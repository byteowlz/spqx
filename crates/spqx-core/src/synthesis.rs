//! Whole-pipeline prepared synthesis shared by CLI and framed workers.
use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Complete model execution engine, distinct from its compute device.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    /// Select by model format and compiled availability; never uses a hosted service.
    #[default]
    Auto,
    /// Apple Silicon MLX.
    Mlx,
    /// Portable whole-pipeline GGML/libqwen.
    Ggml,
    /// Legacy dense libtorch engine, when compiled in.
    Tch,
}
/// Engine settings; explicit device requests do not silently fall back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct EngineOptions {
    /// Execution engine.
    pub backend: Backend,
    /// auto, cpu, cuda[:N], vulkan[:N], or an explicit GGML device name.
    pub device: String,
    /// GGML tokenizer/codec GGUF; not needed for a native model directory.
    pub codec: Option<PathBuf>,
    /// Trusted pinned native runtime. Otherwise only executable-relative paths are searched.
    pub library: Option<PathBuf>,
}
impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            backend: Backend::Auto,
            device: "auto".into(),
            codec: None,
            library: None,
        }
    }
}
/// Per-request sampling; reference state is prepared independently.
#[derive(Debug, Clone)]
pub struct Sampling {
    /// Sampling temperature.
    pub temperature: f64,
    /// Top-k sampling cutoff.
    pub top_k: i64,
    /// Maximum codec frames. Reaching it is not successful completion.
    pub max_new_tokens: i64,
    /// Native engine streaming chunk size.
    pub chunk_size: usize,
}
/// Why synthesis ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// End-of-sequence before the frame cap.
    Eos,
    /// Output hit its hard frame bound.
    CapReached,
    /// Caller requested cancellation.
    Cancelled,
}
impl Stop {
    /// A rejected audio callback must win even over an already observed EOS.
    pub(crate) fn after_callback(self, keep_running: bool) -> Self {
        if keep_running {
            self
        } else {
            Self::Cancelled
        }
    }
    /// Whether the utterance was truncated.
    pub fn truncated(self) -> bool {
        self == Self::CapReached
    }
    /// Stable status-event label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eos => "eos",
            Self::CapReached => "cap_reached",
            Self::Cancelled => "cancelled",
        }
    }
}
/// Resolve engine selection without loading weights or allocating an accelerator.
pub fn select_backend(model: &Path, requested: Backend) -> Result<Backend> {
    let gguf = model.extension().is_some_and(|e| e == "gguf")
        || model.join("qwen-talker-0.6b-base-Q8_0.gguf").is_file();
    let selected = match requested {
        Backend::Auto if gguf => Backend::Ggml,
        Backend::Auto if cfg!(spqx_mlx) => Backend::Mlx,
        Backend::Auto if cfg!(feature = "tch-backend") => Backend::Tch,
        Backend::Auto => {
            bail!("this build requires GGUF model assets; select a GGUF model and codec")
        }
        other => other,
    };
    let available = match selected {
        Backend::Mlx => cfg!(spqx_mlx),
        Backend::Tch => cfg!(feature = "tch-backend"),
        Backend::Ggml => cfg!(feature = "qwentts"),
        Backend::Auto => false,
    };
    if !available {
        bail!("requested engine {selected:?} is not available in this build/target");
    }
    Ok(selected)
}
/// Canonical GGML device name. None deliberately delegates auto selection to GGML.
pub fn ggml_device(device: &str) -> Result<Option<String>> {
    let value = device.trim();
    if value.eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    if value.eq_ignore_ascii_case("cpu") {
        return Ok(Some("CPU".into()));
    }
    for (prefix, canonical) in [("cuda", "CUDA"), ("vulkan", "Vulkan"), ("sycl", "SYCL")] {
        if value.eq_ignore_ascii_case(prefix) {
            return Ok(Some(format!("{canonical}0")));
        }
        if let Some((head, index)) = value.split_once(':') {
            if head.eq_ignore_ascii_case(prefix) {
                let index: u32 = index
                    .parse()
                    .context("device index must be a nonnegative integer")?;
                return Ok(Some(format!("{canonical}{index}")));
            }
        }
    }
    if value.is_empty() || value.bytes().any(|c| c.is_ascii_whitespace() || c == 0) {
        bail!("invalid compute device name");
    }
    Ok(Some(value.to_owned()))
}

/// Process-local allocator bounds and memory observations.
pub mod memory;

