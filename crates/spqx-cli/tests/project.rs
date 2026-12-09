//! Public CLI proof over the same persisted project mechanism used by future renderers.
use serde_json::{json, Value};
use std::{path::Path, process::Command};
fn call(home: &Path, args: &[&str], success: bool) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_spqx"))
        .env("XDG_CONFIG_HOME", home)
        .env("XDG_DATA_HOME", home)
        .env("XDG_STATE_HOME", home)
        .env("SPQX_OFFLINE", "true")
        .args(["--json", "project"])
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        output.status.success(),
        success,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["ok"], success);
    result
}
#[test]
fn schema_and_missing_project_inspection_are_read_only_and_structured() {
    let h = tempfile::tempdir().unwrap();
    let path = h.path().join("missing");
    let p = path.to_str().unwrap();
    call(h.path(), &["schema"], true);
    let failure = call(h.path(), &["inspect", p], false);
    assert_eq!(failure["error"]["code"], "INVALID_PROJECT");
    assert_eq!(std::fs::read_dir(h.path()).unwrap().count(), 0);
}
#[test]
fn actual_cli_edit_import_arrange_reopen_export_and_retry() {
    let h = tempfile::tempdir().unwrap();
    let path = h.path().join("speech");
    let p = path.to_str().unwrap();
    call(h.path(), &["create", p, "--title", "Test"], true);
    for (revision, id, operation) in [
        (
            1,
            "voice",
            json!({"type":"voice.add","name":"Synthetic","binding":"legacy:af_alloy","brief":""}),
        ),
        (
            2,
            "cast",
            json!({"type":"voice.assign","speakerId":"narrator","voiceId":"v100"}),
        ),
        (
            3,
            "text",
            json!({"type":"passage.add","text":"Hello","speakerId":"narrator"}),
        ),
    ] {
        call(
            h.path(),
            &[
                "apply",
                p,
                "--revision",
                &revision.to_string(),
                "--request-id",
                id,
                "--operation",
                &operation.to_string(),
            ],
            true,
        );
    }
    let state = call(h.path(), &["inspect", p], true);
    assert_eq!(state["value"]["project"]["revision"], 4);
    let before = std::fs::read(path.join("project.json")).unwrap();
    call(
        h.path(),
        &[
            "plan",
            p,
            "--operation",
            r#"{"type":"title","value":"not committed"}"#,
        ],
        true,
    );
    assert_eq!(std::fs::read(path.join("project.json")).unwrap(), before);
    let audio = h.path().join("source.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 24000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(&audio, spec).unwrap();
    for n in 0..24000 {
        w.write_sample(if n % 2 == 0 { -1234i16 } else { 4321 })
            .unwrap();
    }
    w.finalize().unwrap();
    let metadata=json!({"passageId":"p101","voiceId":"v100","requestText":"Hello","language":"en","label":"A","producer":"synthetic-cli-fixture"}).to_string();
    let imported = call(
        h.path(),
        &[
            "import-take",
            p,
            "--revision",
            "4",
            "--request-id",
            "take",
            "--audio",
            audio.to_str().unwrap(),
            "--metadata",
            &metadata,
        ],
        true,
    );
    let take = imported["value"]["createdIds"][0].as_str().unwrap();
    let replay = call(
        h.path(),
        &[
            "import-take",
            p,
            "--revision",
            "4",
            "--request-id",
            "take",
            "--audio",
            audio.to_str().unwrap(),
            "--metadata",
            &metadata,
        ],
        true,
    );
    assert_eq!(replay["value"]["replayed"], true);
    let op = json!({"type":"clip.add","passageId":"p101","takeId":take,"start":0.0}).to_string();
    call(
        h.path(),
        &[
            "apply",
            p,
            "--revision",
            "5",
            "--request-id",
            "place",
            "--operation",
            &op,
        ],
        true,
    );
    let stale = call(
        h.path(),
        &[
            "apply",
            p,
            "--revision",
            "5",
            "--request-id",
            "old",
            "--operation",
            r#"{"type":"title","value":"wrong"}"#,
        ],
        false,
    );
    assert_eq!(stale["error"]["code"], "STALE_REVISION");
    let out = h.path().join("mix.wav");
    call(
        h.path(),
        &["export", p, "--out", out.to_str().unwrap()],
        true,
    );
    let expected: Vec<_> = hound::WavReader::open(&audio)
        .unwrap()
        .into_samples::<i16>()
        .map(Result::unwrap)
        .collect();
    let actual: Vec<_> = hound::WavReader::open(&out)
        .unwrap()
        .into_samples::<i16>()
        .map(Result::unwrap)
        .collect();
    assert_eq!(actual, expected);
    let saved = std::fs::read(&out).unwrap();
    call(
        h.path(),
        &["export", p, "--out", out.to_str().unwrap()],
        false,
    );
    assert_eq!(std::fs::read(out).unwrap(), saved);
    call(
        h.path(),
        &["undo", p, "--revision", "6", "--request-id", "undo"],
        true,
    );
    let reopened = call(h.path(), &["inspect", p], true);
    assert_eq!(
        reopened["value"]["project"]["clips"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert!(
        !h.path().join("spqx").exists(),
        "project commands must not create global config/state"
    );
}
