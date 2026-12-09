use super::{
    control::Control,
    identity,
    state::{self, Paths},
    wire::{self, Hello, Speak},
};
use crate::engine::{self, SynthStats};
use anyhow::{bail, Context, Result};
use fs2::FileExt;
use std::{
    os::fd::AsRawFd,
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

pub(super) trait Renderer {
    type Prepared;
    fn prepare(&mut self, request: &Speak) -> Result<Self::Prepared>;
    fn render(
        &mut self,
        session: &Self::Prepared,
        request: &Speak,
        audio: &mut (dyn FnMut(&[f32]) + Send),
        cancelled: &AtomicBool,
    ) -> Result<SynthStats>;
    fn release(&mut self, session: Self::Prepared) {
        drop(session);
    }
}
pub(super) struct Native;
impl Renderer for Native {
    type Prepared = spqx_core::synthesis::Session;
    fn prepare(&mut self, request: &Speak) -> Result<Self::Prepared> {
        let _guard = spqx_core::stdio::StdoutGuard::new()?;
        engine::prepare_session(
            &request.config,
            &request.reference,
            request
                .model
                .as_deref()
                .context("warm cache miss requires a verified model path")?,
        )
    }
    fn render(
        &mut self,
        session: &Self::Prepared,
        request: &Speak,
        audio: &mut (dyn FnMut(&[f32]) + Send),
        cancelled: &AtomicBool,
    ) -> Result<SynthStats> {
        let _guard = spqx_core::stdio::StdoutGuard::new()?;
        engine::stream_session(
            &request.config,
            session,
            &request.text,
            request.reference.frozen.is_none(),
            audio,
            || cancelled.load(Ordering::Acquire),
        )
    }
    fn release(&mut self, session: Self::Prepared) {
        session.release();
    }
}
struct Cache<P> {
    key: String,
    voice: String,
    model: String,
    backend: Option<String>,
    session: P,
}
struct State<R: Renderer> {
    renderer: R,
    cache: Option<Cache<R::Prepared>>,
    runtime: String,
    status: Arc<Mutex<Hello>>,
    shutdown: Arc<AtomicBool>,
}
impl<R: Renderer> State<R> {
    fn publish(&self) {
        match self.status.lock() {
            Ok(mut s) => {
                s.prepared_key = self.cache.as_ref().map(|c| c.key.clone());
                s.voice = self.cache.as_ref().map(|c| c.voice.clone());
                s.model = self.cache.as_ref().map(|c| c.model.clone());
                s.backend = self.cache.as_ref().and_then(|c| c.backend.clone());
            }
            Err(_) => {
                self.shutdown.store(true, Ordering::Release);
            }
        }
    }
    fn invalidate(&mut self) {
        if let Some(cache) = self.cache.take() {
            self.renderer.release(cache.session);
        }
        self.publish();
    }
    fn command(&mut self, connection: &mut UnixStream) -> Result<bool> {
        let (kind, payload) = match wire::receive(connection) {
            Ok(frame) => frame,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::UnexpectedEof) =>
            {
                return Ok(true)
            }
            Err(error) => return Err(error),
        };
        if kind == wire::STOP {
            if !payload.is_empty() {
                bail!("stop payload must be empty");
            }
            wire::send(connection, wire::DONE, &[])?;
            return Ok(false);
        }
        if kind != wire::SPEAK {
            bail!("unknown warm command");
        }
        let request: Speak = wire::json(&payload)?;
        if request.text.trim().is_empty() || request.text.contains('\0') {
            bail!("invalid synthesis text");
        }
        if identity::key(&request.config, &request.reference, &self.runtime)? != request.key {
            bail!("warm inputs changed during preparation; no stale conditioning used");
        }
        if let Ok(mut s) = self.status.lock() {
            s.busy = true;
        }
        let result = self.speak(connection, &request);
        if result.is_err() {
            self.invalidate();
        }
        if let Ok(mut s) = self.status.lock() {
            s.busy = false;
        }
        result?;
        Ok(true)
    }
    fn speak(&mut self, connection: &mut UnixStream, request: &Speak) -> Result<()> {
        let hit = self.cache.as_ref().is_some_and(|c| c.key == request.key);
        let started = Instant::now();
        if !hit {
            self.invalidate();
            let session = self.renderer.prepare(request)?;
            let fresh = identity::key(&request.config, &request.reference, &self.runtime);
            if !matches!(fresh, Ok(key) if key == request.key) {
                self.renderer.release(session);
                bail!("warm inputs changed while preparing; no PCM emitted");
            }
            let model = request
                .model
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            self.cache = Some(Cache {
                key: request.key.clone(),
                voice: request.reference.label.clone(),
                model,
                backend: None,
                session,
            });
            self.publish();
        }
        if self.shutdown.load(Ordering::Acquire) {
            bail!("service stopping");
        }
        let prepare_s = if hit {
            0.0
        } else {
            started.elapsed().as_secs_f64()
        };
        let mut stats = render(
            connection,
            &self.cache.as_ref().expect("prepared cache").session,
            request,
            &mut self.renderer,
            &self.shutdown,
        )?;
        if self.shutdown.load(Ordering::Acquire) {
            bail!("synthesis cancelled by service stop");
        }
        stats.cache_hit = hit;
        stats.prepare_s = prepare_s;
        if let Some(cache) = &mut self.cache {
            cache.backend = Some(stats.backend.clone());
        }
        self.publish();
        wire::send_json(connection, wire::DONE, &stats)
    }
}
impl<R: Renderer> Drop for State<R> {
    fn drop(&mut self) {
        if let Some(cache) = self.cache.take() {
            self.renderer.release(cache.session);
        }
    }
}
struct SocketGuard(std::path::PathBuf);
impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = state::unlink_socket(&self.0);
    }
}