/// One loaded engine with checkpoint-scoped reference or description conditioning.
/// A description session samples candidates; it does not establish a persistent voice identity.
pub struct Session {
    default_seed: Option<u64>,
    kind: Backend,
    inner: Inner,
}
enum Inner {
    #[cfg(any(spqx_mlx, feature = "tch-backend"))]
    Native(Box<NativeSession>),
    #[cfg(feature = "qwentts")]
    Ggml(crate::ggml::Session),
}
impl Session {
    /// Load a local model and prepare a reference once for repeated requests.
    pub fn load(
        model: &Path,
        reference: &Path,
        transcript: &str,
        language: &str,
        options: &EngineOptions,
    ) -> Result<Self> {
        Self::load_reference(model, reference, transcript, language, options, false)
    }
    /// Load one model plus reusable reference encoders for a bounded voice bank.
    pub fn load_voice_bank(
        model: &Path,
        reference: &Path,
        transcript: &str,
        language: &str,
        options: &EngineOptions,
    ) -> Result<Self> {
        Self::load_reference(model, reference, transcript, language, options, true)
    }
    fn load_reference(
        model: &Path,
        reference: &Path,
        transcript: &str,
        language: &str,
        options: &EngineOptions,
        reuse: bool,
    ) -> Result<Self> {
        if transcript.trim().is_empty() {
            bail!("reference transcript must not be empty");
        }
        let _ = reuse;
        let kind = select_backend(model, options.backend)?;
        let inner = match kind {
            #[cfg(any(spqx_mlx, feature = "tch-backend"))]
            Backend::Mlx | Backend::Tch => Inner::Native(Box::new(NativeSession::load(
                model, reference, transcript, language, options, reuse,
            )?)),
            #[cfg(feature = "qwentts")]
            Backend::Ggml => Inner::Ggml(crate::ggml::Session::load(
                model, reference, transcript, language, options,
            )?),
            _ => bail!("engine is not compiled in"),
        };
        Ok(Self {
            kind,
            inner,
            default_seed: None,
        })
    }
    /// Load a VoiceDesign checkpoint once, without reference audio or a preset speaker.
    /// Repeated synthesis reuses the model and description, not an enrolled identity.
    /// Only the pinned GGML engine implements this operation; no backend/SDK fallback.
    /// A seed is scoped to this engine/checkpoint, not portable voice conditioning.
    pub fn load_voice_design(
        model: &Path,
        description: &str,
        language: &str,
        seed: Option<u64>,
        options: &EngineOptions,
    ) -> Result<Self> {
        let seed = validate_design(description, language, seed)?;
        Self::load_conditioned(
            model,
            language,
            options,
            PreparedInput::Description { description, seed },
        )
    }
    /// Load an exact saved raw speaker vector, without reference encoding or ICL substitution.
    /// The consuming backend/artifacts must match; native validates model width before generation.
    pub fn load_frozen(
        model: &Path,
        frozen: &crate::conditioning::FrozenConditioning,
        language: &str,
        seed: Option<u64>,
        options: &EngineOptions,
    ) -> Result<Self> {
        frozen.validate()?;
        let seed = checked_seed(seed)?;
        Self::load_conditioned(
            model,
            language,
            options,
            PreparedInput::Frozen { frozen, seed },
        )
    }
    /// Load the exact speaker vector, original reference codes and text; never reads a source WAV.
    pub fn load_frozen_icl(
        model: &Path,
        prompt: &crate::icl::FrozenIcl,
        language: &str,
        seed: Option<u64>,
        options: &EngineOptions,
    ) -> Result<Self> {
        prompt.validate()?;
        if language.trim().is_empty() || language.len() > 64 || language.contains('\0') {
            bail!("invalid frozen ICL target language");
        }
        Self::load_conditioned(
            model,
            language,
            options,
            PreparedInput::Icl {
                prompt,
                seed: checked_seed(seed)?,
            },
        )
    }
    fn load_conditioned(
        model: &Path,
        language: &str,
        options: &EngineOptions,
        input: PreparedInput<'_>,
    ) -> Result<Self> {
        let kind = select_backend(model, options.backend)?;
        let inner = match kind {
            #[cfg(feature = "qwentts")]
            Backend::Ggml => Inner::Ggml(match input {
                PreparedInput::Description { description, seed } => {
                    crate::ggml::Session::load_voice_design(
                        model,
                        description,
                        language,
                        seed,
                        options,
                    )?
                }
                PreparedInput::Frozen { frozen, seed } => {
                    crate::ggml::Session::load_frozen(model, frozen, language, seed, options)?
                }
                PreparedInput::Icl { prompt, seed } => {
                    crate::ggml::Session::load_frozen_icl(model, prompt, language, seed, options)?
                }
            }),
            #[cfg(spqx_mlx)]
            Backend::Mlx => Inner::Native(Box::new(match input {
                PreparedInput::Description { description, seed } => NativeSession::load_design(
                    model,
                    description,
                    language,
                    u64::try_from(seed).ok(),
                    options,
                )?,
                PreparedInput::Icl { prompt, seed } => NativeSession::load_frozen_icl(
                    model,
                    prompt,
                    language,
                    u64::try_from(seed).ok(),
                    options,
                )?,
                PreparedInput::Frozen { .. } => {
                    bail!("vector-only frozen conditioning is not implemented for MLX; no fallback")
                }
            })),
            _ => bail!(
                "{} is not implemented for {kind:?}; no fallback",
                "requested non-reference conditioning"
            ),
        };
        Ok(Self {
            kind,
            inner,
            default_seed: None,
        })
    }
    /// Whether additional reference voices can share this session's loaded model.
    /// Unsupported engines must not emulate reuse by loading a model per voice.
    pub fn supports_voice_reuse(&self) -> bool {
        #[cfg(spqx_mlx)]
        if let Inner::Native(native) = &self.inner {
            return native.encoders.is_some();
        }
        false
    }

