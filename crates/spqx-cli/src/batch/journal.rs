use super::contract::{bounded_text, Item};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Clip {
    pub id: String,
    pub text: String,
    pub language: String,
    pub seconds: f64,
    pub sample_rate: u32,
    pub sha256: String,
    pub engine: String,
    pub model_sha256: String,
    pub seed: u64,
    pub source_sha256: String,
    pub wall_seconds: f64,
    pub peak_mlx_bytes: Option<usize>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Failure {
    pub id: String,
    pub seed: u64,
    pub reason: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", content = "record", rename_all = "snake_case")]
enum Outcome {
    Running,
    Complete(Clip),
    Rejected(Failure),
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    version: u32,
    id: String,
    seed: u64,
    input_sha256: String,
    outcome: Outcome,
}
pub(super) struct Journal {
    root: PathBuf,
    _lock: File,
    receipts: BTreeMap<String, Receipt>,
    clips: File,
    failures: File,
}
fn no_link(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("output symlink refused: {}", path.display());
    }
    Ok(())
}
fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    let _ = path;
    Ok(())
}
fn atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    no_link(path)?;
    let parent = path.parent().context("missing output parent")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(tmp.as_file_mut(), value)?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    sync_dir(parent)
}
fn write_record<T: Serialize>(file: &mut File, value: &T) -> Result<()> {
    serde_json::to_writer(&mut *file, value)?;
    file.write_all(b"\n")?;
    Ok(())
}
fn append<T: Serialize>(file: &mut File, value: &T) -> Result<()> {
    write_record(file, value)?;
    file.sync_all()?;
    Ok(())
}
fn lines(path: &Path) -> Result<Vec<serde_json::Value>> {
    no_link(path)?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = bounded_text(path, 256 * 1024 * 1024)?;
    // A non-newline tail may be a torn projection write; authoritative receipts repair it.
    let prefix = text.rfind('\n').map_or("", |end| &text[..=end]);
    prefix
        .lines()
        .map(|line| serde_json::from_str(line).context("corrupt completed manifest line"))
        .collect()
}

