//! Bridge from CLI config/flags to the spqx-core inference engine: model and
//! reference resolution plus streaming ICL synthesis.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use spqx_core::audio::resample;
use spqx_core::synthesis::{Sampling, Session, Stop};

use crate::config::Config;
use crate::paths;

/// A resolved reference voice (audio + transcript) for ICL cloning.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Reference {
    pub wav: PathBuf,
    pub text: String,
    pub label: String,
    pub frozen: Option<spqx_core::conditioning::FrozenConditioning>,
    pub icl_context: Option<spqx_core::icl::IclContext>,
    pub seed: Option<u64>,
}

/// Resolve or acquire the configured pinned model (explicit paths stay local).
pub fn resolve_model_dir(config: &Config) -> Result<PathBuf> {
    crate::models::resolve(config)
}

/// Resolve a reference voice from explicit paths, else a registry voice name,
/// else the config default voice.
pub fn resolve_reference(
    config: &Config,
    voice: Option<&str>,
    ref_audio: Option<&Path>,
    ref_text: Option<&str>,
    ref_text_file: Option<&Path>,
) -> Result<Reference> {
    if let Some(wav) = ref_audio {
        let text = if let Some(text) = ref_text {
            text.to_string()
        } else if let Some(file) = ref_text_file {
            std::fs::read_to_string(file)
                .with_context(|| format!("reading ref text file {}", file.display()))?
                .trim()
                .to_string()
        } else {
            bail!("--ref-audio requires --ref-text or --ref-text-file");
        };
        return Ok(Reference {
            wav: wav.to_path_buf(),
            text,
            label: wav.display().to_string(),
            frozen: None,
            icl_context: None,
            seed: None,
        });
    }

    let name = voice.unwrap_or(&config.voice.default);
    let dir = voices_dir(config)?.join(name);
    let wav = dir.join("reference.wav");
    let txt = dir.join("reference.txt");
    if !wav.exists() || !txt.exists() {
        bail!(
            "voice '{name}' not found in the registry ({}). Add one with \
             `spqx voices add {name} --ref-audio <wav> --ref-text-file <txt>`, \
             or pass --ref-audio/--ref-text directly.",
            dir.display()
        );
    }
    let text = std::fs::read_to_string(&txt)
        .with_context(|| format!("reading {}", txt.display()))?
        .trim()
        .to_string();
    Ok(Reference {
        wav,
        text,
        label: name.to_string(),
        frozen: None,
        icl_context: None,
        seed: None,
    })
}

pub fn voices_dir(config: &Config) -> Result<PathBuf> {
    match &config.paths.voices_dir {
        Some(dir) => Ok(expand(dir)),
        None => paths::voices_dir(),
    }
}

/// Timing/summary of one synthesis run.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SynthStats {
    pub backend: String,
    #[serde(default)]
    pub model_resolve_s: f64,
    #[serde(default)]
    pub prepare_s: f64,
    #[serde(default)]
    pub cache_hit: bool,
    #[serde(default)]
    pub request_ttfa_s: f64,
    pub ttfa_s: f64,
    pub wall_s: f64,
    pub audio_s: f64,
    pub sample_rate: u32,
    /// False when generation hit the frame cap instead of emitting EOS, which
    /// means the utterance is cut off mid-sentence.
    pub eos_reached: bool,
}

/// Load the model, build an ICL session for `reference`, and stream synthesis
/// of `text`. `on_chunk` receives f32 PCM as it is produced; the first chunk
/// has already had leading-non-speech gating applied.
pub fn synthesize_streaming(
    config: &Config,
    reference: &Reference,
    text: &str,
    on_chunk: impl FnMut(&[f32]) + Send,
) -> Result<SynthStats> {
    // Keep the engine's println! progress off the CLI's stdout so `--json`
    // and piped output stay clean; it still reaches a human via stderr.
    let _stdout_guard = spqx_core::stdio::StdoutGuard::new()?;

    let started = std::time::Instant::now();
    let model = resolve_model_dir(config)?;
    let model_resolve_s = started.elapsed().as_secs_f64();
    let prepared = std::time::Instant::now();
    let session = prepare_session(config, reference, &model)?;
    let prepare_s = prepared.elapsed().as_secs_f64();
    let mut stats = stream_session(
        config,
        &session,
        text,
        reference.frozen.is_none(),
        on_chunk,
        || false,
    )?;
    stats.model_resolve_s = model_resolve_s;
    stats.prepare_s = prepare_s;
    stats.request_ttfa_s = model_resolve_s + prepare_s + stats.ttfa_s;
    Ok(stats)
}

/// Prepare once from an already resolved model; warm and cold paths share this seam.
pub(crate) fn prepare_session(
    config: &Config,
    reference: &Reference,
    model: &Path,
) -> Result<Session> {
    let language = spqx_core::worker::normalize_language(&config.voice.language);
    if let Some(speaker) = &reference.frozen {
        if let Some(context) = &reference.icl_context {
            let prompt = spqx_core::icl::FrozenIcl::new(speaker.clone(), context.clone())?;
            Session::load_frozen_icl(model, &prompt, &language, reference.seed, &config.engine)
        } else {
            Session::load_frozen(model, speaker, &language, reference.seed, &config.engine)
        }
    } else {
        if reference.icl_context.is_some() {
            bail!("ICL context has no frozen speaker vector; no reference fallback");
        }
        Session::load(
            model,
            &reference.wav,
            &reference.text,
            &language,
            &config.engine,
        )?
        .with_seed(reference.seed)
    }
}

