use crate::{command::TakeMetadata, error::require, Asset, Command, Error, Project, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

const MAX_STATE: u64 = 32 * 1024 * 1024;
const MAX_AUDIO: u64 = 32 * 1024 * 1024;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Mutation {
    Apply { command: Command },
    Undo,
    Redo,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Receipt {
    id: String,
    digest: String,
    revision: u64,
    created_ids: Vec<String>,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    project: Project,
    past: Vec<Project>,
    future: Vec<Project>,
    receipts: Vec<Receipt>,
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    pub project: Project,
    pub can_undo: bool,
    pub can_redo: bool,
    pub stale_clip_ids: Vec<String>,
    pub overlaps: Vec<crate::Overlap>,
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Applied {
    pub request_id: String,
    pub operation_revision: u64,
    pub replayed: bool,
    pub created_ids: Vec<String>,
    pub view: View,
}
/// An explicit project directory; construction and inspection create no files.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}
impl Store {
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    /// Create a NEW private project. Existing directories are never overwritten.
    pub fn create(root: impl Into<PathBuf>, title: String) -> Result<Self> {
        let store = Self::at(root);
        let project = Project::new(title)?;
        if store.root.symlink_metadata().is_ok() {
            return Err(Error::new(
                "ALREADY_EXISTS",
                "Project directory already exists",
            ));
        }
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&store.root)?;
        builder.create(store.root.join("assets"))?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let lock = options.open(store.root.join(".lock"))?;
        lock.sync_all()?;
        store.write_state(&State {
            project,
            past: vec![],
            future: vec![],
            receipts: vec![],
        })?;
        Ok(store)
    }
    pub fn inspect(&self) -> Result<View> {
        let _lock = self.lock(false)?;
        Ok(self.read_state()?.view())
    }
    pub fn plan(&self, op: &Command) -> Result<Project> {
        self.inspect()?.project.apply(op)
    }
    pub fn mutate(&self, revision: u64, id: &str, operation: Mutation) -> Result<Applied> {
        self.transact(revision, id, operation, None)
    }
    /// Retain caller-owned completed WAV bytes, then atomically attach their immutable take.
    pub fn import_take(
        &self,
        revision: u64,
        id: &str,
        take: TakeMetadata,
        wav: &[u8],
    ) -> Result<Applied> {
        let take = take.with_asset(audio_identity(wav)?);
        self.transact(
            revision,
            id,
            Mutation::Apply {
                command: Command::TakeAttach { take },
            },
            Some(wav),
        )
    }
    fn transact(
        &self,
        revision: u64,
        id: &str,
        op: Mutation,
        audio: Option<&[u8]>,
    ) -> Result<Applied> {
        require(
            !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_graphic()),
            "Invalid request ID",
        )?;
        let _lock = self.lock(true)?;
        let mut state = self.read_state()?;
        let digest = hex(&serde_json::to_vec(&(revision, &op))?);
        if let Some(receipt) = state.receipts.iter().find(|r| r.id == id) {
            if receipt.digest != digest {
                return Err(Error::new(
                    "REQUEST_ID_CONFLICT",
                    "Request ID already names another intent",
                ));
            }
            return Ok(Applied {
                request_id: id.into(),
                operation_revision: receipt.revision,
                replayed: true,
                created_ids: receipt.created_ids.clone(),
                view: state.view(),
            });
        }
        if state.project.revision != revision {
            return Err(Error::new(
                "STALE_REVISION",
                format!(
                    "Expected revision{revision}; current{}",
                    state.project.revision
                ),
            ));
        }
        let before = state.project.clone();
        state.change(&op)?;
        if let Mutation::Apply {
            command: Command::TakeAttach { take },
        } = &op
        {
            if let Some(bytes) = audio {
                self.retain_asset(&take.asset, bytes)?;
            } else {
                self.read_asset(&take.asset)?;
            }
        }
        let created_ids = created(&before, &state.project);
        let receipt = Receipt {
            id: id.into(),
            digest,
            revision: state.project.revision,
            created_ids: created_ids.clone(),
        };
        state.receipts.push(receipt.clone());
        if state.receipts.len() > 128 {
            state.receipts.remove(0);
        }
        self.write_state(&state)?;
        Ok(Applied {
            request_id: id.into(),
            operation_revision: receipt.revision,
            replayed: false,
            created_ids,
            view: state.view(),
        })
    }
    fn lock(&self, exclusive: bool) -> Result<File> {
        require(
            real_dir(&self.root) && real_dir(&self.root.join("assets")),
            "Project/assets must be real directories",
        )?;
        let file = open_file(&self.root.join(".lock"), exclusive)?;
        if exclusive {
            FileExt::lock_exclusive(&file)?;
        } else {
            FileExt::lock_shared(&file)?;
        }
        Ok(file)
    }
    fn read_state(&self) -> Result<State> {
        let bytes = bounded_file(&self.root.join("project.json"), MAX_STATE)?;
        let state: State = serde_json::from_slice(&bytes)?;
        state.project.validate()?;
        require(
            state.past.len() <= 50 && state.future.len() <= 50 && state.receipts.len() <= 128,
            "Invalid history/receipt limits",
        )?;
        for p in state.past.iter().chain(&state.future) {
            p.validate()?;
        }
        Ok(state)
    }
    fn write_state(&self, state: &State) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(state)?;
        require(
            bytes.len() as u64 <= MAX_STATE,
            "Project/history exceeds32MiB; command not committed",
        )?;
        atomic(&self.root.join("project.json"), &bytes)
    }
    fn asset_path(&self, asset: &Asset) -> PathBuf {
        self.root
            .join("assets")
            .join(format!("{}.wav", asset.sha256))
    }
    fn retain_asset(&self, asset: &Asset, bytes: &[u8]) -> Result<()> {
        let target = self.asset_path(asset);
        if target.symlink_metadata().is_ok() {
            self.read_asset(asset)?;
            return Ok(());
        }
        let mut file = tempfile::NamedTempFile::new_in(self.root.join("assets"))?;
        file.write_all(bytes)?;
        file.as_file().sync_all()?;
        file.persist_noclobber(&target)
            .map_err(|e| Error::from(e.error))?;
        sync_dir(&self.root.join("assets"))
    }
    pub fn read_asset(&self, asset: &Asset) -> Result<Vec<i16>> {
        require(
            asset.sha256.len() == 64
                && asset
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "Invalid asset key",
        )?;
        require(
            real_dir(&self.root) && real_dir(&self.root.join("assets")),
            "Invalid project/assets directory",
        )?;
        let bytes = bounded_file(&self.asset_path(asset), MAX_AUDIO)?;
        if hex(&bytes) != asset.sha256 || audio_identity(&bytes)? != *asset {
            return Err(Error::new(
                "ASSET_CORRUPT",
                "Take asset identity/format changed",
            ));
        }
        let reader = hound::WavReader::new(std::io::Cursor::new(bytes))?;
        reader
            .into_samples::<i16>()
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Error::from)
    }
    /// Validate all used audio and render a fresh export, never modifying retained takes.
    pub fn export(&self) -> Result<crate::Export> {
        let _lock = self.lock(false)?;
        let project = self.read_state()?.project;
        crate::render::render(&project, |asset| self.read_asset(asset))
    }
}
impl State {
    fn view(&self) -> View {
        View {
            project: self.project.clone(),
            can_undo: !self.past.is_empty(),
            can_redo: !self.future.is_empty(),
            stale_clip_ids: self
                .project
                .clips
                .iter()
                .filter(|c| self.project.stale(c).unwrap_or(true))
                .map(|c| c.id.clone())
                .collect(),
            overlaps: self.project.overlaps(),
        }
    }
    fn change(&mut self, op: &Mutation) -> Result<()> {
        let revision = self.project.revision;
        match op {
            Mutation::Apply { command } => {
                let next = self.project.apply(command)?;
                self.past.push(std::mem::replace(&mut self.project, next));
                self.future.clear();
            }
            Mutation::Undo => {
                let prior = self
                    .past
                    .pop()
                    .ok_or_else(|| Error::new("NO_HISTORY", "Nothing to undo"))?;
                self.future
                    .push(std::mem::replace(&mut self.project, prior));
                self.project.revision = revision + 1;
            }
            Mutation::Redo => {
                let next = self
                    .future
                    .pop()
                    .ok_or_else(|| Error::new("NO_HISTORY", "Nothing to redo"))?;
                self.past.push(std::mem::replace(&mut self.project, next));
                self.project.revision = revision + 1;
            }
        }
        if self.past.len() > 50 {
            self.past.remove(0);
        }
        self.project.validate()
    }
}
pub(crate) fn hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn audio_identity(bytes: &[u8]) -> Result<Asset> {
    require(bytes.len() as u64 <= MAX_AUDIO, "Take WAV exceeds32MiB")?;
    let reader = hound::WavReader::new(std::io::Cursor::new(bytes))?;
    let spec = reader.spec();
    let frames = u64::from(reader.duration());
    require(
        spec.channels == 1
            && spec.sample_rate == crate::RATE
            && spec.bits_per_sample == 16
            && spec.sample_format == hound::SampleFormat::Int,
        "Expected mono24kHzPCM16WAV; no implicit resampling",
    )?;
    require(
        (2400..=u64::from(crate::RATE) * 600).contains(&frames),
        "Audio duration must be0.1..600seconds",
    )?;
    // Decode as well as inspect the header: truncated payloads cannot become completed assets.
    require(
        reader
            .into_samples::<i16>()
            .collect::<std::result::Result<Vec<_>, _>>()?
            .len() as u64
            == frames,
        "Truncated take",
    )?;
    Ok(Asset {
        sha256: hex(bytes),
        frames,
        sample_rate: crate::RATE,
    })
}
fn real_dir(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}
fn open_file(path: &Path, write: bool) -> Result<File> {
    require(
        path.symlink_metadata()?.is_file() && !path.symlink_metadata()?.file_type().is_symlink(),
        "Expected a regular project file",
    )?;
    let mut options = OpenOptions::new();
    options.read(true).write(write);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    Ok(options.open(path)?)
}
fn bounded_file(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = open_file(path, false)?;
    require(
        file.metadata()?.len() <= limit,
        "File exceeds project limit",
    )?;
    let mut bytes = vec![];
    file.take(limit + 1).read_to_end(&mut bytes)?;
    require(
        bytes.len() as u64 <= limit,
        "File grew beyond project limit",
    )?;
    Ok(bytes)
}
pub(crate) fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::new("INVALID_PATH", "Output needs a parent"))?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| Error::from(e.error))?;
    sync_dir(parent)
}
fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}
fn created(before: &Project, after: &Project) -> Vec<String> {
    let old: std::collections::HashSet<_> = before
        .voices
        .iter()
        .map(|x| &x.id)
        .chain(before.speakers.iter().map(|x| &x.id))
        .chain(before.passages.iter().map(|x| &x.id))
        .chain(before.takes.iter().map(|x| &x.id))
        .chain(before.clips.iter().map(|x| &x.id))
        .collect();
    after
        .voices
        .iter()
        .map(|x| &x.id)
        .chain(after.speakers.iter().map(|x| &x.id))
        .chain(after.passages.iter().map(|x| &x.id))
        .chain(after.takes.iter().map(|x| &x.id))
        .chain(after.clips.iter().map(|x| &x.id))
        .filter(|id| !old.contains(id))
        .cloned()
        .collect()
}
