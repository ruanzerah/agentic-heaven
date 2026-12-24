// Project config schema, fail-closed validation and Compose planning for the
// host-side Rust `deploy/ah` CLI. Non-secret setup lives in project.toml;
// secrets live in the referenced project-local `.env` (0600) and are never logged.

use crate::toml::{parse_toml, Value};
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

pub const COMPOSE_FILES: [&str; 4] = [
    "docker-compose.yml",
    "docker-compose.yaml",
    "compose.yml",
    "compose.yaml",
];
pub const MANIFEST_FILE: &str = ".agentic-heaven/stack.json";
pub const MAX_MEMORY_MIB: i64 = 4095;
pub const PROFILES: [&str; 2] = ["core", "sample"];
pub const PROJECT_SERVICES: [&str; 7] = [
    "orchestrator",
    "model-proxy",
    "worker",
    "validator",
    "reviewer",
    "pm",
    "console",
];
const TOP_KEYS: [&str; 16] = [
    "version",
    "project_id",
    "repo_path",
    "github_repo",
    "base_branch",
    "profile",
    "env_file",
    "required_approvals",
    "ticket_ready_mode",
    "human_approval_required",
    "auto_merge",
    "ci_cmd",
    "smoke_test_cmd",
    "setup",
    "features",
    "resources",
];
const SETUP_KEYS: [&str; 3] = ["dockerfile", "compose_file", "manifest"];
const FEATURE_KEYS: [&str; 2] = ["database", "visual"];
const RESOURCE_KEYS: [&str; 3] = ["memory_mib", "cpus", "pids"];
const SAFE_ENV_KEYS: [&str; 9] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
    "XDG_RUNTIME_DIR",
];

#[derive(Debug, Clone)]
pub struct ConfigError(pub String);

impl ConfigError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ConfigError {}

pub type Result<T> = std::result::Result<T, ConfigError>;

fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(ConfigError::new(message))
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Setup {
    pub dockerfile: String,
    pub compose_file: String,
    pub manifest: String,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Features {
    pub database: bool,
    pub visual: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Resource {
    pub memory_mib: i64,
    pub cpus: String,
    pub pids: i64,
    pub tmpfs_mib: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Resources {
    entries: Vec<(String, Resource)>,
}

impl Resources {
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Resource)> {
        self.entries.iter().map(|(k, v)| (k, v))
    }
    #[allow(dead_code)]
    pub fn get(&self, service: &str) -> Option<&Resource> {
        self.entries
            .iter()
            .find(|(k, _)| k == service)
            .map(|(_, v)| v)
    }
}

impl Serialize for Resources {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.entries.len()))?;
        for (k, v) in &self.entries {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Config {
    pub version: i64,
    pub project_id: String,
    pub repo_path: String,
    pub github_repo: String,
    pub base_branch: String,
    pub profile: String,
    pub env_file: String,
    pub required_approvals: i64,
    pub ticket_ready_mode: String,
    pub human_approval_required: bool,
    pub auto_merge: bool,
    pub ci_cmd: String,
    pub smoke_test_cmd: String,
    pub setup: Setup,
    pub features: Features,
    pub resources: Resources,
    #[serde(rename = "memoryTotal")]
    pub memory_total: i64,
}

pub fn is_project_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

pub fn is_github_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let owner = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("");
    if parts.next().is_some() || owner.is_empty() || name.is_empty() {
        return false;
    }
    let ok = |s: &str| {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    };
    ok(owner) && ok(name)
}

fn is_branch(value: &str) -> bool {
    let ok = !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'));
    ok && !value.contains("..") && !value.starts_with('/') && !value.ends_with('/')
}

fn is_env_file_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && value != "."
        && value != ".."
}

fn is_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_cpus_format(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() && i < 2 {
        i += 1;
    }
    if i == 0 || i > 2 {
        return false;
    }
    if i < bytes.len() && bytes[i].is_ascii_digit() {
        return false;
    }
    if i == bytes.len() {
        return true;
    }
    if bytes[i] != b'.' {
        return false;
    }
    i += 1;
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() && i - start < 3 {
        i += 1;
    }
    let count = i - start;
    if count == 0 || count > 3 {
        return false;
    }
    i == bytes.len() && !bytes[i..].iter().any(|b| b.is_ascii_digit())
}

pub fn js_string_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn check_string(value: &Value, label: &str, min: usize, max: usize) -> Result<String> {
    let s = match value {
        Value::String(s) => s,
        _ => return fail(format!("{} must be a string", label)),
    };
    let len = js_string_len(s);
    if len < min || len > max {
        return fail(format!(
            "{} length must be between {} and {}",
            label, min, max
        ));
    }
    Ok(s.clone())
}

fn normalize_cpus(value: &Value, label: &str) -> Result<String> {
    let s = match value {
        Value::String(s) => s,
        _ => return fail(format!("{} must be a string such as \"1.0\"", label)),
    };
    if !is_cpus_format(s) {
        return fail(format!(
            "{} must be a positive decimal with up to 3 places",
            label
        ));
    }
    let numeric: f64 = s.parse().unwrap_or(f64::NAN);
    if !numeric.is_finite() || numeric <= 0.0 || numeric > 16.0 {
        return fail(format!("{} must be > 0 and <= 16", label));
    }
    let (whole, frac) = match s.split_once('.') {
        Some((w, f)) => (w, f),
        None => (s.as_str(), ""),
    };
    let whole_num: u64 = whole.parse().unwrap_or(0);
    let mut frac_padded = String::from(frac);
    frac_padded.push_str("000");
    let frac3: String = frac_padded.chars().take(3).collect();
    Ok(format!("{}.{}", whole_num, frac3))
}