    /// Prepare another voice/language while retaining the same immutable MLX model.
    /// Generated KV and vocoder state are still fresh for every utterance.
    pub fn prepare_reference(
        &self,
        reference: &Path,
        transcript: &str,
        language: &str,
    ) -> Result<Self> {
        if transcript.trim().is_empty()
            || transcript.contains('\0')
            || language.is_empty()
            || language.contains('\0')
        {
            bail!("invalid voice reference transcript/language");
        }
        #[cfg(spqx_mlx)]
        if let Inner::Native(native) = &self.inner {
            return Ok(Self {
                kind: self.kind,
                default_seed: self.default_seed,
                inner: Inner::Native(Box::new(
                    native.prepare_reference(reference, transcript, language)?,
                )),
            });
        }
        let _ = reference;
        bail!("shared-model per-request voice preparation is unavailable for this engine")
    }

    /// Rebuild only language-dependent reference prefixes, sharing the encoded voice and model.
    pub fn prepare_language(&self, language: &str) -> Result<Self> {
        #[cfg(spqx_mlx)]
        if let Inner::Native(native) = &self.inner {
            return Ok(Self {
                kind: self.kind,
                default_seed: self.default_seed,
                inner: Inner::Native(Box::new(native.prepare_language(language)?)),
            });
        }
        let _ = language;
        bail!("shared-model language preparation is unavailable for this engine")
    }

