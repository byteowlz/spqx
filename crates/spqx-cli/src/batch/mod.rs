//! Sequential, crash-resumable bulk generation. This is not batched decoding.
mod contract;
mod journal;
mod render;
#[cfg(test)]
mod tests;
use crate::{models, CommonOpts};
use anyhow::{bail, Context, Result};
use clap::Args;
use contract::Item;
use serde_json::json;
use spqx_core::{
    conditioning::{hash_bytes, hash_file},
    synthesis::{self, Backend},
};
use std::{collections::BTreeSet, io::Write, path::PathBuf};

#[derive(Debug, Args)]
pub struct BatchArgs {
    /// JSONL jobs: id, text, language; optionally voice, reference pair or instruct.
    #[arg(required_unless_present = "schema")]
    pub jobs: Option<PathBuf>,
    /// Fresh or matching resumable private output directory.
    #[arg(long, required_unless_present = "schema")]
    pub out: Option<PathBuf>,
    #[arg(long)]
    pub voice: Option<String>,
    /// Phase 1 supports only 1. Larger batches require the separate decoding implementation.
    #[arg(long, default_value_t = 1)]
    pub batch: usize,
    /// Base added to a stable SHA256(id) seed, reduced to 63 bits.
    #[arg(long, default_value_t = 0)]
    pub seed: u64,
    /// Reject when raw audio exceeds character count times this plus 3 seconds.
    #[arg(long, default_value_t = 0.3)]
    pub max_seconds_per_char: f64,
    /// Process-local MLX allocator cap in GiB, not a whole-device reservation.
    #[arg(long)]
    pub max_memory_gb: Option<f64>,
    /// Maximum unique prepared voice/language entries. Never evict/re-encode silently.
    #[arg(long, default_value_t = 64)]
    pub voice_cache_size: usize,
    /// Print the job JSON schema without loading assets or creating outputs.
    #[arg(long)]
    pub schema: bool,
}
fn emit(writer: &mut impl Write, value: serde_json::Value) -> Result<()> {
    serde_json::to_writer(&mut *writer, &value)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}
