use crate::{config::Config, engine};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use spqx_core::conditioning::{hash_bytes, hash_file};
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Job {
    pub id: String,
    pub text: String,
    pub language: String,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub ref_audio: Option<PathBuf>,
    #[serde(default)]
    pub ref_text: Option<String>,
    #[serde(default)]
    pub instruct: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Source {
    Reference {
        wav: PathBuf,
        text: String,
        sha256: String,
        transcript: Option<PathBuf>,
    },
    Description {
        instruct: String,
    },
}
impl Source {
    pub fn check(&self) -> Result<()> {
        if let Self::Reference {
            wav,
            text,
            sha256,
            transcript,
        } = self
        {
            if hash_file(wav)? != *sha256 {
                bail!("reference audio changed");
            }
            if let Some(path) = transcript {
                if bounded_text(path, 65536)?.trim() != text {
                    bail!("reference transcript changed");
                }
            }
        }
        Ok(())
    }
    pub fn design(&self) -> bool {
        matches!(self, Self::Description { .. })
    }
}
#[derive(Clone)]
pub(super) struct Item {
    pub job: Job,
    pub source: Result<Source, String>,
    pub seed: u64,
    pub key: String,
    pub hash: String,
}

pub(super) use spqx_core::stdio::read_text_file as bounded_text;
pub(super) fn load(path: &Path) -> Result<Vec<Job>> {
    let text = bounded_text(path, 64 * 1024 * 1024)?;
    let mut ids = BTreeSet::new();
    let mut jobs = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if line.len() > 65536 {
            bail!("JSONL line {} exceeds 64 KiB", n + 1);
        }
        let job: Job =
            serde_json::from_str(line).with_context(|| format!("invalid JSONL line {}", n + 1))?;
        if job.id.is_empty()
            || job.id.len() > 128
            || !job.id.as_bytes()[0].is_ascii_alphanumeric()
            || !job
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            bail!("unsafe item id on line {}", n + 1);
        }
        let stem = job.id.split('.').next().unwrap_or("").to_ascii_lowercase();
        if [
            "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7",
            "com8", "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
        ]
        .contains(&stem.as_str())
        {
            bail!("reserved item filename");
        }
        if !ids.insert(job.id.to_ascii_lowercase()) {
            bail!("duplicate/case-colliding id {}", job.id);
        }
        jobs.push(job);
        if jobs.len() > 100000 {
            bail!("batch exceeds 100000 rows");
        }
    }
    if jobs.is_empty() {
        bail!("empty batch");
    }
    Ok(jobs)
}
/// SHA256(id)'s first little-endian u64 plus the base, reduced to the shared i64 range.
pub(super) fn seed(base: u64, id: &str) -> u64 {
    use sha2::{Digest, Sha256};
    let bytes = Sha256::digest(id.as_bytes());
    base.wrapping_add(u64::from_le_bytes(bytes[..8].try_into().unwrap())) & i64::MAX as u64
}
fn source(config: &Config, job: &Job, voice: Option<&str>, parent: &Path) -> Result<Source> {
    let choices = usize::from(job.voice.is_some())
        + usize::from(job.ref_audio.is_some())
        + usize::from(job.instruct.is_some());
    if choices > 1 || (job.ref_audio.is_some() != job.ref_text.is_some()) {
        bail!("choose one voice, reference pair, or description");
    }
    if let Some(instruct) = &job.instruct {
        if instruct.trim().is_empty() || instruct.contains('\0') || instruct.len() > 4096 {
            bail!("invalid VoiceDesign instruction");
        }
        return Ok(Source::Description {
            instruct: instruct.clone(),
        });
    }
    let name = job.voice.as_deref().or(voice);
    if name.is_some_and(|n| {
        n.is_empty()
            || n == "."
            || n == ".."
            || n.chars()
                .any(|c| c.is_control() || ['/', '\\', ':'].contains(&c))
    }) {
        bail!("invalid registry name");
    }
    let wav = job.ref_audio.as_ref().map(|p| {
        if p.is_absolute() {
            p.clone()
        } else {
            parent.join(p)
        }
    });
    let reference =
        engine::resolve_reference(config, name, wav.as_deref(), job.ref_text.as_deref(), None)?;
    let metadata = std::fs::metadata(&reference.wav)?;
    if !metadata.is_file() || metadata.len() > 64 * 1024 * 1024 {
        bail!("reference must be a regular WAV at most 64 MiB");
    }
    let (samples, _) = spqx_core::audio::load_wav_file(
        reference
            .wav
            .to_str()
            .context("reference path is not UTF-8")?,
    )?;
    if samples.is_empty()
        || samples.iter().any(|v| !v.is_finite())
        || reference.text.trim().is_empty()
        || reference.text.contains('\0')
        || reference.text.len() > 65536
    {
        bail!("invalid reference audio/transcript");
    }
    let transcript = if wav.is_none() {
        Some(
            engine::voices_dir(config)?
                .join(name.unwrap_or(&config.voice.default))
                .join("reference.txt"),
        )
    } else {
        None
    };
    Ok(Source::Reference {
        sha256: hash_file(&reference.wav)?,
        wav: reference.wav,
        text: reference.text,
        transcript,
    })
}
pub(super) fn items(
    config: &Config,
    jobs: Vec<Job>,
    voice: Option<&str>,
    base: u64,
    parent: &Path,
) -> Result<Vec<Item>> {
    let mut cache: HashMap<String, Result<Source, String>> = HashMap::new();
    let mut items = Vec::new();
    for mut job in jobs {
        let language = spqx_core::worker::normalize_language(&job.language);
        let supported = [
            "auto",
            "english",
            "german",
            "french",
            "spanish",
            "italian",
            "portuguese",
            "japanese",
            "korean",
            "chinese",
            "russian",
        ]
        .contains(&language.as_str());
        let selector =
            serde_json::to_string(&(&job.voice, &job.ref_audio, &job.ref_text, &job.instruct))?;
        let mut prepared = cache
            .entry(selector)
            .or_insert_with(|| source(config, &job, voice, parent).map_err(|e| format!("{e:#}")))
            .clone();
        if !supported || job.language.trim().is_empty() {
            prepared = Err("unsupported language".into());
        }
        if job.text.trim().is_empty() || job.text.contains('\0') || job.text.len() > 16384 {
            prepared = Err("invalid text (nonempty, no NUL, at most 16 KiB)".into());
        }
        job.language = language;
        let encoded = serde_json::to_vec(&prepared)?;
        let key = hash_bytes(&serde_json::to_vec(&(&prepared, &job.language))?);
        let seed = seed(base, &job.id);
        let hash = hash_bytes(&serde_json::to_vec(&(&job, encoded, seed))?);
        items.push(Item {
            job,
            source: prepared,
            seed,
            key,
            hash,
        });
    }
    Ok(items)
}
/// Hash contents and relative names, not symlink spellings or modification times.
pub(super) fn fingerprint(path: &Path) -> Result<String> {
    fn visit(root: &Path, path: &Path, rows: &mut Vec<(PathBuf, String)>) -> Result<()> {
        if rows.len() > 4096 {
            bail!("model has too many files");
        }
        if path.is_file() {
            rows.push((
                path.strip_prefix(root).unwrap_or(path).to_owned(),
                hash_file(path)?,
            ));
        } else if path.is_dir() {
            if path != root && std::fs::symlink_metadata(path)?.file_type().is_symlink() {
                bail!("model directory symlinks require explicit resolution");
            }
            for entry in std::fs::read_dir(path)? {
                visit(root, &entry?.path(), rows)?;
            }
        } else {
            bail!("missing/unsupported model artifact");
        }
        Ok(())
    }
    let mut rows = Vec::new();
    visit(path, path, &mut rows)?;
    rows.sort();
    Ok(hash_bytes(&serde_json::to_vec(&rows)?))
}
