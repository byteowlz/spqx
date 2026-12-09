use super::contract::{Item, Source};
use crate::{config::Config, engine};
use anyhow::{bail, Context, Result};
use spqx_core::synthesis::{Backend, Sampling, Session, Stop};
use std::{
    collections::HashMap,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};
pub(super) struct Audio {
    pub samples: Vec<f32>,
    pub wall: f64,
    pub peak: Option<usize>,
}
pub(super) struct Renderer {
    owner: Session,
    cache: HashMap<String, (String, Session)>,
    config: Config,
    backend: Backend,
}
impl Renderer {
    pub fn load(config: &Config, model: &Path, backend: Backend, first: &Item) -> Result<Self> {
        let source = first
            .source
            .as_ref()
            .map_err(|e| anyhow::anyhow!(e.clone()))?;
        let owner = if backend == Backend::Mlx {
            Session::load_model(model, &config.engine, source.design())?
        } else {
            match source {
                Source::Reference { wav, text, .. } => {
                    Session::load(model, wav, text, &first.job.language, &config.engine)?
                }
                Source::Description { instruct } => Session::load_voice_design(
                    model,
                    instruct,
                    &first.job.language,
                    None,
                    &config.engine,
                )?,
            }
        };
        Ok(Self {
            owner,
            cache: HashMap::new(),
            config: config.clone(),
            backend,
        })
    }
    fn session(&mut self, item: &Item) -> Result<&Session> {
        if self.backend != Backend::Mlx {
            return Ok(&self.owner);
        }
        if !self.cache.contains_key(&item.key) {
            let source = item
                .source
                .as_ref()
                .map_err(|e| anyhow::anyhow!(e.clone()))?;
            let source_id = spqx_core::conditioning::hash_bytes(&serde_json::to_vec(source)?);
            let prepared = match source {
                Source::Reference { wav, text, .. } => {
                    if let Some((_, existing)) =
                        self.cache.values().find(|(key, _)| key == &source_id)
                    {
                        existing.prepare_language(&item.job.language)?
                    } else {
                        self.owner
                            .prepare_reference(wav, text, &item.job.language)?
                    }
                }
                Source::Description { instruct } => self
                    .owner
                    .prepare_description(instruct, &item.job.language)?,
            };
            source.check()?;
            self.cache.insert(item.key.clone(), (source_id, prepared));
        }
        Ok(&self
            .cache
            .get(&item.key)
            .context("prepared voice disappeared")?
            .1)
    }
    pub fn render(&mut self, item: &Item, ceiling: f64) -> Result<Audio> {
        let started = Instant::now();
        let config = self.config.clone();
        let backend = self.backend;
        let session = self.session(item)?;
        let source = item
            .source
            .as_ref()
            .map_err(|e| anyhow::anyhow!(e.clone()))?;
        source.check()?;
        let sampling = Sampling {
            temperature: config.sampling.temperature,
            top_k: config.sampling.top_k,
            max_new_tokens: 1536,
            chunk_size: 4,
        };
        let limited = AtomicBool::new(false);
        let mut error = None;
        let mut samples = Vec::new();
        let mut first = true;
        let limit = (ceiling * config.audio.sample_rate_hz as f64).floor() as usize;
        let stop = session.synthesize_seeded(
            &item.job.text,
            &sampling,
            item.seed,
            |chunk, rate| {
                let mut buffer =
                    match engine::normalized_chunk(chunk, rate, config.audio.sample_rate_hz) {
                        Ok(b) => b,
                        Err(e) => {
                            error = Some(e);
                            return false;
                        }
                    };
                if first {
                    first = false;
                    if !source.design() {
                        spqx_core::postprocess::gate_leading_nonspeech(
                            buffer.to_mut(),
                            config.audio.sample_rate_hz,
                        );
                    }
                }
                if buffer.iter().any(|v| !v.is_finite()) {
                    error = Some(anyhow::anyhow!("nonfinite generated audio"));
                    return false;
                }
                if samples.len().saturating_add(buffer.len()) > limit {
                    limited.store(true, Ordering::Relaxed);
                    return false;
                }
                samples.extend_from_slice(&buffer);
                true
            },
            || limited.load(Ordering::Relaxed),
        );
        session.clear_cache();
        let stop = stop?;
        if let Some(error) = error {
            return Err(error);
        }
        if limited.load(Ordering::Relaxed) {
            bail!("duration_ceiling");
        }
        if stop != Stop::Eos {
            bail!("generation stopped without EOS ({})", stop.as_str());
        }
        let trailing = spqx_core::postprocess::trailing_nonspeech_seconds(
            &samples,
            config.audio.sample_rate_hz,
        );
        if trailing > 3.0 {
            bail!("generation collapsed into sustained trailing non-speech");
        }
        spqx_core::postprocess::trim_trailing_nonspeech(
            &mut samples,
            config.audio.sample_rate_hz,
            0.5,
        );
        if samples.is_empty()
            || samples.iter().map(|v| v * v).sum::<f32>() / (samples.len() as f32) < 1e-10
        {
            bail!("empty/near-silent generated audio");
        }
        source.check()?;
        let peak = spqx_core::synthesis::memory::usage(backend)?.map(|(_, peak)| peak);
        Ok(Audio {
            samples,
            wall: started.elapsed().as_secs_f64(),
            peak,
        })
    }
}
