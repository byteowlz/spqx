use crate::{config::Config, engine::Reference};
use anyhow::{bail, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{Read, Write};

pub(super) const HELLO: u8 = 1;
pub(super) const SPEAK: u8 = 2;
pub(super) const PCM: u8 = 3;
pub(super) const DONE: u8 = 4;
pub(super) const ERROR: u8 = 5;
pub(super) const STOP: u8 = 6;
pub(super) const PERSIST: u8 = 7;
const MAX_FRAME: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Hello {
    pub version: u32,
    pub pid: u32,
    pub runtime: String,
    pub prepared_key: Option<String>,
    pub voice: Option<String>,
    pub idle_seconds: u64,
    #[serde(default)]
    pub busy: bool,
    #[serde(default)]
    pub stopping: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub persistent: bool,
    #[serde(default)]
    pub supervisor: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Speak {
    pub key: String,
    pub config: Config,
    pub reference: Reference,
    pub model: Option<std::path::PathBuf>,
    pub text: String,
}

pub(super) fn send(writer: &mut impl Write, kind: u8, payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_FRAME {
        bail!("warm frame exceeds 4 MiB");
    }
    writer.write_all(&[kind])?;
    writer.write_all(&(payload.len() as u32).to_le_bytes())?;
    writer.write_all(payload)?;
    writer.flush()?;
    Ok(())
}

pub(super) fn receive(reader: &mut impl Read) -> Result<(u8, Vec<u8>)> {
    let mut header = [0; 5];
    reader
        .read_exact(&mut header)
        .context("warm connection ended before terminal response")?;
    let count = u32::from_le_bytes(header[1..].try_into()?) as usize;
    if count > MAX_FRAME {
        bail!("warm frame exceeds 4 MiB");
    }
    let mut payload = vec![0; count];
    reader.read_exact(&mut payload)?;
    Ok((header[0], payload))
}

pub(super) fn send_json(writer: &mut impl Write, kind: u8, value: &impl Serialize) -> Result<()> {
    send(writer, kind, &serde_json::to_vec(value)?)
}

pub(super) fn json<T: DeserializeOwned>(payload: &[u8]) -> Result<T> {
    Ok(serde_json::from_slice(payload)?)
}
