//! Opt-in real-engine proof. Caller supplies lawful fixtures and compute admission.
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    process::Command,
};
fn invoke(config: &Path, args: &[String], root: &Path, label: &str) -> Result<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_spqx"))
        .arg("--config")
        .arg(config)
        .arg("--offline")
        .args(args)
        .output()?;
    std::fs::write(root.join(format!("{label}.stderr")), &output.stderr)?;
    std::fs::write(root.join(format!("{label}.stdout")), &output.stdout)?;
    anyhow::ensure!(
        output.status.success(),
        "{label} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}
fn records(path: &Path) -> Result<Vec<Value>> {
    std::fs::read_to_string(path)?
        .lines()
        .map(|l| serde_json::from_str(l).map_err(Into::into))
        .collect()
}
#[test]
#[ignore = "explicit SPQX_BATCH_TEST_CONFIG, SPQX_BATCH_TEST_VOICE, SPQX_BATCH_TEST_OUTPUT and admitted native capacity required"]
fn seeded_bulk_equals_cold_say_and_resume_does_not_load_model() -> Result<()> {
    let config = PathBuf::from(
        std::env::var_os("SPQX_BATCH_TEST_CONFIG").context("config fixture required")?,
    );
    let voice =
        std::env::var("SPQX_BATCH_TEST_VOICE").context("lawful named reference required")?;
    let root =
        PathBuf::from(std::env::var_os("SPQX_BATCH_TEST_OUTPUT").context("fresh output required")?);
    anyhow::ensure!(!root.exists(), "output must be fresh");
    std::fs::create_dir_all(&root)?;
    let jobs = root.join("jobs.jsonl");
    std::fs::write(
        &jobs,
        format!(
            "{}\n{}\n{}\n",
            json!({"id":"a","text":"Heute prüfen wir diese gespeicherte Stimme.","language":"de"}),
            json!({"id":"b","text":"Die Sonne scheint durch das offene Fenster.","language":"de"}),
            json!({"id":"reject","text":" ","language":"de"})
        ),
    )?;
    let out = root.join("bulk");
    let mut args = vec![
        "batch".into(),
        jobs.display().to_string(),
        "--out".into(),
        out.display().to_string(),
        "--voice".into(),
        voice.clone(),
        "--seed".into(),
        "42".into(),
    ];
    if let Ok(limit) = std::env::var("SPQX_BATCH_TEST_MEMORY_GB") {
        args.extend(["--max-memory-gb".into(), limit]);
    }
    let progress = invoke(&config, &args, &root, "batch")?;
    let events = progress
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(
        events
            .iter()
            .filter(|e| e["type"] == "model_loaded")
            .count(),
        1
    );
    let clips = records(&out.join("clips.jsonl"))?;
    assert_eq!(clips.len(), 2);
    let failures = std::fs::read(out.join("failures.jsonl"))?;
    assert_eq!(records(&out.join("failures.jsonl"))?.len(), 1);
    for clip in &clips {
        let id = clip["id"].as_str().unwrap();
        let wav = root.join(format!("say-{id}.wav"));
        invoke(
            &config,
            &[
                "say".into(),
                clip["text"].as_str().unwrap().into(),
                "--voice".into(),
                voice.clone(),
                "--language".into(),
                "de".into(),
                "--seed".into(),
                clip["seed"].as_u64().unwrap().to_string(),
                "--cold".into(),
                "--no-play".into(),
                "--out".into(),
                wav.display().to_string(),
            ],
            &root,
            &format!("say-{id}"),
        )?;
        assert_eq!(
            spqx_core::conditioning::hash_file(&wav)?,
            clip["sha256"].as_str().unwrap()
        );
    }
    let before = std::fs::read(out.join("clips.jsonl"))?;
    let resumed = invoke(&config, &args, &root, "resume")?;
    for line in resumed.lines() {
        let e: Value = serde_json::from_str(line)?;
        assert!(![
            "attempt",
            "completed",
            "rejected",
            "model_loaded",
            "model_loading"
        ]
        .contains(&e["type"].as_str().unwrap()));
    }
    assert_eq!(before, std::fs::read(out.join("clips.jsonl"))?);
    assert_eq!(failures, std::fs::read(out.join("failures.jsonl"))?);
    let long = root.join("bounded.jsonl");
    std::fs::write(
        &long,
        format!(
            "{}\n",
            json!({"id":"bounded","text":"Heute sprechen wir einen sehr langen Satz. ".repeat(30),"language":"de"})
        ),
    )?;
    let bounded = root.join("bounded");
    invoke(
        &config,
        &[
            "batch".into(),
            long.display().to_string(),
            "--out".into(),
            bounded.display().to_string(),
            "--voice".into(),
            voice,
            "--max-seconds-per-char".into(),
            "0.000001".into(),
        ],
        &root,
        "ceiling",
    )?;
    assert!(std::fs::read_dir(bounded.join("wav"))?.next().is_none());
    assert_eq!(
        records(&bounded.join("failures.jsonl"))?[0]["reason"],
        "duration_ceiling"
    );
    Ok(())
}