fn defaults_for(service: &str) -> Resource {
    match service {
        "orchestrator" => Resource {
            memory_mib: 512,
            cpus: "1.0".into(),
            pids: 256,
            tmpfs_mib: 32,
        },
        "model-proxy" => Resource {
            memory_mib: 192,
            cpus: "0.5".into(),
            pids: 128,
            tmpfs_mib: 0,
        },
        "worker-db" => Resource {
            memory_mib: 256,
            cpus: "0.5".into(),
            pids: 128,
            tmpfs_mib: 0,
        },
        "worker" => Resource {
            memory_mib: 1024,
            cpus: "2.0".into(),
            pids: 512,
            tmpfs_mib: 128,
        },
        "validator" => Resource {
            memory_mib: 768,
            cpus: "1.5".into(),
            pids: 512,
            tmpfs_mib: 256,
        },
        "reviewer" => Resource {
            memory_mib: 128,
            cpus: "0.5".into(),
            pids: 64,
            tmpfs_mib: 32,
        },
        "pm" => Resource {
            memory_mib: 128,
            cpus: "0.5".into(),
            pids: 64,
            tmpfs_mib: 32,
        },
        "console" => Resource {
            memory_mib: 128,
            cpus: "0.5".into(),
            pids: 64,
            tmpfs_mib: 16,
        },
        _ => Resource {
            memory_mib: 0,
            cpus: "0.5".into(),
            pids: 16,
            tmpfs_mib: 0,
        },
    }
}

fn as_table<'a>(value: &'a Value, label: &str) -> Result<&'a BTreeMap<String, Value>> {
    match value {
        Value::Table(t) => Ok(t),
        _ => fail(format!("{} must be a table", label)),
    }
}

fn assert_known_keys(table: &BTreeMap<String, Value>, allowed: &[&str], label: &str) -> Result<()> {
    for key in table.keys() {
        if !allowed.contains(&key.as_str()) {
            return fail(format!("unknown key {}.{}", label, key));
        }
    }
    Ok(())
}

fn required_string(
    table: &BTreeMap<String, Value>,
    key: &str,
    label: &str,
    min: usize,
    max: usize,
) -> Result<String> {
    match table.get(key) {
        Some(v) => check_string(v, label, min, max),
        None => fail(format!("{} must be a string", label)),
    }
}