    /// Export the raw speaker vector from native reference preparation, without recognition enrollment.
    pub fn frozen_conditioning(&self) -> Result<crate::conditioning::FrozenConditioning> {
        match &self.inner {
            #[cfg(feature = "qwentts")]
            Inner::Ggml(engine) => engine.frozen_conditioning(),
            #[cfg(any(spqx_mlx, feature = "tch-backend"))]
            _ => bail!("raw conditioning export is not implemented for this engine; no fallback"),
        }
    }
    /// Explicit complete ICL export; unsupported engines/modes never return a vector-only substitute.
    pub fn frozen_icl(&self) -> Result<crate::icl::FrozenIcl> {
        match &self.inner {
            #[cfg(feature = "qwentts")]
            Inner::Ggml(engine) => engine.frozen_icl(),
            #[cfg(spqx_mlx)]
            Inner::Native(engine) => engine.frozen_icl(),
            #[cfg(all(feature = "tch-backend", not(spqx_mlx)))]
            _ => bail!("full ICL export is not implemented for this engine; no fallback"),
        }
    }
    /// Selected engine name (not a claim that an automatic device was observed).
    pub fn backend_name(&self) -> &'static str {
        match self.kind {
            Backend::Mlx => "mlx",
            Backend::Tch => "tch",
            Backend::Ggml => "ggml",
            Backend::Auto => "auto",
        }
    }
    /// Select a default request seed without reloading conditioning or weights.
    pub fn with_seed(mut self, seed: Option<u64>) -> Result<Self> {
        checked_seed(seed)?;
        if seed.is_some() && self.kind == Backend::Tch {
            bail!("deterministic request seeds are unavailable for legacy tch");
        }
        self.default_seed = seed;
        Ok(self)
    }
    /// Stream one independently seeded utterance, scoped to the engine/model.
    pub fn synthesize_seeded<F, C>(
        &self,
        text: &str,
        sampling: &Sampling,
        seed: u64,
        audio: F,
        cancelled: C,
    ) -> Result<Stop>
    where
        F: FnMut(&[f32], u32) -> bool + Send,
        C: Fn() -> bool + Send + Sync,
    {
        checked_seed(Some(seed))?;
        if self.kind == Backend::Tch {
            bail!("deterministic request seeds are unavailable for legacy tch");
        }
        self.synthesize_request(text, sampling, Some(seed), audio, cancelled)
    }
    /// Load one unconditioned MLX owner, not a model per voice.
    pub fn load_model(model: &Path, options: &EngineOptions, design: bool) -> Result<Self> {
        #[cfg(spqx_mlx)]
        if select_backend(model, options.backend)? == Backend::Mlx {
            return Ok(Self {
                kind: Backend::Mlx,
                default_seed: None,
                inner: Inner::Native(Box::new(NativeSession::load_model(model, options, design)?)),
            });
        }
        let _ = (model, options, design);
        bail!("unconditioned model sharing is currently available only for MLX")
    }
    /// Prepare another description/language on the same VoiceDesign owner.
    pub fn prepare_description(&self, description: &str, language: &str) -> Result<Self> {
        validate_design(description, language, None)?;
        #[cfg(spqx_mlx)]
        if let Inner::Native(native) = &self.inner {
            crate::voice_design::check_model(native.inference.config())?;
            let session = native
                .inference
                .prepare_voice_design_session(description, language)?;
            return Ok(Self {
                kind: self.kind,
                default_seed: self.default_seed,
                inner: Inner::Native(Box::new(NativeSession {
                    model: native.model.clone(),
                    inference: std::rc::Rc::clone(&native.inference),
                    encoders: None,
                    mode: NativeMode::Design {
                        session,
                        seed: None,
                    },
                    reference_data: None,
                })),
            });
        }
        bail!("shared description preparation is unavailable for this engine")
    }
    /// Stream decoded mono f32 PCM. Callbacks may execute on the native worker thread.
    pub fn synthesize<F, C>(
        &self,
        text: &str,
        sampling: &Sampling,
        audio: F,
        cancelled: C,
    ) -> Result<Stop>
    where
        F: FnMut(&[f32], u32) -> bool + Send,
        C: Fn() -> bool + Send + Sync,
    {
        self.synthesize_request(text, sampling, self.default_seed, audio, cancelled)
    }
    fn synthesize_request<F, C>(
        &self,
        text: &str,
        sampling: &Sampling,
        seed_override: Option<u64>,
        audio: F,
        cancelled: C,
    ) -> Result<Stop>
    where
        F: FnMut(&[f32], u32) -> bool + Send,
        C: Fn() -> bool + Send + Sync,
    {
        if text.trim().is_empty() || text.contains('\0') {
            bail!("synthesis text must be nonempty and without NUL");
        }
        if sampling.max_new_tokens <= 0
            || sampling.chunk_size == 0
            || !sampling.temperature.is_finite()
            || sampling.temperature < 0.0
        {
            bail!("invalid sampling limits");
        }
        match &self.inner {
            #[cfg(any(spqx_mlx, feature = "tch-backend"))]
            Inner::Native(native) => {
                let mut audio = audio;
                let deliver = |samples: &[f32], rate| !cancelled() && audio(samples, rate);
                let stop = match &native.mode {
                    #[cfg(spqx_mlx)]
                    NativeMode::Unprepared => bail!("prepare a voice before synthesis"),
                    NativeMode::Reference(reference) => {
                        #[cfg(spqx_mlx)]
                        let _seed = seed_override.map(|s| crate::random::SeedGuard::new(Some(s)));
                        native.inference.generate_with_icl_session_streaming(
                            reference,
                            text,
                            sampling.temperature,
                            sampling.top_k,
                            sampling.max_new_tokens,
                            sampling.chunk_size,
                            deliver,
                        )?
                    }
                    #[cfg(spqx_mlx)]
                    NativeMode::FrozenIcl { session, seed, .. } => {
                        let _seed = crate::random::SeedGuard::new(seed_override.or(*seed));
                        native.inference.generate_with_icl_session_streaming(
                            session,
                            text,
                            sampling.temperature,
                            sampling.top_k,
                            sampling.max_new_tokens,
                            sampling.chunk_size,
                            deliver,
                        )?
                    }
                    #[cfg(spqx_mlx)]
                    NativeMode::Design { session, seed } => {
                        // Each request replays the same seeded key sequence.
                        let _seed = crate::random::SeedGuard::new(seed_override.or(*seed));
                        native.inference.generate_with_design_session_streaming(
                            session,
                            text,
                            sampling.temperature,
                            sampling.top_k,
                            sampling.max_new_tokens,
                            sampling.chunk_size,
                            deliver,
                        )?
                    }
                };
                Ok(stop)
            }
            #[cfg(feature = "qwentts")]
            Inner::Ggml(engine) => {
                engine.synthesize(text, sampling, seed_override, audio, cancelled)
            }
        }
    }
    /// Drop a prepared session and release unused native allocations afterwards.
    /// A persistent idle worker must not keep freed model weights in the MLX pool.
    pub fn release(self) {
        #[cfg(spqx_mlx)]
        let native = self.kind == Backend::Mlx;
        drop(self);
        #[cfg(spqx_mlx)]
        if native {
            unsafe {
                crate::backend::mlx::ffi::mlx_clear_cache();
            }
        }
    }

    /// Release native transient caches without initializing an unrelated engine.
    pub fn clear_cache(&self) {
        #[cfg(spqx_mlx)]
        if matches!(&self.inner, Inner::Native(_)) {
            unsafe {
                crate::backend::mlx::ffi::mlx_clear_cache();
            }
        }
    }
}

