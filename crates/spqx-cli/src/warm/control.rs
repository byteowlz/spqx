//! A separate, owner-only control endpoint stays responsive during synthesis.
use super::{
    state::{self, Paths},
    wire::{self, Hello},
};
use anyhow::{bail, Result};
use std::{
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

pub(super) struct Control {
    paths: Paths,
    shutdown: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Control {
    pub fn start(
        paths: &Paths,
        status: Arc<Mutex<Hello>>,
        shutdown: Arc<AtomicBool>,
    ) -> Result<Self> {
        state::unlink_socket(&paths.control)?;
        let listener = UnixListener::bind(&paths.control)?;
        std::fs::set_permissions(&paths.control, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let flag = Arc::clone(&shutdown);
        let thread = std::thread::spawn(move || control_loop(listener, status, flag));
        Ok(Self {
            paths: paths.clone(),
            shutdown,
            thread: Some(thread),
        })
    }
}
fn control_loop(listener: UnixListener, status: Arc<Mutex<Hello>>, shutdown: Arc<AtomicBool>) {
    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if let Err(error) = command(&mut stream, &status, &shutdown) {
                    let _ = wire::send(&mut stream, wire::ERROR, error.to_string().as_bytes());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(_) => break,
        }
    }
}
fn command(stream: &mut UnixStream, status: &Mutex<Hello>, shutdown: &AtomicBool) -> Result<()> {
    // Darwin may inherit O_NONBLOCK from the listener.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let hello = status
        .lock()
        .map_err(|_| anyhow::anyhow!("service status poisoned"))?
        .clone();
    wire::send_json(stream, wire::HELLO, &hello)?;
    let (kind, payload) = match wire::receive(stream) {
        Ok(frame) => frame,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::UnexpectedEof) =>
        {
            return Ok(())
        }
        Err(error) => return Err(error),
    };
    if !payload.is_empty() {
        bail!("control payload must be empty");
    }
    let mut status = status
        .lock()
        .map_err(|_| anyhow::anyhow!("service status poisoned"))?;
    match kind {
        wire::STOP => {
            status.stopping = true;
            shutdown.store(true, Ordering::Release);
        }
        wire::PERSIST => status.persistent = true,
        _ => bail!("invalid service control request"),
    }
    wire::send(stream, wire::DONE, &[])
}
impl Drop for Control {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = state::unlink_socket(&self.paths.control);
    }
}
