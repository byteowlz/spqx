use anyhow::{bail, Context, Result};
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

#[derive(Clone)]
pub(super) struct Paths {
    pub root: PathBuf,
    pub socket: PathBuf,
    pub control: PathBuf,
}
impl Paths {
    pub fn new(root: PathBuf) -> Result<Self> {
        let socket = root.join("socket");
        if socket.as_os_str().len() >= 100 {
            bail!("warm socket path too long; shorten XDG_STATE_HOME or use --cold");
        }
        let control = root.join("control");
        Ok(Self {
            root,
            socket,
            control,
        })
    }
    pub fn configured() -> Result<Self> {
        Self::new(crate::paths::state_dir()?.join("warm"))
    }
    pub fn check(&self, create: bool) -> Result<bool> {
        if !self.root.exists() && create {
            let parent = self.root.parent().context("warm directory has no parent")?;
            fs::create_dir_all(parent)?;
            match fs::DirBuilder::new().mode(0o700).create(&self.root) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
        }
        let meta = match fs::symlink_metadata(&self.root) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        if !meta.is_dir() || meta.file_type().is_symlink() || !private(&meta) {
            bail!("warm state must be a real owner-only directory (mode 0700)");
        }
        for path in [&self.socket, &self.control] {
            if let Ok(meta) = fs::symlink_metadata(path) {
                if !meta.file_type().is_socket() || !private(&meta) {
                    bail!("refusing non-private or non-socket warm endpoint");
                }
            }
        }
        Ok(true)
    }
    pub fn file(&self, name: &str, truncate: bool) -> Result<File> {
        let path = self.root.join(name);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(truncate)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        if !private(&file.metadata()?) {
            bail!("warm state file must be owner-only");
        }
        Ok(file)
    }
}
fn private(meta: &fs::Metadata) -> bool {
    meta.uid() == unsafe { libc::geteuid() } && meta.permissions().mode() & 0o077 == 0
}

pub(super) fn unlink_socket(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() && private(&meta) => fs::remove_file(path)?,
        Ok(_) => bail!("refusing to unlink an unexpected warm endpoint"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

use std::os::unix::fs::DirBuilderExt;
