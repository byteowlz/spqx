use super::*;
use contract::{Job, Source};
use journal::{Clip, Journal};
use std::{
    fs,
    io::Write,
    path::Path,
    time::{Duration, Instant},
};
fn items() -> Vec<Item> {
    ["a", "b"]
        .into_iter()
        .map(|id| {
            let job = Job {
                id: id.into(),
                text: "A deterministic synthetic test.".into(),
                language: "english".into(),
                voice: None,
                ref_audio: None,
                ref_text: None,
                instruct: Some("Synthetic adult voice".into()),
            };
            Item {
                hash: hash_bytes(&serde_json::to_vec(&job).unwrap()),
                seed: contract::seed(42, id),
                job,
                source: Ok(Source::Description {
                    instruct: "Synthetic adult voice".into(),
                }),
                key: "source".into(),
            }
        })
        .collect()
}
fn identity() -> serde_json::Value {
    json!({"version":1,"model_sha256":"model","engine":"fake"})
}
fn clip(item: &Item) -> Clip {
    Clip {
        id: item.job.id.clone(),
        text: item.job.text.clone(),
        language: item.job.language.clone(),
        seconds: 0.1,
        sample_rate: 24000,
        sha256: String::new(),
        engine: "fake".into(),
        model_sha256: "model".into(),
        seed: item.seed,
        source_sha256: item.key.clone(),
        wall_seconds: 0.01,
        peak_mlx_bytes: None,
    }
}
#[test]
fn strict_input_ids_schema_limits_and_stable_seeds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.jsonl");
    fs::write(
        &path,
        "{\"id\":\"a\",\"text\":\"ok\",\"language\":\"en\"}\n",
    )
    .unwrap();
    assert_eq!(contract::load(&path).unwrap().len(), 1);
    for text in ["{\"id\":\"../escape\",\"text\":\"ok\",\"language\":\"en\"}",
        "{\"id\":\"a\",\"text\":\"ok\",\"language\":\"en\",\"typo\":1}",
        "{\"id\":\"A\",\"text\":\"ok\",\"language\":\"en\"}\n{\"id\":\"a\",\"text\":\"ok\",\"language\":\"en\"}",
        "{\"id\":\"CON\",\"text\":\"ok\",\"language\":\"en\"}","{}"] {
        fs::write(&path,text).unwrap();assert!(contract::load(&path).is_err());
    }
    let seed = contract::seed(42, "a");
    assert_eq!(seed, contract::seed(42, "a"));
    assert_ne!(seed, contract::seed(42, "b"));
    assert_eq!(contract::seed(43, "a"), seed + 1);
    assert!(contract::seed(u64::MAX, "any") <= i64::MAX as u64);
    let mut jobs = items().into_iter().map(|i| i.job).collect::<Vec<_>>();
    jobs[0].text = " ".into();
    let result =
        contract::items(&crate::config::Config::default(), jobs, None, 0, dir.path()).unwrap();
    assert!(result[0].source.is_err());
    assert!(
        result[1].source.is_ok(),
        "bad text poisoned a shared source"
    );
    assert!(validate_scopes(&items(), Backend::Mlx, 0).is_err());
    assert!(memory_bytes(Some(f64::NAN)).is_err());
}
#[test]
fn complete_reject_resume_and_torn_projection_are_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = items();
    {
        let mut run = Journal::open(dir.path(), &identity(), &jobs).unwrap();
        assert!(
            Journal::open(dir.path(), &identity(), &jobs).is_err(),
            "lock not exclusive"
        );
        run.begin(&jobs[0]).unwrap();
        run.complete(&jobs[0], clip(&jobs[0]), &[0.1; 2400])
            .unwrap();
        run.begin(&jobs[1]).unwrap();
        run.reject(&jobs[1], "synthetic_reject".into()).unwrap();
        assert_eq!(run.counts(), (1, 1));
    }
    let path = dir.path().join("clips.jsonl");
    let before = fs::read(&path).unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"id\":")
        .unwrap();
    for _ in 0..2 {
        let run = Journal::open(dir.path(), &identity(), &jobs).unwrap();
        assert_eq!(run.counts(), (1, 1));
        assert_eq!(fs::read(&path).unwrap(), before);
    }
    let mut changed = identity();
    changed["model_sha256"] = json!("changed");
    assert!(Journal::open(dir.path(), &changed, &jobs).is_err());
    let receipt_path = dir.path().join(".receipts/a.json");
    let original = fs::read(&receipt_path).unwrap();
    let mut changed_receipt: serde_json::Value = serde_json::from_slice(&original).unwrap();
    changed_receipt["outcome"]["record"]["model_sha256"] = json!("wrong-model");
    fs::write(&receipt_path, serde_json::to_vec(&changed_receipt).unwrap()).unwrap();
    assert!(
        Journal::open(dir.path(), &identity(), &jobs).is_err(),
        "incorrect clip provenance was accepted"
    );
    fs::write(&receipt_path, &original).unwrap();
    fs::write(dir.path().join("wav/a.wav"), b"corrupted").unwrap();
    assert!(
        Journal::open(dir.path(), &identity(), &jobs).is_err(),
        "corrupt completion was silently rerendered"
    );
}
#[test]
fn unowned_outputs_and_modified_manifest_are_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("unrelated"), b"keep").unwrap();
    assert!(Journal::open(dir.path(), &identity(), &items()).is_err());
    let dir = tempfile::tempdir().unwrap();
    let jobs = items();
    {
        let mut run = Journal::open(dir.path(), &identity(), &jobs).unwrap();
        run.begin(&jobs[0]).unwrap();
        run.reject(&jobs[0], "reject".into()).unwrap();
    }
    let path = dir.path().join("failures.jsonl");
    let before = fs::read(&path).unwrap();
    let mut duplicate = fs::OpenOptions::new().append(true).open(&path).unwrap();
    duplicate.write_all(&before).unwrap();
    drop(duplicate);
    assert!(Journal::open(dir.path(), &identity(), &jobs).is_err());
    assert_eq!(fs::read(&path).unwrap(), [before.clone(), before].concat());
}
#[test]
fn process_kill_loses_at_most_the_inflight_item_without_reroll() {
    for phase in ["attempt", "wav", "receipt"] {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "batch::tests::crash_child",
                "--ignored",
                "--nocapture",
            ])
            .env("SPQX_BATCH_TEST_ROOT", dir.path())
            .env("SPQX_BATCH_TEST_PHASE", phase)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !dir.path().join("ready").exists() {
            if started.elapsed() > Duration::from_secs(10) {
                let _ = child.kill();
                panic!("child failed to reach durable checkpoint");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let jobs = items();
        let mut run = Journal::open(dir.path(), &identity(), &jobs).unwrap();
        assert!(run.done("a"));
        assert!(!run.done("b"));
        if phase == "receipt" {
            assert_eq!(run.counts(), (1, 0));
        } else {
            assert_eq!(run.counts(), (0, 1));
            assert!(fs::read_to_string(dir.path().join("failures.jsonl"))
                .unwrap()
                .contains("interrupted_no_reroll"));
        }
        if phase == "wav" {
            assert!(dir.path().join("quarantine/a.wav").exists());
            assert!(!dir.path().join("wav/a.wav").exists());
        }
        run.begin(&jobs[1]).unwrap();
        run.complete(&jobs[1], clip(&jobs[1]), &[0.1; 2400])
            .unwrap();
        drop(run);
        let run = Journal::open(dir.path(), &identity(), &jobs).unwrap();
        assert!(run.done("a") && run.done("b"));
    }
}
#[test]
#[ignore = "model-free subprocess crash fixture"]
fn crash_child() {
    let root = std::env::var_os("SPQX_BATCH_TEST_ROOT").unwrap();
    let root = Path::new(&root);
    let phase = std::env::var("SPQX_BATCH_TEST_PHASE").unwrap();
    let jobs = items();
    let mut run = Journal::open(root, &identity(), &jobs).unwrap();
    run.begin(&jobs[0]).unwrap();
    if phase == "wav" {
        spqx_core::audio::write_wav_file(
            root.join("wav/a.wav").to_str().unwrap(),
            &[0.1; 2400],
            24000,
        )
        .unwrap();
    }
    if phase == "receipt" {
        run.complete(&jobs[0], clip(&jobs[0]), &[0.1; 2400])
            .unwrap();
        let file = fs::OpenOptions::new()
            .write(true)
            .open(root.join("clips.jsonl"))
            .unwrap();
        file.set_len(0).unwrap();
        file.sync_all().unwrap();
    }
    fs::write(root.join("ready"), b"ready").unwrap();
    loop {
        std::thread::park();
    }
}
