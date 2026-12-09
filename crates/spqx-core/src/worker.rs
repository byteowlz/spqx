//! Persistent binary-framed TTS worker, shared by the standalone
//! `spqx-tts-worker` binary and `spqx serve`.
//!
//! Frame header: `u8 type, u32 request_id, u32 payload_len` (little-endian),
//! then payload. Input frames: speak(1)/cancel(2)/shutdown(3). Output frames:
//! ready(1)/audio_start(2)/audio_chunk(3)/audio_done(4)/error(5). PCM audio
//! is little-endian i16 mono. Status events are JSON on stderr.
//!
//! The worker is deliberately config-file-free: everything comes from an
//! explicit [`WorkerConfig`], so low-latency hosts (foxline) construct it from
//! flags and the CLI constructs it from its config + flags — one code path.

use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

mod exit;
mod protocol;
#[cfg(test)]
mod tests;
mod voices;
use protocol::{read_frame, Frame, Speak};
use std::thread;
use std::time::Instant;
pub use voices::VoiceRegistry;
use voices::{Reference, VoiceBank};

use anyhow::Result;
use serde_json::json;

use crate::audio::{resample, write_wav_file};
use crate::synthesis::{EngineOptions, Sampling, Stop};

const FRAME_HEADER_BYTES: usize = 9;

/// Input frame containing UTF-8 synthesis text.
pub const WORKER_INPUT_SPEAK: u8 = 1;
/// Input frame cancelling its request ID.
pub const WORKER_INPUT_CANCEL: u8 = 2;
/// Input frame requesting worker shutdown.
pub const WORKER_INPUT_SHUTDOWN: u8 = 3;
/// Version-2 JSON speak with optional per-request voice and language.
pub const WORKER_INPUT_SPEAK_V2: u8 = 4;
/// Request capabilities without generating speech (empty payload).
pub const WORKER_INPUT_CAPABILITIES: u8 = 5;
/// Model/reference initialization completed.
pub const WORKER_OUTPUT_READY: u8 = 1;
/// Output stream sample rate announcement.
pub const WORKER_OUTPUT_AUDIO_START: u8 = 2;
/// Output mono PCM16 audio bytes.
pub const WORKER_OUTPUT_AUDIO_CHUNK: u8 = 3;
/// Terminal successful/cancelled request acknowledgement.
pub const WORKER_OUTPUT_AUDIO_DONE: u8 = 4;
/// Terminal request or startup error.
pub const WORKER_OUTPUT_ERROR: u8 = 5;
/// JSON capabilities response to an explicit query.
pub const WORKER_OUTPUT_CAPABILITIES: u8 = 6;

/// Everything needed to build a worker. Resolved by the caller (binary or CLI)
/// from flags/config — no config-file reading happens here.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// Local model directory.
    pub model_path: PathBuf,
    /// Reference audio path (ICL voice cloning).
    pub ref_audio: PathBuf,
    /// Reference transcript (already resolved from text/file).
    pub ref_text: String,
    /// Target language (already normalized; `auto` allowed).
    pub language: String,
    /// Sampling temperature.
    pub temperature: f64,
    /// Top-k sampling limit.
    pub top_k: i64,
    /// Maximum generated codec frames.
    pub max_new_tokens: i64,
    /// Framed PCM output rate in Hz.
    pub output_sample_rate: u32,
    /// Maximum output block size in samples.
    pub blocksize: usize,
    /// Native Rust engine codec-frame chunk width; GGML uses its own ramp.
    pub streaming_chunk_size: usize,
}

struct BinaryWriter<W: Write = crate::stdio::Descriptor> {
    inner: W,
}

impl<W: Write> BinaryWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner }
    }

    fn write_frame(&mut self, frame_type: u8, request_id: u32, payload: &[u8]) -> Result<()> {
        let payload_len = u32::try_from(payload.len())?;
        let mut header = [0u8; FRAME_HEADER_BYTES];
        header[0] = frame_type;
        header[1..5].copy_from_slice(&request_id.to_le_bytes());
        header[5..9].copy_from_slice(&payload_len.to_le_bytes());
        self.inner.write_all(&header)?;
        self.inner.write_all(payload)?;
        self.inner.flush()?;
        Ok(())
    }
}

