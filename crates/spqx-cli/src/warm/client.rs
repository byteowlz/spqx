use super::{
    identity,
    state::Paths,
    supervisor,
    wire::{self, Hello, Speak},
};
use crate::{
    config::{Config, Supervisor},
    engine::{self, Reference, SynthStats},
};
use anyhow::{bail, Context, Result};
use fs2::FileExt;
use std::{
    fs::File,
    net::Shutdown,
    os::unix::{net::UnixStream, process::CommandExt},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn connect(
    paths: &Paths,
    endpoint: &std::path::Path,
    timeout: Duration,
) -> Result<Option<(UnixStream, Hello)>> {
    if !paths.check(false)? {
        return Ok(None);
    }
    let mut stream = match UnixStream::connect(endpoint) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error.into()),
    };
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let (kind, payload) = wire::receive(&mut stream)?;
    if kind != wire::HELLO {
        bail!("unexpected warm worker greeting");
    }
    let hello: Hello = wire::json(&payload)?;
    if hello.version != 1 {
        bail!("unsupported warm protocol; stop the old worker explicitly");
    }
    Ok(Some((stream, hello)))
}

pub(super) fn status(paths: &Paths) -> Result<Option<Hello>> {
    Ok(connect(paths, &paths.control, Duration::from_secs(5))?.map(|(_, hello)| hello))
}

pub(super) fn start(config: &Config) -> Result<Hello> {
    config.warm.validate()?;
    let paths = Paths::configured()?;
    let runtime = identity::runtime()?;
    let hello = match status(&paths)? {
        Some(hello) if hello.runtime == runtime => {
            if config.service.supervisor == Supervisor::Dpty && hello.supervisor != "dpty" {
                bail!("standalone service is running; stop it before selecting dpty");
            }
            hello
        }
        _ => {
            let (stream, hello) = ensure(&paths, config, &runtime, true)?;
            drop(stream);
            hello
        }
    };
    if !hello.persistent {
        let (mut control, _) = connect(&paths, &paths.control, Duration::from_secs(5))?
            .context("service control unavailable")?;
        wire::send(&mut control, wire::PERSIST, &[])?;
        let (kind, payload) = wire::receive(&mut control)?;
        if kind != wire::DONE || !payload.is_empty() {
            bail!("service promotion failed");
        }
    }
    status(&paths)?.context("service stopped during startup")
}