enum PreparedInput<'a> {
    Icl {
        prompt: &'a crate::icl::FrozenIcl,
        seed: i64,
    },
    Description {
        description: &'a str,
        seed: i64,
    },
    Frozen {
        frozen: &'a crate::conditioning::FrozenConditioning,
        seed: i64,
    },
}
fn validate_design(description: &str, language: &str, seed: Option<u64>) -> Result<i64> {
    if description.trim().is_empty() || description.len() > 4096 || description.contains('\0') {
        bail!("VoiceDesign description must be nonempty UTF-8, at most 4096 bytes, without NUL");
    }
    if language.trim().is_empty() || language.contains('\0') {
        bail!("VoiceDesign language must be nonempty and without NUL");
    }
    checked_seed(seed)
}
fn checked_seed(seed: Option<u64>) -> Result<i64> {
    Ok(seed
        .map(i64::try_from)
        .transpose()
        .context("seed exceeds native i64 range")?
        .unwrap_or(-1))
}

#[cfg(all(test, spqx_mlx))]
mod voice_reuse_native_tests;

#[cfg(any(spqx_mlx, feature = "tch-backend"))]
struct NativeSession {
    #[cfg(spqx_mlx)]
    model: PathBuf,
    #[cfg(spqx_mlx)]
    inference: std::rc::Rc<crate::inference::TTSInference>,
    #[cfg(all(feature = "tch-backend", not(spqx_mlx)))]
    inference: crate::inference::TTSInference,
    #[cfg(spqx_mlx)]
    encoders: Option<std::rc::Rc<ReferenceEncoders>>,
    mode: NativeMode,
    #[cfg(spqx_mlx)]
    reference_data: Option<NativeReferenceData>,
}
#[cfg(any(spqx_mlx, feature = "tch-backend"))]
struct PreparedReference {
    session: crate::inference::IclSession,
    embedding: crate::tensor::Tensor,
    codes: Vec<Vec<i64>>,
    audio_sha256: String,
}
#[cfg(any(spqx_mlx, feature = "tch-backend"))]
struct ReferenceEncoders {
    speaker: crate::speaker_encoder::SpeakerEncoder,
    audio: crate::audio_encoder::AudioEncoder,
}
#[cfg(any(spqx_mlx, feature = "tch-backend"))]
impl ReferenceEncoders {
    fn prepare(
        &self,
        inference: &crate::inference::TTSInference,
        reference: &Path,
        transcript: &str,
        language: &str,
    ) -> Result<PreparedReference> {
        let audio_sha256 = crate::conditioning::hash_file(reference)?;
        let (samples, rate) = crate::audio::load_wav_file(
            reference.to_str().context("reference path must be UTF-8")?,
        )?;
        if samples.is_empty() || samples.iter().any(|v| !v.is_finite()) {
            bail!("reference audio must contain finite samples");
        }
        if crate::conditioning::hash_file(reference)? != audio_sha256 {
            bail!("reference audio changed during preparation");
        }
        let wanted = inference.config().speaker_encoder_config.sample_rate;
        let samples = if rate == wanted {
            samples
        } else {
            crate::audio::resample(&samples, rate, wanted)?
        };
        let embedding = self.speaker.extract_embedding(&samples)?;
        let codes = self.audio.encode(&samples)?;
        let session = inference.prepare_icl_session(transcript, &codes, &embedding, language)?;
        Ok(PreparedReference {
            session,
            embedding,
            codes,
            audio_sha256,
        })
    }
}
#[cfg(spqx_mlx)]
struct NativeReferenceData {
    model: std::path::PathBuf,
    text: String,
    audio_sha256: String,
    embedding: crate::tensor::Tensor,
    codes: Vec<Vec<i64>>,
}
#[cfg(any(spqx_mlx, feature = "tch-backend"))]
enum NativeMode {
    #[cfg(spqx_mlx)]
    Unprepared,
    Reference(crate::inference::IclSession),
    #[cfg(spqx_mlx)]
    FrozenIcl {
        session: crate::inference::IclSession,
        prompt: Box<crate::icl::FrozenIcl>,
        seed: Option<u64>,
    },
    #[cfg(spqx_mlx)]
    Design {
        session: crate::inference::DesignSession,
        seed: Option<u64>,
    },
}
#[cfg(any(spqx_mlx, feature = "tch-backend"))]
impl NativeSession {
    #[cfg(spqx_mlx)]
    fn load_model(model: &Path, options: &EngineOptions, design: bool) -> Result<Self> {
        if !["auto", "metal", "gpu"].contains(&options.device.to_lowercase().as_str()) {
            bail!("MLX requires its Metal device");
        }
        let config = crate::config::Qwen3TTSConfig::from_file(&model.join("config.json"))?;
        if design {
            crate::voice_design::check_model(&config)?;
        } else if config.tts_model_type.as_deref() != Some("base") {
            bail!("reference bulk generation requires a Base checkpoint");
        }
        crate::backend::mlx::stream::init_mlx(true);
        let device = crate::tensor::Device::Cpu;
        let inference = crate::inference::TTSInference::new(model, device)?;
        let encoders = if design {
            None
        } else {
            Some(std::rc::Rc::new(ReferenceEncoders {
                speaker: crate::speaker_encoder::SpeakerEncoder::load(
                    inference.weights(),
                    &config.speaker_encoder_config,
                    device,
                )?,
                audio: crate::audio_encoder::AudioEncoder::load(
                    &model.join("speech_tokenizer/model.safetensors"),
                    device,
                )?,
            }))
        };
        Ok(Self {
            model: model.into(),
            inference: std::rc::Rc::new(inference),
            encoders,
            mode: NativeMode::Unprepared,
            reference_data: None,
        })
    }
    fn load(
        model: &Path,
        reference: &Path,
        transcript: &str,
        language: &str,
        options: &EngineOptions,
        reuse: bool,
    ) -> Result<Self> {
        use crate::{audio_encoder::AudioEncoder, speaker_encoder::SpeakerEncoder, tensor::Device};
        #[cfg(spqx_mlx)]
        if !["auto", "metal", "gpu"].contains(&options.device.to_lowercase().as_str()) {
            bail!("MLX requires its Metal device; select GGML plus GGUF assets for another device");
        }
        #[cfg(spqx_mlx)]
        crate::backend::mlx::stream::init_mlx(true);
        #[cfg(spqx_mlx)]
        let device = Device::Cpu; // MLX's initialized default stream owns device placement.
        #[cfg(feature = "tch-backend")]
        let device = match options.device.to_lowercase().as_str() {
            "cpu" => Device::Cpu,
            "auto" if !tch::Cuda::is_available() => Device::Cpu,
            "auto" | "cuda" | "cuda:0" => Device::Gpu(0),
            _ => bail!("legacy tch accepts auto, cpu or cuda:0"),
        };
        let inference = crate::inference::TTSInference::new(model, device)?;
        let speaker = SpeakerEncoder::load(
            inference.weights(),
            &inference.config().speaker_encoder_config,
            device,
        )?;
        let encoder =
            AudioEncoder::load(&model.join("speech_tokenizer/model.safetensors"), device)?;
        let encoders = ReferenceEncoders {
            speaker,
            audio: encoder,
        };
        let PreparedReference {
            session: reference,
            embedding,
            codes,
            audio_sha256,
        } = encoders.prepare(&inference, reference, transcript, language)?;
        #[cfg(not(spqx_mlx))]
        let _ = (&embedding, &codes, &audio_sha256, reuse);
        #[cfg(spqx_mlx)]
        let inference = std::rc::Rc::new(inference);
        Ok(Self {
            #[cfg(spqx_mlx)]
            model: model.to_owned(),
            inference,
            #[cfg(spqx_mlx)]
            encoders: if reuse {
                Some(std::rc::Rc::new(encoders))
            } else {
                None
            },
            mode: NativeMode::Reference(reference),
            #[cfg(spqx_mlx)]
            reference_data: Some(NativeReferenceData {
                model: model.to_owned(),
                text: transcript.to_owned(),
                audio_sha256,
                embedding,
                codes,
            }),
        })
    }
    #[cfg(spqx_mlx)]
    fn prepare_reference(
        &self,
        reference: &Path,
        transcript: &str,
        language: &str,
    ) -> Result<Self> {
        let encoders = self
            .encoders
            .as_ref()
            .context("reference encoders unavailable")?;
        let PreparedReference {
            session,
            embedding,
            codes,
            audio_sha256,
        } = encoders.prepare(&self.inference, reference, transcript, language)?;
        Ok(Self {
            #[cfg(spqx_mlx)]
            model: self.model.clone(),
            inference: std::rc::Rc::clone(&self.inference),
            encoders: self.encoders.clone(),
            mode: NativeMode::Reference(session),
            reference_data: Some(NativeReferenceData {
                model: self.model.clone(),
                text: transcript.into(),
                audio_sha256,
                embedding,
                codes,
            }),
        })
    }