pub fn normalize_config(raw: &Value) -> Result<Config> {
    let raw = as_table(raw, "config")?;
    assert_known_keys(raw, &TOP_KEYS, "config")?;
    if !matches!(raw.get("version"), Some(Value::Int(1))) {
        return fail("version must be 1");
    }
    let project_id = check_string(
        raw.get("project_id").unwrap_or(&Value::Bool(false)),
        "project_id",
        0,
        63,
    )?;
    if !is_project_id(&project_id) {
        return fail("project_id has invalid format");
    }
    let repo_path = required_string(raw, "repo_path", "repo_path", 1, 4096)?;
    let github_repo = match raw.get("github_repo") {
        None => String::new(),
        Some(v) => check_string(v, "github_repo", 0, 200)?,
    };
    if !github_repo.is_empty() && !is_github_repo(&github_repo) {
        return fail("github_repo must use owner/repo format");
    }
    let profile = match raw.get("profile") {
        None => "core".to_string(),
        Some(Value::String(s)) if PROFILES.contains(&s.as_str()) => s.clone(),
        Some(_) => return fail("profile must be one of: core, sample"),
    };
    let base_branch = match raw.get("base_branch") {
        None => "main".to_string(),
        Some(v) => check_string(v, "base_branch", 0, 128)?,
    };
    if !is_branch(&base_branch) {
        return fail("base_branch has invalid format");
    }
    let env_file = match raw.get("env_file") {
        None => ".env".to_string(),
        Some(v) => check_string(v, "env_file", 1, 255)?,
    };
    if !is_env_file_name(&env_file) {
        return fail("env_file must be a plain file name next to project.toml");
    }
    let required_approvals = match raw.get("required_approvals") {
        None => 1,
        Some(Value::Int(n)) if (1..=5).contains(n) => *n,
        Some(_) => return fail("required_approvals must be an integer between 1 and 5"),
    };
    let ticket_ready_mode = match raw.get("ticket_ready_mode") {
        None => "auto".to_string(),
        Some(Value::String(s)) if s == "auto" || s == "manual" => s.clone(),
        Some(_) => return fail("ticket_ready_mode must be auto or manual"),
    };
    let human_approval_required = match raw.get("human_approval_required") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return fail("human_approval_required must be a boolean"),
    };
    let auto_merge = match raw.get("auto_merge") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return fail("auto_merge must be a boolean"),
    };
    let ci_cmd = match raw.get("ci_cmd") {
        None => String::new(),
        Some(v) => check_string(v, "ci_cmd", 0, 4096)?,
    };
    let smoke_test_cmd = match raw.get("smoke_test_cmd") {
        None => String::new(),
        Some(v) => check_string(v, "smoke_test_cmd", 0, 4096)?,
    };

    let empty_map = BTreeMap::new();
    let setup_raw = match raw.get("setup") {
        None => &empty_map,
        Some(v) => as_table(v, "setup")?,
    };
    assert_known_keys(setup_raw, &SETUP_KEYS, "setup")?;
    let mut setup = Setup {
        dockerfile: String::new(),
        compose_file: String::new(),
        manifest: String::new(),
    };
    if let Some(v) = setup_raw.get("dockerfile") {
        let value = check_string(v, "setup.dockerfile", 0, 255)?;
        if !value.is_empty() && value != "Dockerfile" {
            return fail("setup.dockerfile must be the root Dockerfile or empty");
        }
        setup.dockerfile = value;
    }
    if let Some(v) = setup_raw.get("compose_file") {
        let value = check_string(v, "setup.compose_file", 0, 255)?;
        if !value.is_empty() && !COMPOSE_FILES.contains(&value.as_str()) {
            return fail(format!(
                "setup.compose_file must be one of: {}",
                COMPOSE_FILES.join(", ")
            ));
        }
        setup.compose_file = value;
    }
    if let Some(v) = setup_raw.get("manifest") {
        let value = check_string(v, "setup.manifest", 0, 255)?;
        if !value.is_empty() && value != MANIFEST_FILE {
            return fail(format!("setup.manifest must be {} or empty", MANIFEST_FILE));
        }
        setup.manifest = value;
    }
    if !setup.manifest.is_empty() && setup.dockerfile.is_empty() && setup.compose_file.is_empty() {
        return fail("setup.manifest requires setup.dockerfile or setup.compose_file");
    }

    let features_raw = match raw.get("features") {
        None => &empty_map,
        Some(v) => as_table(v, "features")?,
    };
    assert_known_keys(features_raw, &FEATURE_KEYS, "features")?;
    let default_feature = profile == "sample";
    let mut features = Features {
        database: default_feature,
        visual: default_feature,
    };
    for key in FEATURE_KEYS {
        if let Some(v) = features_raw.get(key) {
            match v {
                Value::Bool(b) => {
                    if key == "database" {
                        features.database = *b;
                    } else {
                        features.visual = *b;
                    }
                }
                _ => return fail(format!("features.{} must be a boolean", key)),
            }
        }
    }
    if profile == "sample" && (!features.database || !features.visual) {
        return fail("sample profile requires features.database = true and features.visual = true");
    }

    let resources_raw = match raw.get("resources") {
        None => &empty_map,
        Some(v) => as_table(v, "resources")?,
    };
    let mut allowed_services: Vec<&str> = PROJECT_SERVICES.to_vec();
    if features.database {
        allowed_services.push("worker-db");
    }
    for service in resources_raw.keys() {
        if !allowed_services.contains(&service.as_str()) {
            return fail(format!("unknown or inactive resources.{}", service));
        }
    }
    let mut entries = Vec::new();
    let mut memory_total: i64 = 0;
    for service in &allowed_services {
        let defaults = defaults_for(service);
        let override_map = match resources_raw.get(*service) {
            None => &empty_map,
            Some(v) => as_table(v, &format!("resources.{}", service))?,
        };
        assert_known_keys(
            override_map,
            &RESOURCE_KEYS,
            &format!("resources.{}", service),
        )?;
        let memory = match override_map.get("memory_mib") {
            None => defaults.memory_mib,
            Some(Value::Int(n)) if (32..=65536).contains(n) => *n,
            Some(_) => {
                return fail(format!(
                    "resources.{}.memory_mib must be an integer between 32 and 65536",
                    service
                ))
            }
        };
        let tmpfs = defaults.tmpfs_mib;
        if memory < tmpfs {
            return fail(format!(
                "resources.{}.memory_mib must cover the {} MiB /tmp tmpfs",
                service, tmpfs
            ));
        }
        if *service == "worker-db" && memory < 128 {
            return fail("resources.worker-db.memory_mib must be at least 128 (MariaDB floor)");
        }
        let cpus = match override_map.get("cpus") {
            None => defaults.cpus,
            Some(v) => normalize_cpus(v, &format!("resources.{}.cpus", service))?,
        };
        let pids = match override_map.get("pids") {
            None => defaults.pids,
            Some(Value::Int(n)) if (16..=65536).contains(n) => *n,
            Some(_) => {
                return fail(format!(
                    "resources.{}.pids must be an integer between 16 and 65536",
                    service
                ))
            }
        };
        memory_total += memory;
        entries.push((
            service.to_string(),
            Resource {
                memory_mib: memory,
                cpus,
                pids,
                tmpfs_mib: tmpfs,
            },
        ));
    }
    if memory_total > MAX_MEMORY_MIB {
        return fail(format!(
            "total memory {} MiB exceeds the {} MiB budget",
            memory_total, MAX_MEMORY_MIB
        ));
    }
    Ok(Config {
        version: 1,
        project_id,
        repo_path,
        github_repo,
        base_branch,
        profile: profile.to_string(),
        env_file,
        required_approvals,
        ticket_ready_mode,
        human_approval_required,
        auto_merge,
        ci_cmd,
        smoke_test_cmd,
        setup,
        features,
        resources: Resources { entries },
        memory_total,
    })
}