fn read_receipts(
    root: &Path,
    items: &[Item],
    identity: &serde_json::Value,
) -> Result<BTreeMap<String, Receipt>> {
    let expected: BTreeMap<_, _> = items.iter().map(|i| (i.job.id.as_str(), i)).collect();
    let mut receipts = BTreeMap::new();
    for entry in fs::read_dir(root.join(".receipts"))? {
        let p = entry?.path();
        no_link(&p)?;
        if p.extension().is_none_or(|s| s != "json") {
            continue;
        }
        let receipt: Receipt = serde_json::from_str(&bounded_text(&p, 131072)?)?;
        let item = expected
            .get(receipt.id.as_str())
            .context("receipt has an unknown id")?;
        if receipt.version != 1
            || receipt.input_sha256 != item.hash
            || receipt.seed != item.seed
            || p.file_stem() != Some(std::ffi::OsStr::new(&receipt.id))
        {
            bail!("receipt identity mismatch");
        }
        match &receipt.outcome {
            Outcome::Complete(c) => {
                let wav = root.join("wav").join(format!("{}.wav", c.id));
                no_link(&wav)?;
                if identity.get("model_sha256").and_then(|v| v.as_str())
                    != Some(c.model_sha256.as_str())
                    || identity.get("engine").and_then(|v| v.as_str()) != Some(c.engine.as_str())
                {
                    bail!("clip provenance differs from its run");
                }
                let reader = hound::WavReader::open(&wav)?;
                if reader.spec().channels != 1
                    || reader.spec().sample_rate != c.sample_rate
                    || reader.duration() as f64 / c.sample_rate as f64 != c.seconds
                    || c.source_sha256 != item.key
                {
                    bail!("WAV metadata differs from its receipt");
                }

                if c.id != receipt.id
                    || c.seed != receipt.seed
                    || c.text != item.job.text
                    || c.language != item.job.language
                    || spqx_core::conditioning::hash_file(&wav)? != c.sha256
                {
                    bail!("completed WAV/receipt mismatch; never regenerate a completed id");
                }
            }
            Outcome::Rejected(f) => {
                if f.id != receipt.id || f.seed != receipt.seed {
                    bail!("rejection identity mismatch");
                }
            }
            Outcome::Running => {}
        }
        if receipts.insert(receipt.id.clone(), receipt).is_some() {
            bail!("duplicate receipt");
        }
    }

    Ok(receipts)
}
fn verify_projections(root: &Path, receipts: &BTreeMap<String, Receipt>) -> Result<()> {
    for (name, success) in [("clips.jsonl", true), ("failures.jsonl", false)] {
        let mut seen = std::collections::BTreeSet::new();
        for value in lines(&root.join(name))? {
            let id = value
                .get("id")
                .and_then(|v| v.as_str())
                .context("manifest id missing")?;
            let receipt = receipts.get(id).context("manifest has no receipt")?;
            let expected = match &receipt.outcome {
                Outcome::Complete(c) if success => serde_json::to_value(c)?,
                Outcome::Rejected(f) if !success => serde_json::to_value(f)?,
                _ => bail!("manifest disagrees with terminal receipt"),
            };
            if value != expected || !seen.insert(id.to_owned()) {
                bail!("duplicate or modified manifest record");
            }
        }
    }

    Ok(())
}
fn recover_interrupted(root: &Path, receipts: &mut BTreeMap<String, Receipt>) -> Result<()> {
    // At most one serial item can be in flight. It becomes a terminal reject, never a new take.
    for receipt in receipts.values_mut() {
        if matches!(&receipt.outcome, Outcome::Running) {
            let wav = root.join("wav").join(format!("{}.wav", receipt.id));
            no_link(&wav)?;
            if wav.exists() {
                let target = root.join("quarantine").join(format!("{}.wav", receipt.id));
                if target.exists() {
                    no_link(&target)?;
                    if spqx_core::conditioning::hash_file(&target)?
                        != spqx_core::conditioning::hash_file(&wav)?
                    {
                        bail!("quarantine collision");
                    }
                } else {
                    fs::hard_link(&wav, &target)?;
                }
                fs::remove_file(&wav)?;
                sync_dir(&root.join("wav"))?;
                sync_dir(&root.join("quarantine"))?;
            }
            receipt.outcome = Outcome::Rejected(Failure {
                id: receipt.id.clone(),
                seed: receipt.seed,
                reason: "interrupted_no_reroll".into(),
            });
            atomic(
                &root.join(".receipts").join(format!("{}.json", receipt.id)),
                receipt,
            )?;
        }
    }

    Ok(())
}
fn project_receipts(
    root: &Path,
    items: &[Item],
    receipts: &BTreeMap<String, Receipt>,
) -> Result<(File, File)> {
    let mut projected = [
        tempfile::NamedTempFile::new_in(root)?,
        tempfile::NamedTempFile::new_in(root)?,
    ];
    for item in items {
        if let Some(r) = receipts.get(&item.job.id) {
            match &r.outcome {
                Outcome::Complete(c) => write_record(projected[0].as_file_mut(), c)?,
                Outcome::Rejected(f) => write_record(projected[1].as_file_mut(), f)?,
                Outcome::Running => unreachable!(),
            }
        } else if root
            .join("wav")
            .join(format!("{}.wav", item.job.id))
            .exists()
        {
            bail!("unowned WAV without a receipt");
        }
    }
    for (tmp, name) in projected.into_iter().zip(["clips.jsonl", "failures.jsonl"]) {
        tmp.as_file().sync_all()?;
        no_link(&root.join(name))?;
        tmp.persist(root.join(name)).map_err(|e| e.error)?;
    }
    sync_dir(root)?;
    let clips = OpenOptions::new()
        .append(true)
        .open(root.join("clips.jsonl"))?;
    let failures = OpenOptions::new()
        .append(true)
        .open(root.join("failures.jsonl"))?;

    Ok((clips, failures))
}