fn memory_bytes(value: Option<f64>) -> Result<Option<usize>> {
    value
        .map(|v| {
            if !v.is_finite() || v <= 0.0 || v > 1024.0 {
                bail!("invalid memory limit (0 < GiB <= 1024)");
            }
            Ok((v * 1073741824.0).floor() as usize)
        })
        .transpose()
}
fn model_hash(
    model: &std::path::Path,
    config: &crate::config::Config,
    backend: Backend,
) -> Result<String> {
    let mut artifacts = vec![contract::fingerprint(model)?];
    if backend == Backend::Ggml {
        let base = if model.is_dir() {
            model
        } else {
            model.parent().context("GGUF parent missing")?
        };
        let codec = config
            .engine
            .codec
            .clone()
            .unwrap_or_else(|| base.join("qwen-tokenizer-12hz-F32.gguf"));
        artifacts.push(contract::fingerprint(&codec)?);
    }
    Ok(hash_bytes(&serde_json::to_vec(&artifacts)?))
}
fn validate_scopes(items: &[Item], backend: Backend, capacity: usize) -> Result<()> {
    let keys: BTreeSet<_> = items
        .iter()
        .filter(|i| i.source.is_ok())
        .map(|i| &i.key)
        .collect();
    let modes: BTreeSet<_> = items
        .iter()
        .filter_map(|i| i.source.as_ref().ok().map(|s| s.design()))
        .collect();
    if modes.len() > 1 {
        bail!("one model per run: split Base reference and VoiceDesign jobs");
    }
    if keys.len() > capacity {
        bail!("unique conditioning exceeds --voice-cache-size; split the job or increase the explicit bound");
    }
    if backend != Backend::Mlx && keys.len() > 1 {
        bail!("phase 1 GGML supports one fixed voice/language per invocation; no model-per-voice fallback");
    }
    if ![Backend::Mlx, Backend::Ggml].contains(&backend) {
        bail!("batch requires an engine with qualified request seeds");
    }
    Ok(())
}
pub fn run(args: BatchArgs, common: &CommonOpts) -> Result<()> {
    if args.schema {
        println!(
            "{}",
            serde_json::to_string_pretty(&schemars::schema_for!(contract::Job))?
        );
        return Ok(());
    }
    if args.batch != 1 {
        bail!("true batched decoding is phase 2; this implementation requires --batch 1");
    }
    if args.voice_cache_size == 0
        || args.voice_cache_size > 64
        || !args.max_seconds_per_char.is_finite()
        || args.max_seconds_per_char <= 0.0
        || args.max_seconds_per_char > 10.0
    {
        bail!("invalid conditioning/duration limits");
    }
    let jobs = args.jobs.as_ref().context("JOBS.jsonl is required")?;
    let out = args.out.as_ref().context("--out is required")?;
    let config = common.load_config()?;
    let items = contract::items(
        &config,
        contract::load(jobs)?,
        args.voice.as_deref(),
        args.seed,
        jobs.parent().unwrap_or(std::path::Path::new(".")),
    )?;
    let design = items
        .iter()
        .any(|i| i.source.as_ref().is_ok_and(|s| s.design()));
    let model = models::resolve_for(
        &config,
        if design {
            models::Purpose::Design
        } else {
            models::Purpose::Clone
        },
    )?;
    let backend = synthesis::select_backend(&model, config.engine.backend)?;
    validate_scopes(&items, backend, args.voice_cache_size)?;
    let cap = memory_bytes(args.max_memory_gb)?;
    // Native progress is redirected before any engine initialization, JSONL uses the saved descriptor.
    let mut progress = spqx_core::stdio::framed_stdout()?;
    let hash = model_hash(&model, &config, backend)?;
    let exe = std::env::current_exe()?;
    let library_hash = config
        .engine
        .library
        .as_ref()
        .map(|p| hash_file(p))
        .transpose()?;
    let metal = if backend == Backend::Mlx {
        Some(hash_file(
            &exe.parent()
                .context("binary directory missing")?
                .join("mlx.metallib"),
        )?)
    } else {
        None
    };
    let identity = json!({"version":1,"jobs":items.iter().map(|i|&i.hash).collect::<Vec<_>>(),
        "base_seed":args.seed,"seed_scheme":"sha256-id-le64-add-mod63-v1","model_sha256":hash,
        "engine":backend,"device":config.engine.device,"sampling":config.sampling,"sample_rate":config.audio.sample_rate_hz,
        "max_seconds_per_char":args.max_seconds_per_char,"binary_sha256":hash_file(&exe)?,
        "library_sha256":library_hash,"metallib_sha256":metal,"cuda_visible_devices":std::env::var("CUDA_VISIBLE_DEVICES").ok()});
    let mut journal = journal::Journal::open(out, &identity, &items)?;
    emit(
        &mut progress,
        json!({"type":"start","items":items.len(),"batch":1,"engine":backend,"model_sha256":hash}),
    )?;
    let pending = items
        .iter()
        .find(|i| !journal.done(&i.job.id) && i.source.is_ok());
    let _memory = synthesis::memory::MemoryLimit::apply(backend, cap)?;
    let mut renderer = if let Some(first) = pending {
        emit(&mut progress, json!({"type":"model_loading"}))?;
        let engine = render::Renderer::load(&config, &model, backend, first)?;
        if model_hash(&model, &config, backend)? != hash {
            bail!("model artifacts changed during load");
        }
        emit(&mut progress, json!({"type":"model_loaded"}))?;
        Some(engine)
    } else {
        None
    };
    for item in &items {
        if journal.done(&item.job.id) {
            emit(
                &mut progress,
                json!({"type":"skipped","id":item.job.id,"seed":item.seed}),
            )?;
            continue;
        }
        journal.begin(item)?;
        emit(
            &mut progress,
            json!({"type":"attempt","id":item.job.id,"seed":item.seed}),
        )?;
        let result = match &item.source {
            Err(reason) => Err(anyhow::anyhow!(reason.clone())),
            Ok(_) => renderer
                .as_mut()
                .context("model owner unavailable")?
                .render(
                    item,
                    item.job.text.chars().count() as f64 * args.max_seconds_per_char + 3.0,
                ),
        };
        match result {
            Ok(audio) => {
                let clip = journal::Clip {
                    id: item.job.id.clone(),
                    text: item.job.text.clone(),
                    language: item.job.language.clone(),
                    seconds: audio.samples.len() as f64 / config.audio.sample_rate_hz as f64,
                    sample_rate: config.audio.sample_rate_hz,
                    sha256: String::new(),
                    engine: format!("{backend:?}").to_ascii_lowercase(),
                    model_sha256: hash.clone(),
                    seed: item.seed,
                    source_sha256: item.key.clone(),
                    wall_seconds: audio.wall,
                    peak_mlx_bytes: audio.peak,
                };
                let clip = journal.complete(item, clip, &audio.samples)?;
                emit(
                    &mut progress,
                    json!({"type":"completed","id":clip.id,"seed":clip.seed,"sha256":clip.sha256,"seconds":clip.seconds}),
                )?;
            }
            Err(error) => {
                let reason = format!("{error:#}");
                journal.reject(item, reason.clone())?;
                emit(
                    &mut progress,
                    json!({"type":"rejected","id":item.job.id,"seed":item.seed,"reason":reason}),
                )?;
            }
        }
    }
    let (completed, rejected) = journal.counts();
    emit(
        &mut progress,
        json!({"type":"summary","completed":completed,"rejected":rejected,"success":rejected==0}),
    )
}