pub fn path_to_string(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::Normal(p) => out.push(p),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

#[allow(dead_code)]
pub fn resolve_path(raw: &str) -> String {
    let p = Path::new(raw);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    };
    path_to_string(&lexical_normalize(&abs))
}

pub fn join_path(base: &str, child: &str) -> String {
    path_to_string(&lexical_normalize(&Path::new(base).join(child)))
}

#[allow(dead_code)]
pub fn display_path(root: &str, target: &str) -> String {
    let root_norm = lexical_normalize(Path::new(root));
    let target_norm = lexical_normalize(Path::new(target));
    if let Ok(rel) = target_norm.strip_prefix(&root_norm) {
        let rel_s = path_to_string(rel);
        if !rel_s.is_empty() && !rel_s.starts_with("..") {
            return rel_s;
        }
    }
    target.to_string()
}

pub fn load_project_config(project_dir: &str) -> Result<Config> {
    let config_path = join_path(project_dir, "project.toml");
    let stat = match fs::symlink_metadata(&config_path) {
        Ok(s) => s,
        Err(e) => return fail(format!("cannot read {}: {}", config_path, e)),
    };
    if stat.file_type().is_symlink() || !stat.is_file() {
        return fail(format!("{} must be a regular file", config_path));
    }
    let bytes = match fs::read(&config_path) {
        Ok(b) => b,
        Err(e) => return fail(format!("cannot read {}: {}", config_path, e)),
    };
    let text = String::from_utf8_lossy(&bytes);
    let raw = match parse_toml(&text) {
        Ok(v) => v,
        Err(e) => return fail(format!("{}: {}", config_path, e)),
    };
    normalize_config(&raw)
}

fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

pub fn render_config_toml(config: &Config) -> String {
    let mut lines: Vec<String> = vec![
        "# Agentic Heaven project configuration (non-secret).".into(),
        "# Secrets live in the referenced .env file (0600); never commit it.".into(),
        "version = 1".into(),
        format!("project_id = {}", json_string(&config.project_id)),
        format!("repo_path = {}", json_string(&config.repo_path)),
        format!("profile = {}", json_string(&config.profile)),
        format!("env_file = {}", json_string(&config.env_file)),
    ];
    if !config.github_repo.is_empty() {
        lines.push(format!(
            "github_repo = {}",
            json_string(&config.github_repo)
        ));
    }
    lines.push(format!(
        "base_branch = {}",
        json_string(&config.base_branch)
    ));
    lines.push(format!(
        "required_approvals = {}",
        config.required_approvals
    ));
    lines.push(format!(
        "ticket_ready_mode = {}",
        json_string(&config.ticket_ready_mode)
    ));
    lines.push(format!(
        "human_approval_required = {}",
        config.human_approval_required
    ));
    lines.push(format!("auto_merge = {}", config.auto_merge));
    if !config.ci_cmd.is_empty() {
        lines.push(format!("ci_cmd = {}", json_string(&config.ci_cmd)));
    }
    if !config.smoke_test_cmd.is_empty() {
        lines.push(format!(
            "smoke_test_cmd = {}",
            json_string(&config.smoke_test_cmd)
        ));
    }
    lines.push(String::new());
    lines.push("[setup]".into());
    lines.push(format!(
        "dockerfile = {}",
        json_string(&config.setup.dockerfile)
    ));
    lines.push(format!(
        "compose_file = {}",
        json_string(&config.setup.compose_file)
    ));
    lines.push(format!(
        "manifest = {}",
        json_string(&config.setup.manifest)
    ));
    lines.push(String::new());
    lines.push("[features]".into());
    lines.push(format!("database = {}", config.features.database));
    lines.push(format!("visual = {}", config.features.visual));
    for (service, item) in config.resources.iter() {
        lines.push(String::new());
        lines.push(format!("[resources.{}]", service));
        lines.push(format!("memory_mib = {}", item.memory_mib));
        lines.push(format!("cpus = {}", json_string(&item.cpus)));
        lines.push(format!("pids = {}", item.pids));
    }
    lines.join("\n") + "\n"
}

use std::os::unix::fs::MetadataExt;

