//! Portable original reference, separate from any later generated audition.
use crate::{
    bundles::{read_asset, write_new},
    engine,
    workbench::write_json,
    CommonOpts,
};
use anyhow::{ensure, Context, Result};
use clap::Args;
use serde::{Deserialize, Serialize};
use spqx_core::conditioning::hash_bytes;
use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
};

#[derive(Debug, Args)]
pub(crate) struct SourceArgs {
    #[arg(long)]
    name: String,
    #[arg(long)]
    ref_audio: PathBuf,
    #[arg(long)]
    ref_text_file: PathBuf,
    #[arg(long, default_value = "german")]
    language: String,
    /// Original VoiceDesign JSON receipt, retained verbatim.
    #[arg(long)]
    design_receipt: Option<PathBuf>,
    #[arg(long)]
    out: PathBuf,
}

impl SourceArgs {
    pub(crate) fn run(self) -> Result<()> {
        ensure!(
            fs::metadata(&self.ref_audio)?.len() <= 20_000_000,
            "reference audio too large"
        );
        ensure!(
            fs::metadata(&self.ref_text_file)?.len() <= 16384,
            "reference transcript too large"
        );
        let audio = fs::read(self.ref_audio)?;
        let text = fs::read(self.ref_text_file)?;
        let receipt = self
            .design_receipt
            .map(|path| {
                ensure!(
                    fs::metadata(&path)?.len() <= 65536,
                    "design receipt too large"
                );
                Ok::<_, anyhow::Error>(fs::read(path)?)
            })
            .transpose()?;
        let source = VoiceSource::create(
            &self.out,
            self.name,
            self.language,
            &audio,
            &text,
            receipt.as_deref(),
        )?;
        println!(
            "{}",
            serde_json::json!({"source":self.out,"name":source.name,"source_audio_sha256":source.audio_sha256,"registry_promoted":false})
        );
        Ok(())
    }
}

#[derive(Debug, Args)]
pub(crate) struct ConvertArgs {
    #[arg(long)]
    source: PathBuf,
    #[arg(long)]
    out: PathBuf,
}

