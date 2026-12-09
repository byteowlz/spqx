use super::{
    client, identity,
    server::{self, Renderer},
    state::Paths,
    wire::{self, Hello, Speak},
};
use crate::{
    config::Config,
    engine::{Reference, SynthStats},
};
use anyhow::{bail, Result};
use std::{
    io::Write,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
#[path = "tests_supervisor.rs"]
mod supervision;

#[derive(Clone, Default)]
struct Counts {
    prepared: Arc<AtomicUsize>,
    cancelled: Arc<AtomicUsize>,
    released: Arc<AtomicUsize>,
}
struct Fake(Counts);
impl Renderer for Fake {
    type Prepared = String;
    fn prepare(&mut self, request: &Speak) -> Result<String> {
        if request.model.is_none() {
            bail!("missing verified model");
        }
        self.0.prepared.fetch_add(1, Ordering::SeqCst);
        if request.text == "mutate-input" {
            std::fs::write(&request.reference.wav, b"changed while preparing")?;
        }
        Ok(request.reference.text.clone())
    }
    fn release(&mut self, _: String) {
        self.0.released.fetch_add(1, Ordering::SeqCst);
    }
    fn render(
        &mut self,
        session: &String,
        request: &Speak,
        audio: &mut (dyn FnMut(&[f32]) + Send),
        cancelled: &AtomicBool,
    ) -> Result<SynthStats> {
        assert_eq!(session, &request.reference.text);
        if request.text == "error" {
            bail!("synthetic renderer failure");
        }
        let count = if request.text == "slow" { 200 } else { 3 };
        for _ in 0..count {
            if cancelled.load(Ordering::Acquire) {
                self.0.cancelled.fetch_add(1, Ordering::SeqCst);
                bail!("cancelled");
            }
            audio(&[
                f32::from_bits(0x80000000),
                f32::from_bits(1),
                0.125,
                request.text.len() as f32,
            ]);
            if request.text == "slow" {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        Ok(SynthStats {
            backend: "fake".into(),
            model_resolve_s: 0.0,
            prepare_s: 0.0,
            cache_hit: false,
            request_ttfa_s: 0.0,
            ttfa_s: 0.001,
            wall_s: 0.002,
            audio_s: 12.0 / 24000.0,
            sample_rate: 24000,
            eos_reached: true,
        })
    }
}

struct Fixture {
    temp: tempfile::TempDir,
    paths: Paths,
    config: Config,
    reference: Reference,
    counts: Counts,
    worker: Option<std::thread::JoinHandle<Result<()>>>,
}
impl Fixture {
    fn start(idle: Duration) -> Self {
        Self::policy(idle, false)
    }
    fn policy(idle: Duration, persistent: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let paths = Paths::new(temp.path().join("w")).unwrap();
        paths.check(true).unwrap();
        let model = temp.path().join("model");
        std::fs::create_dir(&model).unwrap();
        std::fs::write(model.join("weights"), b"synthetic model").unwrap();
        let wav = temp.path().join("reference.wav");
        std::fs::write(&wav, b"fake reference").unwrap();
        let mut config = Config::default();
        config.model.path = Some(model.to_str().unwrap().into());
        let reference = Reference {
            wav,
            text: "original reference transcript".into(),
            label: "synthetic".into(),
            frozen: None,
            icl_context: None,
            seed: None,
        };
        let counts = Counts::default();
        let renderer = Fake(counts.clone());
        let p = paths.clone();
        let worker = std::thread::spawn(move || {
            server::serve_policy(&p, idle, renderer, persistent, "standalone")
        });
        let started = Instant::now();
        loop {
            if [&paths.socket, &paths.control]
                .iter()
                .all(|p| std::fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o077 == 0))
                && client::status(&paths).unwrap().is_some()
            {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "worker did not start"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        Self {
            temp,
            paths,
            config,
            reference,
            counts,
            worker: Some(worker),
        }
    }
    fn request(&self, text: &str, model: bool) -> Speak {
        Speak {
            key: identity::key(&self.config, &self.reference, &identity::runtime().unwrap())
                .unwrap(),
            config: self.config.clone(),
            reference: self.reference.clone(),
            model: model.then(|| self.temp.path().join("model")),
            text: text.into(),
        }
    }
    fn connect(&self) -> (UnixStream, Hello) {
        let mut stream = UnixStream::connect(&self.paths.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (kind, payload) = wire::receive(&mut stream).unwrap();
        assert_eq!(kind, wire::HELLO);
        (stream, wire::json(&payload).unwrap())
    }
    fn say(&self, text: &str, model: bool) -> Result<(Vec<u32>, SynthStats)> {
        let (stream, _) = self.connect();
        let request = self.request(text, model);
        let mut pcm = Vec::new();
        let stats = client::exchange(stream, &request, Instant::now(), |values| {
            pcm.extend(values.iter().map(|v| v.to_bits()))
        })?;
        Ok((pcm, stats))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = client::stop(&self.paths);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[test]
fn prepared_voice_reused_and_f32_bits_preserved() {
    let f = Fixture::start(Duration::from_secs(3));
    let (cold, a) = f.say("first", true).unwrap();
    let (warm, b) = f.say("first", false).unwrap();
    assert_eq!(cold, warm);
    assert_eq!(cold[0], 0x80000000);
    assert_eq!(cold[1], 1);
    assert!(!a.cache_hit);
    assert!(b.cache_hit);
    assert_eq!(b.prepare_s, 0.0);
    assert_eq!(f.counts.prepared.load(Ordering::SeqCst), 1);
    assert!(f.say("second text", false).unwrap().1.cache_hit);
    assert_eq!(f.counts.prepared.load(Ordering::SeqCst), 1);
}

#[test]
fn rapid_request_completion_never_leaks_a_blocked_cancel_monitor() {
    let f = Fixture::start(Duration::from_secs(3));
    for n in 0..100 {
        let (_, stats) = f.say("rapid", n == 0).unwrap();
        assert_eq!(stats.cache_hit, n != 0);
    }
    assert_eq!(f.counts.prepared.load(Ordering::SeqCst), 1);
}

#[test]
fn reference_and_model_changes_invalidate_without_stale_reuse() {
    let mut f = Fixture::start(Duration::from_secs(3));
    f.say("hello", true).unwrap();
    std::fs::write(&f.reference.wav, b"changed source audio").unwrap();
    assert!(!f.say("hello", true).unwrap().1.cache_hit);
    f.reference.text = "different exact transcript".into();
    assert!(!f.say("hello", true).unwrap().1.cache_hit);
    std::fs::write(f.temp.path().join("model/weights"), b"changed weights").unwrap();
    assert!(!f.say("hello", true).unwrap().1.cache_hit);
    assert_eq!(f.counts.prepared.load(Ordering::SeqCst), 4);
}

#[test]
fn linked_model_directories_are_supported_without_following_cycles_forever() {
    let mut f = Fixture::start(Duration::from_secs(3));
    let model = f.temp.path().join("model");
    let link = f.temp.path().join("model-link");
    std::os::unix::fs::symlink(&model, &link).unwrap();
    std::os::unix::fs::symlink(&model, model.join("cycle")).unwrap();
    f.config.model.path = Some(link.to_str().unwrap().into());
    assert!(!f.say("linked model", true).unwrap().1.cache_hit);
    assert!(f.say("linked model", false).unwrap().1.cache_hit);
    std::fs::write(model.join("weights"), b"changed through alias").unwrap();
    assert!(!f.say("linked model", true).unwrap().1.cache_hit);
}

#[test]
fn inputs_changed_during_preparation_are_rejected_before_any_pcm() {
    let f = Fixture::start(Duration::from_secs(3));
    assert!(f.say("mutate-input", true).is_err());
    assert_eq!(f.counts.released.load(Ordering::SeqCst), 1);
    assert!(client::status(&f.paths)
        .unwrap()
        .unwrap()
        .prepared_key
        .is_none());
    assert!(!f.say("recovered", true).unwrap().1.cache_hit);
}

#[test]
fn stale_key_and_bad_frames_fail_before_preparation_then_recover() {
    let f = Fixture::start(Duration::from_secs(3));
    let (stream, _) = f.connect();
    let mut request = f.request("hello", true);
    request.key = "stale".into();
    assert!(client::exchange(stream, &request, Instant::now(), |_| ()).is_err());
    assert_eq!(f.counts.prepared.load(Ordering::SeqCst), 0);
    let (mut stream, _) = f.connect();
    stream
        .write_all(&[wire::SPEAK, 255, 255, 255, 127])
        .unwrap();
    assert_eq!(wire::receive(&mut stream).unwrap().0, wire::ERROR);
    drop(stream);
    let (mut stream, _) = f.connect();
    wire::send(&mut stream, wire::SPEAK, b"not json").unwrap();
    assert_eq!(wire::receive(&mut stream).unwrap().0, wire::ERROR);
    drop(stream);
    assert!(!f.say("valid recovery", true).unwrap().1.cache_hit);
}

#[test]
fn disconnect_cancels_and_next_connection_has_no_old_audio() {
    let f = Fixture::start(Duration::from_secs(3));
    let (mut stream, _) = f.connect();
    wire::send_json(&mut stream, wire::SPEAK, &f.request("slow", true)).unwrap();
    assert_eq!(wire::receive(&mut stream).unwrap().0, wire::PCM);
    drop(stream);
    let start = Instant::now();
    while f.counts.cancelled.load(Ordering::SeqCst) == 0 {
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(2));
    }
    let (pcm, stats) = f.say("recovery", true).unwrap();
    assert!(!stats.cache_hit);
    assert_eq!(pcm.len(), 12);
    assert_eq!(f32::from_bits(pcm[3]), 8.0);
    assert_eq!(f.counts.prepared.load(Ordering::SeqCst), 2);
}

#[test]
fn engine_error_evicts_only_private_prepared_state() {
    let f = Fixture::start(Duration::from_secs(3));
    assert!(f.say("error", true).is_err());
    assert!(!f.say("recovered", true).unwrap().1.cache_hit);
    assert_eq!(f.counts.prepared.load(Ordering::SeqCst), 2);
}

#[test]
fn concurrent_clients_serialize_without_mixing_audio() {
    let f = Fixture::start(Duration::from_secs(3));
    std::thread::scope(|scope| {
        let a = scope.spawn(|| f.say("one", true).unwrap());
        let b = scope.spawn(|| f.say("three", true).unwrap());
        let c = scope.spawn(|| f.say("longer phrase", true).unwrap());
        for (result, length) in [
            (a.join().unwrap(), 3),
            (b.join().unwrap(), 5),
            (c.join().unwrap(), 13),
        ] {
            assert_eq!(result.0.len(), 12);
            assert_eq!(f32::from_bits(result.0[3]), length as f32);
        }
    });
    assert_eq!(f.counts.prepared.load(Ordering::SeqCst), 1);
}

#[test]
fn control_status_and_stop_are_responsive_during_synthesis() {
    let f = Fixture::start(Duration::from_secs(3));
    let (mut stream, _) = f.connect();
    wire::send_json(&mut stream, wire::SPEAK, &f.request("slow", true)).unwrap();
    assert_eq!(wire::receive(&mut stream).unwrap().0, wire::PCM);
    let start = Instant::now();
    assert!(client::status(&f.paths).unwrap().unwrap().busy);
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(client::stop(&f.paths).unwrap());
    assert!(!f.paths.socket.exists());
    assert_eq!(f.counts.cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(f.counts.released.load(Ordering::SeqCst), 1);
}

#[test]
fn persistent_controller_unloads_idle_voice_but_stays_available() {
    let f = Fixture::policy(Duration::from_millis(80), true);
    f.say("hello", true).unwrap();
    let pid = client::status(&f.paths).unwrap().unwrap().pid;
    let start = Instant::now();
    loop {
        let status = client::status(&f.paths).unwrap().unwrap();
        assert_eq!(status.pid, pid);
        if status.prepared_key.is_none() {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(f.counts.released.load(Ordering::SeqCst), 1);
    assert!(!f.say("after idle", true).unwrap().1.cache_hit);
    assert_eq!(f.counts.prepared.load(Ordering::SeqCst), 2);
}

#[test]
fn explicit_stop_releases_socket_and_idle_exits_without_model() {
    let f = Fixture::start(Duration::from_secs(3));
    assert!(client::stop(&f.paths).unwrap());
    assert!(!f.paths.socket.exists());
    assert!(client::status(&f.paths).unwrap().is_none());
    let f = Fixture::start(Duration::from_millis(80));
    let start = Instant::now();
    while f.paths.socket.exists() {
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(f.counts.prepared.load(Ordering::SeqCst), 0);
}

#[test]
fn status_does_not_create_state_and_unsafe_endpoints_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let paths = Paths::new(temp.path().join("state")).unwrap();
    assert!(client::status(&paths).unwrap().is_none());
    assert!(!paths.root.exists());
    std::os::unix::fs::symlink(temp.path(), &paths.root).unwrap();
    assert!(paths.check(false).is_err());
    std::fs::remove_file(&paths.root).unwrap();
    paths.check(true).unwrap();
    std::fs::write(&paths.socket, b"not a socket").unwrap();
    assert!(paths.check(false).is_err());
}

#[test]
fn wire_limits_and_empty_terminal_audio_fail_closed() {
    let oversized = [wire::PCM, 255, 255, 255, 127];
    assert!(wire::receive(&mut oversized.as_slice()).is_err());
    let f = Fixture::start(Duration::from_secs(3));
    let (stream, _) = f.connect();
    let mut request = f.request("hello", true);
    request.text.clear();
    assert!(client::exchange(stream, &request, Instant::now(), |_| ()).is_err());
    assert_eq!(f.counts.prepared.load(Ordering::SeqCst), 0);
}
