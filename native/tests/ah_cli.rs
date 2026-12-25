#[path = "../src/bin/ah/config.rs"]
mod config;
#[path = "../src/bin/ah/toml.rs"]
mod toml;

use config::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use toml::{parse_toml, Value};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let base = PathBuf::from("/tmp/opencode");
        let _ = fs::create_dir_all(&base);
        let unique = format!(
            "{}-{}-{}",
            name,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let path = base.join(unique);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
    fn path(&self) -> &Path {
        &self.path
    }
    fn str(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }
    fn join(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

fn base_raw() -> BTreeMap<String, Value> {
    let mut raw = BTreeMap::new();
    raw.insert("version".into(), Value::Int(1));
    raw.insert("project_id".into(), s("alpha"));
    raw.insert("repo_path".into(), s("/tmp/alpha-repo"));
    raw
}

fn normalize_ok(raw: BTreeMap<String, Value>) -> Config {
    normalize_config(&Value::Table(raw)).expect("config should normalize")
}

fn normalize_err(raw: BTreeMap<String, Value>) -> String {
    normalize_config(&Value::Table(raw))
        .expect_err("config should fail")
        .0
}

fn table(entries: Vec<(&str, Value)>) -> Value {
    let mut t = BTreeMap::new();
    for (k, v) in entries {
        t.insert(k.to_string(), v);
    }
    Value::Table(t)
}

fn sample_config() -> Config {
    let mut raw = base_raw();
    raw.insert("profile".into(), s("sample"));
    normalize_ok(raw)
}

#[test]
fn toml_parser_supports_config_subset() {
    let parsed = parse_toml(
        "# comment\nversion = 1\nproject_id = 'alpha' # inline\nrepo_path = \"/tmp/a\\tb\"\n[features]\ndatabase = true\nvisual = false\n[resources.worker]\nmemory_mib = 1024\ncpus = \"2.0\"\npids = 512\n",
    )
    .expect("valid TOML");
    let root = parsed.as_table().unwrap();
    assert_eq!(root.get("version"), Some(&Value::Int(1)));
    assert_eq!(root.get("project_id"), Some(&s("alpha")));
    assert_eq!(root.get("repo_path"), Some(&s("/tmp/a\tb")));
    let features = root.get("features").unwrap().as_table().unwrap();
    assert_eq!(features.get("database"), Some(&Value::Bool(true)));
    assert_eq!(features.get("visual"), Some(&Value::Bool(false)));
    let resources = root.get("resources").unwrap().as_table().unwrap();
    let worker = resources.get("worker").unwrap().as_table().unwrap();
    assert_eq!(worker.get("memory_mib"), Some(&Value::Int(1024)));
    assert_eq!(worker.get("cpus"), Some(&s("2.0")));
    assert_eq!(worker.get("pids"), Some(&Value::Int(512)));
}

#[test]
fn toml_parser_is_strict() {
    let cases = [
        ("a = 1\na = 2\n", "line 2: duplicate key: a"),
        ("[a]\nx = 1\n[a]\ny = 2\n", "line 3: duplicate table [a]"),
        ("a\t= 1\n", "line 1: tab characters are not supported"),
        ("a = 1.5\n", "line 1: unsupported bare value: 1.5"),
        (
            "a = 2024-01-01\n",
            "line 1: unsupported bare value: 2024-01-01",
        ),
        ("a = \"unterminated\n", "line 1: unterminated basic string"),
        ("a = \"bad\\q\"\n", "line 1: unsupported escape \\q"),
        (
            "a = [\"x\", 1]\n",
            "line 1: arrays may contain only strings",
        ),
        (
            "a = [\n\"x\"]\n",
            "line 1: multiline arrays are not supported",
        ),
        ("[a\n", "line 1: unterminated table header"),
        ("[[a]]\n", "line 1: array tables are not supported"),
        ("a = 01\n", "line 1: unsupported bare value: 01"),
        ("a = 9007199254740992\n", "line 1: integer out of range"),
        ("just text\n", "line 1: expected key = value"),
        ("a = {x = 1}\n", "line 1: invalid value"),
        ("[a.b]\nx = 1\n[a]\ny = 2\nz = 3\n", ""),
    ];
    for (text, expected) in cases {
        if expected.is_empty() {
            parse_toml(text).expect("table parent after child should parse");
            continue;
        }
        let err = parse_toml(text)
            .expect_err("invalid TOML should fail")
            .to_string();
        assert_eq!(err, expected, "input: {:?}", text);
    }
}

#[test]
fn normalize_config_applies_defaults_and_budget() {
    let config = normalize_ok(base_raw());
    assert_eq!(config.version, 1);
    assert_eq!(config.project_id, "alpha");
    assert_eq!(config.base_branch, "main");
    assert_eq!(config.profile, "core");
    assert_eq!(config.env_file, ".env");
    assert_eq!(config.required_approvals, 1);
    assert_eq!(config.ticket_ready_mode, "auto");
    assert!(config.human_approval_required);
    assert!(!config.auto_merge);
    assert_eq!(config.ci_cmd, "");
    assert_eq!(config.smoke_test_cmd, "");
    assert_eq!(config.github_repo, "");
    assert_eq!(config.setup.dockerfile, "");
    assert_eq!(config.setup.compose_file, "");
    assert_eq!(config.setup.manifest, "");
    assert!(!config.features.database);
    assert!(!config.features.visual);
    assert_eq!(config.memory_total, 2880);
    let names: Vec<&str> = config.resources.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        names,
        [
            "orchestrator",
            "model-proxy",
            "worker",
            "validator",
            "reviewer",
            "pm",
            "console"
        ]
    );
    let worker = config.resources.get("worker").unwrap();
    assert_eq!(worker.memory_mib, 1024);
    assert_eq!(worker.cpus, "2.0");
    assert_eq!(worker.pids, 512);
    assert_eq!(worker.tmpfs_mib, 128);
}

#[test]
fn normalize_config_sample_and_overrides() {
    let mut raw = base_raw();
    raw.insert("profile".into(), s("sample"));
    raw.insert("github_repo".into(), s("owner/repo.name"));
    raw.insert("base_branch".into(), s("feature/x-1.0"));
    raw.insert("env_file".into(), s("alpha.env"));
    raw.insert("required_approvals".into(), Value::Int(3));
    raw.insert("ticket_ready_mode".into(), s("manual"));
    raw.insert("human_approval_required".into(), Value::Bool(false));
    raw.insert("auto_merge".into(), Value::Bool(true));
    raw.insert("ci_cmd".into(), s("cargo test"));
    raw.insert("smoke_test_cmd".into(), s("make smoke"));
    raw.insert(
        "setup".into(),
        table(vec![
            ("dockerfile", s("Dockerfile")),
            ("compose_file", s("compose.yaml")),
            ("manifest", s(".agentic-heaven/stack.json")),
        ]),
    );
    raw.insert(
        "resources".into(),
        table(vec![
            (
                "worker-db",
                table(vec![
                    ("memory_mib", Value::Int(128)),
                    ("cpus", s("01.2")),
                    ("pids", Value::Int(32)),
                ]),
            ),
            (
                "validator",
                table(vec![
                    ("memory_mib", Value::Int(512)),
                    ("cpus", s("1")),
                    ("pids", Value::Int(128)),
                ]),
            ),
        ]),
    );
    let config = normalize_ok(raw);
    assert_eq!(config.profile, "sample");
    assert_eq!(config.github_repo, "owner/repo.name");
    assert_eq!(config.base_branch, "feature/x-1.0");
    assert_eq!(config.env_file, "alpha.env");
    assert_eq!(config.required_approvals, 3);
    assert_eq!(config.ticket_ready_mode, "manual");
    assert!(!config.human_approval_required);
    assert!(config.auto_merge);
    assert_eq!(config.ci_cmd, "cargo test");
    assert_eq!(config.smoke_test_cmd, "make smoke");
    assert_eq!(config.setup.compose_file, "compose.yaml");
    assert_eq!(config.setup.manifest, ".agentic-heaven/stack.json");
    assert!(config.features.database);
    assert!(config.features.visual);
    let names: Vec<&str> = config.resources.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(names.last(), Some(&"worker-db"));
    let db = config.resources.get("worker-db").unwrap();
    assert_eq!(db.memory_mib, 128);
    assert_eq!(db.cpus, "1.200");
    assert_eq!(db.pids, 32);
    let validator = config.resources.get("validator").unwrap();
    assert_eq!(validator.memory_mib, 512);
    assert_eq!(validator.cpus, "1.000");
    assert_eq!(validator.pids, 128);
    assert_eq!(
        config.memory_total,
        512 + 192 + 1024 + 512 + 128 + 128 + 128 + 128
    );
}

#[test]
fn normalize_config_rejects_invalid_values_fail_closed() {
    let mut cases: Vec<(BTreeMap<String, Value>, &str)> = Vec::new();
    let mut raw = base_raw();
    raw.insert("extra".into(), Value::Bool(true));
    cases.push((raw, "unknown key config.extra"));

    let mut raw = base_raw();
    raw.insert("version".into(), Value::Int(2));
    cases.push((raw, "version must be 1"));

    for bad_id in ["", "UPPER", "-bad", "a_b"] {
        let mut raw = base_raw();
        raw.insert("project_id".into(), s(bad_id));
        cases.push((raw, "project_id has invalid format"));
    }

    let long_id = "a".repeat(64);
    let mut raw = base_raw();
    raw.insert("project_id".into(), s(&long_id));
    cases.push((raw, "project_id length must be between 0 and 63"));

    let mut raw = base_raw();
    raw.remove("project_id");
    cases.push((raw, "project_id must be a string"));

    let mut raw = base_raw();
    raw.insert("repo_path".into(), s(""));
    cases.push((raw, "repo_path length must be between 1 and 4096"));

    let mut raw = base_raw();
    raw.insert("github_repo".into(), s("bad repo"));
    cases.push((raw, "github_repo must use owner/repo format"));

    let mut raw = base_raw();
    raw.insert("profile".into(), s("enterprise"));
    cases.push((raw, "profile must be one of: core, sample"));

    for bad_branch in ["", "/main", "main/", "a..b", "bad branch"] {
        let mut raw = base_raw();
        raw.insert("base_branch".into(), s(bad_branch));
        cases.push((raw, "base_branch has invalid format"));
    }

    for bad_env in ["", ".", "..", "sub/.env", "bad env"] {
        let mut raw = base_raw();
        raw.insert("env_file".into(), s(bad_env));
        cases.push((
            raw,
            if bad_env.is_empty() {
                "env_file length must be between 1 and 255"
            } else {
                "env_file must be a plain file name next to project.toml"
            },
        ));
    }

    for bad in [0, 6, -1] {
        let mut raw = base_raw();
        raw.insert("required_approvals".into(), Value::Int(bad));
        cases.push((raw, "required_approvals must be an integer between 1 and 5"));
    }

    let mut raw = base_raw();
    raw.insert("ticket_ready_mode".into(), s("whenever"));
    cases.push((raw, "ticket_ready_mode must be auto or manual"));

    let mut raw = base_raw();
    raw.insert("human_approval_required".into(), s("yes"));
    cases.push((raw, "human_approval_required must be a boolean"));

    let mut raw = base_raw();
    raw.insert("auto_merge".into(), Value::Int(1));
    cases.push((raw, "auto_merge must be a boolean"));

    let mut raw = base_raw();
    raw.insert(
        "setup".into(),
        table(vec![("dockerfile", s("docker/Dockerfile"))]),
    );
    cases.push((raw, "setup.dockerfile must be the root Dockerfile or empty"));

    let mut raw = base_raw();
    raw.insert(
        "setup".into(),
        table(vec![("compose_file", s("other.yml"))]),
    );
    cases.push((raw, "setup.compose_file must be one of: docker-compose.yml, docker-compose.yaml, compose.yml, compose.yaml"));

    let mut raw = base_raw();
    raw.insert(
        "setup".into(),
        table(vec![("manifest", s("manifest.json"))]),
    );
    cases.push((
        raw,
        "setup.manifest must be .agentic-heaven/stack.json or empty",
    ));

    let mut raw = base_raw();
    raw.insert(
        "setup".into(),
        table(vec![("manifest", s(".agentic-heaven/stack.json"))]),
    );
    cases.push((
        raw,
        "setup.manifest requires setup.dockerfile or setup.compose_file",
    ));

    let mut raw = base_raw();
    raw.insert("profile".into(), s("sample"));
    raw.insert(
        "features".into(),
        table(vec![("database", Value::Bool(false))]),
    );
    cases.push((
        raw,
        "sample profile requires features.database = true and features.visual = true",
    ));

    let mut raw = base_raw();
    raw.insert("features".into(), table(vec![("database", s("true"))]));
    cases.push((raw, "features.database must be a boolean"));

    let mut raw = base_raw();
    raw.insert(
        "resources".into(),
        table(vec![("worker-db", table(vec![]))]),
    );
    cases.push((raw, "unknown or inactive resources.worker-db"));

    let mut raw = base_raw();
    raw.insert(
        "features".into(),
        table(vec![("database", Value::Bool(true))]),
    );
    raw.insert(
        "resources".into(),
        table(vec![(
            "worker-db",
            table(vec![("memory_mib", Value::Int(64))]),
        )]),
    );
    cases.push((
        raw,
        "resources.worker-db.memory_mib must be at least 128 (MariaDB floor)",
    ));

    let mut raw = base_raw();
    raw.insert(
        "resources".into(),
        table(vec![(
            "validator",
            table(vec![("memory_mib", Value::Int(128))]),
        )]),
    );
    cases.push((
        raw,
        "resources.validator.memory_mib must cover the 256 MiB /tmp tmpfs",
    ));

    let mut raw = base_raw();
    raw.insert(
        "resources".into(),
        table(vec![(
            "worker",
            table(vec![("memory_mib", Value::Int(16))]),
        )]),
    );
    cases.push((
        raw,
        "resources.worker.memory_mib must be an integer between 32 and 65536",
    ));

    let mut raw = base_raw();
    raw.insert(
        "resources".into(),
        table(vec![("worker", table(vec![("pids", Value::Int(4))]))]),
    );
    cases.push((
        raw,
        "resources.worker.pids must be an integer between 16 and 65536",
    ));

    for bad_cpus in ["0", "16.1", "17", "1.2345", "1.", ".5", "1,0", "001"] {
        let mut raw = base_raw();
        raw.insert(
            "resources".into(),
            table(vec![("worker", table(vec![("cpus", s(bad_cpus))]))]),
        );
        cases.push((
            raw,
            if matches!(bad_cpus, "0" | "16.1" | "17") {
                "resources.worker.cpus must be > 0 and <= 16"
            } else {
                "resources.worker.cpus must be a positive decimal with up to 3 places"
            },
        ));
    }

    let mut raw = base_raw();
    raw.insert(
        "resources".into(),
        table(vec![
            ("worker", table(vec![("memory_mib", Value::Int(3000))])),
            ("validator", table(vec![("memory_mib", Value::Int(2000))])),
        ]),
    );
    cases.push((raw, "total memory 6088 MiB exceeds the 4095 MiB budget"));

    for (raw, expected) in cases {
        let err = normalize_err(raw);
        assert_eq!(err, expected);
    }
}

#[test]
fn render_config_toml_round_trips() {
    let config = sample_config();
    let rendered = render_config_toml(&config);
    assert!(rendered.starts_with("# Agentic Heaven project configuration (non-secret).\n"));
    assert!(rendered.contains("[setup]\ndockerfile = \"\"\ncompose_file = \"\"\nmanifest = \"\"\n"));
    assert!(rendered.contains("[features]\ndatabase = true\nvisual = true\n"));
    assert!(
        rendered.contains("[resources.worker]\nmemory_mib = 1024\ncpus = \"2.0\"\npids = 512\n")
    );
    assert!(rendered.ends_with('\n'));
    let parsed = parse_toml(&rendered).expect("rendered TOML must parse");
    let reloaded = normalize_config(&parsed).expect("rendered config must normalize");
    assert_eq!(reloaded.project_id, config.project_id);
    assert_eq!(reloaded.features, config.features);
    assert_eq!(reloaded.memory_total, config.memory_total);
    assert_eq!(reloaded.resources.get("worker").unwrap().cpus, "2.000");

    let tmp = TempDir::new("ah-load");
    fs::create_dir_all(tmp.join("deploy/projects/alpha")).unwrap();
    fs::write(tmp.join("deploy/projects/alpha/project.toml"), &rendered).unwrap();
    let loaded = load_project_config(&tmp.join("deploy/projects/alpha").to_string_lossy()).unwrap();
    assert_eq!(loaded, reloaded);
}

fn config_with_repo(repo_path: &str, setup: Value) -> Config {
    let mut raw = base_raw();
    raw.insert("repo_path".into(), s(repo_path));
    raw.insert("setup".into(), setup);
    normalize_ok(raw)
}

#[test]
fn validate_repo_setup_checks_files_and_symlinks() {
    let tmp = TempDir::new("ah-setup");
    let missing = tmp.join("missing-repo");
    let config = normalize_ok(base_raw());
    let validation = validate_repo_setup(&config).unwrap();
    assert_eq!(validation.warnings.len(), 1);
    assert!(validation.warnings[0].contains("does not exist yet"));

    let empty_repo = tmp.join("empty-repo");
    fs::create_dir_all(&empty_repo).unwrap();
    let config = config_with_repo(
        &empty_repo.to_string_lossy(),
        table(vec![("dockerfile", s("Dockerfile"))]),
    );
    let missing_file_err = validate_repo_setup(&config).unwrap_err().0;
    assert!(missing_file_err.contains("setup.dockerfile declares Dockerfile, which is missing"));
    // The previous call itself explains the missing file; hitting it again is a clean error path.
    fs::write(empty_repo.join("Dockerfile"), "FROM scratch\n").unwrap();
    validate_repo_setup(&config).unwrap();

    let link_repo = tmp.join("link-repo");
    std::os::unix::fs::symlink(&empty_repo, &link_repo).unwrap();
    let link_config = config_with_repo(&link_repo.to_string_lossy(), table(vec![]));
    assert_eq!(
        validate_repo_setup(&link_config).unwrap_err().0,
        format!(
            "repo_path {} must not be a symlink",
            link_repo.to_string_lossy()
        )
    );

    let file_repo = tmp.join("file-repo");
    fs::write(&file_repo, "not a dir").unwrap();
    let file_config = config_with_repo(&file_repo.to_string_lossy(), table(vec![]));
    assert!(validate_repo_setup(&file_config)
        .unwrap_err()
        .0
        .contains("must be a directory"));

    let symlink_file = tmp.join("symlink-file-repo");
    fs::create_dir_all(&symlink_file).unwrap();
    let outside = tmp.join("outside-dockerfile");
    fs::write(&outside, "FROM scratch\n").unwrap();
    std::os::unix::fs::symlink(&outside, symlink_file.join("Dockerfile")).unwrap();
    let symlink_file_config = config_with_repo(
        &symlink_file.to_string_lossy(),
        table(vec![("dockerfile", s("Dockerfile"))]),
    );
    assert_eq!(
        validate_repo_setup(&symlink_file_config).unwrap_err().0,
        "setup.dockerfile path Dockerfile must not use symlinks"
    );

    let manifest_repo = tmp.join("manifest-repo");
    fs::create_dir_all(&manifest_repo).unwrap();
    fs::write(manifest_repo.join("Dockerfile"), "FROM scratch\n").unwrap();
    fs::write(manifest_repo.join(".agentic-heaven"), "not a dir").unwrap();
    let manifest_config = config_with_repo(
        &manifest_repo.to_string_lossy(),
        table(vec![
            ("dockerfile", s("Dockerfile")),
            ("manifest", s(".agentic-heaven/stack.json")),
        ]),
    );
    assert_eq!(
        validate_repo_setup(&manifest_config).unwrap_err().0,
        "setup.manifest path .agentic-heaven/stack.json has a non-directory component"
    );

    let dir_manifest_repo = tmp.join("dir-manifest-repo");
    fs::create_dir_all(dir_manifest_repo.join(".agentic-heaven/stack.json")).unwrap();
    fs::write(dir_manifest_repo.join("Dockerfile"), "FROM scratch\n").unwrap();
    let dir_manifest_config = config_with_repo(
        &dir_manifest_repo.to_string_lossy(),
        table(vec![
            ("dockerfile", s("Dockerfile")),
            ("manifest", s(".agentic-heaven/stack.json")),
        ]),
    );
    assert_eq!(
        validate_repo_setup(&dir_manifest_config).unwrap_err().0,
        "setup.manifest declares .agentic-heaven/stack.json, which is not a regular file"
    );
    let _ = missing;
}

fn env_values_map(env: &[(String, String)]) -> HashMap<String, String> {
    env.iter().cloned().collect()
}

#[test]
fn compose_planning_and_env_whitelist() {
    let core = normalize_ok(base_raw());
    let sample = sample_config();
    let root = "/tmp/ah-root";
    assert_eq!(project_stack_name(&core), "ah-alpha");
    assert_eq!(
        project_env_path("/r/deploy/projects/alpha", &core),
        "/r/deploy/projects/alpha/.env"
    );

    assert_eq!(
        compose_file_args(root, &core),
        vec!["-f", "/tmp/ah-root/deploy/docker-compose.yml"]
    );
    assert_eq!(
        compose_file_args(root, &sample),
        vec![
            "-f",
            "/tmp/ah-root/deploy/docker-compose.yml",
            "-f",
            "/tmp/ah-root/deploy/features/database.yml",
            "-f",
            "/tmp/ah-root/deploy/features/visual.yml",
        ]
    );

    let secrets = HashMap::from([
        (
            "MODEL_PROXY_ADMIN_TOKEN".to_string(),
            "secret-admin".to_string(),
        ),
        ("WORKER_TOKEN".to_string(), "secret-worker".to_string()),
    ]);
    let env = env_values_map(&compose_env_for_project(&secrets, &sample));
    assert_eq!(
        env.get("WORKER_PROJECT_ID").map(String::as_str),
        Some("alpha")
    );
    assert_eq!(env.get("WORKER_ID").map(String::as_str), Some("worker"));
    assert_eq!(
        env.get("WORKER_AGENT_ID").map(String::as_str),
        Some("worker")
    );
    assert_eq!(
        env.get("VALIDATOR_AGENT_ID").map(String::as_str),
        Some("validator-1")
    );
    assert_eq!(
        env.get("REVIEWER_AGENT_ID").map(String::as_str),
        Some("reviewer-1")
    );
    assert_eq!(env.get("PM_AGENT_ID").map(String::as_str), Some("pm-agent"));
    assert_eq!(
        env.get("CONSOLE_PROJECT_ID").map(String::as_str),
        Some("alpha")
    );
    assert_eq!(
        env.get("AH_ORCHESTRATOR_MEM").map(String::as_str),
        Some("512m")
    );
    assert_eq!(
        env.get("AH_ORCHESTRATOR_CPUS").map(String::as_str),
        Some("1.0")
    );
    assert_eq!(
        env.get("AH_ORCHESTRATOR_PIDS").map(String::as_str),
        Some("256")
    );
    assert_eq!(
        env.get("AH_WORKER_DB_MEM").map(String::as_str),
        Some("256m")
    );
    assert_eq!(
        env.get("AH_WORKER_DB_CPUS").map(String::as_str),
        Some("0.5")
    );
    assert_eq!(
        env.get("AH_WORKER_DB_PIDS").map(String::as_str),
        Some("128")
    );
    assert!(!env.contains_key("MODEL_PROXY_ADMIN_TOKEN"));
    assert!(!env.contains_key("WORKER_TOKEN"));
    assert!(!env.values().any(|v| v.contains("secret-")));
}

#[test]
fn parse_env_text_and_secret_helpers() {
    let parsed =
        parse_env_text("# c\nA=1\r\nB = \"two words\"\nC='three'\nD=\nE=''\nF=\"\n").unwrap();
    assert_eq!(parsed.get("A").map(String::as_str), Some("1"));
    assert_eq!(parsed.get("B").map(String::as_str), Some("two words"));
    assert_eq!(parsed.get("C").map(String::as_str), Some("three"));
    assert_eq!(parsed.get("D").map(String::as_str), Some(""));
    assert_eq!(parsed.get("E").map(String::as_str), Some(""));
    assert_eq!(parsed.get("F").map(String::as_str), Some(""));
    assert_eq!(
        parse_env_text("NO_EQUALS\n").unwrap_err().0,
        "invalid .env line: NO_EQUALS"
    );
    assert_eq!(
        parse_env_text("1BAD=x\n").unwrap_err().0,
        "invalid .env key: 1BAD"
    );
    assert_eq!(
        parse_env_text("BAD-KEY=x\n").unwrap_err().0,
        "invalid .env key: BAD-KEY"
    );

    let secret = random_secret(24);
    assert_eq!(secret.len(), 48);
    assert!(secret
        .bytes()
        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    assert_ne!(random_secret(24), secret);
    assert_eq!(random_secret(32).len(), 64);

    let core = normalize_ok(base_raw());
    assert_eq!(
        required_secret_keys(&core, true),
        vec![
            "MODEL_PROXY_ADMIN_TOKEN",
            "CONSOLE_ACCESS_TOKEN",
            "WORKER_MODEL_PROXY_TOKEN",
            "REVIEWER_MODEL_PROXY_TOKEN",
            "PM_MODEL_PROXY_TOKEN",
        ]
    );
    let all = required_secret_keys(&core, false);
    assert!(all.contains(&"WORKER_TOKEN".to_string()));
    assert!(all.contains(&"ORCHESTRATOR_ADMIN_TOKEN".to_string()));
    let sample = sample_config();
    assert!(required_secret_keys(&sample, true).contains(&"WORKER_DB_PASSWORD".to_string()));
    let values = HashMap::from([("MODEL_PROXY_ADMIN_TOKEN".to_string(), "x".to_string())]);
    let missing = missing_secret_keys(&core, &values, true);
    assert!(!missing.contains(&"MODEL_PROXY_ADMIN_TOKEN".to_string()));
    assert!(missing.contains(&"CONSOLE_ACCESS_TOKEN".to_string()));
}

fn make_env_dir(name: &str) -> (TempDir, String, Config) {
    let tmp = TempDir::new(name);
    let dir = tmp.join("project");
    fs::create_dir_all(&dir).unwrap();
    let config = normalize_ok(base_raw());
    (tmp, dir.to_string_lossy().into_owned(), config)
}

fn env_line(text: &str, key: &str) -> String {
    parse_env_text(text)
        .unwrap()
        .get(key)
        .cloned()
        .unwrap_or_default()
}

#[test]
fn ensure_env_file_creates_0600_and_is_idempotent() {
    let (tmp, dir, config) = make_env_dir("ah-env-create");
    let ensured = ensure_env_file(&dir, &config, &[], false, &[]).unwrap();
    assert!(ensured.created);
    assert!(ensured.changed);
    let env_path = tmp.join("project/.env");
    assert_eq!(env_path, PathBuf::from(&ensured.path));
    assert_eq!(fs::metadata(&env_path).unwrap().mode() & 0o777, 0o600);
    let text = fs::read_to_string(&env_path).unwrap();
    assert!(
        text.starts_with("# Project-local secrets for Agentic Heaven (0600, ignored by git).\n")
    );
    assert!(text.contains("# project_id=alpha\n"));
    assert!(!text.contains("MODEL_PROXY_BUDGET_USD"));
    assert!(!text.contains("WORKER_DB_PASSWORD="));
    assert!(text.contains("CONSOLE_WORKSPACE_TOKEN=\n"));
    let admin = env_line(&text, "MODEL_PROXY_ADMIN_TOKEN");
    let console = env_line(&text, "CONSOLE_ACCESS_TOKEN");
    let model = env_line(&text, "WORKER_MODEL_PROXY_TOKEN");
    assert_eq!(admin.len(), 64);
    assert_eq!(console.len(), 48);
    assert_eq!(model.len(), 48);
    assert_eq!(env_line(&text, "REVIEWER_MODEL_PROXY_TOKEN"), model);
    assert_eq!(env_line(&text, "PM_MODEL_PROXY_TOKEN"), model);
    assert_eq!(env_line(&text, "MODEL_PROXY_PROJECT_TOKEN"), model);
    assert!(text
        .trim_end()
        .ends_with(&format!("MODEL_PROXY_PROJECT_TOKEN={}", model)));
    assert!(!text.contains("MODEL_PROXY_PROJECT_TOKENS"));
    let map: serde_json::Value =
        serde_json::from_str(&env_line(&text, "MODEL_PROXY_PROJECTS")).unwrap();
    assert_eq!(
        map.get("alpha")
            .and_then(|v| v.get("token"))
            .and_then(|v| v.as_str()),
        Some(model.as_str())
    );

    let second = ensure_env_file(&dir, &config, &[], false, &[]).unwrap();
    assert!(!second.created);
    assert!(!second.changed);
    assert_eq!(second.text, text);

    let info = read_project_env(&dir, &config).unwrap();
    assert_eq!(info.path, ensured.path);
    assert_eq!(info.mode, 0o600);
    assert_eq!(
        info.values.get("WORKER_TOKEN").map(String::as_str),
        Some("")
    );
}

#[test]
fn ensure_env_file_database_defaults_and_operator_updates() {
    let tmp = TempDir::new("ah-env-update");
    let dir = tmp.join("project");
    fs::create_dir_all(&dir).unwrap();
    let dir_s = dir.to_string_lossy().into_owned();
    let config = sample_config();
    let first = ensure_env_file(&dir_s, &config, &[], false, &[]).unwrap();
    assert!(first
        .text
        .contains("# MariaDB password for the project-scoped worker-db service."));
    let db_pass = env_line(&first.text, "WORKER_DB_PASSWORD");
    assert_eq!(db_pass.len(), 48);

    let updates = vec![
        ("GITHUB_APP_ID".to_string(), "123".to_string()),
        ("WORKER_TOKEN".to_string(), "tok1".to_string()),
        ("EMPTY_VALUE".to_string(), String::new()),
    ];
    let second = ensure_env_file(&dir_s, &config, &updates, false, &[]).unwrap();
    assert!(second.changed);
    assert_eq!(
        second.values.get("GITHUB_APP_ID").map(String::as_str),
        Some("123")
    );
    assert_eq!(
        second.values.get("WORKER_TOKEN").map(String::as_str),
        Some("tok1")
    );
    assert!(!second.values.contains_key("EMPTY_VALUE"));

    let overwrite = vec![
        ("GITHUB_APP_ID".to_string(), "999".to_string()),
        ("WORKER_TOKEN".to_string(), "tok2".to_string()),
    ];
    let third = ensure_env_file(&dir_s, &config, &overwrite, false, &[]).unwrap();
    assert!(!third.changed);
    assert_eq!(
        third.values.get("GITHUB_APP_ID").map(String::as_str),
        Some("123")
    );
    assert_eq!(
        third.values.get("WORKER_TOKEN").map(String::as_str),
        Some("tok1")
    );

    let forced = ensure_env_file(
        &dir_s,
        &config,
        &overwrite,
        false,
        &["GITHUB_APP_ID".to_string()],
    )
    .unwrap();
    assert!(forced.changed);
    assert_eq!(
        forced.values.get("GITHUB_APP_ID").map(String::as_str),
        Some("999")
    );
    assert_eq!(
        forced.values.get("WORKER_TOKEN").map(String::as_str),
        Some("tok1")
    );

    let force_all = ensure_env_file(&dir_s, &config, &overwrite, true, &[]).unwrap();
    assert!(force_all.changed);
    assert_eq!(
        force_all.values.get("WORKER_TOKEN").map(String::as_str),
        Some("tok2")
    );

    let bad_key = vec![("bad-key".to_string(), "x".to_string())];
    assert_eq!(
        ensure_env_file(&dir_s, &config, &bad_key, false, &[])
            .unwrap_err()
            .0,
        "invalid env key: bad-key"
    );
    assert_eq!(
        env_line(
            &fs::read_to_string(dir.join(".env")).unwrap(),
            "WORKER_TOKEN"
        ),
        "tok2"
    );
}

#[test]
fn ensure_env_file_migrates_and_preserves_project_policy_map_entries() {
    let tmp = TempDir::new("ah-env-map");
    let dir = tmp.join("project");
    fs::create_dir_all(&dir).unwrap();
    let dir_s = dir.to_string_lossy().into_owned();
    let config = normalize_ok(base_raw());
    let env_path = dir.join(".env");
    let base =
        "MODEL_PROXY_ADMIN_TOKEN=aaa\nCONSOLE_ACCESS_TOKEN=bbb\nWORKER_MODEL_PROXY_TOKEN=wtok\n";

    fs::write(
        &env_path,
        format!(
            "{}MODEL_PROXY_PROJECT_TOKENS={{\"other\":\"keep\",\"alpha\":\"\"}}\n",
            base
        ),
    )
    .unwrap();
    fs::set_permissions(&env_path, fs::Permissions::from_mode(0o600)).unwrap();
    let ensured = ensure_env_file(&dir_s, &config, &[], false, &[]).unwrap();
    assert!(ensured.changed);
    assert_eq!(
        ensured
            .values
            .get("REVIEWER_MODEL_PROXY_TOKEN")
            .map(String::as_str),
        Some("wtok")
    );
    assert!(!ensured.values.contains_key("MODEL_PROXY_PROJECT_TOKENS"));
    assert!(!ensured.text.contains("MODEL_PROXY_PROJECT_TOKENS"));
    let map: serde_json::Value =
        serde_json::from_str(&ensured.values["MODEL_PROXY_PROJECTS"]).unwrap();
    assert_eq!(
        map.pointer("/other/token").and_then(|v| v.as_str()),
        Some("keep")
    );
    assert_eq!(
        map.pointer("/alpha/token").and_then(|v| v.as_str()),
        Some("wtok")
    );
    assert_eq!(env_line(&ensured.text, "MODEL_PROXY_ADMIN_TOKEN"), "aaa");
    assert_eq!(env_line(&ensured.text, "CONSOLE_ACCESS_TOKEN"), "bbb");
    assert!(
        !ensure_env_file(&dir_s, &config, &[], false, &[])
            .unwrap()
            .changed
    );

    let custom = ensured.text.replace(
        &ensured
            .text
            .lines()
            .find(|l| l.starts_with("MODEL_PROXY_PROJECTS="))
            .unwrap()
            .to_string(),
        "MODEL_PROXY_PROJECTS={\"alpha\":{\"rate_limit_rpm\":10,\"token\":\"custom\"},\"other\":{\"max_concurrent\":2,\"token\":\"keep\"}}",
    );
    fs::write(&env_path, &custom).unwrap();
    fs::set_permissions(&env_path, fs::Permissions::from_mode(0o600)).unwrap();
    let custom_ensured = ensure_env_file(&dir_s, &config, &[], false, &[]).unwrap();
    assert!(!custom_ensured.changed);
    assert!(custom_ensured.text.contains(
        "MODEL_PROXY_PROJECTS={\"alpha\":{\"rate_limit_rpm\":10,\"token\":\"custom\"},\"other\":{\"max_concurrent\":2,\"token\":\"keep\"}}\n"
    ));
    let map: serde_json::Value =
        serde_json::from_str(&custom_ensured.values["MODEL_PROXY_PROJECTS"]).unwrap();
    assert_eq!(
        map.pointer("/alpha/token").and_then(|v| v.as_str()),
        Some("custom")
    );
    assert_eq!(
        map.pointer("/alpha/rate_limit_rpm")
            .and_then(|v| v.as_u64()),
        Some(10)
    );
    assert_eq!(
        map.pointer("/other/max_concurrent")
            .and_then(|v| v.as_u64()),
        Some(2)
    );

    fs::write(
        &env_path,
        format!(
            "{}MODEL_PROXY_PROJECT_TOKENS={{\"alpha\":\"legacy\"}}\nMODEL_PROXY_PROJECTS={{\"alpha\":{{\"rate_limit_rpm\":10}}}}\n",
            base
        ),
    )
    .unwrap();
    fs::set_permissions(&env_path, fs::Permissions::from_mode(0o600)).unwrap();
    let merged = ensure_env_file(&dir_s, &config, &[], false, &[]).unwrap();
    assert!(merged.changed);
    assert!(!merged.values.contains_key("MODEL_PROXY_PROJECT_TOKENS"));
    assert!(!merged.text.contains("MODEL_PROXY_PROJECT_TOKENS"));
    let map: serde_json::Value =
        serde_json::from_str(&merged.values["MODEL_PROXY_PROJECTS"]).unwrap();
    assert_eq!(
        map.pointer("/alpha/token").and_then(|v| v.as_str()),
        Some("legacy")
    );
    assert_eq!(
        map.pointer("/alpha/rate_limit_rpm")
            .and_then(|v| v.as_u64()),
        Some(10)
    );

    for raw in ["not-json", "[]"] {
        fs::write(
            &env_path,
            format!("{}MODEL_PROXY_PROJECT_TOKENS={}\n", base, raw),
        )
        .unwrap();
        fs::set_permissions(&env_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            ensure_env_file(&dir_s, &config, &[], false, &[])
                .unwrap_err()
                .0,
            "MODEL_PROXY_PROJECT_TOKENS must be a JSON object"
        );
    }
    for raw in ["not-json", "[]"] {
        fs::write(&env_path, format!("{}MODEL_PROXY_PROJECTS={}\n", base, raw)).unwrap();
        fs::set_permissions(&env_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            ensure_env_file(&dir_s, &config, &[], false, &[])
                .unwrap_err()
                .0,
            "MODEL_PROXY_PROJECTS must be a JSON object"
        );
    }
}

#[test]
fn ensure_env_file_rejects_conflicting_project_token_sources() {
    let tmp = TempDir::new("ah-env-map-conflict");
    let dir = tmp.join("project");
    fs::create_dir_all(&dir).unwrap();
    let dir_s = dir.to_string_lossy().into_owned();
    let config = normalize_ok(base_raw());
    let env_path = dir.join(".env");
    let original = "MODEL_PROXY_ADMIN_TOKEN=aaa\nCONSOLE_ACCESS_TOKEN=bbb\nWORKER_MODEL_PROXY_TOKEN=wtok\nMODEL_PROXY_PROJECT_TOKENS={\"alpha\":\"legacy\"}\nMODEL_PROXY_PROJECTS={\"alpha\":{\"token\":\"custom\"}}\n";
    fs::write(&env_path, original).unwrap();
    fs::set_permissions(&env_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        ensure_env_file(&dir_s, &config, &[], false, &[])
            .unwrap_err()
            .0,
        "invalid project token source"
    );
    assert_eq!(fs::read_to_string(&env_path).unwrap(), original);
}

#[test]
fn env_file_permissions_and_symlinks_fail_closed() {
    let (tmp, dir, config) = make_env_dir("ah-env-perms");
    let env_path = tmp.join("project/.env");
    let missing = read_project_env(&dir, &config).unwrap_err().0;
    assert!(missing.contains(".env is missing; run deploy/ah add or setup first"));

    ensure_env_file(&dir, &config, &[], false, &[]).unwrap();
    fs::set_permissions(&env_path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        read_project_env(&dir, &config).unwrap_err().0,
        format!(
            "{} must not be accessible by group/other (chmod 600)",
            env_path.to_string_lossy()
        )
    );
    let fixed = ensure_env_file(&dir, &config, &[], false, &[]).unwrap();
    assert!(fixed.changed);
    assert_eq!(fs::metadata(&env_path).unwrap().mode() & 0o777, 0o600);
    read_project_env(&dir, &config).unwrap();

    fs::remove_file(&env_path).unwrap();
    let real = tmp.join("real-env");
    fs::write(&real, "MODEL_PROXY_ADMIN_TOKEN=real\n").unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&real, &env_path).unwrap();
    assert_eq!(
        read_project_env(&dir, &config).unwrap_err().0,
        format!("{} must be a regular file", env_path.to_string_lossy())
    );
    assert_eq!(
        ensure_env_file(&dir, &config, &[], false, &[])
            .unwrap_err()
            .0,
        format!("{} must be a regular file", env_path.to_string_lossy())
    );
}

struct Fixture {
    root: TempDir,
}

fn write_fake_docker(root: &TempDir) {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let script = r#"#!/usr/bin/env python3
import json, os, sys
ROOT = __ROOT__
LOG = os.path.join(ROOT, "docker-calls.jsonl")
PROJECTS = os.path.join(ROOT, "fake-projects.json")
SEQ = os.path.join(ROOT, "fake-seq.txt")
args = sys.argv[1:]
call = {"args": args, "token": os.environ.get("ORCHESTRATOR_TOKEN", ""), "env": {k: v for k, v in os.environ.items() if k != "LC_CTYPE"}}
with open(LOG, "a", encoding="utf-8") as f:
    f.write(json.dumps(call) + "\n")

def load_projects():
    try:
        with open(PROJECTS, encoding="utf-8") as f:
            return json.load(f)
    except Exception:
        return []

def save_projects(projects):
    with open(PROJECTS, "w", encoding="utf-8") as f:
        json.dump(projects, f)

def parse_opts(items):
    out = {"values": {}, "flags": set(), "positional": []}
    i = 0
    while i < len(items):
        a = items[i]
        if a in ("-v", "-e"):
            out["values"].setdefault(a, []).append(items[i + 1])
            i += 2
            continue
        if a.startswith("--"):
            k = a[2:]
            if i + 1 < len(items) and not items[i + 1].startswith("--"):
                out["values"][k] = items[i + 1]
                i += 2
            else:
                out["flags"].add(k)
                i += 1
            continue
        out["positional"].append(a)
        i += 1
    return out

def out(obj):
    sys.stdout.write(json.dumps(obj))
    sys.exit(0)

def fail(msg):
    sys.stderr.write(msg)
    sys.exit(1)

if "run" not in args:
    if "ps" in args:
        sys.stdout.write("NAME STATUS\nNAME STATUS\n")
    sys.exit(0)

db_idx = args.index("--db")
cli = args[db_idx + 2:]
cmd = cli[0]
proj_id = None
try:
    pidx = cli.index("--project-id")
    proj_id = cli[pidx + 1]
except ValueError:
    pass

if cmd == "issue-admin-token":
    out({"token": "adm_test"})
if cmd == "issue-workspace-operator-token":
    out({"token": "wop_test"})
if cmd == "issue-worker-token":
    o = parse_opts(cli[1:])
    seq = 0
    try:
        with open(SEQ, encoding="utf-8") as f:
            seq = int(f.read().strip() or "0")
    except Exception:
        pass
    seq += 1
    with open(SEQ, "w", encoding="utf-8") as f:
        f.write(str(seq))
    role = o["values"].get("--role", o["values"].get("role", "worker"))
    pid = o["values"].get("project_id", o["values"].get("--project-id", proj_id or "x"))
    out({"token": "wrk_%s_%s_%d" % (pid, role, seq)})
if cmd == "sync-repo":
    out({"status": "synced"})
if cmd == "call-tool":
    o = parse_opts(cli[1:])
    name = o["values"].get("name")
    payload = json.loads(o["values"].get("args-json", "{}"))
    token = os.environ.get("ORCHESTRATOR_TOKEN", "")
    if token and token != "adm_test":
        fail(json.dumps({"error": {"code": "unauthorized", "message": "invalid token"}}))
    if name == "list_projects":
        out(load_projects())
    if name == "register_project":
        projects = load_projects()
        if any(p.get("project_id") == payload.get("project_id") for p in projects):
            fail("already exists")
        row = dict(payload)
        row["status"] = "active"
        projects.append(row)
        save_projects(projects)
        out(row)
    if name == "update_project":
        projects = load_projects()
        for row in projects:
            if row.get("project_id") == payload.get("project_id"):
                for k, v in payload.items():
                    if k != "project_id":
                        row[k] = v
                save_projects(projects)
                out(row)
        fail("not found")
    if name == "register_profile" or name == "approve_profile" or name == "select_project_profile":
        out({})
    fail("unknown tool %s" % name)
fail("unexpected %s" % " ".join(cli))
"#;
    let body = script.replace("__ROOT__", &format!("{:?}", root.str()));
    let path = bin.join("docker");
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = TempDir::new(name);
        for p in ["core", "sample"] {
            let dir = root.join(&format!("profiles/{}", p));
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("1.json"),
                format!(
                    "{{\"display_name\":\"{}\",\"prompts\":{{}},\"commands\":{{}},\"validation\":{{\"required\":false,\"phases\":[]}},\"permissions\":{{}}}}",
                    p
                ),
            )
            .unwrap();
        }
        for repo in ["repo", "repo2"] {
            let dir = root.join(repo);
            fs::create_dir_all(dir.join(".git")).unwrap();
            fs::write(dir.join("Dockerfile"), "FROM scratch\n").unwrap();
        }
        let cgroup = root.join("cgroup");
        fs::create_dir_all(&cgroup).unwrap();
        fs::write(cgroup.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(
            cgroup.join("cgroup.subtree_control"),
            "+cpu +memory +pids\n",
        )
        .unwrap();
        write_fake_docker(&root);
        Self { root }
    }

    fn run_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> CliRun {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_ah"));
        cmd.args(args)
            .current_dir(self.root.path())
            .env_clear()
            .env("AH_ROOT", self.root.str())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.join("bin").display()),
            )
            .env("HOME", self.root.str())
            .env("CI_CGROUP_ROOT", self.root.join("cgroup"))
            .env("SECRET_PARENT", "must-not-leak");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let output = cmd.output().expect("run ah binary");
        CliRun {
            code: output.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn run(&self, args: &[&str]) -> CliRun {
        self.run_env(args, &[])
    }

    fn calls(&self) -> Vec<serde_json::Value> {
        let text = fs::read_to_string(self.root.join("docker-calls.jsonl")).unwrap_or_default();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn projects(&self) -> Vec<serde_json::Value> {
        let path = self.root.join("fake-projects.json");
        let text = fs::read_to_string(path).unwrap_or_else(|_| "[]".into());
        serde_json::from_str(&text).unwrap()
    }
}

struct CliRun {
    code: i32,
    stdout: String,
    stderr: String,
}

impl CliRun {
    fn ok(&self) -> &Self {
        assert_eq!(
            self.code, 0,
            "expected success\nstdout: {}\nstderr: {}",
            self.stdout, self.stderr
        );
        self
    }

    fn failed(&self) -> &Self {
        assert_eq!(
            self.code, 1,
            "expected failure\nstdout: {}\nstderr: {}",
            self.stdout, self.stderr
        );
        self
    }
}

#[test]
fn cli_smoke_lifecycle_env_bootstrap_and_compose_args() {
    let fx = Fixture::new("ah-e2e");
    let root = &fx.root;
    let repo = root.join("repo").to_string_lossy().into_owned();
    let repo2 = root.join("repo2").to_string_lossy().into_owned();

    let r = fx.run(&["add", "alpha", "--repo", &repo]);
    r.ok();
    assert!(r.stdout.contains("Configured project alpha"));
    assert!(r.stdout.contains("Next: deploy/ah up alpha --build"));
    let env_path = root.join("deploy/projects/alpha/.env");
    assert_eq!(fs::metadata(&env_path).unwrap().mode() & 0o777, 0o600);
    let toml_text = fs::read_to_string(root.join("deploy/projects/alpha/project.toml")).unwrap();
    assert!(toml_text.contains("dockerfile = \"Dockerfile\""));
    assert!(toml_text.contains("database = false"));
    assert!(toml_text.contains("visual = false"));

    let r = fx.run(&["up", "alpha"]);
    r.ok();
    let projects = fx.projects();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0]["repo_path"].as_str(), Some(repo.as_str()));
    assert_eq!(projects[0]["ci_config"]["cmd"].as_str(), Some(""));
    let env_text1 = fs::read_to_string(&env_path).unwrap();
    let worker_token = env_line(&env_text1, "WORKER_TOKEN");
    assert!(!worker_token.is_empty());
    let project_token = env_line(&env_text1, "WORKER_MODEL_PROXY_TOKEN");
    assert!(!env_text1.contains("MODEL_PROXY_PROJECT_TOKENS"));
    let project_map: serde_json::Value =
        serde_json::from_str(&env_line(&env_text1, "MODEL_PROXY_PROJECTS")).unwrap();
    assert_eq!(
        project_map.pointer("/alpha/token").and_then(|v| v.as_str()),
        Some(project_token.as_str())
    );
    assert!(!r.stdout.contains(&worker_token));
    assert!(!r.stderr.contains(&worker_token));
    assert!(!r.stdout.contains("SECRET_PARENT"));
    assert_eq!(
        fs::read_to_string(root.join("deploy/projects/.active"))
            .unwrap()
            .trim(),
        "alpha"
    );

    let calls = fx.calls();
    let first_compose = calls
        .iter()
        .find(|c| c["args"].as_array().unwrap().iter().any(|a| a == "up"))
        .unwrap();
    let cargs: Vec<&str> = first_compose["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(
        &cargs[0..7],
        &[
            "compose",
            "--env-file",
            env_path.to_str().unwrap(),
            "-p",
            "ah-alpha",
            "-f",
            root.join("deploy/docker-compose.yml").to_str().unwrap(),
        ]
    );
    assert_eq!(&cargs[7..], &["up", "-d", "--wait"]);
    let env_obj = first_compose["env"].as_object().unwrap();
    assert!(env_obj.contains_key("WORKER_PROJECT_ID"));
    assert!(env_obj.contains_key("AH_WORKER_MEM"));
    assert!(!env_obj.contains_key("SECRET_PARENT"));
    assert!(!env_obj.contains_key("ORCHESTRATOR_TOKEN"));
    let allowed: HashSet<&str> = [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "TMPDIR",
        "DOCKER_HOST",
        "DOCKER_CONTEXT",
        "DOCKER_CONFIG",
        "XDG_RUNTIME_DIR",
    ]
    .into_iter()
    .chain([
        "WORKER_PROJECT_ID",
        "WORKER_ID",
        "WORKER_AGENT_ID",
        "VALIDATOR_PROJECT_ID",
        "VALIDATOR_AGENT_ID",
        "REVIEWER_PROJECT_ID",
        "REVIEWER_AGENT_ID",
        "PM_PROJECT_ID",
        "PM_AGENT_ID",
        "CONSOLE_PROJECT_ID",
        "AH_ORCHESTRATOR_MEM",
        "AH_ORCHESTRATOR_CPUS",
        "AH_ORCHESTRATOR_PIDS",
        "AH_MODEL_PROXY_MEM",
        "AH_MODEL_PROXY_CPUS",
        "AH_MODEL_PROXY_PIDS",
        "AH_WORKER_MEM",
        "AH_WORKER_CPUS",
        "AH_WORKER_PIDS",
        "AH_VALIDATOR_MEM",
        "AH_VALIDATOR_CPUS",
        "AH_VALIDATOR_PIDS",
        "AH_REVIEWER_MEM",
        "AH_REVIEWER_CPUS",
        "AH_REVIEWER_PIDS",
        "AH_PM_MEM",
        "AH_PM_CPUS",
        "AH_PM_PIDS",
        "AH_CONSOLE_MEM",
        "AH_CONSOLE_CPUS",
        "AH_CONSOLE_PIDS",
    ])
    .collect();
    for key in env_obj.keys() {
        assert!(
            allowed.contains(key.as_str()),
            "unexpected compose env key {}",
            key
        );
    }

    let orchestrator_call = calls
        .iter()
        .find(|c| {
            c["args"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a == "call-tool")
        })
        .unwrap();
    let oargs: Vec<&str> = orchestrator_call["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    let run_pos = oargs.iter().position(|a| *a == "run").unwrap();
    assert_eq!(
        &oargs[run_pos..run_pos + 4],
        &["run", "--rm", "--no-deps", "-T"]
    );
    assert!(oargs.contains(&"ORCHESTRATOR_TOKEN"));
    assert_eq!(orchestrator_call["token"].as_str(), Some("adm_test"));
    let issue_admin = calls
        .iter()
        .find(|c| {
            c["args"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a == "issue-admin-token")
        })
        .unwrap();
    assert_eq!(issue_admin["token"].as_str(), Some(""));
    let register_payload = calls
        .iter()
        .find_map(|c| {
            let a = c["args"].as_array()?;
            let idx = a.iter().position(|x| x == "call-tool")?;
            let name = a.get(idx + 2)?.as_str()?;
            if name == "register_project" {
                Some(a.get(idx + 4)?.as_str().unwrap().to_string())
            } else {
                None
            }
        })
        .unwrap();
    let register_payload: serde_json::Value = serde_json::from_str(&register_payload).unwrap();
    assert_eq!(register_payload["repo_path"].as_str(), Some(repo.as_str()));

    let r = fx.run(&["up", "alpha"]);
    r.ok();
    assert_eq!(fs::read_to_string(&env_path).unwrap(), env_text1);
    assert_eq!(
        fx.calls()
            .iter()
            .filter(|c| c["args"].as_array().unwrap().iter().any(|a| a == "up"))
            .count(),
        2
    );

    let r = fx.run(&["add", "beta", "--repo", &repo2, "--profile", "sample"]);
    r.ok();
    let beta_toml = fs::read_to_string(root.join("deploy/projects/beta/project.toml")).unwrap();
    assert!(beta_toml.contains("database = true"));
    assert!(beta_toml.contains("visual = true"));

    let r = fx.run(&["up", "beta"]);
    r.failed();
    assert!(r.stderr.contains("project alpha is active"));

    let r = fx.run(&["list", "--json"]);
    r.ok();
    let listed: serde_json::Value = serde_json::from_str(r.stdout.trim()).unwrap();
    let rows = listed.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.iter().find(|x| x["project_id"] == "alpha").unwrap()["active"],
        true
    );
    assert_eq!(
        rows.iter().find(|x| x["project_id"] == "beta").unwrap()["active"],
        false
    );

    let r = fx.run(&["config", "beta"]);
    r.ok();
    assert!(!r.stdout.contains("wrk_"));
    assert!(r.stdout.contains("missing bootstrap tokens"));

    let r = fx.run(&["config", "beta", "--json"]);
    r.ok();
    let cfg: serde_json::Value = serde_json::from_str(r.stdout.trim()).unwrap();
    assert_eq!(cfg["env"]["mode"].as_str(), Some("0600"));
    assert_eq!(cfg["config"]["features"]["database"], true);
    assert!(cfg["config"].get("memory_total").is_none());
    assert!(cfg["config"]["memoryTotal"].as_i64().unwrap() > 2880);

    let r = fx.run(&["switch", "beta"]);
    r.ok();
    assert_eq!(
        fs::read_to_string(root.join("deploy/projects/.active"))
            .unwrap()
            .trim(),
        "beta"
    );
    assert_eq!(
        fx.calls()
            .iter()
            .filter(|c| c["args"].as_array().unwrap().iter().any(|a| a == "down"))
            .count(),
        1
    );
    let beta_compose = fx
        .calls()
        .iter()
        .filter(|c| c["args"].as_array().unwrap().iter().any(|a| a == "up"))
        .last()
        .unwrap()
        .clone();
    let bargs: Vec<&str> = beta_compose["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert!(bargs.iter().any(|a| a.ends_with("/features/database.yml")));
    assert!(bargs.iter().any(|a| a.ends_with("/features/visual.yml")));
    assert_eq!(
        beta_compose["env"]["AH_WORKER_DB_MEM"].as_str(),
        Some("256m")
    );
    assert!(beta_compose["env"]
        .as_object()
        .unwrap()
        .contains_key("AH_WORKER_DB_MEM"));

    let r = fx.run(&["status", "--json"]);
    r.ok();
    let st: serde_json::Value = serde_json::from_str(r.stdout.trim()).unwrap();
    assert_eq!(st["active"].as_str(), Some("beta"));
    assert_eq!(st["project_id"].as_str(), Some("beta"));
    assert!(st.get("error").is_none());
    assert_eq!(st["compose_ps"].as_str(), Some("NAME STATUS\nNAME STATUS"));

    let r = fx.run(&["down"]);
    r.ok();
    assert!(!root.join("deploy/projects/.active").exists());

    let r = fx.run(&["up", "alpha"]);
    r.ok();
    let before = fs::read_to_string(&env_path).unwrap();
    let r = fx.run(&["up", "alpha", "--reissue-tokens"]);
    r.ok();
    let after = fs::read_to_string(&env_path).unwrap();
    assert_ne!(before, after);
    assert!(after.contains("\"alpha\":{\"token\":\""));
    assert_ne!(
        env_line(&before, "WORKER_TOKEN"),
        env_line(&after, "WORKER_TOKEN")
    );

    let missing_cgroup = root.join("missing-cgroup").to_string_lossy().into_owned();
    let r = fx.run_env(&["up", "alpha"], &[("CI_CGROUP_ROOT", &missing_cgroup)]);
    r.failed();
    assert!(r.stderr.contains("cgroup root"));

    let r = fx.run_env(
        &["up", "alpha", "--skip-cgroup-check"],
        &[("CI_CGROUP_ROOT", &missing_cgroup)],
    );
    r.ok();

    let r = fx.run(&["bogus"]);
    r.failed();
    assert!(r.stderr.contains("unknown command: bogus"));
}