struct Worker {
    model_name: String,
    voices: VoiceBank<crate::synthesis::Session>,
    temperature: f64,
    top_k: i64,
    max_new_tokens: i64,
    output_sample_rate: u32,
    blocksize: usize,
    streaming_chunk_size: usize,
}

impl Worker {
    fn load(
        config: &WorkerConfig,
        options: &crate::synthesis::EngineOptions,
        registry: Option<VoiceRegistry>,
    ) -> Result<Self> {
        let reference = Reference::snapshot(config.ref_audio.clone(), config.ref_text.clone())?;
        let load = if registry.is_some() {
            crate::synthesis::Session::load_voice_bank
        } else {
            crate::synthesis::Session::load
        };
        let engine = load(
            &config.model_path,
            &config.ref_audio,
            &config.ref_text,
            &config.language,
            options,
        )?;
        Ok(Self {
            model_name: config.model_path.display().to_string(),
            voices: VoiceBank::new(engine, reference, &config.language, registry)?,
            temperature: config.temperature,
            top_k: config.top_k,
            max_new_tokens: config.max_new_tokens,
            output_sample_rate: config.output_sample_rate,
            blocksize: config.blocksize.max(1),
            streaming_chunk_size: config.streaming_chunk_size.max(1),
        })
    }

    fn capabilities(&self) -> serde_json::Value {
        let reusable = self.voices.base().supports_voice_reuse();
        json!({"protocol":"spqx-worker","versions":[1,2],"speak_v2_type":WORKER_INPUT_SPEAK_V2,
            "per_request_voice":reusable && self.voices.has_registry(),"per_request_language":reusable,
            "voice_cache_capacity":self.voices.capacity(),"pinned_default":true})
    }
    fn prepare_request(&mut self, frame: &Frame) -> Result<PreparedRequest> {
        let started = Instant::now();
        let request = Speak::parse(frame.frame_type, &frame.payload)?;
        let before_preparation = Instant::now();
        let selected = self.voices.select(
            request.voice.as_deref(),
            request.language.as_deref(),
            self.voices.base().supports_voice_reuse(),
            |base, reference, language, same_source| {
                if same_source {
                    base.prepare_language(language)
                } else {
                    base.prepare_reference(&reference.wav, &reference.text, language)
                }
            },
        )?;
        let timing = RequestTiming {
            started,
            prepare_s: before_preparation.elapsed().as_secs_f64(),
            cache_hit: selected.cache_hit,
            voice_changed: selected.voice_changed,
        };
        Ok(PreparedRequest {
            text: request.text,
            selected,
            timing,
        })
    }
    fn handle_speak(
        &mut self,
        frame: &Frame,
        writer: &mut BinaryWriter<impl Write + Send>,
        cancelled: &Arc<Mutex<HashSet<u32>>>,
        shutdown: &AtomicBool,
    ) -> Result<()> {
        let request_id = frame.request_id;
        if take_cancelled_or_shutdown(cancelled, shutdown, request_id) {
            writer.write_frame(WORKER_OUTPUT_AUDIO_DONE, request_id, &[])?;
            return Ok(());
        }

        let PreparedRequest {
            text,
            selected,
            timing,
        } = self.prepare_request(frame)?;
        if take_cancelled_or_shutdown(cancelled, shutdown, request_id) {
            writer.write_frame(WORKER_OUTPUT_AUDIO_DONE, request_id, &[])?;
            return Ok(());
        }

        writer.write_frame(
            WORKER_OUTPUT_AUDIO_START,
            request_id,
            &self.output_sample_rate.to_le_bytes(),
        )?;

        log_json(json!({
            "type": "ready",
            "backend": selected.session.backend_name(),
            "model": self.model_name,
            "modelType": "base",
            "chunkSize": self.streaming_chunk_size,
            "chunkSizeScope": "configured_native_rust_engine_only",
            "maxNewTokens": self.max_new_tokens,
            "temperature": self.temperature,
            "topK": self.top_k,
        }));

        let started = Instant::now();
        let mut streamer = PcmStreamer::new(self.output_sample_rate, self.blocksize);
        streamer.timing = Some(timing);
        let mut ttfa_logged = false;
        let mut stream_error: Option<anyhow::Error> = None;

        let sampling = Sampling {
            temperature: self.temperature,
            top_k: self.top_k,
            max_new_tokens: self.max_new_tokens,
            chunk_size: self.streaming_chunk_size,
        };
        let stop = selected.session.synthesize(
            &text,
            &sampling,
            |samples, sample_rate| {
                if take_cancelled_or_shutdown(cancelled, shutdown, request_id) {
                    return false;
                }
                let gated;
                let samples: &[f32] = if ttfa_logged {
                    samples
                } else {
                    log_json(json!({
                        "type": "ttfa",
                        "seconds": round3(started.elapsed().as_secs_f64()),
                        "label": "voice_clone_rust"
                    }));
                    ttfa_logged = true;
                    let mut buffer = samples.to_vec();
                    // SPQX_NO_GATE=1 bypasses output cleanup for debugging.
                    if std::env::var_os("SPQX_NO_GATE").is_none() {
                        crate::postprocess::gate_leading_nonspeech(&mut buffer, sample_rate);
                    }
                    gated = buffer;
                    &gated
                };
                if let Err(error) = streamer.push(samples, sample_rate, request_id, writer) {
                    stream_error = Some(error);
                    return false;
                }
                true
            },
            || cancellation_requested(cancelled, shutdown, request_id),
        )?;
        if let Some(error) = stream_error {
            return Err(error);
        }
        // Also honor cancellation arriving after the engine's last callback.
        let stop =
            stop.after_callback(!take_cancelled_or_shutdown(cancelled, shutdown, request_id));
        if stop == Stop::Cancelled {
            log_json(json!({ "type": "request_cancelled", "id": request_id }));
            writer.write_frame(WORKER_OUTPUT_AUDIO_DONE, request_id, &[])?;
            clear_cancelled(cancelled, request_id);
            selected.session.clear_cache();
            return Ok(());
        }
        streamer.finish(request_id, writer)?;

        let elapsed = started.elapsed().as_secs_f64();
        let audio_seconds = streamer.audio_samples as f64 / self.output_sample_rate as f64;
        let trailing_s = streamer.trailing_nonspeech_seconds();
        log_json(json!({
            "type": "generated",
            "seconds": round3(elapsed),
            "audioSeconds": round3(audio_seconds),
            "rtf": round3(audio_seconds / elapsed.max(f64::EPSILON)),
            "stop": stop.as_str(),
            "trailingSilenceSeconds": round3(trailing_s),
            "label": "voice_clone_rust"
        }));
        clear_cancelled(cancelled, request_id);
        selected.session.clear_cache();

        // The audio is already streamed, so this cannot un-send it — but the
        // caller must not treat a truncated or collapsed utterance as a
        // complete one. Both failures are silent otherwise: the model stops
        // speaking and the run still looks successful.
        if let Some(reason) = degenerate_reason(stop, trailing_s) {
            log_json(json!({ "type": "degenerate", "reason": reason }));
            writer.write_frame(WORKER_OUTPUT_ERROR, request_id, reason.as_bytes())?;
            return Ok(());
        }
        writer.write_frame(WORKER_OUTPUT_AUDIO_DONE, request_id, &[])?;
        Ok(())
    }
}