    #[cfg(spqx_mlx)]
    fn prepare_language(&self, language: &str) -> Result<Self> {
        if language.is_empty() || language.contains('\0') {
            bail!("invalid language");
        }
        let data = self
            .reference_data
            .as_ref()
            .context("session has no reusable reference")?;
        let session = self.inference.prepare_icl_session(
            &data.text,
            &data.codes,
            &data.embedding,
            language,
        )?;
        Ok(Self {
            #[cfg(spqx_mlx)]
            model: self.model.clone(),
            inference: std::rc::Rc::clone(&self.inference),
            encoders: self.encoders.clone(),
            mode: NativeMode::Reference(session),
            reference_data: Some(NativeReferenceData {
                model: data.model.clone(),
                text: data.text.clone(),
                audio_sha256: data.audio_sha256.clone(),
                embedding: data.embedding.shallow_clone(),
                codes: data.codes.clone(),
            }),
        })
    }

    /// Description-only conditioning: official prompt, no speaker, explicit checkpoint kind.
    #[cfg(spqx_mlx)]
    fn load_design(
        model: &Path,
        description: &str,
        language: &str,
        seed: Option<u64>,
        options: &EngineOptions,
    ) -> Result<Self> {
        if !model.is_dir() {
            bail!("MLX VoiceDesign requires a local checkpoint directory");
        }
        if !["auto", "metal", "gpu"].contains(&options.device.to_lowercase().as_str()) {
            bail!("MLX requires its Metal device; select GGML plus GGUF assets for another device");
        }
        // Reject the wrong checkpoint before loading gigabytes of weights.
        let config = crate::config::Qwen3TTSConfig::from_file(&model.join("config.json"))?;
        crate::voice_design::check_model(&config)?;
        crate::backend::mlx::stream::init_mlx(true);
        let inference = crate::inference::TTSInference::new(model, crate::tensor::Device::Cpu)?;
        let session = inference.prepare_voice_design_session(description, language)?;
        Ok(Self {
            #[cfg(spqx_mlx)]
            model: model.to_owned(),
            inference: std::rc::Rc::new(inference),
            encoders: None,
            mode: NativeMode::Design { session, seed },
            reference_data: None,
        })
    }