#[test]
fn cli_update_project_sends_repo_path_and_has_no_drift_warning() {
    let fx = Fixture::new("ah-e2e-repo");
    let root = &fx.root;
    let repo = root.join("repo").to_string_lossy().into_owned();
    let repo2 = root.join("repo2").to_string_lossy().into_owned();
    fx.run(&["add", "alpha", "--repo", &repo]).ok();
    fx.run(&["up", "alpha"]).ok();
    fx.run(&["add", "alpha", "--repo", &repo2, "--force"]).ok();
    let r = fx.run(&["up", "alpha"]);
    r.ok();
    assert!(!r.stdout.contains("cannot change repo_path"));
    assert!(!r.stderr.contains("cannot change repo_path"));
    let projects = fx.projects();
    assert_eq!(projects[0]["repo_path"].as_str(), Some(repo2.as_str()));
    let updates: Vec<serde_json::Value> = fx
        .calls()
        .iter()
        .filter_map(|c| {
            let a = c["args"].as_array()?;
            let idx = a.iter().position(|x| x == "call-tool")?;
            if a.get(idx + 2)?.as_str()? != "update_project" {
                return None;
            }
            let payload = a.get(idx + 4)?.as_str()?;
            Some(serde_json::from_str(payload).unwrap())
        })
        .collect();
    assert!(!updates.is_empty());
    assert!(updates.iter().all(|p| p.get("repo_path").is_some()));
    assert_eq!(
        updates.last().unwrap()["repo_path"].as_str(),
        Some(repo2.as_str())
    );
}

