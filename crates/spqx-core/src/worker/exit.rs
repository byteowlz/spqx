//! Best-effort stderr reporting; SIGKILL and abort cannot run cleanup callbacks.
use anyhow::{bail, Result};
use std::{
    io::Write,
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
};
static REPORTED: AtomicBool = AtomicBool::new(true);
static REGISTERED: OnceLock<bool> = OnceLock::new();
extern "C" {
    fn atexit(callback: extern "C" fn()) -> i32;
}
// Exercise the C runtime that owns the callback. Rust's Windows process exit
// can call ExitProcess without running C atexit callbacks.
#[cfg(test)]
pub(super) fn exit_via_crt(code: i32) -> ! {
    extern "C" {
        #[link_name = "exit"]
        fn c_exit(status: i32) -> !;
    }
    unsafe { c_exit(code) }
}

extern "C" fn unreported_exit() {
    if !REPORTED.swap(true, Ordering::SeqCst) {
        let _=std::io::stderr().write_all(b"spqx worker exit: reason=unreported_process_exit (worker completion was not reached; see preceding diagnostics and process exit code/signal)\n");
    }
}
pub(super) fn run(body: impl FnOnce() -> Result<&'static str>) -> Result<()> {
    if !REGISTERED.get_or_init(|| unsafe { atexit(unreported_exit) == 0 }) {
        bail!("cannot register worker exit reporter");
    }
    REPORTED.store(false, Ordering::SeqCst);
    let result = body();
    match &result {
        Ok(reason) => eprintln!("spqx worker exit: reason={reason}"),
        Err(error) => eprintln!("spqx worker exit: reason=worker_error error={error:#}"),
    }
    REPORTED.store(true, Ordering::SeqCst);
    result.map(|_| ())
}