fn check_repo_file(repo_path: &str, relative: &str, declared: &str) -> Result<()> {
    let parts: Vec<&str> = relative.split('/').collect();
    let mut current = PathBuf::from(repo_path);
    for (idx, part) in parts.iter().enumerate() {
        current = current.join(part);
        let current_s = path_to_string(&current);
        let stat = match fs::symlink_metadata(&current) {
            Ok(s) => s,
            Err(_) => {
                return fail(format!(
                    "setup.{} declares {}, which is missing from {}",
                    declared, relative, repo_path
                ))
            }
        };
        if stat.file_type().is_symlink() {
            return fail(format!(
                "setup.{} path {} must not use symlinks",
                declared, relative
            ));
        }
        if idx + 1 != parts.len() {
            if !stat.is_dir() {
                return fail(format!(
                    "setup.{} path {} has a non-directory component",
                    declared, relative
                ));
            }
        } else if !stat.is_file() {
            return fail(format!(
                "setup.{} declares {}, which is not a regular file",
                declared, relative
            ));
        }
        let _ = current_s;
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct SetupValidation {
    pub warnings: Vec<String>,
}

pub fn validate_repo_setup(config: &Config) -> Result<SetupValidation> {
    let mut warnings = Vec::new();
    let repo_path = &config.repo_path;
    let root_stat = match fs::symlink_metadata(repo_path) {
        Ok(s) => s,
        Err(_) => {
            warnings.push(format!(
                "repo_path {} does not exist yet; bootstrap will register it without a local checkout",
                repo_path
            ));
            return Ok(SetupValidation { warnings });
        }
    };
    if root_stat.file_type().is_symlink() {
        return fail(format!("repo_path {} must not be a symlink", repo_path));
    }
    if !root_stat.is_dir() {
        return fail(format!("repo_path {} must be a directory", repo_path));
    }
    if !config.setup.dockerfile.is_empty() {
        check_repo_file(repo_path, &config.setup.dockerfile, "dockerfile")?;
    }
    if !config.setup.compose_file.is_empty() {
        check_repo_file(repo_path, &config.setup.compose_file, "compose_file")?;
    }
    if !config.setup.manifest.is_empty() {
        check_repo_file(repo_path, &config.setup.manifest, "manifest")?;
    }
    Ok(SetupValidation { warnings })
}

pub fn js_split_lines(text: &str) -> Vec<String> {
    let parts: Vec<&str> = text.split('\n').collect();
    let last_idx = parts.len().saturating_sub(1);
    parts
        .into_iter()
        .enumerate()
        .map(|(i, p)| {
            if i < last_idx {
                p.strip_suffix('\r').unwrap_or(p).to_string()
            } else {
                p.to_string()
            }
        })
        .collect()
}

pub fn parse_env_text(text: &str) -> Result<HashMap<String, String>> {
    let mut values = HashMap::new();
    for raw_line in js_split_lines(text) {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let eq = match line.find('=') {
            Some(pos) if pos >= 1 => pos,
            _ => return fail(format!("invalid .env line: {}", raw_line)),
        };
        let key = line[..eq].trim();
        if !is_env_key(key) {
            return fail(format!("invalid .env key: {}", key));
        }
        let mut value = line[eq + 1..].trim().to_string();
        if (value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\''))
        {
            if value.len() <= 1 {
                value = String::new();
            } else {
                value = value[1..value.len() - 1].to_string();
            }
        }
        values.insert(key.to_string(), value);
    }
    Ok(values)
}

pub fn random_secret(bytes: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes * 2);
    while out.len() < bytes * 2 {
        let uuid = Uuid::new_v4();
        for b in uuid.as_bytes() {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
            if out.len() >= bytes * 2 {
                break;
            }
        }
    }
    out
}

pub fn compose_env_for_project(
    _env_values: &HashMap<String, String>,
    config: &Config,
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    let mut set = |key: &str, value: String| {
        if let Some(existing) = env.iter_mut().find(|(k, _)| k == key) {
            existing.1 = value;
        } else {
            env.push((key.to_string(), value));
        }
    };
    for key in SAFE_ENV_KEYS {
        if let Ok(value) = std::env::var(key) {
            set(key, value);
        }
    }
    let derived = [
        ("WORKER_PROJECT_ID", config.project_id.as_str()),
        ("WORKER_ID", "worker"),
        ("WORKER_AGENT_ID", "worker"),
        ("VALIDATOR_PROJECT_ID", config.project_id.as_str()),
        ("VALIDATOR_AGENT_ID", "validator-1"),
        ("REVIEWER_PROJECT_ID", config.project_id.as_str()),
        ("REVIEWER_AGENT_ID", "reviewer-1"),
        ("PM_PROJECT_ID", config.project_id.as_str()),
        ("PM_AGENT_ID", "pm-agent"),
        ("CONSOLE_PROJECT_ID", config.project_id.as_str()),
    ];
    for (key, value) in derived {
        set(key, value.to_string());
    }
    for (service, item) in config.resources.iter() {
        let prefix = format!("AH_{}", service.replace('-', "_").to_uppercase());
        set(&format!("{}_MEM", prefix), format!("{}m", item.memory_mib));
        set(&format!("{}_CPUS", prefix), item.cpus.clone());
        set(&format!("{}_PIDS", prefix), item.pids.to_string());
    }
    env
}

pub fn compose_file_args(root_dir: &str, config: &Config) -> Vec<String> {
    let deploy_dir = join_path(root_dir, "deploy");
    let mut args = vec![
        "-f".to_string(),
        join_path(&deploy_dir, "docker-compose.yml"),
    ];
    if config.features.database {
        args.push("-f".to_string());
        args.push(join_path(
            &join_path(&deploy_dir, "features"),
            "database.yml",
        ));
    }
    if config.features.visual {
        args.push("-f".to_string());
        args.push(join_path(&join_path(&deploy_dir, "features"), "visual.yml"));
    }
    args
}

pub fn project_stack_name(config: &Config) -> String {
    format!("ah-{}", config.project_id)
}

pub fn project_env_path(project_dir: &str, config: &Config) -> String {
    join_path(project_dir, &config.env_file)
}

#[derive(Debug, Clone)]
pub struct EnvInfo {
    #[allow(dead_code)]
    pub path: String,
    pub values: HashMap<String, String>,
    pub mode: u32,
}