#[test]
fn cli_up_with_repo_and_init_help_errors() {
    let fx = Fixture::new("ah-e2e-misc");
    let root = &fx.root;
    let repo = root.join("repo").to_string_lossy().into_owned();

    let r = fx.run(&["init"]);
    r.ok();
    assert!(r
        .stdout
        .contains("Projects directory ready: deploy/projects"));
    assert_eq!(
        fs::metadata(root.join("deploy/projects")).unwrap().mode() & 0o777,
        0o700
    );

    let r = fx.run(&["up", "gamma", "--repo", &repo]);
    r.ok();
    let config = fs::read_to_string(root.join("deploy/projects/gamma/project.toml")).unwrap();
    assert!(config.contains("repo_path ="));
    assert_eq!(fx.projects().len(), 1);
    assert_eq!(fx.projects()[0]["project_id"].as_str(), Some("gamma"));

    let r = fx.run(&["help"]);
    r.ok();
    assert!(r.stdout.contains("Usage: deploy/ah <command> [options]"));
    let r = fx.run(&[]);
    r.ok();

    let r = fx.run(&["up"]);
    r.failed();
    assert!(r.stderr.contains("usage: deploy/ah up"));
    let r = fx.run(&["up", "missing"]);
    r.failed();
    assert!(r.stderr.contains("project missing is not configured"));
    let r = fx.run(&["add", "Bad", "--repo", &repo]);
    r.failed();
    assert!(r.stderr.contains("project_id must match"));
    let r = fx.run(&["add", "bad", "--repo", "/does/not/exist"]);
    r.ok();
    assert!(r.stdout.contains("does not exist yet"));

    let r = fx.run(&["status", "--json"]);
    r.ok();
    let st: serde_json::Value = serde_json::from_str(r.stdout.trim()).unwrap();
    assert!(st.get("projects").is_none() || st["active"].as_str() == Some("gamma"));
}