struct PreparedRequest {
    text: String,
    selected: voices::Selected<crate::synthesis::Session>,
    timing: RequestTiming,
}
struct RequestTiming {
    started: Instant,
    prepare_s: f64,
    cache_hit: bool,
    voice_changed: bool,
}
struct PcmStreamer {
    timing: Option<RequestTiming>,
    output_sample_rate: u32,
    blocksize: usize,
    found_speech: bool,
    leftover: Vec<i16>,
    audio_samples: usize,
    /// Rolling window of the most recent output, kept so the end of the
    /// utterance can be inspected after streaming. Bounded because a
    /// collapsed generation can run for minutes.
    tail: Vec<i16>,
}

impl PcmStreamer {
    /// Longer than any tail worth reporting, short enough to stay cheap.
    const TAIL_SECONDS: usize = 30;

    fn new(output_sample_rate: u32, blocksize: usize) -> Self {
        Self {
            timing: None,
            output_sample_rate,
            blocksize,
            found_speech: false,
            leftover: Vec::new(),
            audio_samples: 0,
            tail: Vec::new(),
        }
    }

    fn remember_tail(&mut self, chunk: &[i16]) {
        self.tail.extend_from_slice(chunk);
        let cap = self.output_sample_rate as usize * Self::TAIL_SECONDS;
        if self.tail.len() > cap {
            self.tail.drain(0..self.tail.len() - cap);
        }
    }