fn released(file: &File, timeout: Duration) -> Result<()> {
    let start = Instant::now();
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => {
                FileExt::unlock(file)?;
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
            Err(e) => return Err(e.into()),
        }
        if start.elapsed() >= timeout {
            bail!("warm worker has not released its model; no replacement started");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn stop_connection(paths: &Paths, mut stream: UnixStream) -> Result<()> {
    wire::send(&mut stream, wire::STOP, &[])?;
    let (kind, payload) = wire::receive(&mut stream)?;
    if kind != wire::DONE || !payload.is_empty() {
        bail!("warm shutdown not acknowledged");
    }
    released(&paths.file("worker.lock", false)?, Duration::from_secs(30))
}

pub(super) fn stop(paths: &Paths) -> Result<bool> {
    if let Some((stream, _)) = connect(paths, &paths.control, Duration::from_secs(30))? {
        stop_connection(paths, stream)?;
        return Ok(true);
    }
    Ok(false)
}

fn ensure(
    paths: &Paths,
    config: &Config,
    runtime: &str,
    persistent: bool,
) -> Result<(UnixStream, Hello)> {
    paths.check(true)?;
    let startup = paths.file("startup.lock", false)?;
    startup.lock_exclusive()?;
    if let Some(connection) = reuse_existing(paths, config, runtime)? {
        return Ok(connection);
    }
    released(&paths.file("worker.lock", false)?, Duration::from_secs(5))?;
    let mut starting = Starting(spawn(paths, config, persistent)?);
    let connection = await_ready(paths, config, runtime, &mut starting)?;
    let _ = starting.0.take(); // Ready: lifetime belongs to the bounded service, not this CLI.
    Ok(connection)
}
fn reuse_existing(
    paths: &Paths,
    config: &Config,
    runtime: &str,
) -> Result<Option<(UnixStream, Hello)>> {
    let Some((stream, hello)) = connect(
        paths,
        &paths.socket,
        Duration::from_secs(config.warm.timeout_seconds),
    )?
    else {
        return Ok(None);
    };
    if config.service.supervisor == Supervisor::Dpty && hello.supervisor != "dpty" {
        bail!("standalone service is running; stop it before selecting dpty");
    }
    if hello.runtime == runtime {
        if config.service.supervisor == Supervisor::Dpty {
            supervisor::clear_pending(paths)?;
        }
        return Ok(Some((stream, hello)));
    }
    drop(stream);
    if hello.supervisor == "dpty" {
        supervisor::stop(config, paths)?;
    } else {
        stop(paths)?;
    }
    Ok(None)
}
struct Starting(Option<std::process::Child>);
impl Drop for Starting {
    fn drop(&mut self) {
        // Only reap a Child spawned here; never kill an externally owned PID.
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
fn spawn(paths: &Paths, config: &Config, persistent: bool) -> Result<Option<std::process::Child>> {
    if config.service.supervisor == Supervisor::Dpty {
        supervisor::request(config, paths)?;
        return Ok(None);
    }
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("warm-worker")
        .arg("--root")
        .arg(&paths.root)
        .arg("--idle-seconds")
        .arg(config.warm.idle_seconds.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(paths.file("worker.log", true)?));
    if persistent {
        command.arg("--persistent");
    }
    // Independent of the caller's shell/tmux/herdr process group.
    unsafe {
        command.pre_exec(|| {
            libc::umask(0o077);
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    Ok(Some(
        command.spawn().context("starting private warm worker")?,
    ))
}
fn await_ready(
    paths: &Paths,
    config: &Config,
    runtime: &str,
    starting: &mut Starting,
) -> Result<(UnixStream, Hello)> {
    let began = Instant::now();
    loop {
        match connect(paths, &paths.socket, Duration::from_secs(1)) {
            Ok(Some((stream, hello))) => {
                if hello.runtime != runtime {
                    bail!("runtime changed while starting warm worker");
                }
                if config.service.supervisor == Supervisor::Dpty {
                    supervisor::clear_pending(paths)?;
                }
                return Ok((stream, hello));
            }
            Ok(None) => (),
            Err(error)
                if error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    )
                }) => {}
            Err(error) => return Err(error),
        }
        if let Some(child) = &mut starting.0 {
            if let Some(code) = child.try_wait()? {
                let _ = starting.0.take();
                bail!(
                    "warm worker exited {code}; inspect {}",
                    paths.root.join("worker.log").display()
                );
            }
        }
        if began.elapsed() > Duration::from_secs(5) {
            bail!("service startup unconfirmed; inspect service status / dpty status; no synthesis replayed");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn synthesize(
    config: &Config,
    reference: &Reference,
    text: &str,
    mut audio: impl FnMut(&[f32]) + Send,
) -> Result<SynthStats> {
    config.warm.validate()?;
    let started = Instant::now();
    let paths = Paths::configured()?;
    let runtime = identity::runtime()?;
    let (mut stream, hello) = ensure(&paths, config, &runtime, false)?;
    let mut key = identity::key(config, reference, &runtime)?;
    let mut model_resolve_s = 0.0;
    let model = if hello.prepared_key.as_deref() == Some(key.as_str()) {
        None
    } else {
        // Downloads keep their normal interactive progress in the caller's terminal.
        // Do not hold the worker connection while resolving a missing multi-GB model.
        let _ = stream.shutdown(Shutdown::Both);
        drop(stream);
        let resolving = Instant::now();
        let model = engine::resolve_model_dir(config)?;
        model_resolve_s = resolving.elapsed().as_secs_f64();
        key = identity::key(config, reference, &runtime)?;
        stream = ensure(&paths, config, &runtime, false)?.0;
        Some(model)
    };
    let request = Speak {
        key,
        config: config.clone(),
        reference: reference.clone(),
        model,
        text: text.to_owned(),
    };
    let mut stats = exchange(stream, &request, started, &mut audio)?;
    stats.model_resolve_s = model_resolve_s;
    Ok(stats)
}

pub(super) fn exchange(
    mut stream: UnixStream,
    request: &Speak,
    started: Instant,
    mut audio: impl FnMut(&[f32]) + Send,
) -> Result<SynthStats> {
    wire::send_json(&mut stream, wire::SPEAK, request)?;
    let mut first = None;
    loop {
        let (kind, payload) = wire::receive(&mut stream)?;
        match kind {
            wire::PCM => {
                if payload.is_empty() || payload.len() % 4 != 0 {
                    bail!("invalid warm f32 PCM frame");
                }
                first.get_or_insert_with(|| started.elapsed().as_secs_f64());
                let pcm = payload
                    .chunks_exact(4)
                    .map(|v| f32::from_le_bytes(v.try_into().expect("four bytes")))
                    .collect::<Vec<_>>();
                audio(&pcm);
            }
            wire::DONE => {
                let mut stats: SynthStats = wire::json(&payload)?;
                stats.request_ttfa_s = first.context("warm worker completed without audio")?;
                return Ok(stats);
            }
            wire::ERROR => bail!("{}", String::from_utf8_lossy(&payload)),
            _ => bail!("unexpected warm response; no request replayed"),
        }
    }
}