pub fn read_project_env(project_dir: &str, config: &Config) -> Result<EnvInfo> {
    let env_path = project_env_path(project_dir, config);
    let stat = match fs::symlink_metadata(&env_path) {
        Ok(s) => s,
        Err(_) => {
            return fail(format!(
                "{} is missing; run deploy/ah add or setup first",
                env_path
            ))
        }
    };
    if stat.file_type().is_symlink() || !stat.is_file() {
        return fail(format!("{} must be a regular file", env_path));
    }
    let mode = stat.mode() & 0o777;
    if (stat.mode() & 0o077) != 0 {
        return fail(format!(
            "{} must not be accessible by group/other (chmod 600)",
            env_path
        ));
    }
    let bytes = fs::read(&env_path)
        .map_err(|e| ConfigError::new(format!("cannot read {}: {}", env_path, e)))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let values = parse_env_text(&text)?;
    Ok(EnvInfo {
        path: env_path,
        values,
        mode,
    })
}

pub fn initial_env_text(config: &Config, generated: &HashMap<String, String>) -> String {
    let g = |k: &str| generated.get(k).cloned().unwrap_or_default();
    let project_map = json!({
        config.project_id.clone(): {"token": g("MODEL_PROXY_PROJECT_TOKEN")}
    });
    let map_str = serde_json::to_string(&project_map).unwrap_or_else(|_| "{}".to_string());
    let mut lines: Vec<String> = vec![
        "# Project-local secrets for Agentic Heaven (0600, ignored by git).".into(),
        "# Generated once; existing non-empty values are never regenerated.".into(),
        format!("# project_id={}", config.project_id),
        format!("MODEL_PROXY_ADMIN_TOKEN={}", g("MODEL_PROXY_ADMIN_TOKEN")),
        format!("CONSOLE_ACCESS_TOKEN={}", g("CONSOLE_ACCESS_TOKEN")),
        format!("MODEL_PROXY_PROJECTS={}", map_str),
        format!(
            "WORKER_MODEL_PROXY_TOKEN={}",
            g("MODEL_PROXY_PROJECT_TOKEN")
        ),
        format!(
            "REVIEWER_MODEL_PROXY_TOKEN={}",
            g("MODEL_PROXY_PROJECT_TOKEN")
        ),
        format!("PM_MODEL_PROXY_TOKEN={}", g("MODEL_PROXY_PROJECT_TOKEN")),
        String::new(),
        "# Provider keys and GitHub App credentials are operator-supplied.".into(),
        "GITHUB_APP_ID=".into(),
        "GITHUB_APP_INSTALLATION_ID=".into(),
        "GITHUB_APP_PRIVATE_KEY_B64=".into(),
        "PROVIDER_A_API_KEY=".into(),
        "PROVIDER_B_API_KEY=".into(),
        "PROVIDER_C_API_KEY=".into(),
    ];
    if config.features.database {
        lines.push(String::new());
        lines.push("# MariaDB password for the project-scoped worker-db service.".into());
        lines.push(format!("WORKER_DB_PASSWORD={}", g("WORKER_DB_PASSWORD")));
    }
    lines.extend([
        String::new(),
        "# Filled by `deploy/ah up` bootstrap without rotating existing tokens.".into(),
        "ORCHESTRATOR_ADMIN_TOKEN=".into(),
        "WORKER_TOKEN=".into(),
        "VALIDATOR_TOKEN=".into(),
        "REVIEWER_TOKEN=".into(),
        "PM_TOKEN=".into(),
        "OWNER_TOKEN=".into(),
        "CONSOLE_WORKSPACE_TOKEN=".into(),
        String::new(),
    ]);
    lines.join("\n")
}