    #[cfg(spqx_mlx)]
    fn load_frozen_icl(
        model: &Path,
        prompt: &crate::icl::FrozenIcl,
        language: &str,
        seed: Option<u64>,
        options: &EngineOptions,
    ) -> Result<Self> {
        if !["auto", "metal", "gpu"].contains(&options.device.to_lowercase().as_str()) {
            bail!("MLX requires its Metal device; no fallback");
        }
        prompt.validate()?;
        prompt
            .speaker
            .require_scope(&mlx_icl_scope(model, prompt.speaker.values.len())?)?;
        let codes = prompt.context.frame_major_codes()?;
        crate::backend::mlx::stream::init_mlx(true);
        let inference = crate::inference::TTSInference::new(model, crate::tensor::Device::Cpu)?;
        let embedding = crate::tensor::Tensor::from_slice_f32(&prompt.speaker.values);
        let session =
            inference.prepare_icl_session(&prompt.context.text, &codes, &embedding, language)?;
        Ok(Self {
            #[cfg(spqx_mlx)]
            model: model.to_owned(),
            inference: std::rc::Rc::new(inference),
            encoders: None,
            mode: NativeMode::FrozenIcl {
                session,
                prompt: Box::new(prompt.clone()),
                seed,
            },
            reference_data: None,
        })
    }

