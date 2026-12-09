//! Optional dpty adapter: only an explicitly configured, tagged recipe is mutable.
//! Never install/restart dpty, replace a shared loadout, or touch another recipe.
use super::{client, state::Paths};
use crate::config::{Config, Supervisor};
use anyhow::{bail, Context, Result};
use fs2::FileExt;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};
use toml_edit::DocumentMut;

struct Recipe {
    path: PathBuf,
    before: String,
    doc: DocumentMut,
    id: String,
}
fn recipe(config: &Config) -> Result<Recipe> {
    if config.service.supervisor != Supervisor::Dpty {
        bail!("autostart requires optional service.supervisor=\"dpty\"; standalone start/run need no supervisor");
    }
    let id = config
        .service
        .dpty_recipe
        .clone()
        .context("configure service.dpty_recipe")?;
    let path =
        config.service.dpty_recipe_file.clone().context(
            "configure service.dpty_recipe_file (registered, tagged spqx-service recipe)",
        )?;
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        bail!("service recipe must be a real file");
    }
    let before = fs::read_to_string(&path)?;
    let doc = before.parse::<DocumentMut>()?;
    if doc["definition"]["id"].as_str() != Some(id.as_str()) {
        bail!("service recipe id mismatch");
    }
    if doc["lifecycle"]["supervisor"].as_str() != Some("dpty") {
        bail!("service recipe must use direct dpty supervision, not platform init");
    }
    let tagged = doc["record"]["tags"]
        .as_array()
        .is_some_and(|tags| tags.iter().any(|v| v.as_str() == Some("spqx-service")));
    if !tagged {
        bail!("recipe must explicitly opt in with the spqx-service tag");
    }
    let args = doc["runtime"]["args"]
        .as_array()
        .context("service recipe has no argv")?;
    let args = args
        .iter()
        .map(|v| v.as_str().context("recipe argv must be strings"))
        .collect::<Result<Vec<_>>>()?;
    let executable = args.first().context("service recipe has empty argv")?;
    let expanded = executable
        .strip_prefix("$HOME/")
        .or_else(|| executable.strip_prefix("${HOME}/"))
        .and_then(|rest| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest)))
        .unwrap_or_else(|| crate::engine::expand(executable));
    if expanded.canonicalize()? != std::env::current_exe()?.canonicalize()?
        || !args.windows(2).any(|a| a == ["service", "run"])
        || !args.contains(&"--managed-by-dpty")
    {
        bail!("recipe must run this executable as service run --managed-by-dpty");
    }
    Ok(Recipe {
        path,
        before,
        doc,
        id,
    })
}
fn replace(path: &Path, before: &str, after: &str) -> Result<()> {
    if fs::read_to_string(path)? != before {
        bail!("service recipe changed concurrently; not overwriting it");
    }
    let parent = path.parent().context("recipe parent missing")?;
    let permissions = fs::metadata(path)?.permissions();
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(after.as_bytes())?;
    temp.as_file().set_permissions(permissions)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}
fn invoke(config: &Config, verb: &str, id: &str) -> Result<()> {
    let output = Command::new(&config.service.dpty_program)
        .args([verb, "--recipe", id])
        .output()
        .context("dpty unavailable; standalone service mode remains available")?;
    if !output.status.success() {
        bail!(
            "dpty {verb} failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    if !output.stdout.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&output.stdout));
    }
    Ok(())
}
fn marker(paths: &Paths) -> PathBuf {
    paths.root.join("start-request.json")
}
fn mark(paths: &Paths, id: &str) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(&paths.root)?;
    serde_json::to_writer(&mut temp, &serde_json::json!({"recipe":id}))?;
    temp.as_file().sync_all()?;
    temp.persist(marker(paths)).map_err(|e| e.error)?;
    Ok(())
}
pub(super) fn pending(config: &Config, paths: &Paths) -> Result<bool> {
    let path = marker(paths);
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes)?;
    Ok(config
        .service
        .dpty_recipe
        .as_deref()
        .is_some_and(|id| value["recipe"].as_str() == Some(id)))
}
pub(super) fn clear_pending(paths: &Paths) -> Result<()> {
    match fs::remove_file(marker(paths)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}
pub(super) fn request(config: &Config, paths: &Paths) -> Result<()> {
    let lock = paths.file("request.lock", false)?;
    lock.lock_exclusive()?;
    let spec = recipe(config)?;
    if pending(config, paths)? {
        return Ok(());
    }
    invoke(config, "request", &spec.id)?;
    mark(paths, &spec.id)
}
pub(super) fn enabled(config: &Config) -> Result<bool> {
    if config.service.supervisor == Supervisor::Standalone {
        return Ok(false);
    }
    Ok(recipe(config)?.doc["lifecycle"]["resume"].as_str() == Some("restart-manifest"))
}
fn scalar(item: &mut toml_edit::Item, mut replacement: toml_edit::Value) {
    if let Some(previous) = item.as_value() {
        *replacement.decor_mut() = previous.decor().clone();
    }
    *item = toml_edit::Item::Value(replacement);
}
pub(super) fn set_enabled(config: &Config, paths: &Paths, enabled: bool) -> Result<()> {
    paths.check(true)?;
    let lock = paths.file("supervisor.lock", false)?;
    lock.lock_exclusive()?;
    let mut spec = recipe(config)?;
    let running = client::status(paths)?;
    if enabled && running.as_ref().is_some_and(|s| s.supervisor != "dpty") {
        bail!("standalone service is running; stop it explicitly before enabling dpty supervision");
    }
    let resume = if enabled { "restart-manifest" } else { "none" };
    if spec.doc["lifecycle"]["resume"].as_str() != Some(resume) {
        scalar(
            &mut spec.doc["lifecycle"]["resume"],
            toml_edit::Value::from(resume),
        );
        let revision = spec.doc["definition"]["rev"]
            .as_integer()
            .context("service recipe must have an integer revision")?;
        scalar(
            &mut spec.doc["definition"]["rev"],
            toml_edit::Value::from(
                revision
                    .checked_add(1)
                    .context("recipe revision overflow")?,
            ),
        );
    }
    let after = spec.doc.to_string();
    replace(&spec.path, &spec.before, &after)?;
    if enabled && running.is_none() {
        if let Err(error) = request(config, paths) {
            replace(&spec.path, &after, &spec.before)
                .context("dpty request failed and recipe rollback was blocked by another edit")?;
            return Err(error);
        }
    }
    Ok(())
}
pub(super) fn stop(config: &Config, paths: &Paths) -> Result<()> {
    paths.check(true)?;
    let lock = paths.file("request.lock", false)?;
    lock.lock_exclusive()?;
    let spec = recipe(config)?;
    invoke(config, "stop", &spec.id)?;
    clear_pending(paths)
}
pub(super) fn restart(config: &Config, paths: &Paths) -> Result<()> {
    paths.check(true)?;
    let lock = paths.file("request.lock", false)?;
    lock.lock_exclusive()?;
    let spec = recipe(config)?;
    invoke(config, "restart", &spec.id)?;
    mark(paths, &spec.id)
}