pub fn generated_env_defaults(config: &Config) -> HashMap<String, String> {
    let model_token = random_secret(24);
    let mut generated = HashMap::new();
    generated.insert("MODEL_PROXY_ADMIN_TOKEN".into(), random_secret(32));
    generated.insert("CONSOLE_ACCESS_TOKEN".into(), random_secret(24));
    generated.insert("MODEL_PROXY_PROJECT_TOKEN".into(), model_token.clone());
    generated.insert("WORKER_MODEL_PROXY_TOKEN".into(), model_token.clone());
    generated.insert("REVIEWER_MODEL_PROXY_TOKEN".into(), model_token.clone());
    generated.insert("PM_MODEL_PROXY_TOKEN".into(), model_token);
    if config.features.database {
        generated.insert("WORKER_DB_PASSWORD".into(), random_secret(24));
    }
    generated
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct EnvEnsure {
    pub path: String,
    pub text: String,
    pub values: HashMap<String, String>,
    pub created: bool,
    pub changed: bool,
}

fn js_truthy(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        serde_json::Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct StagedEnvFile {
    pub path: String,
    pub tmp: Option<String>,
    pub created: bool,
    pub changed: bool,
    pub text: String,
    pub values: HashMap<String, String>,
    original_bytes: Option<Vec<u8>>,
    original_mode: Option<u32>,
}

pub fn stage_env_file(
    project_dir: &str,
    config: &Config,
    updates: &[(String, String)],
    force: bool,
    force_keys: &[String],
) -> Result<StagedEnvFile> {
    let env_path = project_env_path(project_dir, config);
    let stat = match fs::symlink_metadata(&env_path) {
        Ok(s) => Some(s),
        Err(_) => None,
    };
    if let Some(s) = &stat {
        if s.file_type().is_symlink() || !s.is_file() {
            return fail(format!("{} must be a regular file", env_path));
        }
    }
    let created = stat.is_none();
    let original_bytes = if created {
        None
    } else {
        Some(
            fs::read(&env_path)
                .map_err(|e| ConfigError::new(format!("cannot read {}: {}", env_path, e)))?,
        )
    };
    let original_mode = stat.as_ref().map(|s| s.mode() & 0o777);
    let old_text = original_bytes
        .as_ref()
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned());
    let mut text = if created {
        let generated = generated_env_defaults(config);
        initial_env_text(config, &generated)
    } else {
        old_text.clone().unwrap_or_default()
    };
    let mut values = parse_env_text(&text)?;
    let is_set = |vals: &HashMap<String, String>, key: &str| -> bool {
        vals.get(key).map(|v| !v.is_empty()).unwrap_or(false)
    };
    for key in ["MODEL_PROXY_ADMIN_TOKEN", "CONSOLE_ACCESS_TOKEN"] {
        if !is_set(&values, key) {
            let secret = random_secret(32);
            text = set_env_line(&text, key, &secret);
            values.insert(key.to_string(), secret);
        }
    }
    let model_token = if is_set(&values, "WORKER_MODEL_PROXY_TOKEN") {
        values.get("WORKER_MODEL_PROXY_TOKEN").cloned().unwrap()
    } else if is_set(&values, "MODEL_PROXY_PROJECT_TOKEN") {
        values.get("MODEL_PROXY_PROJECT_TOKEN").cloned().unwrap()
    } else {
        random_secret(24)
    };
    for key in [
        "MODEL_PROXY_PROJECT_TOKEN",
        "WORKER_MODEL_PROXY_TOKEN",
        "REVIEWER_MODEL_PROXY_TOKEN",
        "PM_MODEL_PROXY_TOKEN",
    ] {
        if !is_set(&values, key) {
            text = set_env_line(&text, key, &model_token);
            values.insert(key.to_string(), model_token.clone());
        }
    }
    if config.features.database && !is_set(&values, "WORKER_DB_PASSWORD") {
        let secret = random_secret(24);
        text = set_env_line(&text, "WORKER_DB_PASSWORD", &secret);
        values.insert("WORKER_DB_PASSWORD".to_string(), secret);
    }
    let has_legacy_map = values.contains_key("MODEL_PROXY_PROJECT_TOKENS");
    let mut legacy_tokens: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
    if let Some(raw) = values.get("MODEL_PROXY_PROJECT_TOKENS") {
        if !raw.is_empty() {
            let parsed: serde_json::Value = match serde_json::from_str(raw) {
                Ok(v) => v,
                Err(_) => return fail("MODEL_PROXY_PROJECT_TOKENS must be a JSON object"),
            };
            match parsed {
                serde_json::Value::Object(m) => legacy_tokens = m,
                _ => return fail("MODEL_PROXY_PROJECT_TOKENS must be a JSON object"),
            }
        }
    }
    let mut project_policies: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
    if let Some(raw) = values.get("MODEL_PROXY_PROJECTS") {
        if !raw.is_empty() {
            let parsed: serde_json::Value = match serde_json::from_str(raw) {
                Ok(v) => v,
                Err(_) => return fail("MODEL_PROXY_PROJECTS must be a JSON object"),
            };
            match parsed {
                serde_json::Value::Object(m) => project_policies = m,
                _ => return fail("MODEL_PROXY_PROJECTS must be a JSON object"),
            }
        }
    }
    let mut canonical_changed = false;
    for (id, token) in legacy_tokens {
        let policy = project_policies
            .entry(id)
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        let valid_target = policy
            .as_object()
            .is_some_and(|object| !object.contains_key("token"));
        if !valid_target {
            return fail("invalid project token source");
        }
        if let Some(object) = policy.as_object_mut() {
            object.insert("token".into(), token);
        }
        canonical_changed = true;
    }
    let current_has_token = match project_policies.get(&config.project_id) {
        None => false,
        Some(serde_json::Value::Object(policy)) => {
            policy.get("token").map(js_truthy).unwrap_or(false)
        }
        Some(_) => return fail("invalid project policy"),
    };
    if !current_has_token {
        let worker_token = values
            .get("WORKER_MODEL_PROXY_TOKEN")
            .cloned()
            .unwrap_or_default();
        let policy = project_policies
            .entry(config.project_id.clone())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        let object = match policy {
            serde_json::Value::Object(object) => object,
            _ => return fail("invalid project policy"),
        };
        object.insert("token".into(), serde_json::Value::String(worker_token));
        canonical_changed = true;
    }
    if canonical_changed {
        let serialized = serde_json::to_string(&serde_json::Value::Object(project_policies))
            .unwrap_or_else(|_| "{}".to_string());
        text = set_env_line(&text, "MODEL_PROXY_PROJECTS", &serialized);
        values.insert("MODEL_PROXY_PROJECTS".to_string(), serialized);
    }
    if has_legacy_map {
        text = remove_env_line(&text, "MODEL_PROXY_PROJECT_TOKENS");
        values.remove("MODEL_PROXY_PROJECT_TOKENS");
    }
    let forced: HashSet<String> = force_keys.iter().cloned().collect();
    for (key, value) in updates {
        if !is_env_key(key) {
            return fail(format!("invalid env key: {}", key));
        }
        if force || forced.contains(key) || !is_set(&values, key) {
            if value.is_empty() {
                continue;
            }
            text = set_env_line(&text, key, value);
            values.insert(key.clone(), value.clone());
        }
    }
    let mode_bad = stat
        .as_ref()
        .map(|s| (s.mode() & 0o777) != 0o600)
        .unwrap_or(false);
    let changed = created || text != old_text.clone().unwrap_or_default() || mode_bad;
    let content = if text.ends_with('\n') {
        text.clone()
    } else {
        format!("{}\n", text)
    };
    let final_text = if changed {
        content
    } else {
        old_text.unwrap_or_default()
    };
    let final_values = parse_env_text(&final_text)?;
    let mut tmp_path = None;
    if changed {
        let tmp = format!("{}.tmp-{}", env_path, std::process::id());
        let write_result = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(final_text.as_bytes())?;
            file.sync_all().ok();
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
            Ok(())
        })();
        if let Err(e) = write_result {
            let _ = fs::remove_file(&tmp);
            return fail(format!("cannot write {}: {}", env_path, e));
        }
        tmp_path = Some(tmp);
    }
    Ok(StagedEnvFile {
        path: env_path,
        tmp: tmp_path,
        created,
        changed,
        text: final_text,
        values: final_values,
        original_bytes,
        original_mode,
    })
}

