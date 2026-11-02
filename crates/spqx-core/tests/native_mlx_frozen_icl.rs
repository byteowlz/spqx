//! Real MLX ICL custody/replay proof; explicit model and reference, no downloads.
#![cfg(all(target_os = "macos", target_arch = "aarch64", feature = "mlx"))]

use anyhow::{ensure, Context, Result};
use spqx_core::synthesis::{Backend, EngineOptions, Sampling, Session, Stop};
use std::path::PathBuf;

#[test]
#[ignore = "requires explicit pinned MLX assets, lawful reference and fresh admitted capacity"]
fn mlx_frozen_icl_replays_without_source() -> Result<()> {
    let model = PathBuf::from(std::env::var("SPQX_ICL_MODEL")?);
    let original = PathBuf::from(std::env::var("SPQX_ICL_REFERENCE")?);
    let transcript = std::env::var("SPQX_ICL_TRANSCRIPT")?;
    let output = PathBuf::from(std::env::var("SPQX_ICL_OUTPUT")?);
    std::fs::create_dir(&output).context("output must be a fresh directory")?;
    let reference = output.join("temporary-reference.wav");
    std::fs::copy(&original, &reference)?;
    let options = EngineOptions {
        backend: Backend::Mlx,
        device: "auto".into(),
        ..EngineOptions::default()
    };
    let sampling = Sampling {
        temperature: 0.0,
        top_k: 1,
        max_new_tokens: 1536,
        chunk_size: 4,
    };
    let text = "Hör gut zu, mein Freund. Hinter dem alten Wald wartet ein Geheimnis.";
    let session = Session::load(&model, &reference, &transcript, "german", &options)?;
    let frozen = session.frozen_icl()?;
    let encoded = serde_json::to_vec(&frozen)?;
    std::fs::write(output.join("frozen-icl.json"), &encoded)?;
    let mut original_pcm = Vec::new();
    let stop = session.synthesize(
        text,
        &sampling,
        |chunk, _| {
            original_pcm.extend_from_slice(chunk);
            true
        },
        || false,
    )?;
    ensure!(
        stop == Stop::Eos,
        "reference generation incomplete: {stop:?}"
    );
    drop(session);
    std::fs::remove_file(reference)?;
    let frozen: spqx_core::icl::FrozenIcl = serde_json::from_slice(&encoded)?;
    let replay = Session::load_frozen_icl(&model, &frozen, "german", Some(4242), &options)?;
    let mut replay_pcm = Vec::new();
    let stop = replay.synthesize(
        text,
        &sampling,
        |chunk, _| {
            replay_pcm.extend_from_slice(chunk);
            true
        },
        || false,
    )?;
    ensure!(stop == Stop::Eos, "frozen generation incomplete: {stop:?}");
    ensure!(
        !original_pcm.is_empty() && original_pcm == replay_pcm,
        "frozen PCM differs from reference PCM"
    );
    ensure!(
        serde_json::to_vec(&replay.frozen_icl()?)? == encoded,
        "re-export changed frozen ICL"
    );
    std::fs::write(
        output.join("replay.wav"),
        spqx_core::audio::write_wav_bytes(&replay_pcm, 24000)?,
    )?;
    Ok(())
}