impl Journal {
    pub fn open(root: &Path, identity: &serde_json::Value, items: &[Item]) -> Result<Self> {
        no_link(root)?;
        fs::create_dir_all(root)?;
        let lockpath = root.join(".lock");
        no_link(&lockpath)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lockpath)?;
        fs2::FileExt::try_lock_exclusive(&lock)
            .context("another process owns this output directory")?;
        let run = root.join("run.json");
        no_link(&run)?;
        if run.exists() {
            let previous: serde_json::Value =
                serde_json::from_str(&bounded_text(&run, 1024 * 1024)?)?;
            if previous != *identity {
                bail!("resume identity differs (jobs, sources, model, sampler, seed or policy); use a fresh output");
            }
        } else {
            if fs::read_dir(root)?.any(|e| e.map(|e| e.file_name() != ".lock").unwrap_or(true)) {
                bail!("refusing a nonempty output without run.json");
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
            }
            atomic(&run, identity)?;
        }
        for dir in ["wav", ".receipts", "quarantine"] {
            let p = root.join(dir);
            no_link(&p)?;
            fs::create_dir_all(p)?;
        }
        let mut receipts = read_receipts(root, items, identity)?;
        verify_projections(root, &receipts)?;
        recover_interrupted(root, &mut receipts)?;
        let (clips, failures) = project_receipts(root, items, &receipts)?;
        Ok(Self {
            root: root.into(),
            _lock: lock,
            receipts,
            clips,
            failures,
        })
    }
    pub fn counts(&self) -> (usize, usize) {
        self.receipts
            .values()
            .fold((0, 0), |(c, f), r| match r.outcome {
                Outcome::Complete(_) => (c + 1, f),
                Outcome::Rejected(_) => (c, f + 1),
                Outcome::Running => (c, f),
            })
    }
    pub fn done(&self, id: &str) -> bool {
        self.receipts.contains_key(id)
    }
    fn store(&mut self, receipt: Receipt) -> Result<()> {
        atomic(
            &self
                .root
                .join(".receipts")
                .join(format!("{}.json", receipt.id)),
            &receipt,
        )?;
        self.receipts.insert(receipt.id.clone(), receipt);
        Ok(())
    }
    pub fn begin(&mut self, item: &Item) -> Result<()> {
        if self.done(&item.job.id) {
            bail!("id already has an attempt");
        }
        self.store(Receipt {
            version: 1,
            id: item.job.id.clone(),
            seed: item.seed,
            input_sha256: item.hash.clone(),
            outcome: Outcome::Running,
        })
    }
    fn require_running(&self, item: &Item) -> Result<()> {
        if !self.receipts.get(&item.job.id).is_some_and(|r| {
            r.input_sha256 == item.hash
                && r.seed == item.seed
                && matches!(r.outcome, Outcome::Running)
        }) {
            bail!("only a matching in-flight attempt may finish");
        }
        Ok(())
    }
    pub fn reject(&mut self, item: &Item, reason: String) -> Result<()> {
        self.require_running(item)?;
        let failure = Failure {
            id: item.job.id.clone(),
            seed: item.seed,
            reason,
        };
        self.store(Receipt {
            version: 1,
            id: failure.id.clone(),
            seed: item.seed,
            input_sha256: item.hash.clone(),
            outcome: Outcome::Rejected(failure.clone()),
        })?;
        append(&mut self.failures, &failure)
    }
    pub fn complete(&mut self, item: &Item, mut clip: Clip, samples: &[f32]) -> Result<Clip> {
        self.require_running(item)?;
        if clip.id != item.job.id || clip.seed != item.seed || clip.source_sha256 != item.key {
            bail!("clip differs from its attempt");
        }
        let temp = tempfile::NamedTempFile::new_in(self.root.join("wav"))?;
        spqx_core::audio::write_wav_file(
            temp.path().to_str().context("output path is not UTF-8")?,
            samples,
            clip.sample_rate,
        )?;
        temp.as_file().sync_all()?;
        clip.sha256 = spqx_core::conditioning::hash_file(temp.path())?;
        let wav = self.root.join("wav").join(format!("{}.wav", clip.id));
        temp.persist_noclobber(&wav).map_err(|e| e.error)?;
        sync_dir(&self.root.join("wav"))?;
        self.store(Receipt {
            version: 1,
            id: clip.id.clone(),
            seed: item.seed,
            input_sha256: item.hash.clone(),
            outcome: Outcome::Complete(clip.clone()),
        })?;
        append(&mut self.clips, &clip)?;
        Ok(clip)
    }
}