    fn trailing_nonspeech_seconds(&self) -> f64 {
        let floats: Vec<f32> = self
            .tail
            .iter()
            .map(|s| *s as f32 / i16::MAX as f32)
            .collect();
        crate::postprocess::trailing_nonspeech_seconds(&floats, self.output_sample_rate)
    }

    fn push(
        &mut self,
        samples: &[f32],
        sample_rate: u32,
        request_id: u32,
        writer: &mut BinaryWriter<impl Write + Send>,
    ) -> Result<()> {
        let samples = if sample_rate == self.output_sample_rate {
            samples.to_vec()
        } else {
            resample(samples, sample_rate, self.output_sample_rate)?
        };
        let mut pcm = samples_to_i16(&samples);
        if !self.found_speech && std::env::var_os("SPQX_NO_GATE").is_some() {
            self.found_speech = true;
        }
        if !self.found_speech {
            // Low threshold and generous preroll: a soft unvoiced plosive at
            // utterance start ("T" in "Tune") sits well below typical speech
            // level, and trimming into it drops the first consonant.
            let threshold = (32768.0 * 0.005) as i16;
            if let Some(first_speech) = pcm.iter().position(|sample| sample.abs() > threshold) {
                let preroll = (self.output_sample_rate as f64 * 0.080) as usize;
                let start = first_speech.saturating_sub(preroll);
                pcm.drain(0..start);
                self.found_speech = true;
            } else {
                return Ok(());
            }
        }

        if !self.leftover.is_empty() {
            let mut combined = Vec::with_capacity(self.leftover.len() + pcm.len());
            combined.append(&mut self.leftover);
            combined.append(&mut pcm);
            pcm = combined;
        }

        let complete = (pcm.len() / self.blocksize) * self.blocksize;
        for chunk in pcm[..complete].chunks(self.blocksize) {
            self.audio_samples += chunk.len();
            self.write_chunk(request_id, chunk, writer)?;
        }
        self.leftover = pcm[complete..].to_vec();
        Ok(())
    }

    fn finish(
        &mut self,
        request_id: u32,
        writer: &mut BinaryWriter<impl Write + Send>,
    ) -> Result<()> {
        if self.leftover.is_empty() {
            return Ok(());
        }
        self.audio_samples += self.leftover.len();
        let mut chunk = std::mem::take(&mut self.leftover);
        chunk.resize(self.blocksize, 0);
        self.write_chunk(request_id, &chunk, writer)
    }
    fn write_chunk(
        &mut self,
        request_id: u32,
        chunk: &[i16],
        writer: &mut BinaryWriter<impl Write + Send>,
    ) -> Result<()> {
        self.remember_tail(chunk);
        writer.write_frame(WORKER_OUTPUT_AUDIO_CHUNK, request_id, &i16_bytes(chunk))?;
        if let Some(timing) = self.timing.take() {
            log_json(
                json!({"type":"first_pcm","id":request_id,"seconds":timing.started.elapsed().as_secs_f64(),
                "prepareSeconds":timing.prepare_s,"voiceCacheHit":timing.cache_hit,"voiceSwitch":timing.voice_changed}),
            );
        }
        Ok(())
    }
}

/// Run the persistent worker on stdin/stdout. Redirects the engine's stdout
/// chatter to stderr so the real stdout carries only binary frames. Blocks
/// until a shutdown frame or EOF.
pub fn run_stdio(config: WorkerConfig) -> Result<()> {
    run_stdio_with_engine(config, EngineOptions::default())
}

/// Run the unchanged frame protocol using an explicitly selected engine.
pub fn run_stdio_with_engine(config: WorkerConfig, options: EngineOptions) -> Result<()> {
    run_stdio_with_voices(config, options, None)
}