pub(super) fn serve_policy<R: Renderer>(
    paths: &Paths,
    idle: Duration,
    renderer: R,
    persistent: bool,
    supervisor: &str,
) -> Result<()> {
    paths.check(true)?;
    let ownership = paths.file("worker.lock", false)?;
    ownership
        .try_lock_exclusive()
        .context("service already owns this endpoint")?;
    state::unlink_socket(&paths.socket)?;
    let listener = UnixListener::bind(&paths.socket)?;
    std::fs::set_permissions(&paths.socket, std::fs::Permissions::from_mode(0o600))?;
    let _socket = SocketGuard(paths.socket.clone());
    let runtime = identity::runtime()?;
    let status = Arc::new(Mutex::new(Hello {
        version: 1,
        pid: std::process::id(),
        runtime: runtime.clone(),
        prepared_key: None,
        voice: None,
        idle_seconds: idle.as_secs(),
        busy: false,
        stopping: false,
        model: None,
        backend: None,
        persistent,
        supervisor: supervisor.into(),
    }));
    let shutdown = Arc::new(AtomicBool::new(false));
    let _control = Control::start(paths, Arc::clone(&status), Arc::clone(&shutdown))?;
    let mut state = State {
        renderer,
        cache: None,
        runtime,
        status,
        shutdown,
    };
    state.run(&listener, idle)
}
impl<R: Renderer> State<R> {
    fn run(&mut self, listener: &UnixListener, idle: Duration) -> Result<()> {
        let mut last = Instant::now();
        while !self.shutdown.load(Ordering::Acquire) {
            if last.elapsed() >= idle {
                self.invalidate();
                if !self
                    .status
                    .lock()
                    .map_err(|_| anyhow::anyhow!("service status poisoned"))?
                    .persistent
                {
                    break;
                }
                last = Instant::now();
            }
            if !wait(
                listener,
                idle.saturating_sub(last.elapsed())
                    .min(Duration::from_millis(100)),
            )? {
                continue;
            }
            if self.shutdown.load(Ordering::Acquire) || !self.accept(listener)? {
                break;
            }
            last = Instant::now();
        }
        Ok(())
    }
    fn accept(&mut self, listener: &UnixListener) -> Result<bool> {
        let (mut connection, _) = listener.accept()?;
        connection.set_read_timeout(Some(Duration::from_secs(30)))?;
        connection.set_write_timeout(Some(Duration::from_secs(30)))?;
        let hello = self
            .status
            .lock()
            .map_err(|_| anyhow::anyhow!("service status poisoned"))?
            .clone();
        if wire::send_json(&mut connection, wire::HELLO, &hello).is_err() {
            return Ok(true);
        }
        match self.command(&mut connection) {
            Ok(keep) => Ok(keep),
            Err(error) => {
                let _ = wire::send(&mut connection, wire::ERROR, error.to_string().as_bytes());
                Ok(true)
            }
        }
    }
}
fn wait(listener: &UnixListener, timeout: Duration) -> Result<bool> {
    let mut fd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let result =
        unsafe { libc::poll(&mut fd, 1, timeout.as_millis().min(i32::MAX as u128) as i32) };
    if result < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(error.into());
    }
    Ok(result > 0)
}
fn render<R: Renderer>(
    connection: &mut UnixStream,
    session: &R::Prepared,
    request: &Speak,
    renderer: &mut R,
    shutdown: &Arc<AtomicBool>,
) -> Result<SynthStats> {
    let cancelled = Arc::new(AtomicBool::new(shutdown.load(Ordering::Acquire)));
    let flag = Arc::clone(&cancelled);
    let stopped = Arc::clone(shutdown);
    let finished = Arc::new(AtomicBool::new(false));
    let done = Arc::clone(&finished);
    let monitor = connection.try_clone()?;
    let watcher = std::thread::spawn(move || {
        // Poll instead of cross-thread shutdown/read: clones share SO_RCVTIMEO.
        while !done.load(Ordering::Acquire) {
            let mut fd = libc::pollfd {
                fd: monitor.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let event = unsafe { libc::poll(&mut fd, 1, 10) };
            if event > 0 || stopped.load(Ordering::Acquire) {
                flag.store(true, Ordering::Release);
                break;
            }
            if event < 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                flag.store(true, Ordering::Release);
                break;
            }
        }
    });
    let mut failed = None;
    let mut bytes = Vec::new();
    let result = renderer.render(
        session,
        request,
        &mut |pcm| {
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            bytes.clear();
            bytes.extend(pcm.iter().flat_map(|v| v.to_le_bytes()));
            if let Err(error) = wire::send(connection, wire::PCM, &bytes) {
                failed = Some(error);
                cancelled.store(true, Ordering::Release);
            }
        },
        &cancelled,
    );
    finished.store(true, Ordering::Release);
    let _ = watcher.join();
    if let Some(error) = failed {
        return Err(error);
    }
    result
}