impl ConvertArgs {
    pub(crate) fn run(self, common: &CommonOpts) -> Result<()> {
        ensure!(
            !self.out.exists(),
            "output already exists; it will not be overwritten"
        );
        let (manifest, _, transcript) = VoiceSource::load(&self.source)?;
        let config = common.load_config()?;
        let model = engine::resolve_model_dir(&config)?;
        let guard = spqx_core::stdio::StdoutGuard::new()?;
        let session = spqx_core::synthesis::Session::load(
            &model,
            &self.source.join("source.wav"),
            &transcript,
            &spqx_core::worker::normalize_language(&manifest.language),
            &config.engine,
        )?;
        let prompt = session.frozen_icl()?;
        ensure!(
            prompt.context.source_audio_sha256 == manifest.audio_sha256,
            "source changed during conversion"
        );
        VoiceSource::load(&self.source)?;
        write_json(&self.out, &prompt)?;
        drop(guard);
        println!(
            "{}",
            serde_json::json!({"conditioning":self.out,"source":self.source,"name":manifest.name,"scope":prompt.speaker.scope,"mode":"full_icl","registry_promoted":false})
        );
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceSource {
    pub version: u32,
    pub name: String,
    pub language: String,
    pub audio_sha256: String,
    pub transcript_sha256: String,
    /// Optional original design receipt, retained as evidence, not verified identity.
    pub receipt_sha256: Option<String>,
}

impl VoiceSource {
    pub fn create(
        out: &Path,
        name: String,
        language: String,
        audio: &[u8],
        transcript: &[u8],
        receipt: Option<&[u8]>,
    ) -> Result<Self> {
        ensure!(
            !name.trim().is_empty() && name.len() <= 256 && !name.contains('\0'),
            "invalid voice name"
        );
        ensure!(
            !language.trim().is_empty() && language.len() <= 64 && !language.contains('\0'),
            "invalid reference language"
        );
        validate_input(audio, transcript)?;
        ensure!(
            receipt.is_none_or(|r| r.len() <= 65536),
            "design receipt too large"
        );
        let manifest = Self {
            version: 1,
            name,
            language,
            audio_sha256: hash_bytes(audio),
            transcript_sha256: hash_bytes(transcript),
            receipt_sha256: receipt.map(hash_bytes),
        };
        if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        fs::create_dir(out)
            .context("voice source directory already exists or cannot be created")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(out, fs::Permissions::from_mode(0o700))?;
        }
        write_new(&out.join("source.wav"), audio)?;
        write_new(&out.join("source.txt"), transcript)?;
        if let Some(bytes) = receipt {
            write_new(&out.join("design-receipt.json"), bytes)?;
        }
        // Manifest is the final commit marker; interrupted creation never validates.
        write_new(
            &out.join("source.json"),
            &serde_json::to_vec_pretty(&manifest)?,
        )?;
        Ok(manifest)
    }

    pub fn load(root: &Path) -> Result<(Self, Vec<u8>, String)> {
        let manifest: Self = serde_json::from_slice(&read_asset(root, "source.json", 65536)?)?;
        ensure!(
            manifest.version == 1
                && !manifest.name.trim().is_empty()
                && manifest.name.len() <= 256
                && !manifest.name.contains('\0'),
            "invalid voice source manifest"
        );
        ensure!(
            !manifest.language.trim().is_empty()
                && manifest.language.len() <= 64
                && !manifest.language.contains('\0'),
            "invalid voice source language"
        );
        let audio = read_asset(root, "source.wav", 20_000_000)?;
        let transcript = read_asset(root, "source.txt", 16384)?;
        validate_input(&audio, &transcript)?;
        ensure!(
            manifest.audio_sha256 == hash_bytes(&audio)
                && manifest.transcript_sha256 == hash_bytes(&transcript),
            "voice source audio or transcript changed"
        );
        if let Some(expected) = &manifest.receipt_sha256 {
            ensure!(
                *expected == hash_bytes(&read_asset(root, "design-receipt.json", 65536)?),
                "design receipt changed"
            );
        }
        Ok((manifest, audio, String::from_utf8(transcript)?))
    }
}

fn validate_input(audio: &[u8], text: &[u8]) -> Result<()> {
    ensure!(audio.len() <= 20_000_000, "reference audio too large");
    let wav = hound::WavReader::new(Cursor::new(audio)).context("reference must be WAV")?;
    let spec = wav.spec();
    ensure!(
        (1..=2).contains(&spec.channels)
            && (8000..=192000).contains(&spec.sample_rate)
            && wav.duration() > 0,
        "invalid reference WAV"
    );
    let transcript = std::str::from_utf8(text)?;
    ensure!(
        !transcript.trim().is_empty() && text.len() <= 16384 && !transcript.contains('\0'),
        "invalid reference transcript"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_is_exact_and_tamper_evident_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voice");
        let wav = spqx_core::audio::write_wav_bytes(&vec![0.1; 24000], 24000).unwrap();
        let receipt = br#"{"seed":4242}"#;
        VoiceSource::create(
            &path,
            "Witch".into(),
            "german".into(),
            &wav,
            b"Original words",
            Some(receipt),
        )
        .unwrap();
        let (manifest, saved, transcript) = VoiceSource::load(&path).unwrap();
        assert_eq!(manifest.name, "Witch");
        assert_eq!(saved, wav);
        assert_eq!(transcript, "Original words");
        assert!(VoiceSource::create(
            &path,
            "Other".into(),
            "german".into(),
            &wav,
            b"Original words",
            None
        )
        .is_err());
        fs::write(path.join("source.txt"), b"Changed").unwrap();
        assert!(VoiceSource::load(&path).is_err());
    }
}