/// Run the compatible worker with an optional read-only registry and conditioning LRU.
pub fn run_stdio_with_voices(
    config: WorkerConfig,
    options: EngineOptions,
    registry: Option<VoiceRegistry>,
) -> Result<()> {
    exit::run(|| {
        let mut writer = BinaryWriter::new(crate::stdio::framed_stdout()?);
        match Worker::load(&config, &options, registry) {
            Ok(worker) => serve(worker, &mut writer),
            Err(error) => {
                let _ = writer.write_frame(WORKER_OUTPUT_ERROR, 0, error.to_string().as_bytes());
                Err(error.context("worker startup failed"))
            }
        }
    })
}

/// One-shot synthesis using the default engine policy.
pub fn generate_to_wav(config: &WorkerConfig, text: &str, output: &Path) -> Result<()> {
    generate_to_wav_with_engine(config, &EngineOptions::default(), text, output)
}

/// One-shot synthesis through the same prepared engine used by the worker.
pub fn generate_to_wav_with_engine(
    config: &WorkerConfig,
    options: &EngineOptions,
    text: &str,
    output: &Path,
) -> Result<()> {
    let _stdout_guard = crate::stdio::StdoutGuard::new()?;
    let worker = Worker::load(config, options, None)?;
    let sampling = Sampling {
        temperature: config.temperature,
        top_k: config.top_k,
        max_new_tokens: config.max_new_tokens,
        chunk_size: config.streaming_chunk_size.max(1),
    };
    let mut audio = Vec::new();
    let mut sample_rate = 24000;
    let stop = worker.voices.base().synthesize(
        text,
        &sampling,
        |samples, rate| {
            sample_rate = rate;
            audio.extend_from_slice(samples);
            true
        },
        || false,
    )?;
    let audio = if sample_rate == config.output_sample_rate {
        audio
    } else {
        resample(&audio, sample_rate, config.output_sample_rate)?
    };
    write_wav_file(path_str(output)?, &audio, config.output_sample_rate)?;
    if stop.truncated() {
        anyhow::bail!("generation hit frame cap; partial WAV saved");
    }
    Ok(())
}

enum ReaderEvent {
    Frame(Frame),
    Exit {
        reason: &'static str,
        error: Option<anyhow::Error>,
    },
}
fn receive_requests(
    reader: &mut impl Read,
    sender: mpsc::Sender<ReaderEvent>,
    cancelled: Arc<Mutex<HashSet<u32>>>,
    shutdown: Arc<AtomicBool>,
) {
    loop {
        let frame = match read_frame(reader) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                let _ = sender.send(ReaderEvent::Exit {
                    reason: "stdin_eof",
                    error: None,
                });
                break;
            }
            Err(error) => {
                shutdown.store(true, Ordering::Release);
                let _ = sender.send(ReaderEvent::Exit {
                    reason: "input_error",
                    error: Some(error),
                });
                break;
            }
        };
        if frame.frame_type == WORKER_INPUT_CANCEL {
            if let Ok(mut set) = cancelled.lock() {
                set.insert(frame.request_id);
            }
            continue;
        }
        if frame.frame_type == WORKER_INPUT_SHUTDOWN {
            shutdown.store(true, Ordering::Release);
            let _ = sender.send(ReaderEvent::Exit {
                reason: "shutdown_frame",
                error: None,
            });
            break;
        }
        if sender.send(ReaderEvent::Frame(frame)).is_err() {
            break;
        }
    }
}
fn serve(mut worker: Worker, writer: &mut BinaryWriter<impl Write + Send>) -> Result<&'static str> {
    let (sender, receiver) = mpsc::channel();
    let cancelled = Arc::new(Mutex::new(HashSet::new()));
    let shutdown = Arc::new(AtomicBool::new(false));
    let reader_cancelled = Arc::clone(&cancelled);
    let reader_shutdown = Arc::clone(&shutdown);
    thread::spawn(move || {
        receive_requests(
            &mut io::stdin().lock(),
            sender,
            reader_cancelled,
            reader_shutdown,
        )
    });
    writer.write_frame(WORKER_OUTPUT_READY, 0, &[])?;
    log_json(
        json!({"type":"server_ready","backend":worker.voices.base().backend_name(),"model":worker.model_name}),
    );
    loop {
        match receiver
            .recv()
            .map_err(|_| anyhow::anyhow!("worker input thread disconnected unexpectedly"))?
        {
            ReaderEvent::Exit {
                reason,
                error: None,
            } => return Ok(reason),
            ReaderEvent::Exit {
                reason,
                error: Some(error),
            } => return Err(error.context(reason)),
            ReaderEvent::Frame(frame) => {
                let result = match frame.frame_type {
                    WORKER_INPUT_SPEAK | WORKER_INPUT_SPEAK_V2 => {
                        worker.handle_speak(&frame, writer, &cancelled, &shutdown)
                    }
                    WORKER_INPUT_CAPABILITIES => writer.write_frame(
                        WORKER_OUTPUT_CAPABILITIES,
                        frame.request_id,
                        &serde_json::to_vec(&worker.capabilities())?,
                    ),
                    other => Err(anyhow::anyhow!("unknown frame type {other}")),
                };
                if let Err(error) = result {
                    log_json(
                        json!({"type":"request_error","id":frame.request_id,"error":error.to_string()}),
                    );
                    writer.write_frame(
                        WORKER_OUTPUT_ERROR,
                        frame.request_id,
                        error.to_string().as_bytes(),
                    )?;
                    clear_cancelled(&cancelled, frame.request_id);
                }
            }
        }
    }
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| anyhow::anyhow!("path is not valid UTF-8: {}", path.display()))
}