fn repo_config(root: &TempDir, id: &str) -> Config {
    load_project_config(
        &root
            .join(&format!("deploy/projects/{}", id))
            .to_string_lossy(),
    )
    .expect("load project config")
}

fn assert_no_secret_leak(run: &CliRun, env_path: &Path) {
    let text = fs::read_to_string(env_path).expect("read env file");
    let values = parse_env_text(&text).expect("parse env file");
    for key in [
        "MODEL_PROXY_ADMIN_TOKEN",
        "CONSOLE_ACCESS_TOKEN",
        "WORKER_MODEL_PROXY_TOKEN",
        "REVIEWER_MODEL_PROXY_TOKEN",
        "PM_MODEL_PROXY_TOKEN",
        "MODEL_PROXY_PROJECT_TOKEN",
        "WORKER_DB_PASSWORD",
        "WORKER_TOKEN",
        "VALIDATOR_TOKEN",
        "REVIEWER_TOKEN",
        "PM_TOKEN",
        "OWNER_TOKEN",
        "CONSOLE_WORKSPACE_TOKEN",
        "ORCHESTRATOR_ADMIN_TOKEN",
    ] {
        if let Some(secret) = values.get(key) {
            if secret.len() >= 8 {
                assert!(
                    !run.stdout.contains(secret),
                    "secret {} leaked to stdout: {}",
                    key,
                    run.stdout
                );
                assert!(
                    !run.stderr.contains(secret),
                    "secret {} leaked to stderr: {}",
                    key,
                    run.stderr
                );
            }
        }
    }
    if let Some(raw) = values.get("MODEL_PROXY_PROJECTS") {
        let map: serde_json::Value = serde_json::from_str(raw).expect("parse project map");
        if let Some(projects) = map.as_object() {
            for (project, policy) in projects {
                if let Some(secret) = policy.get("token").and_then(|v| v.as_str()) {
                    if secret.len() >= 8 {
                        assert!(
                            !run.stdout.contains(secret),
                            "project token for {} leaked to stdout",
                            project
                        );
                        assert!(
                            !run.stderr.contains(secret),
                            "project token for {} leaked to stderr",
                            project
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn cli_github_repo_urls_and_flag_validation() {
    let fx = Fixture::new("ah-cli-repo-url");
    let cases = [
        ("gh-https", "https://github.com/owner/repo"),
        ("gh-git", "https://github.com/owner/repo.git"),
        ("gh-http-slash", "http://github.com/owner/repo/"),
        ("gh-ssh", "git@github.com:owner/repo.git"),
    ];
    for (id, url) in cases {
        let r = fx.run(&["add", id, "--repo", url]);
        r.ok();
        assert!(r.stdout.contains("(GitHub owner/repo)"));
        let cfg = repo_config(&fx.root, id);
        assert_eq!(cfg.repo_path, format!("/data/workspace/repos/{}", id));
        assert_eq!(cfg.github_repo, "owner/repo");
    }
    let r = fx.run(&[
        "add",
        "gh-match",
        "--repo",
        "https://github.com/owner/repo",
        "--github",
        "owner/repo",
    ]);
    r.ok();
    assert_eq!(repo_config(&fx.root, "gh-match").github_repo, "owner/repo");
    let r = fx.run(&[
        "add",
        "gh-mismatch",
        "--repo",
        "https://github.com/owner/repo",
        "--github",
        "other/repo",
    ]);
    r.failed();
    assert!(r.stderr.contains("--github does not match --repo URL"));
    assert!(!fx.root.join("deploy/projects/gh-mismatch").exists());
}

#[test]
fn cli_repo_url_rejections_local_github_and_unsafe_sync_paths() {
    let fx = Fixture::new("ah-cli-local");
    let root = &fx.root;
    let repo = root.join("repo").to_string_lossy().into_owned();

    let bad_urls = [
        "https://gitlab.com/a/b",
        "ssh://git@github.com/owner/repo.git",
        "ftp://github.com/owner/repo",
        "git@gitlab.com:owner/repo.git",
        "https://github.com/owner/repo/extra",
        "https://github.com/owner",
        "https://github.com/owner/bad$name",
        "https://github.com/bad owner/repo",
    ];
    for (idx, url) in bad_urls.iter().enumerate() {
        let id = format!("gh-bad-{}", idx);
        let r = fx.run(&["add", &id, "--repo", url]);
        r.failed();
        assert!(
            r.stderr
                .contains("only local paths and GitHub HTTPS/SSH links are supported"),
            "url: {} stderr: {}",
            url,
            r.stderr
        );
        assert!(!root.join(&format!("deploy/projects/{}", id)).exists());
    }
    let r = fx.run(&["add", "gh-repo-missing"]);
    r.failed();
    assert!(r.stderr.contains("--repo is required"));

    let r = fx.run(&["add", "localgh", "--repo", &repo, "--github", "owner/repo"]);
    r.ok();
    let cfg = repo_config(root, "localgh");
    assert_eq!(cfg.repo_path, repo);
    assert_eq!(cfg.github_repo, "owner/repo");

    for bad in ["bad", "a/b/c", "owner/"] {
        let r = fx.run(&["add", "badgh", "--repo", &repo, "--github", bad]);
        r.failed();
        assert!(
            r.stderr.contains("github_repo must use owner/repo format"),
            "bad {} stderr {}",
            bad,
            r.stderr
        );
    }
    assert!(!root.join("deploy/projects/badgh").exists());

    for (id, name) in [("colon", "repo:colon"), ("comma", "repo,comma")] {
        let dir = root.join(name);
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join("Dockerfile"), "FROM scratch\n").unwrap();
        let dir_s = dir.to_string_lossy().into_owned();
        fx.run(&["add", id, "--repo", &dir_s]).ok();
        let r = fx.run(&["up", id]);
        r.failed();
        assert!(
            r.stderr.contains(
                "repo_path containing ':' or ',' is not supported for local repository sync"
            ),
            "stderr: {}",
            r.stderr
        );
        assert!(!root.join("deploy/projects/.active").exists());
    }
}

#[test]
fn cli_add_profile_features_and_resource_overrides() {
    let fx = Fixture::new("ah-cli-add-options");
    let root = &fx.root;
    let repo = root.join("repo").to_string_lossy().into_owned();

    fx.run(&["add", "coredef", "--repo", &repo]).ok();
    let cfg = repo_config(root, "coredef");
    assert_eq!(cfg.profile, "core");
    assert!(!cfg.features.database);
    assert!(!cfg.features.visual);
    assert_eq!(cfg.memory_total, 2880);
    assert_eq!(cfg.resources.get("orchestrator").unwrap().cpus, "1.000");
    assert!(cfg.resources.get("worker-db").is_none());

    fx.run(&["add", "sampledef", "--repo", &repo, "--profile", "sample"])
        .ok();
    let cfg = repo_config(root, "sampledef");
    assert_eq!(cfg.profile, "sample");
    assert!(cfg.features.database);
    assert!(cfg.features.visual);
    assert_eq!(cfg.memory_total, 3136);
    assert_eq!(cfg.resources.get("worker-db").unwrap().memory_mib, 256);

    fx.run(&[
        "add",
        "dbfeat",
        "--repo",
        &repo,
        "--profile",
        "core",
        "--database",
    ])
    .ok();
    let cfg = repo_config(root, "dbfeat");
    assert!(cfg.features.database);
    assert!(!cfg.features.visual);
    assert!(cfg.resources.get("worker-db").is_some());

    fx.run(&[
        "add",
        "visfeat",
        "--repo",
        &repo,
        "--no-database",
        "--visual",
    ])
    .ok();
    let cfg = repo_config(root, "visfeat");
    assert!(!cfg.features.database);
    assert!(cfg.features.visual);

    let r = fx.run(&[
        "add",
        "mutdb",
        "--repo",
        &repo,
        "--database",
        "--no-database",
    ]);
    r.failed();
    assert!(r
        .stderr
        .contains("--database and --no-database are mutually exclusive"));
    let r = fx.run(&["add", "mutvis", "--repo", &repo, "--visual", "--no-visual"]);
    r.failed();
    assert!(r
        .stderr
        .contains("--visual and --no-visual are mutually exclusive"));
    let r = fx.run(&["add", "badprof", "--repo", &repo, "--profile", "enterprise"]);
    r.failed();
    assert!(r.stderr.contains("profile must be one of: core, sample"));
    let r = fx.run(&[
        "add",
        "sampledb",
        "--repo",
        &repo,
        "--profile",
        "sample",
        "--no-database",
    ]);
    r.failed();
    assert!(r
        .stderr
        .contains("sample profile requires features.database = true and features.visual = true"));
    let r = fx.run(&[
        "add",
        "samplevis",
        "--repo",
        &repo,
        "--profile",
        "sample",
        "--no-visual",
    ]);
    r.failed();
    assert!(r
        .stderr
        .contains("sample profile requires features.database = true"));
}

#[test]
fn cli_add_resource_overrides_and_validation() {
    let fx = Fixture::new("ah-cli-resources");
    let root = &fx.root;
    let repo = root.join("repo").to_string_lossy().into_owned();

    let r = fx.run(&[
        "add",
        "res",
        "--repo",
        &repo,
        "--memory",
        "worker=896,validator=512",
        "--cpus",
        "orchestrator=1.5,worker=1.25",
        "--pids",
        "worker=300,pm=32",
    ]);
    r.ok();
    let cfg = repo_config(root, "res");
    assert_eq!(cfg.resources.get("worker").unwrap().memory_mib, 896);
    assert_eq!(cfg.resources.get("validator").unwrap().memory_mib, 512);
    assert_eq!(cfg.resources.get("orchestrator").unwrap().cpus, "1.500");
    assert_eq!(cfg.resources.get("worker").unwrap().cpus, "1.250");
    assert_eq!(cfg.resources.get("worker").unwrap().pids, 300);
    assert_eq!(cfg.resources.get("pm").unwrap().pids, 32);
    assert_eq!(cfg.memory_total, 512 + 192 + 896 + 512 + 128 + 128 + 128);
    let toml_text = fs::read_to_string(root.join("deploy/projects/res/project.toml")).unwrap();
    assert!(
        toml_text.contains("[resources.worker]\nmemory_mib = 896\ncpus = \"1.250\"\npids = 300\n")
    );

    fx.run(&[
        "add",
        "sres",
        "--repo",
        &repo,
        "--profile",
        "sample",
        "--memory",
        "worker-db=384",
        "--cpus",
        "worker-db=1.25",
        "--pids",
        "worker-db=200",
    ])
    .ok();
    let cfg = repo_config(root, "sres");
    let db = cfg.resources.get("worker-db").unwrap();
    assert_eq!(
        (db.memory_mib, db.cpus.as_str(), db.pids),
        (384, "1.250", 200)
    );

    let bad = |args: &[&str], needle: &str| {
        let r = fx.run(args);
        r.failed();
        assert!(
            r.stderr.contains(needle),
            "args {:?}: expected {:?}, stderr {}",
            args,
            needle,
            r.stderr
        );
    };
    bad(
        &["add", "badopt", "--repo", &repo, "--memory", "nope=100"],
        "unknown resource service nope",
    );
    bad(
        &[
            "add",
            "badopt",
            "--repo",
            &repo,
            "--memory",
            "worker-db=300",
        ],
        "unknown resource service worker-db",
    );
    bad(
        &["add", "badopt", "--repo", &repo, "--memory", "worker=abc"],
        "--memory worker expects an integer MiB",
    );
    bad(
        &["add", "badopt", "--repo", &repo, "--memory", "worker=16"],
        "resources.worker.memory_mib must be an integer between 32 and 65536",
    );
    bad(
        &["add", "badopt", "--repo", &repo, "--pids", "worker=abc"],
        "--pids worker expects an integer",
    );
    bad(
        &["add", "badopt", "--repo", &repo, "--pids", "worker=4"],
        "resources.worker.pids must be an integer between 16 and 65536",
    );
    bad(
        &["add", "badopt", "--repo", &repo, "--cpus", "worker=abc"],
        "resources.worker.cpus must be a positive decimal with up to 3 places",
    );
    bad(
        &["add", "badopt", "--repo", &repo, "--cpus", "worker=0"],
        "resources.worker.cpus must be > 0 and <= 16",
    );
    bad(
        &["add", "badopt", "--repo", &repo, "--memory", "worker"],
        "--memory expects SERVICE=VALUE",
    );
    assert!(!root.join("deploy/projects/badopt").exists());
}

#[test]
fn cli_add_setup_env_file_force_and_option_errors() {
    let fx = Fixture::new("ah-cli-setup");
    let root = &fx.root;
    let repo = root.join("repo").to_string_lossy().into_owned();
    let repo2 = root.join("repo2").to_string_lossy().into_owned();
    let missing = root.join("missing-repo").to_string_lossy().into_owned();

    let r = fx.run(&[
        "add",
        "custom",
        "--repo",
        &missing,
        "--dockerfile",
        "Dockerfile",
        "--compose-file",
        "compose.yaml",
        "--manifest",
        ".agentic-heaven/stack.json",
        "--env-file",
        "custom.env",
    ]);
    r.ok();
    let cfg = repo_config(root, "custom");
    assert_eq!(cfg.setup.dockerfile, "Dockerfile");
    assert_eq!(cfg.setup.compose_file, "compose.yaml");
    assert_eq!(cfg.setup.manifest, ".agentic-heaven/stack.json");
    assert_eq!(cfg.env_file, "custom.env");
    let env_path = root.join("deploy/projects/custom/custom.env");
    assert_eq!(fs::metadata(&env_path).unwrap().mode() & 0o777, 0o600);
    let toml_text = fs::read_to_string(root.join("deploy/projects/custom/project.toml")).unwrap();
    assert!(toml_text.contains("env_file = \"custom.env\""));
    assert!(!root.join("deploy/projects/custom/.env").exists());

    fx.run(&["add", "forcep", "--repo", &repo]).ok();
    let env_path = root.join("deploy/projects/forcep/.env");
    let before = fs::read_to_string(&env_path).unwrap();
    let r = fx.run(&["add", "forcep", "--repo", &repo2]);
    r.failed();
    assert!(r
        .stderr
        .contains("already exists; use --force to rewrite project.toml"));
    assert_eq!(repo_config(root, "forcep").repo_path, repo);
    let r = fx.run(&["add", "forcep", "--repo", &repo2, "--force"]);
    r.ok();
    assert_eq!(repo_config(root, "forcep").repo_path, repo2);
    assert_eq!(fs::read_to_string(&env_path).unwrap(), before);

    let bad = |args: &[&str], needle: &str| {
        let r = fx.run(args);
        r.failed();
        assert!(
            r.stderr.contains(needle),
            "args {:?}: expected {:?}, stderr {}",
            args,
            needle,
            r.stderr
        );
    };
    bad(
        &[
            "add",
            "badset",
            "--repo",
            &repo,
            "--dockerfile",
            "docker/Dockerfile",
        ],
        "setup.dockerfile must be the root Dockerfile or empty",
    );
    bad(
        &["add", "badset", "--repo", &repo, "--compose-file", "other.yml"],
        "setup.compose_file must be one of: docker-compose.yml, docker-compose.yaml, compose.yml, compose.yaml",
    );
    bad(
        &["add", "badset", "--repo", &repo, "--manifest", "other.json"],
        "setup.manifest must be .agentic-heaven/stack.json or empty",
    );
    let empty_repo = root.join("empty-repo");
    fs::create_dir_all(&empty_repo).unwrap();
    let empty_repo_s = empty_repo.to_string_lossy().into_owned();
    bad(
        &[
            "add",
            "badset",
            "--repo",
            &empty_repo_s,
            "--manifest",
            ".agentic-heaven/stack.json",
        ],
        "setup.manifest requires setup.dockerfile or setup.compose_file",
    );
    bad(
        &[
            "add",
            "badset",
            "--repo",
            &repo,
            "--manifest",
            ".agentic-heaven/stack.json",
        ],
        "setup.manifest declares .agentic-heaven/stack.json, which is missing",
    );
    bad(
        &["add", "badset", "--repo", &repo, "--env-file", "../escape"],
        "env_file must be a plain file name next to project.toml",
    );
    bad(
        &["add", "badset", "--repo", &repo, "--env-file", "."],
        "env_file must be a plain file name next to project.toml",
    );
    bad(
        &["add", "badset", "--repo", &repo, "--bogus"],
        "unknown option --bogus",
    );
    bad(
        &["add", "badset", "--repo", &repo, "--repo", &repo2],
        "--repo was provided more than once",
    );
    bad(
        &["add", "badset", "--force=1", "--repo", &repo],
        "--force does not accept a value",
    );
    bad(&["add", "badset", "--repo"], "--repo requires a value");
    bad(
        &["add", "badset", "--repo", &repo, "--profile"],
        "--profile requires a value",
    );
    bad(
        &["add", "--repo", &repo],
        "usage: deploy/ah add <project_id> --repo <path-or-github-url> [options]",
    );
    bad(
        &["add", "badset", "extra", "--repo", &repo],
        "usage: deploy/ah add <project_id> --repo <path-or-github-url> [options]",
    );
    assert!(!root.join("deploy/projects/badset").exists());
}

#[test]
fn cli_add_is_atomic_when_env_validation_or_commit_fails() {
    let fx = Fixture::new("ah-cli-add-atomic");
    let root = &fx.root;
    let repo = root.join("repo").to_string_lossy().into_owned();
    let repo2 = root.join("repo2").to_string_lossy().into_owned();
    fx.run(&["add", "alpha", "--repo", &repo]).ok();
    let dir = root.join("deploy/projects/alpha");
    let config_before = fs::read_to_string(dir.join("project.toml")).unwrap();
    let env_path = dir.join(".env");
    let leftovers = |dir: &Path| -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                if name.contains(".tmp-") || name.contains(".rollback-") {
                    Some(name)
                } else {
                    None
                }
            })
            .collect()
    };

    fs::write(&env_path, "not a valid env line\n").unwrap();
    let r = fx.run(&["add", "alpha", "--repo", &repo2, "--force"]);
    r.failed();
    assert!(r.stderr.contains("invalid .env line"), "{}", r.stderr);
    assert_eq!(
        fs::read_to_string(dir.join("project.toml")).unwrap(),
        config_before
    );
    assert_eq!(
        fs::read_to_string(&env_path).unwrap(),
        "not a valid env line\n"
    );
    assert_eq!(repo_config(root, "alpha").repo_path, repo);
    assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));

    fs::remove_file(&env_path).unwrap();
    let target = root.join("env-target");
    fs::write(&target, "KEEP=1\n").unwrap();
    std::os::unix::fs::symlink(&target, &env_path).unwrap();
    let r = fx.run(&["add", "alpha", "--repo", &repo2, "--force"]);
    r.failed();
    assert!(
        r.stderr.contains(".env must be a regular file"),
        "{}",
        r.stderr
    );
    assert_eq!(
        fs::read_to_string(dir.join("project.toml")).unwrap(),
        config_before
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "KEEP=1\n");
    assert!(fs::symlink_metadata(&env_path)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
    fs::remove_file(&env_path).unwrap();

    let long_name = format!("{}.env", "a".repeat(250));
    let r = fx.run(&[
        "add",
        "alpha",
        "--repo",
        &repo2,
        "--force",
        "--env-file",
        &long_name,
    ]);
    r.failed();
    assert!(r.stderr.contains("cannot write"), "{}", r.stderr);
    assert_eq!(
        fs::read_to_string(dir.join("project.toml")).unwrap(),
        config_before
    );
    assert!(!dir.join(&long_name).exists());
    assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));

    let r = fx.run(&["add", "fresh", "--repo", &repo, "--env-file", &long_name]);
    r.failed();
    assert!(r.stderr.contains("cannot write"), "{}", r.stderr);
    assert!(!root.join("deploy/projects/fresh").exists());

    fs::remove_file(dir.join("project.toml")).unwrap();
    fs::create_dir(dir.join("project.toml")).unwrap();
    let r = fx.run(&["add", "alpha", "--repo", &repo2, "--force"]);
    r.failed();
    assert!(r.stderr.contains("cannot write"), "{}", r.stderr);
    assert!(dir.join("project.toml").is_dir());
    assert!(!env_path.exists());
    assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));

    // A pre-existing .env with non-default mode and non-normalized trailing
    // bytes must be restored exactly when the project.toml rename fails.
    let original_env = b"KEEP=1\n\nTRAILING=value";
    fs::write(&env_path, original_env).unwrap();
    fs::set_permissions(&env_path, fs::Permissions::from_mode(0o640)).unwrap();
    let r = fx.run(&["add", "alpha", "--repo", &repo2, "--force"]);
    r.failed();
    assert!(r.stderr.contains("cannot write"), "{}", r.stderr);
    assert!(dir.join("project.toml").is_dir());
    assert_eq!(fs::read(&env_path).unwrap(), original_env);
    assert_eq!(
        fs::metadata(&env_path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
}

#[test]
fn cli_config_toml_list_status_text_and_down_volumes() {
    let fx = Fixture::new("ah-cli-inspect");
    let root = &fx.root;
    let repo = root.join("repo").to_string_lossy().into_owned();

    let r = fx.run(&["list"]);
    r.ok();
    assert!(r.stdout.contains("No projects configured"));

    let r = fx.run(&["status"]);
    r.ok();
    assert_eq!(r.stdout.trim(), "No active project. Run: deploy/ah list");
    let r = fx.run(&["down"]);
    r.failed();
    assert!(r.stderr.contains("no active project"));

    fx.run(&["add", "alpha", "--repo", &repo]).ok();
    fx.run(&["add", "beta", "--repo", &repo, "--profile", "sample"])
        .ok();

    let r = fx.run(&["config", "beta", "--toml"]);
    r.ok();
    let parsed = parse_toml(&r.stdout).expect("config --toml output parses");
    let cfg = normalize_config(&parsed).expect("config --toml output normalizes");
    assert_eq!(cfg.project_id, "beta");
    assert_eq!(cfg.profile, "sample");
    assert!(cfg.features.database && cfg.features.visual);
    assert_eq!(cfg.memory_total, 3136);
    assert_eq!(cfg.resources.get("worker-db").unwrap().memory_mib, 256);

    let r = fx.run(&["config", "beta"]);
    r.ok();
    assert!(r.stdout.contains("project: beta"));
    assert!(r
        .stdout
        .contains("profile=sample; database=true; visual=true; memory=3136 MiB"));
    assert!(r.stdout.contains("compose: "));
    assert!(r.stdout.contains("features/database.yml"));
    assert!(r.stdout.contains("features/visual.yml"));

    let r = fx.run(&["up", "beta"]);
    r.ok();
    let r = fx.run(&["list"]);
    r.ok();
    assert!(r
        .stdout
        .contains("* beta  profile=sample db=true visual=true mem=3136MiB"));
    assert!(r
        .stdout
        .contains("  alpha  profile=core db=false visual=false mem=2880MiB"));

    let r = fx.run(&["status"]);
    r.ok();
    assert!(r.stdout.contains("active: beta"));
    assert!(r
        .stdout
        .contains("project: beta (stack ah-beta, profile=sample, memory=3136 MiB)"));
    assert!(r.stdout.contains("NAME STATUS"));

    let r = fx.run(&["status", "alpha"]);
    r.ok();
    assert!(r.stdout.contains("active: beta"));
    assert!(r
        .stdout
        .contains("project: alpha (stack ah-alpha, profile=core, memory=2880 MiB)"));

    let r = fx.run(&["down", "beta", "--volumes"]);
    r.ok();
    assert!(r
        .stdout
        .contains("Stopped project beta stack (ah-beta) and removed volumes"));
    assert!(!root.join("deploy/projects/.active").exists());
    let down_call = fx
        .calls()
        .iter()
        .rev()
        .find(|c| c["args"].as_array().unwrap().iter().any(|a| a == "down"))
        .unwrap()
        .clone();
    let args: Vec<&str> = down_call["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    let down_pos = args.iter().position(|a| *a == "down").unwrap();
    assert_eq!(
        &args[down_pos..],
        &["down", "-t", "1", "--remove-orphans", "-v"]
    );

    fx.run(&["up", "alpha"]).ok();
    let r = fx.run(&["down"]);
    r.ok();
    assert!(r.stdout.contains("; volumes preserved"));
    let down_call = fx
        .calls()
        .iter()
        .rev()
        .find(|c| c["args"].as_array().unwrap().iter().any(|a| a == "down"))
        .unwrap()
        .clone();
    let args: Vec<&str> = down_call["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert!(!args.contains(&"-v"));
}

#[test]
fn cli_switch_with_repo_build_and_invalid_ids_and_symlinks() {
    let fx = Fixture::new("ah-cli-switch");
    let root = &fx.root;
    let repo = root.join("repo").to_string_lossy().into_owned();
    let repo2 = root.join("repo2").to_string_lossy().into_owned();

    for (args, needle) in [
        (vec!["add", "Bad", "--repo", &repo], "project_id must match"),
        (vec!["up", "Bad"], "project_id must match"),
        (vec!["switch", "Bad"], "project_id must match"),
        (vec!["down", "Bad"], "project_id must match"),
        (vec!["status", "Bad"], "project_id must match"),
        (vec!["config", "Bad"], "project_id must match"),
        (vec!["config", "alpha", "--bogus"], "unknown option --bogus"),
        (vec!["list", "extra"], "usage: deploy/ah list [--json]"),
        (vec!["switch"], "usage: deploy/ah switch"),
        (vec!["config"], "usage: deploy/ah config"),
        (vec!["status", "a", "b"], "usage: deploy/ah status"),
        (vec!["down", "a", "b"], "usage: deploy/ah down"),
    ] {
        let r = fx.run(&args);
        r.failed();
        assert!(
            r.stderr.contains(needle),
            "args {:?}: expected {:?}, stderr {}",
            args,
            needle,
            r.stderr
        );
    }

    fx.run(&["add", "alpha", "--repo", &repo]).ok();
    fx.run(&["up", "alpha"]).ok();
    let r = fx.run(&["switch", "beta"]);
    r.failed();
    assert!(r.stderr.contains("project beta is not configured"));
    let r = fx.run(&["switch", "beta", "--repo", &repo2, "--build"]);
    r.ok();
    assert_eq!(
        fs::read_to_string(root.join("deploy/projects/.active"))
            .unwrap()
            .trim(),
        "beta"
    );
    let cfg = repo_config(root, "beta");
    assert_eq!(cfg.repo_path, repo2);
    let calls = fx.calls();
    assert!(calls
        .iter()
        .any(|c| c["args"].as_array().unwrap().iter().any(|a| a == "build")));
    let last_up = calls
        .iter()
        .rev()
        .find(|c| c["args"].as_array().unwrap().iter().any(|a| a == "up"))
        .unwrap();
    let args: Vec<&str> = last_up["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    let up_pos = args.iter().position(|a| *a == "up").unwrap();
    assert_eq!(&args[up_pos..], &["up", "-d", "--wait"]);
    assert_eq!(
        calls
            .iter()
            .filter(|c| c["args"].as_array().unwrap().iter().any(|a| a == "down"))
            .count(),
        1
    );

    let project = root.join("deploy/projects/beta");
    let outside = root.join("outside-beta");
    fs::rename(&project, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &project).unwrap();
    let r = fx.run(&["config", "beta"]);
    r.failed();
    assert!(r.stderr.contains("project directory"));
    assert!(r.stderr.contains("must be a real directory"));
    fs::remove_file(&project).unwrap();
    fs::rename(&outside, &project).unwrap();

    let env_path = project.join(".env");
    let outside_env = root.join("outside.env");
    fs::rename(&env_path, &outside_env).unwrap();
    std::os::unix::fs::symlink(&outside_env, &env_path).unwrap();
    let r = fx.run(&["down", "beta"]);
    r.failed();
    assert!(
        r.stderr.contains("must be a regular file"),
        "stderr: {}",
        r.stderr
    );
    let r = fx.run(&["config", "beta"]);
    r.ok();
    assert!(r.stdout.contains("env note:"));
    assert!(r.stdout.contains("must be a regular file"));
    let r = fx.run(&["status", "beta"]);
    r.ok();
    assert!(r.stdout.contains("warning:"));
    assert!(r.stdout.contains("must be a regular file"));
    assert_eq!(
        fs::read_to_string(root.join("deploy/projects/.active"))
            .unwrap()
            .trim(),
        "beta"
    );
}

fn json_as_i64(value: &serde_json::Value) -> i64 {
    if let Some(n) = value.as_i64() {
        return n;
    }
    if let Some(s) = value.as_str() {
        if let Ok(n) = s.parse::<i64>() {
            return n;
        }
    }
    panic!("expected integer JSON value, got {:?}", value);
}

fn json_as_f64(value: &serde_json::Value) -> f64 {
    if let Some(n) = value.as_f64() {
        return n;
    }
    if let Some(s) = value.as_str() {
        if let Ok(n) = s.parse::<f64>() {
            return n;
        }
    }
    panic!("expected decimal JSON value, got {:?}", value);
}

fn run_ah_at(root: &TempDir, path: &str, args: &[&str]) -> CliRun {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_ah"));
    cmd.args(args)
        .current_dir(root.path())
        .env_clear()
        .env("AH_ROOT", root.str())
        .env("PATH", path)
        .env("HOME", root.str());
    let output = cmd.output().expect("run ah binary");
    CliRun {
        code: output.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn cli_generated_projects_validate_with_real_docker_compose() {
    let version = std::process::Command::new("docker")
        .args(["compose", "version"])
        .output()
        .expect("host must provide real docker compose (docker compose version failed to start)");
    assert!(
        version.status.success(),
        "host must provide real docker compose: {}",
        String::from_utf8_lossy(&version.stderr)
    );

    let root = TempDir::new("ah-real-compose");
    let temp_bin = root.join("bin");
    fs::create_dir_all(&temp_bin).unwrap();
    let path = format!(
        "{}:{}",
        temp_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let real_path = std::env::var("PATH").unwrap_or_default();
    for name in ["core-repo", "sample-repo"] {
        let repo = root.join(name);
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join("Dockerfile"), "FROM scratch\n").unwrap();
    }
    let core_repo = root.join("core-repo").to_string_lossy().into_owned();
    let sample_repo = root.join("sample-repo").to_string_lossy().into_owned();

    let core_add = run_ah_at(
        &root,
        &path,
        &[
            "add",
            "core",
            "--repo",
            &core_repo,
            "--memory",
            "worker=896",
            "--cpus",
            "worker=1.25",
            "--pids",
            "worker=300",
        ],
    );
    core_add.ok();
    let core_cfg = repo_config(&root, "core");
    assert_eq!(core_cfg.profile, "core");
    assert!(!core_cfg.features.database);
    assert_eq!(core_cfg.resources.get("worker").unwrap().memory_mib, 896);
    assert_eq!(core_cfg.resources.get("worker").unwrap().cpus, "1.250");
    assert_eq!(core_cfg.resources.get("worker").unwrap().pids, 300);
    let core_env_file = root.join("deploy/projects/core/.env");
    assert_eq!(fs::metadata(&core_env_file).unwrap().mode() & 0o777, 0o600);
    assert_no_secret_leak(&core_add, &core_env_file);
    let core_env_text = fs::read_to_string(&core_env_file).unwrap();
    let core_env_values = parse_env_text(&core_env_text).unwrap();
    assert!(!core_env_values
        .get("CONSOLE_ACCESS_TOKEN")
        .unwrap_or(&String::new())
        .is_empty());
    assert!(!core_env_values.contains_key("WORKER_DB_PASSWORD"));

    let sample_add = run_ah_at(
        &root,
        &path,
        &[
            "add",
            "sample",
            "--repo",
            &sample_repo,
            "--profile",
            "sample",
        ],
    );
    sample_add.ok();
    let sample_cfg = repo_config(&root, "sample");
    assert_eq!(sample_cfg.profile, "sample");
    assert!(sample_cfg.features.database && sample_cfg.features.visual);
    let sample_env_file = root.join("deploy/projects/sample/.env");
    assert_eq!(
        fs::metadata(&sample_env_file).unwrap().mode() & 0o777,
        0o600
    );
    assert_no_secret_leak(&sample_add, &sample_env_file);
    let sample_env_text = fs::read_to_string(&sample_env_file).unwrap();
    let sample_env_values = parse_env_text(&sample_env_text).unwrap();
    for key in ["CONSOLE_ACCESS_TOKEN", "WORKER_DB_PASSWORD"] {
        assert!(
            sample_env_values
                .get(key)
                .map(|v| !v.is_empty())
                .unwrap_or(false),
            "sample .env must contain non-empty {}",
            key
        );
    }

    for args in [
        vec!["list"],
        vec!["config", "core"],
        vec!["config", "core", "--json"],
        vec!["config", "core", "--toml"],
        vec!["config", "sample"],
        vec!["config", "sample", "--json"],
        vec!["config", "sample", "--toml"],
    ] {
        let run = run_ah_at(&root, &path, &args);
        run.ok();
        assert_no_secret_leak(&run, &core_env_file);
        assert_no_secret_leak(&run, &sample_env_file);
        for output in [&run.stdout, &run.stderr] {
            for key in ["CONSOLE_ACCESS_TOKEN=", "WORKER_DB_PASSWORD="] {
                assert!(
                    !output.contains(key),
                    "CLI output must not include {} lines",
                    key
                );
            }
        }
    }

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("native crate sits inside repository root")
        .to_path_buf();
    let compose_yml = repo_root.join("deploy/docker-compose.yml");
    let database_yml = repo_root.join("deploy/features/database.yml");
    let visual_yml = repo_root.join("deploy/features/visual.yml");
    let env_example = repo_root.join("deploy/.env.example");
    for file in [&compose_yml, &database_yml, &visual_yml, &env_example] {
        assert!(
            file.is_file(),
            "missing repository compose fixture {}",
            file.display()
        );
    }

    let run_compose = |env_file: &Path,
                       project: &str,
                       features: &[&Path],
                       env_pairs: &[(String, String)]|
     -> (bool, String, String) {
        let mut cmd = std::process::Command::new("docker");
        cmd.current_dir(&repo_root)
            .arg("compose")
            .arg("--env-file")
            .arg(env_file)
            .arg("-p")
            .arg(project)
            .arg("-f")
            .arg(&compose_yml);
        for feature in features {
            cmd.arg("-f").arg(feature);
        }
        cmd.args(["config", "--format", "json"]);
        cmd.env_clear()
            .env("PATH", &real_path)
            .env("HOME", root.str());
        for (key, value) in env_pairs {
            cmd.env(key, value);
        }
        let output = cmd.output().expect("run real docker compose");
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };

    let core_dir = root.join("deploy/projects/core");
    let core_info = read_project_env(&core_dir.to_string_lossy(), &core_cfg).unwrap();
    let core_pairs = compose_env_for_project(&core_info.values, &core_cfg);
    assert!(core_pairs
        .iter()
        .any(|(k, v)| k == "AH_WORKER_MEM" && v == "896m"));
    assert!(core_pairs
        .iter()
        .any(|(k, v)| k == "AH_WORKER_CPUS" && v == "1.250"));
    assert!(core_pairs
        .iter()
        .any(|(k, v)| k == "AH_WORKER_PIDS" && v == "300"));
    assert!(!core_pairs.iter().any(|(k, _)| k == "AH_WORKER_DB_MEM"));

    let (ok, out, err) = run_compose(&core_env_file, "ah-core", &[], &core_pairs);
    assert!(ok, "docker compose config failed for core: {}", err);
    let core_rendered: serde_json::Value = serde_json::from_str(&out).expect("compose JSON");
    let core_services = core_rendered["services"].as_object().unwrap();
    let mut core_names: Vec<&str> = core_services.keys().map(String::as_str).collect();
    core_names.sort();
    assert_eq!(
        core_names,
        vec![
            "console",
            "model-proxy",
            "orchestrator",
            "pm",
            "reviewer",
            "validator",
            "worker"
        ]
    );

    let check_limits = |services: &serde_json::Map<String, serde_json::Value>,
                        name: &str,
                        mem_mib: i64,
                        cpus: f64,
                        pids: i64| {
        let service = &services[name];
        let expected_mem = mem_mib * 1024 * 1024;
        assert_eq!(
            json_as_i64(&service["mem_limit"]),
            expected_mem,
            "{} mem_limit",
            name
        );
        assert_eq!(
            json_as_i64(&service["memswap_limit"]),
            expected_mem,
            "{} memswap_limit",
            name
        );
        let actual_cpus = json_as_f64(&service["cpus"]);
        assert!(
            (actual_cpus - cpus).abs() < 1e-9,
            "{} cpus rendered {} expected {}",
            name,
            actual_cpus,
            cpus
        );
        assert_eq!(
            json_as_i64(&service["pids_limit"]),
            pids,
            "{} pids_limit",
            name
        );
    };

    check_limits(core_services, "orchestrator", 512, 1.0, 256);
    check_limits(core_services, "model-proxy", 192, 0.5, 128);
    check_limits(core_services, "worker", 896, 1.25, 300);
    check_limits(core_services, "validator", 768, 1.5, 512);
    check_limits(core_services, "reviewer", 128, 0.5, 64);
    check_limits(core_services, "pm", 128, 0.5, 64);
    check_limits(core_services, "console", 128, 0.5, 64);
    assert!(core_rendered["services"].get("worker-db").is_none());

    let sample_dir = root.join("deploy/projects/sample");
    let sample_info = read_project_env(&sample_dir.to_string_lossy(), &sample_cfg).unwrap();
    let sample_pairs = compose_env_for_project(&sample_info.values, &sample_cfg);
    assert!(sample_pairs
        .iter()
        .any(|(k, v)| k == "AH_WORKER_DB_MEM" && v == "256m"));
    assert!(sample_pairs
        .iter()
        .any(|(k, v)| k == "AH_WORKER_DB_PIDS" && v == "128"));
    let (ok, out, err) = run_compose(
        &sample_env_file,
        "ah-sample",
        &[&database_yml, &visual_yml],
        &sample_pairs,
    );
    assert!(ok, "docker compose config failed for sample: {}", err);
    let sample_rendered: serde_json::Value = serde_json::from_str(&out).expect("compose JSON");
    let sample_services = sample_rendered["services"].as_object().unwrap();
    let mut sample_names: Vec<&str> = sample_services.keys().map(String::as_str).collect();
    sample_names.sort();
    assert_eq!(
        sample_names,
        vec![
            "console",
            "model-proxy",
            "orchestrator",
            "pm",
            "reviewer",
            "validator",
            "worker",
            "worker-db"
        ]
    );
    check_limits(sample_services, "orchestrator", 512, 1.0, 256);
    check_limits(sample_services, "model-proxy", 192, 0.5, 128);
    check_limits(sample_services, "worker", 1024, 2.0, 512);
    check_limits(sample_services, "validator", 768, 1.5, 512);
    check_limits(sample_services, "reviewer", 128, 0.5, 64);
    check_limits(sample_services, "pm", 128, 0.5, 64);
    check_limits(sample_services, "console", 128, 0.5, 64);
    check_limits(sample_services, "worker-db", 256, 0.5, 128);
    let worker_env = sample_services["worker"]["environment"]
        .as_object()
        .unwrap();
    assert_eq!(
        worker_env.get("WORKER_DB_HOST").and_then(|v| v.as_str()),
        Some("worker-db")
    );
    assert_eq!(
        worker_env.get("DISPLAY").and_then(|v| v.as_str()),
        Some(":91")
    );

    let (ok, _out, err) = run_compose(&env_example, "ah-example", &[], &[]);
    assert!(
        !ok,
        "empty deploy/.env.example must fail closed on required variables"
    );
    assert!(
        err.contains("CONSOLE_ACCESS_TOKEN"),
        "expected missing CONSOLE_ACCESS_TOKEN, stderr: {}",
        err
    );
    assert!(
        err.to_lowercase().contains("required variable")
            && err.to_lowercase().contains("missing a value"),
        "expected docker compose missing-variable error, stderr: {}",
        err
    );

    let (ok, _out, err) = run_compose(&core_env_file, "ah-core-db", &[&database_yml], &core_pairs);
    assert!(
        !ok,
        "core .env without WORKER_DB_PASSWORD must fail when database.yml is merged"
    );
    assert!(
        err.contains("WORKER_DB_PASSWORD"),
        "expected missing WORKER_DB_PASSWORD, stderr: {}",
        err
    );
}
