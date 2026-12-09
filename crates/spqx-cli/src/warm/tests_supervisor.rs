use super::super::supervisor;
use super::*;
use crate::config::Supervisor;

struct DptyFixture {
    temp: tempfile::TempDir,
    paths: Paths,
    config: Config,
    recipe: std::path::PathBuf,
    log: std::path::PathBuf,
}
fn quote(path: &std::path::Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}
impl DptyFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let paths = Paths::new(temp.path().join("w")).unwrap();
        paths.check(true).unwrap();
        let log = temp.path().join("calls");
        let fail = temp.path().join("refuse");
        let program = temp.path().join("fake-dpty");
        std::fs::write(&program,format!("#!/usr/bin/env bash\nset -eu\nprintf '%s\\n' \"$@\" >> {}\nprintf 'CTX=%s\\n' \"${{AGENT_CTX_AGENT_ID-}}\" >> {}\nif [[ -e {} ]]; then echo 'synthetic refusal' >&2; exit 17; fi\necho accepted\n",quote(&log),quote(&log),quote(&fail))).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let recipe = temp.path().join("owned.toml");
        let argv = toml::Value::Array(
            vec![
                std::env::current_exe().unwrap().to_str().unwrap(),
                "service",
                "run",
                "--managed-by-dpty",
            ]
            .into_iter()
            .map(|s| toml::Value::String(s.into()))
            .collect(),
        );
        std::fs::write(&recipe,format!("# Keep this comment\n[definition]\nid = \"tts/spqx-cli\"\nrev = 1 # keep revision comment\n[runtime]\nargs = {argv}\n[lifecycle]\nsupervisor = \"dpty\"\nresume = \"none\" # keep inline comment\nrestart = \"on-failure\"\n[record]\ntags = [\"spqx-service\"]\n")).unwrap();
        let mut config = Config::default();
        config.service.supervisor = Supervisor::Dpty;
        config.service.dpty_program = program;
        config.service.dpty_recipe = Some("tts/spqx-cli".into());
        config.service.dpty_recipe_file = Some(recipe.clone());
        Self {
            temp,
            paths,
            config,
            recipe,
            log,
        }
    }
    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

#[test]
fn enable_disable_are_owned_idempotent_and_preserve_comments() {
    let f = DptyFixture::new();
    supervisor::set_enabled(&f.config, &f.paths, true).unwrap();
    assert!(supervisor::enabled(&f.config).unwrap());
    let enabled = std::fs::read_to_string(&f.recipe).unwrap();
    assert!(enabled.contains("# Keep this comment"));
    assert!(enabled.contains("# keep inline comment"));
    assert!(enabled.contains("rev = 2 # keep revision comment"));
    assert!(enabled.contains("restart = \"on-failure\""));
    supervisor::set_enabled(&f.config, &f.paths, true).unwrap();
    assert_eq!(std::fs::read_to_string(&f.recipe).unwrap(), enabled);
    assert_eq!(
        f.calls().iter().filter(|s| s.as_str() == "request").count(),
        1
    );
    supervisor::set_enabled(&f.config, &f.paths, false).unwrap();
    assert!(!supervisor::enabled(&f.config).unwrap());
    let disabled = std::fs::read_to_string(&f.recipe).unwrap();
    assert!(disabled.contains("# keep inline comment"));
    assert!(disabled.contains("rev = 3 # keep revision comment"));
    supervisor::set_enabled(&f.config, &f.paths, false).unwrap();
    assert_eq!(std::fs::read_to_string(&f.recipe).unwrap(), disabled);
    assert!(!f
        .calls()
        .iter()
        .any(|s| s == "stop" || s == "loadout" || s == "service"));
}

#[test]
fn refused_enable_restores_exact_recipe_and_preserves_caller_provenance() {
    let f = DptyFixture::new();
    let before = std::fs::read(&f.recipe).unwrap();
    std::fs::write(f.temp.path().join("refuse"), []).unwrap();
    assert!(supervisor::set_enabled(&f.config, &f.paths, true)
        .unwrap_err()
        .to_string()
        .contains("synthetic refusal"));
    assert_eq!(std::fs::read(&f.recipe).unwrap(), before);
    assert!(!supervisor::pending(&f.config, &f.paths).unwrap());
    assert!(f.calls().contains(&format!(
        "CTX={}",
        std::env::var("AGENT_CTX_AGENT_ID").unwrap_or_default()
    )));
}

#[test]
fn unrelated_and_init_supervised_recipes_are_refused_without_mutation() {
    for (from, to) in [
        ("spqx-service", "unrelated"),
        ("supervisor = \"dpty\"", "supervisor = \"init\""),
        ("tts/spqx-cli", "other/service"),
        ("\"service\", \"run\"", "\"other\", \"run\""),
    ] {
        let f = DptyFixture::new();
        let original = std::fs::read_to_string(&f.recipe).unwrap();
        let changed = original.replace(from, to);
        assert_ne!(changed, original);
        std::fs::write(&f.recipe, &changed).unwrap();
        assert!(supervisor::set_enabled(&f.config, &f.paths, true).is_err());
        assert_eq!(std::fs::read_to_string(&f.recipe).unwrap(), changed);
        assert!(f.calls().is_empty());
    }
}

#[test]
fn pending_start_is_not_double_submitted_and_lifecycle_scope_is_exact() {
    let f = DptyFixture::new();
    supervisor::request(&f.config, &f.paths).unwrap();
    supervisor::request(&f.config, &f.paths).unwrap();
    assert!(supervisor::pending(&f.config, &f.paths).unwrap());
    supervisor::stop(&f.config, &f.paths).unwrap();
    assert!(!supervisor::pending(&f.config, &f.paths).unwrap());
    supervisor::restart(&f.config, &f.paths).unwrap();
    let calls = f.calls();
    let args = calls
        .iter()
        .filter(|s| !s.starts_with("CTX="))
        .map(String::as_str)
        .collect::<Vec<_>>();
    assert_eq!(
        args,
        vec![
            "request",
            "--recipe",
            "tts/spqx-cli",
            "stop",
            "--recipe",
            "tts/spqx-cli",
            "restart",
            "--recipe",
            "tts/spqx-cli"
        ]
    );
}

#[test]
fn disable_does_not_stop_active_service_and_enable_requires_explicit_handoff() {
    let service = Fixture::start(Duration::from_secs(3));
    service.say("active", true).unwrap();
    let f = DptyFixture::new();
    let before = std::fs::read(&f.recipe).unwrap();
    assert!(supervisor::set_enabled(&f.config, &service.paths, true).is_err());
    assert_eq!(std::fs::read(&f.recipe).unwrap(), before);
    supervisor::set_enabled(&f.config, &service.paths, false).unwrap();
    assert!(client::status(&service.paths)
        .unwrap()
        .unwrap()
        .prepared_key
        .is_some());
    assert!(service.say("still available", false).unwrap().1.cache_hit);
    assert!(f.calls().is_empty());
    assert_eq!(service.counts.cancelled.load(Ordering::SeqCst), 0);
}
