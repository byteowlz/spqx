use crate::{config::Config, engine::Reference};
use anyhow::{bail, Result};
use std::{fs, os::unix::fs::MetadataExt, path::Path};

fn stamp(
    path: &Path,
    bytes: &mut Vec<u8>,
    remaining: &mut usize,
    visited: &mut std::collections::BTreeSet<(u64, u64)>,
) -> Result<()> {
    if *remaining == 0 {
        bail!("too many runtime inputs for warm reuse; use --cold");
    }
    *remaining -= 1;
    bytes.extend_from_slice(format!("{path:?}\n").as_bytes());
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            bytes.extend_from_slice(b"missing\n");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    if meta.file_type().is_symlink() {
        bytes.extend_from_slice(format!("link:{:?}\n", fs::read_link(path)?).as_bytes());
    }
    let target = fs::metadata(path)?;
    bytes.extend_from_slice(
        format!(
            "{}:{}:{}:{}:{}:{}:{}\n",
            target.dev(),
            target.ino(),
            target.len(),
            target.mtime(),
            target.mtime_nsec(),
            target.ctime(),
            target.ctime_nsec()
        )
        .as_bytes(),
    );
    if target.is_dir() && visited.insert((target.dev(), target.ino())) {
        let mut entries = fs::read_dir(path)?
            .map(|e| e.map(|e| e.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort();
        for entry in entries {
            stamp(&entry, bytes, remaining, visited)?;
        }
    }
    Ok(())
}

pub(super) fn runtime() -> Result<String> {
    let exe = std::env::current_exe()?;
    let parent = exe.parent().expect("executable parent");
    let mut bytes = Vec::new();
    let mut remaining = 4096;
    let mut visited = std::collections::BTreeSet::new();
    for path in [
        exe.clone(),
        parent.join("mlx.metallib"),
        parent.join("lib"),
        parent.join("runtime"),
        parent.join("libqwen.so"),
        parent.join("libqwen.dylib"),
    ] {
        stamp(&path, &mut bytes, &mut remaining, &mut visited)?;
    }
    let mut env = std::env::vars_os()
        .filter(|(key, _)| {
            let key = key.to_string_lossy();
            [
                "MLX_",
                "GGML_",
                "CUDA_",
                "DYLD_",
                "LD_",
                "OMP_",
                "MKL_",
                "OPENBLAS_",
                "VECLIB_",
                "TORCH_",
                "CUBLAS_",
                "HIP_",
                "ROCR_",
                "LC_",
                "LIBTORCH",
                "TOKENIZERS_",
            ]
            .iter()
            .any(|p| key.starts_with(p))
                || [
                    "LANG",
                    "LANGUAGE",
                    "HF_HOME",
                    "HF_HUB_CACHE",
                    "HF_HUB_OFFLINE",
                    "SPQX_MODELS_DIR",
                ]
                .contains(&key.as_ref())
        })
        .collect::<Vec<_>>();
    env.sort();
    bytes.extend_from_slice(format!("{env:?}").as_bytes());
    Ok(spqx_core::conditioning::hash_bytes(&bytes))
}

pub(super) fn key(config: &Config, reference: &Reference, runtime: &str) -> Result<String> {
    let mut bytes = serde_json::to_vec(&(config, reference, runtime))?;
    let mut remaining = 4096;
    let mut visited = std::collections::BTreeSet::new();
    for path in crate::models::reuse_inputs(config)? {
        stamp(&path, &mut bytes, &mut remaining, &mut visited)?;
    }
    for path in [&config.engine.codec, &config.engine.library]
        .into_iter()
        .flatten()
    {
        stamp(path, &mut bytes, &mut remaining, &mut visited)?;
    }
    if reference.frozen.is_none() {
        bytes.extend_from_slice(spqx_core::conditioning::hash_file(&reference.wav)?.as_bytes());
    }
    Ok(spqx_core::conditioning::hash_bytes(&bytes))
}