#[allow(dead_code)]
pub fn discard_staged_env(staged: &mut StagedEnvFile) {
    if let Some(tmp) = staged.tmp.take() {
        let _ = fs::remove_file(tmp);
    }
}

pub fn commit_staged_env(staged: &mut StagedEnvFile) -> Result<EnvEnsure> {
    if let Some(tmp) = staged.tmp.clone() {
        if let Err(e) = fs::rename(&tmp, &staged.path) {
            let _ = fs::remove_file(&tmp);
            staged.tmp = None;
            return fail(format!("cannot write {}: {}", staged.path, e));
        }
        staged.tmp = None;
    }
    Ok(EnvEnsure {
        path: staged.path.clone(),
        text: staged.text.clone(),
        values: staged.values.clone(),
        created: staged.created,
        changed: staged.changed,
    })
}

#[allow(dead_code)]
pub fn rollback_staged_env(staged: &mut StagedEnvFile) -> Result<()> {
    discard_staged_env(staged);
    if !staged.changed {
        return Ok(());
    }
    if let Some(bytes) = &staged.original_bytes {
        let mode = staged.original_mode.unwrap_or(0o600);
        let tmp = format!("{}.rollback-{}", staged.path, std::process::id());
        let res = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(mode)
                .open(&tmp)?;
            file.write_all(bytes)?;
            file.sync_all().ok();
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
            fs::rename(&tmp, &staged.path)?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return fail(format!("cannot restore {}: {}", staged.path, e));
        }
    } else if let Err(e) = fs::remove_file(&staged.path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return fail(format!("cannot remove {}: {}", staged.path, e));
        }
    }
    Ok(())
}

pub fn ensure_env_file(
    project_dir: &str,
    config: &Config,
    updates: &[(String, String)],
    force: bool,
    force_keys: &[String],
) -> Result<EnvEnsure> {
    let mut staged = stage_env_file(project_dir, config, updates, force, force_keys)?;
    commit_staged_env(&mut staged)
}

fn remove_env_line(text: &str, key: &str) -> String {
    let prefix = format!("{}=", key);
    js_split_lines(text)
        .into_iter()
        .filter(|line| !line.starts_with(&prefix))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn set_env_line(text: &str, key: &str, value: &str) -> String {
    let mut lines = js_split_lines(text);
    let prefix = format!("{}=", key);
    let mut found = false;
    let mut i = 0;
    while i < lines.len() {
        if lines[i].starts_with(&prefix) {
            if !found {
                lines[i] = format!("{}{}", prefix, value);
                found = true;
            } else {
                lines.remove(i);
                continue;
            }
        }
        i += 1;
    }
    if !found {
        let new_line = format!("{}{}", prefix, value);
        if lines.last().map(|l| l.is_empty()).unwrap_or(false) {
            let idx = lines.len() - 1;
            lines.insert(idx, new_line);
        } else {
            lines.push(new_line);
        }
    }
    lines.join("\n")
}

pub fn required_secret_keys(config: &Config, bootstrap: bool) -> Vec<String> {
    let mut keys: Vec<String> = vec![
        "MODEL_PROXY_ADMIN_TOKEN".into(),
        "CONSOLE_ACCESS_TOKEN".into(),
        "WORKER_MODEL_PROXY_TOKEN".into(),
        "REVIEWER_MODEL_PROXY_TOKEN".into(),
        "PM_MODEL_PROXY_TOKEN".into(),
    ];
    if config.features.database {
        keys.push("WORKER_DB_PASSWORD".into());
    }
    if !bootstrap {
        for key in [
            "WORKER_TOKEN",
            "VALIDATOR_TOKEN",
            "REVIEWER_TOKEN",
            "PM_TOKEN",
            "CONSOLE_WORKSPACE_TOKEN",
            "ORCHESTRATOR_ADMIN_TOKEN",
        ] {
            keys.push(key.to_string());
        }
    }
    keys
}

pub fn missing_secret_keys(
    config: &Config,
    values: &HashMap<String, String>,
    bootstrap: bool,
) -> Vec<String> {
    required_secret_keys(config, bootstrap)
        .into_iter()
        .filter(|key| !values.get(key).map(|v| !v.is_empty()).unwrap_or(false))
        .collect()
}