fn samples_to_i16(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|sample| (sample.clamp(-1.0, 1.0) * 32768.0).clamp(-32768.0, 32767.0) as i16)
        .collect()
}

fn i16_bytes(samples: &[i16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

fn cancellation_requested(
    cancelled: &Arc<Mutex<HashSet<u32>>>,
    shutdown: &AtomicBool,
    id: u32,
) -> bool {
    shutdown.load(Ordering::Acquire)
        || cancelled
            .lock()
            .map(|set| set.contains(&id))
            .unwrap_or(true)
}
fn take_cancelled_or_shutdown(
    cancelled: &Arc<Mutex<HashSet<u32>>>,
    shutdown: &AtomicBool,
    id: u32,
) -> bool {
    shutdown.load(Ordering::Acquire) || take_cancelled(cancelled, id)
}
fn take_cancelled(cancelled: &Arc<Mutex<HashSet<u32>>>, request_id: u32) -> bool {
    cancelled
        .lock()
        .map(|mut set| set.remove(&request_id))
        .unwrap_or(false)
}

fn clear_cancelled(cancelled: &Arc<Mutex<HashSet<u32>>>, request_id: u32) {
    if let Ok(mut set) = cancelled.lock() {
        set.remove(&request_id);
    }
}

/// Normalize language aliases (`de` -> `german`); `auto` passes through.
pub fn normalize_language(language: &str) -> String {
    match language.trim().to_lowercase().replace('_', "-").as_str() {
        "" | "auto" => "auto".to_string(),
        "de" | "de-de" => "german".to_string(),
        "en" | "en-us" | "en-gb" => "english".to_string(),
        "fr" | "fr-fr" => "french".to_string(),
        "es" | "es-es" => "spanish".to_string(),
        "it" | "it-it" => "italian".to_string(),
        "pt" | "pt-br" | "pt-pt" => "portuguese".to_string(),
        "ja" | "ja-jp" => "japanese".to_string(),
        "ko" | "ko-kr" => "korean".to_string(),
        "zh" | "zh-cn" | "zh-tw" => "chinese".to_string(),
        "ru" | "ru-ru" => "russian".to_string(),
        normalized => normalized.to_string(),
    }
}

fn log_json(value: serde_json::Value) {
    eprintln!("{value}");
}

/// Whether a finished generation should be reported as failed.
///
/// `CapReached` means no EOS, so the utterance is cut off. A long silent tail
/// means the model stopped speaking but kept emitting frames. Both produce a
/// WAV that looks fine to the caller.
fn degenerate_reason(stop: Stop, trailing_s: f64) -> Option<String> {
    const MAX_TRAILING_S: f64 = 3.0;
    if stop.truncated() {
        return Some(
            "generation hit the frame cap without reaching EOS; the utterance is truncated \
             — split the text into shorter segments"
                .to_string(),
        );
    }
    if trailing_s > MAX_TRAILING_S {
        return Some(format!(
            "generation collapsed: {trailing_s:.1}s of trailing non-speech — split the text \
             into shorter segments"
        ));
    }
    None
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}