/// One explicit frozen-mode choice shared by preview and canonical consumption.
pub(crate) fn load_frozen_session(
    config: &Config,
    speaker: &spqx_core::conditioning::FrozenConditioning,
    context: Option<&spqx_core::icl::IclContext>,
    language: &str,
    seed: Option<u64>,
) -> Result<Session> {
    let model = resolve_model_dir(config)?;
    if let Some(context) = context {
        let prompt = spqx_core::icl::FrozenIcl::new(speaker.clone(), context.clone())?;
        Session::load_frozen_icl(&model, &prompt, language, seed, &config.engine)
    } else {
        Session::load_frozen(&model, speaker, language, seed, &config.engine)
    }
}
/// Native description-only generation; never resolves or substitutes a registry reference.
/// Returns generation statistics and preparation time separately. No audio postprocessing.
pub fn design_streaming(
    config: &Config,
    description: &str,
    seed: Option<u64>,
    text: &str,
    on_chunk: impl FnMut(&[f32]) + Send,
) -> Result<(SynthStats, f64, PathBuf)> {
    let _stdout_guard = spqx_core::stdio::StdoutGuard::new()?;
    let started = std::time::Instant::now();
    let model = crate::models::resolve_for(config, crate::models::Purpose::Design)?;
    let session = Session::load_voice_design(
        &model,
        description,
        &spqx_core::worker::normalize_language(&config.voice.language),
        seed,
        &config.engine,
    )?;
    let prepare_s = started.elapsed().as_secs_f64();
    Ok((
        stream_session(config, &session, text, false, on_chunk, || false)?,
        prepare_s,
        model,
    ))
}

pub(crate) fn stream_session(
    config: &Config,
    session: &Session,
    text: &str,
    gate_leading: bool,
    mut on_chunk: impl FnMut(&[f32]) + Send,
    cancelled: impl Fn() -> bool + Send + Sync,
) -> Result<SynthStats> {
    let sample_rate = config.audio.sample_rate_hz;
    let started = std::time::Instant::now();
    let mut ttfa_s = 0.0;
    let mut first = true;
    let mut audio_samples = 0usize;

    let sampling = Sampling {
        temperature: config.sampling.temperature,
        top_k: config.sampling.top_k,
        max_new_tokens: 1536,
        chunk_size: 4,
    };
    let mut stream_error = None;
    let stop = session.synthesize(
        text,
        &sampling,
        |chunk, chunk_sr| {
            let mut buffer = match normalized_chunk(chunk, chunk_sr, sample_rate) {
                Ok(buffer) => buffer,
                Err(error) => {
                    stream_error = Some(error);
                    return false;
                }
            };
            if first {
                first = false;
                ttfa_s = started.elapsed().as_secs_f64();
                if gate_leading {
                    spqx_core::postprocess::gate_leading_nonspeech(buffer.to_mut(), sample_rate);
                }
            }
            audio_samples += buffer.len();
            on_chunk(&buffer);
            true
        },
        &cancelled,
    )?;
    if let Some(error) = stream_error {
        return Err(error);
    }

    if cancelled() || stop == Stop::Cancelled {
        bail!("synthesis cancelled");
    }
    Ok(SynthStats {
        backend: session.backend_name().to_string(),
        request_ttfa_s: ttfa_s,
        ttfa_s,
        wall_s: started.elapsed().as_secs_f64(),
        audio_s: audio_samples as f64 / sample_rate as f64,
        sample_rate,
        eos_reached: stop == Stop::Eos,
        ..Default::default()
    })
}

pub(crate) fn normalized_chunk(
    samples: &[f32],
    source: u32,
    target: u32,
) -> Result<std::borrow::Cow<'_, [f32]>> {
    if source == target {
        return Ok(std::borrow::Cow::Borrowed(samples));
    }
    Ok(std::borrow::Cow::Owned(resample(samples, source, target)?))
}

pub(crate) fn expand(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(path)
}

#[cfg(test)]
mod chunk_tests {
    use super::*;
    #[test]
    fn same_rate_borrows_exact_bits_and_mutating_gate_cannot_change_the_source() {
        let source = [f32::from_bits(0x80000000), f32::from_bits(1), 0.25];
        let mut chunk = normalized_chunk(&source, 24000, 24000).unwrap();
        assert!(matches!(chunk, std::borrow::Cow::Borrowed(_)));
        assert_eq!(chunk.as_ptr(), source.as_ptr());
        chunk.to_mut()[2] = 0.5;
        assert_eq!(source[2], 0.25);
        assert_eq!(chunk[0].to_bits(), 0x80000000);
        assert_eq!(chunk[1].to_bits(), 1);
    }
    #[test]
    fn resampling_remains_the_existing_core_operation() {
        let source: Vec<f32> = (0..2400).map(|n| (n as f32 * 0.1).sin() * 0.1).collect();
        let expected = resample(&source, 24000, 16000).unwrap();
        let actual = normalized_chunk(&source, 24000, 16000).unwrap();
        assert!(matches!(actual, std::borrow::Cow::Owned(_)));
        assert!(actual
            .iter()
            .zip(&expected)
            .all(|(a, b)| a.to_bits() == b.to_bits()));
        assert_eq!(actual.len(), expected.len());
    }
}