    #[cfg(spqx_mlx)]
    fn frozen_icl(&self) -> Result<crate::icl::FrozenIcl> {
        if let NativeMode::FrozenIcl { prompt, .. } = &self.mode {
            return Ok((**prompt).clone());
        }
        let data = self
            .reference_data
            .as_ref()
            .context("this session has no ICL reference; no substitution")?;
        let values = data.embedding.to_vec_f32();
        let scope = mlx_icl_scope(&data.model, values.len())?;
        let speaker = crate::conditioning::FrozenConditioning {
            version: 1,
            scope: scope.clone(),
            values,
            recipe: None,
        };
        let context = crate::icl::IclContext::from_frame_major(
            scope,
            &data.codes,
            data.text.clone(),
            data.audio_sha256.clone(),
        )?;
        crate::icl::FrozenIcl::new(speaker, context)
    }
}

/// Fingerprint all artifacts that affect native MLX reference preparation and text conditioning.
#[cfg(spqx_mlx)]
fn mlx_icl_scope(model: &Path, dimension: usize) -> Result<crate::conditioning::ConditioningScope> {
    use crate::conditioning::{hash_bytes, hash_file, ConditioningBackend, ConditioningScope};
    let config = crate::config::Qwen3TTSConfig::from_file(&model.join("config.json"))?;
    if config.tts_model_type.as_deref() != Some("base") {
        bail!("MLX frozen ICL requires a Base checkpoint");
    }
    if dimension != config.speaker_encoder_config.enc_dim
        || dimension != config.talker_config.hidden_size
    {
        bail!("MLX frozen ICL speaker width does not match the loaded model");
    }
    let mut manifest = String::new();
    for name in [
        "model.safetensors",
        "config.json",
        "vocab.json",
        "merges.txt",
        "tokenizer_config.json",
        "speech_tokenizer/config.json",
    ] {
        manifest.push_str(name);
        manifest.push(':');
        manifest.push_str(&hash_file(&model.join(name))?);
        manifest.push('\n');
    }
    let codec_sha256 = hash_file(&model.join("speech_tokenizer/model.safetensors"))?;
    if codec_sha256 != crate::icl::QWEN_12HZ_MLX_CODEC {
        bail!("unsupported MLX ICL codec; no codec substitution");
    }
    let scope = ConditioningScope {
        backend: ConditioningBackend::Mlx,
        model_sha256: hash_bytes(manifest.as_bytes()),
        codec_sha256,
        encoder: "spqx/mlx-qwen3-icl-encoder-v1".into(),
        dimension,
        representation: "raw-f32".into(),
    };
    scope.validate()?;
    Ok(scope)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tail_callback_cancellation_overrides_eos_and_cap() {
        assert_eq!(Stop::Eos.after_callback(false), Stop::Cancelled);
        assert_eq!(Stop::CapReached.after_callback(false), Stop::Cancelled);
        assert_eq!(Stop::Eos.after_callback(true), Stop::Eos);
        assert_eq!(Stop::Cancelled.after_callback(true), Stop::Cancelled);
    }
    #[test]
    fn design_validation_is_model_free_and_seed_is_not_silently_changed() {
        assert_eq!(
            validate_design("Adult fictional German voice", "german", Some(4242)).unwrap(),
            4242
        );
        assert_eq!(validate_design("A voice", "auto", None).unwrap(), -1);
        for description in ["", " \n", "bad\0instruction", &"x".repeat(4097)] {
            assert!(validate_design(description, "german", None).is_err());
        }
        assert!(validate_design("A voice", "", None).is_err());
        assert!(validate_design("A voice", "de\0", None).is_err());
        assert!(validate_design("A voice", "german", Some(u64::MAX)).is_err());
    }
    #[test]
    fn devices_are_explicit() {
        assert_eq!(ggml_device("cuda:2").unwrap(), Some("CUDA2".into()));
        assert_eq!(ggml_device("cpu").unwrap(), Some("CPU".into()));
        assert_eq!(ggml_device("auto").unwrap(), None);
        assert!(ggml_device("cuda:-1").is_err());
        assert!(ggml_device("bad device").is_err());
    }
    #[test]
    fn auto_gguf_uses_whole_pipeline_engine() {
        #[cfg(feature = "qwentts")]
        assert_eq!(
            select_backend(Path::new("model.gguf"), Backend::Auto).unwrap(),
            Backend::Ggml
        );
    }
}
