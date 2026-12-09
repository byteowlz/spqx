//! Explicitly admitted native f32 proof; never downloads or runs in ordinary CI.
use super::{
    client, identity, server,
    state::Paths,
    wire::{self, Speak},
};
use crate::{config::Config, engine};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

fn required(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name}; explicit assets/admission required"))
}
struct ProbeClient {
    paths: Paths,
}
impl ProbeClient {
    fn start(paths: Paths) -> Self {
        let worker = Self { paths };
        let began = Instant::now();
        use std::os::unix::fs::PermissionsExt;
        while !std::fs::metadata(&worker.paths.control)
            .is_ok_and(|m| m.permissions().mode() & 0o077 == 0)
            || client::status(&worker.paths).unwrap().is_none()
        {
            assert!(
                began.elapsed() < Duration::from_secs(5),
                "native endpoint not ready"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        worker
    }
    fn render(&self, request: &Speak) -> (Vec<u32>, engine::SynthStats) {
        let mut stream = std::os::unix::net::UnixStream::connect(&self.paths.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        assert_eq!(wire::receive(&mut stream).unwrap().0, wire::HELLO);
        let mut bits = Vec::new();
        let stats = client::exchange(stream, request, Instant::now(), |s| {
            bits.extend(s.iter().map(|x| x.to_bits()))
        })
        .unwrap();
        assert!(stats.eos_reached);
        (bits, stats)
    }
}
impl Drop for ProbeClient {
    fn drop(&mut self) {
        let _ = client::stop(&self.paths);
    }
}
#[test]
#[ignore = "requires explicit native config/registry/reference/text plus fresh compute admission"]
fn admitted_native_cold_and_resident_f32_are_exact() {
    let mut config =
        Config::load_from(std::path::Path::new(&required("SPQX_WARM_CONFIG"))).unwrap();
    config.model.offline = true;
    config.model.auto_download = false;
    config.voice.language = required("SPQX_WARM_LANGUAGE");
    let registry = PathBuf::from(required("SPQX_WARM_REGISTRY"));
    let mut reference = crate::bundles::resolve(
        &required("SPQX_WARM_VOICE"),
        Some(&required("SPQX_WARM_REFERENCE")),
        Some(&registry),
    )
    .unwrap();
    reference.seed = Some(4242);
    let text = required("SPQX_WARM_TEXT");
    let mut cold = Vec::new();
    let stats = engine::synthesize_streaming(&config, &reference, &text, |s| {
        cold.extend(s.iter().map(|x| x.to_bits()))
    })
    .unwrap();
    assert!(stats.eos_reached);
    assert!(!cold.is_empty());
    let second_text = required("SPQX_WARM_TEXT2");
    let mut second_cold = Vec::new();
    let second_stats = engine::synthesize_streaming(&config, &reference, &second_text, |s| {
        second_cold.extend(s.iter().map(|x| x.to_bits()));
    })
    .unwrap();
    assert!(second_stats.eos_reached);
    let temp = tempfile::tempdir().unwrap();
    let paths = Paths::new(temp.path().join("w")).unwrap();
    let runtime = identity::runtime().unwrap();
    let mut request = Speak {
        key: identity::key(&config, &reference, &runtime).unwrap(),
        config: config.clone(),
        reference,
        model: Some(engine::resolve_model_dir(&config).unwrap()),
        text,
    };
    let client_paths = paths.clone();
    let verifier = std::thread::spawn(move || {
        let worker = ProbeClient::start(client_paths);
        let (first, first_stats) = worker.render(&request);
        assert!(!first_stats.cache_hit);
        assert_eq!(first, cold, "first resident f32 differs from cold");
        request.model = None;
        for _ in 0..3 {
            let (warm, stats) = worker.render(&request);
            assert!(stats.cache_hit);
            assert_eq!(warm, cold, "cached f32 differs from cold");
        }
        let original_text = request.text.clone();
        request.text = second_text;
        let (other, other_stats) = worker.render(&request);
        assert!(other_stats.cache_hit);
        assert_eq!(other, second_cold, "changed text inherited generated state");
        request.text = original_text;
        let (returned, returned_stats) = worker.render(&request);
        assert!(returned_stats.cache_hit);
        assert_eq!(returned, cold, "returning text inherited generated state");
        eprintln!(
            "native f32 equality passed: {} samples, backend {}",
            cold.len(),
            stats.backend
        );
    });
    // MLX initialization and every model operation stay on the cold owner's thread.
    server::serve_policy(
        &paths,
        Duration::from_secs(60),
        server::Native,
        true,
        "standalone",
    )
    .unwrap();
    verifier.join().unwrap();
}
