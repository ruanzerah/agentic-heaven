// Host-side, dependency-free CLI for a single-active-project baseline.
// It owns project TOML configs, 0600 project-local env files and Compose
// lifecycle. It never executes repository files or prints secret values.

use crate::config::*;
use crate::toml::Value;
use serde_json::{json, Map, Value as JsonValue};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Command;

const ACTIVE_FILE: &str = ".active";

fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(ConfigError::new(message))
}

fn project_id_or_fail(id: &str) -> Result<String> {
    if !is_project_id(id) {
        return fail("project_id must match [a-z0-9][a-z0-9-]{0,62}");
    }
    Ok(id.to_string())
}

fn projects_dir(root_dir: &str) -> String {
    join_path(&join_path(root_dir, "deploy"), "projects")
}

fn lstat(path: &str) -> Option<fs::Metadata> {
    fs::symlink_metadata(path).ok()
}

fn project_dir(root_dir: &str, id: &str) -> Result<String> {
    project_id_or_fail(id)?;
    let dir = join_path(&projects_dir(root_dir), id);
    let stat = match lstat(&dir) {
        Some(s) => s,
        None => {
            return fail(format!(
                "project {} is not configured; run: deploy/ah add {} --repo <path-or-github-url>",
                id, id
            ))
        }
    };
    if stat.file_type().is_symlink() || !stat.is_dir() {
        return fail(format!(
            "project directory {} must be a real directory",
            dir
        ));
    }
    Ok(dir)
}

fn ensure_projects_dir(root_dir: &str) -> Result<String> {
    let dir = projects_dir(root_dir);
    if let Err(e) = fs::create_dir_all(&dir) {
        return fail(format!("cannot create {}: {}", dir, e));
    }
    let stat = match lstat(&dir) {
        Some(s) => s,
        None => return fail(format!("{} must be a real directory", dir)),
    };
    if stat.file_type().is_symlink() || !stat.is_dir() {
        return fail(format!("{} must be a real directory", dir));
    }
    if let Err(e) = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)) {
        return fail(format!("cannot chmod {}: {}", dir, e));
    }
    Ok(dir)
}

fn active_file(root_dir: &str) -> String {
    join_path(&projects_dir(root_dir), ACTIVE_FILE)
}

fn read_active(root_dir: &str) -> Result<String> {
    let file = active_file(root_dir);
    let stat = match lstat(&file) {
        Some(s) => s,
        None => return Ok(String::new()),
    };
    if stat.file_type().is_symlink() || !stat.is_file() {
        return fail(format!("{} must be a regular file", file));
    }
    let bytes =
        fs::read(&file).map_err(|e| ConfigError::new(format!("cannot read {}: {}", file, e)))?;
    let id = String::from_utf8_lossy(&bytes).trim().to_string();
    if id.is_empty() {
        return Ok(String::new());
    }
    project_id_or_fail(&id)
}

fn write_active(root_dir: &str, id: &str) -> Result<()> {
    ensure_projects_dir(root_dir)?;
    let file = active_file(root_dir);
    let tmp = format!("{}.tmp-{}", file, std::process::id());
    let content = format!("{}\n", project_id_or_fail(id)?);
    let res = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(content.as_bytes())?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        fs::rename(&tmp, &file)?;
        Ok(())
    })();
    if let Err(e) = res {
        return fail(format!("cannot write {}: {}", file, e));
    }
    Ok(())
}

fn clear_active(root_dir: &str, expected: Option<&str>) -> Result<()> {
    let current = read_active(root_dir)?;
    if !current.is_empty() && (expected.is_none() || expected == Some(current.as_str())) {
        let _ = fs::remove_file(active_file(root_dir));
    }
    Ok(())
}

struct ParsedOptions {
    values: HashMap<String, String>,
    flags: HashSet<String>,
    positional: Vec<String>,
}

fn parse_options(
    argv: &[String],
    value_keys: &[&str],
    flag_keys: &[&str],
) -> Result<ParsedOptions> {
    let mut values = HashMap::new();
    let mut flags = HashSet::new();
    let mut positional = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        let raw = &argv[i];
        if !raw.starts_with("--") {
            positional.push(raw.clone());
            i += 1;
            continue;
        }
        let (name, inline) = match raw.find('=') {
            Some(eq) => (raw[2..eq].to_string(), Some(raw[eq + 1..].to_string())),
            None => (raw[2..].to_string(), None),
        };
        if flag_keys.contains(&name.as_str()) {
            if inline.is_some() {
                return fail(format!("--{} does not accept a value", name));
            }
            flags.insert(name);
            i += 1;
            continue;
        }
        if value_keys.contains(&name.as_str()) {
            let value = match inline {
                Some(v) => Some(v),
                None => {
                    i += 1;
                    argv.get(i).cloned()
                }
            };
            let value = match value {
                Some(v) if !v.is_empty() => v,
                _ => return fail(format!("--{} requires a value", name)),
            };
            if values.contains_key(&name) {
                return fail(format!("--{} was provided more than once", name));
            }
            values.insert(name, value);
            i += 1;
            continue;
        }
        return fail(format!("unknown option --{}", name));
    }
    Ok(ParsedOptions {
        values,
        flags,
        positional,
    })
}

fn detect_setup(repo_path: &str) -> Result<Setup> {
    let mut setup = Setup {
        dockerfile: String::new(),
        compose_file: String::new(),
        manifest: String::new(),
    };
    if repo_path.is_empty() || !Path::new(repo_path).is_absolute() {
        return Ok(setup);
    }
    let stat = match lstat(repo_path) {
        Some(s) => s,
        None => return Ok(setup),
    };
    if stat.file_type().is_symlink() || !stat.is_dir() {
        return Ok(setup);
    }
    let regular = |relative: &str| -> bool {
        match lstat(&join_path(repo_path, relative)) {
            Some(s) => s.is_file() && !s.file_type().is_symlink(),
            None => false,
        }
    };
    if regular("Dockerfile") {
        setup.dockerfile = "Dockerfile".to_string();
    }
    let candidates: Vec<&str> = COMPOSE_FILES
        .iter()
        .copied()
        .filter(|c| regular(c))
        .collect();
    if candidates.len() > 1 {
        return fail(format!(
            "repository {} has multiple compose candidates: {}",
            repo_path,
            candidates.join(", ")
        ));
    }
    if candidates.len() == 1 {
        setup.compose_file = candidates[0].to_string();
    }
    if regular(MANIFEST_FILE) {
        setup.manifest = MANIFEST_FILE.to_string();
    }
    Ok(setup)
}

fn parse_resource_override(
    raw: &str,
    allowed_services: &[&str],
    field: &str,
) -> Result<(String, String)> {
    let eq = raw.find('=');
    let eq = match eq {
        Some(pos) if pos >= 1 => pos,
        _ => return fail(format!("--{} expects SERVICE=VALUE", field)),
    };
    let service = raw[..eq].trim().to_string();
    let value = raw[eq + 1..].trim().to_string();
    if !allowed_services.contains(&service.as_str()) {
        return fail(format!("unknown resource service {}", service));
    }
    Ok((service, value))
}

struct RepoArg {
    repo_path: String,
    github_repo: String,
}

fn is_url_scheme(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    let mut i = 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-') {
            i += 1;
        } else {
            break;
        }
    }
    value[i..].starts_with("://")
}

fn match_github_url(trimmed: &str) -> Option<(String, String)> {
    let rest = if let Some(r) = trimmed.strip_prefix("https://github.com/") {
        r
    } else if let Some(r) = trimmed.strip_prefix("http://github.com/") {
        r
    } else if let Some(r) = trimmed.strip_prefix("git@github.com:") {
        r
    } else {
        return None;
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let slash = rest.find('/')?;
    let owner = &rest[..slash];
    let mut name = &rest[slash + 1..];
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    let ok = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    };
    if !ok(owner) || !ok(name) {
        return None;
    }
    if let Some(stripped) = name.strip_suffix(".git") {
        if !stripped.is_empty() && ok(stripped) {
            name = stripped;
        }
    }
    Some((owner.to_string(), name.to_string()))
}

fn parse_repo_arg(repo: Option<&str>, id: &str, github_flag: Option<&str>) -> Result<RepoArg> {
    let trimmed = repo.unwrap_or("").trim().to_string();
    if trimmed.is_empty() {
        return fail("--repo is required");
    }
    if let Some((owner, name)) = match_github_url(&trimmed) {
        let repo_id = format!("{}/{}", owner, name);
        if !is_github_repo(&repo_id) {
            return fail("invalid GitHub repository");
        }
        if let Some(flag) = github_flag {
            if flag != repo_id {
                return fail("--github does not match --repo URL");
            }
        }
        return Ok(RepoArg {
            repo_path: format!("/data/workspace/repos/{}", id),
            github_repo: repo_id,
        });
    }
    if is_url_scheme(&trimmed) || trimmed.starts_with("git@") {
        return fail("only local paths and GitHub HTTPS/SSH links are supported");
    }
    Ok(RepoArg {
        repo_path: resolve_path(&trimmed),
        github_repo: github_flag.unwrap_or("").to_string(),
    })
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn digits_to_i64_or_max(s: &str) -> i64 {
    s.parse::<i64>().unwrap_or(i64::MAX)
}

const ADD_VALUE_KEYS: [&str; 10] = [
    "repo",
    "github",
    "profile",
    "env-file",
    "memory",
    "cpus",
    "pids",
    "dockerfile",
    "compose-file",
    "manifest",
];
const ADD_FLAG_KEYS: [&str; 5] = ["force", "database", "no-database", "visual", "no-visual"];
const UP_FLAG_KEYS: [&str; 10] = [
    "build",
    "sync",
    "no-sync",
    "reissue-tokens",
    "skip-cgroup-check",
    "force",
    "database",
    "no-database",
    "visual",
    "no-visual",
];
const UP_VALUE_KEYS: [&str; 10] = ADD_VALUE_KEYS;

fn sv(s: &str) -> Value {
    Value::String(s.to_string())
}

fn add_command(root_dir: &str, argv: &[String]) -> Result<()> {
    let opts = parse_options(argv, &ADD_VALUE_KEYS, &ADD_FLAG_KEYS)?;
    if opts.positional.len() != 1 {
        return fail("usage: deploy/ah add <project_id> --repo <path-or-github-url> [options]");
    }
    let id = project_id_or_fail(&opts.positional[0])?;
    if opts.flags.contains("database") && opts.flags.contains("no-database") {
        return fail("--database and --no-database are mutually exclusive");
    }
    if opts.flags.contains("visual") && opts.flags.contains("no-visual") {
        return fail("--visual and --no-visual are mutually exclusive");
    }
    let profile = opts
        .values
        .get("profile")
        .cloned()
        .unwrap_or_else(|| "core".to_string());
    let repo = parse_repo_arg(
        opts.values.get("repo").map(|s| s.as_str()),
        &id,
        opts.values.get("github").map(|s| s.as_str()),
    )?;
    let mut setup = detect_setup(&repo.repo_path)?;
    if let Some(v) = opts.values.get("dockerfile") {
        setup.dockerfile = v.clone();
    }
    if let Some(v) = opts.values.get("compose-file") {
        setup.compose_file = v.clone();
    }
    if let Some(v) = opts.values.get("manifest") {
        setup.manifest = v.clone();
    }
    let database = if opts.flags.contains("database") {
        true
    } else if opts.flags.contains("no-database") {
        false
    } else {
        profile == "sample"
    };
    let visual = if opts.flags.contains("visual") {
        true
    } else if opts.flags.contains("no-visual") {
        false
    } else {
        profile == "sample"
    };
    let mut allowed_services: Vec<&str> = PROJECT_SERVICES.to_vec();
    if database {
        allowed_services.push("worker-db");
    }
    let mut setup_table = BTreeMap::new();
    setup_table.insert("dockerfile".to_string(), sv(&setup.dockerfile));
    setup_table.insert("compose_file".to_string(), sv(&setup.compose_file));
    setup_table.insert("manifest".to_string(), sv(&setup.manifest));
    let mut features_table = BTreeMap::new();
    features_table.insert("database".to_string(), Value::Bool(database));
    features_table.insert("visual".to_string(), Value::Bool(visual));
    let mut resources_table: BTreeMap<String, Value> = BTreeMap::new();
    for field in ["memory", "cpus", "pids"] {
        let items: Vec<&str> = match opts.values.get(field) {
            Some(raw) => raw.split(',').collect(),
            None => Vec::new(),
        };
        for item in items {
            if item.is_empty() {
                continue;
            }
            let (service, value) = parse_resource_override(item, &allowed_services, field)?;
            let entry = resources_table
                .entry(service.clone())
                .or_insert_with(|| Value::Table(BTreeMap::new()));
            let inner = match entry {
                Value::Table(t) => t,
                _ => unreachable!(),
            };
            match field {
                "memory" => {
                    if !all_digits(&value) {
                        return fail(format!("--memory {} expects an integer MiB", service));
                    }
                    inner.insert(
                        "memory_mib".to_string(),
                        Value::Int(digits_to_i64_or_max(&value)),
                    );
                }
                "cpus" => {
                    inner.insert("cpus".to_string(), Value::String(value));
                }
                _ => {
                    if !all_digits(&value) {
                        return fail(format!("--pids {} expects an integer", service));
                    }
                    inner.insert("pids".to_string(), Value::Int(digits_to_i64_or_max(&value)));
                }
            }
        }
    }
    let mut raw = BTreeMap::new();
    raw.insert("version".to_string(), Value::Int(1));
    raw.insert("project_id".to_string(), sv(&id));
    raw.insert("repo_path".to_string(), sv(&repo.repo_path));
    raw.insert("profile".to_string(), sv(&profile));
    raw.insert("ticket_ready_mode".to_string(), sv("auto"));
    raw.insert("human_approval_required".to_string(), Value::Bool(true));
    raw.insert("auto_merge".to_string(), Value::Bool(false));
    raw.insert("setup".to_string(), Value::Table(setup_table));
    raw.insert("features".to_string(), Value::Table(features_table));
    raw.insert("resources".to_string(), Value::Table(resources_table));
    if !repo.github_repo.is_empty() {
        raw.insert("github_repo".to_string(), sv(&repo.github_repo));
    }
    if let Some(env_file) = opts.values.get("env-file") {
        raw.insert("env_file".to_string(), sv(env_file));
    }
    let config = normalize_config(&Value::Table(raw))?;
    let warnings = validate_repo_setup(&config)?.warnings;
    let projects = ensure_projects_dir(root_dir)?;
    let dir = join_path(&projects, &id);
    let mut exists = false;
    if let Some(stat) = lstat(&dir) {
        exists = stat.is_dir() && !stat.file_type().is_symlink();
    }
    if exists && !opts.flags.contains("force") {
        return fail(format!(
            "project {} already exists; use --force to rewrite project.toml",
            id
        ));
    }
    if exists {
        if let Some(stat) = lstat(&dir) {
            if stat.file_type().is_symlink() {
                return fail(format!("{} must be a real directory", dir));
            }
        }
    } else {
        let res = (|| -> std::io::Result<()> {
            fs::create_dir(&dir)?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
            Ok(())
        })();
        if let Err(e) = res {
            return fail(format!("cannot create {}: {}", dir, e));
        }
    }
    let created_dir = !exists;
    let cleanup_created_dir = |dir: &str| {
        if created_dir {
            let _ = fs::remove_dir(dir);
        }
    };
    let config_path = join_path(&dir, "project.toml");
    let tmp = format!("{}.tmp-{}", config_path, std::process::id());
    let rendered = render_config_toml(&config);
    let mut staged_env = match stage_env_file(&dir, &config, &[], false, &[]) {
        Ok(staged) => staged,
        Err(e) => {
            cleanup_created_dir(&dir);
            return Err(e);
        }
    };
    let write_config_tmp = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o644)
            .open(&tmp)?;
        f.write_all(rendered.as_bytes())?;
        f.sync_all().ok();
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644))?;
        Ok(())
    })();
    if let Err(e) = write_config_tmp {
        let _ = fs::remove_file(&tmp);
        discard_staged_env(&mut staged_env);
        cleanup_created_dir(&dir);
        return fail(format!("cannot write {}: {}", config_path, e));
    }
    if let Err(e) = commit_staged_env(&mut staged_env) {
        let _ = fs::remove_file(&tmp);
        cleanup_created_dir(&dir);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, &config_path) {
        let _ = fs::remove_file(&tmp);
        let rollback = rollback_staged_env(&mut staged_env);
        cleanup_created_dir(&dir);
        let mut message = format!("cannot write {}: {}", config_path, e);
        if let Err(rb) = rollback {
            message.push_str(&format!("; rollback failed: {}", rb));
        }
        return fail(message);
    }
    println!(
        "Configured project {} at {}",
        id,
        display_path(root_dir, &dir)
    );
    println!(
        "  repo: {}{}",
        config.repo_path,
        if config.github_repo.is_empty() {
            String::new()
        } else {
            format!(" (GitHub {})", config.github_repo)
        }
    );
    println!(
        "  profile: {}; features: database={} visual={}; memory={} MiB",
        config.profile, config.features.database, config.features.visual, config.memory_total
    );
    for warning in warnings {
        println!("  warning: {}", warning);
    }
    println!("Next: deploy/ah up {} --build", id);
    Ok(())
}

use serde::Serialize;

#[derive(Serialize)]
#[serde(untagged)]
enum ListRow {
    Valid {
        project_id: String,
        active: bool,
        repo_path: String,
        github_repo: String,
        profile: String,
        database: bool,
        visual: bool,
        memory_mib: i64,
    },
    Error {
        project_id: String,
        error: String,
        active: bool,
    },
}

fn list_command(root_dir: &str, argv: &[String]) -> Result<()> {
    let opts = parse_options(argv, &[], &["json"])?;
    if !opts.positional.is_empty() {
        return fail("usage: deploy/ah list [--json]");
    }
    let dir = projects_dir(root_dir);
    let mut names: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir && is_project_id(&name) {
                names.push(name);
            }
        }
    }
    names.sort();
    let active = read_active(root_dir)?;
    let mut rows: Vec<ListRow> = Vec::new();
    for name in names {
        let project_path = join_path(&dir, &name);
        match load_project_config(&project_path) {
            Err(error) => rows.push(ListRow::Error {
                project_id: name.clone(),
                error: error.0,
                active: name == active,
            }),
            Ok(config) => rows.push(ListRow::Valid {
                project_id: config.project_id.clone(),
                active: config.project_id == active,
                repo_path: config.repo_path,
                github_repo: config.github_repo,
                profile: config.profile,
                database: config.features.database,
                visual: config.features.visual,
                memory_mib: config.memory_total,
            }),
        }
    }
    if opts.flags.contains("json") {
        let text = serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".to_string());
        println!("{}", text);
        return Ok(());
    }
    if rows.is_empty() {
        println!("No projects configured. Run: deploy/ah add <id> --repo <path-or-github-url>");
        return Ok(());
    }
    for row in rows {
        match row {
            ListRow::Error {
                project_id,
                error,
                active,
            } => {
                println!(
                    "{} {}  invalid: {}",
                    if active { "*" } else { " " },
                    project_id,
                    error
                );
            }
            ListRow::Valid {
                project_id,
                active,
                repo_path,
                profile,
                database,
                visual,
                memory_mib,
                ..
            } => {
                println!(
                    "{} {}  profile={} db={} visual={} mem={}MiB  {}",
                    if active { "*" } else { " " },
                    project_id,
                    profile,
                    database,
                    visual,
                    memory_mib,
                    repo_path
                );
            }
        }
    }
    Ok(())
}

struct ExecResult {
    status: i32,
    stdout: String,
    stderr: String,
}

fn env_vec_set(env: &mut Vec<(String, String)>, key: &str, value: String) {
    if let Some(existing) = env.iter_mut().find(|(k, _)| k == key) {
        existing.1 = value;
    } else {
        env.push((key.to_string(), value));
    }
}

fn docker_binary() -> String {
    std::env::var("AH_DOCKER_BIN")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "docker".to_string())
}

fn default_exec(
    cmd: &str,
    args: &[String],
    cwd: &str,
    env: &[(String, String)],
) -> Result<ExecResult> {
    let mut command = Command::new(cmd);
    command.args(args);
    command.current_dir(cwd);
    command.env_clear();
    for (k, v) in env {
        command.env(k, v);
    }
    let output = match command.output() {
        Ok(o) => o,
        Err(e) => return fail(format!("cannot run {}: {}", cmd, e)),
    };
    let status = output.status.code().unwrap_or(1);
    Ok(ExecResult {
        status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn slice_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn compose_error_detail(result: &ExecResult) -> String {
    let raw = if !result.stderr.is_empty() {
        result.stderr.as_str()
    } else {
        result.stdout.as_str()
    };
    slice_chars(raw.trim(), 2000)
}

struct Runner {
    root_dir: String,
    config: Config,
    stack: String,
    env_path: String,
    files: Vec<String>,
}

impl Runner {
    fn compose(
        &self,
        args: &[String],
        extra_env: &[(String, String)],
        check: bool,
    ) -> Result<ExecResult> {
        let mut full_args: Vec<String> = vec![
            "compose".to_string(),
            "--env-file".to_string(),
            self.env_path.clone(),
            "-p".to_string(),
            self.stack.clone(),
        ];
        full_args.extend(self.files.clone());
        full_args.extend(args.iter().cloned());
        let mut env = compose_env_for_project(&HashMap::new(), &self.config);
        for (k, v) in extra_env {
            env_vec_set(&mut env, k, v.clone());
        }
        let result = default_exec(&docker_binary(), &full_args, &self.root_dir, &env)?;
        if check && result.status != 0 {
            let detail = compose_error_detail(&result);
            let first = args.first().map(|s| s.as_str()).unwrap_or("");
            if detail.is_empty() {
                return fail(format!("docker compose {} failed", first));
            }
            return fail(format!("docker compose {} failed: {}", first, detail));
        }
        Ok(result)
    }

    fn orch(
        &self,
        cli_args: &[String],
        token: &str,
        extra_volumes: &[String],
        allow_failure: bool,
    ) -> Result<ExecResult> {
        let mut run_args: Vec<String> = vec![
            "run".to_string(),
            "--rm".to_string(),
            "--no-deps".to_string(),
            "-T".to_string(),
        ];
        for volume in extra_volumes {
            run_args.push("-v".to_string());
            run_args.push(volume.clone());
        }
        if !token.is_empty() {
            run_args.push("-e".to_string());
            run_args.push("ORCHESTRATOR_TOKEN".to_string());
        }
        run_args.push("orchestrator".to_string());
        run_args.push("--db".to_string());
        run_args.push("/data/orchestrator.db".to_string());
        run_args.extend(cli_args.iter().cloned());
        let mut extra_env: Vec<(String, String)> = Vec::new();
        if !token.is_empty() {
            extra_env.push(("ORCHESTRATOR_TOKEN".to_string(), token.to_string()));
        }
        self.compose(&run_args, &extra_env, !allow_failure)
    }
}

fn create_runner(root_dir: &str, config: &Config, _env_info: &EnvInfo) -> Result<Runner> {
    let stack = project_stack_name(config);
    let dir = project_dir(root_dir, &config.project_id)?;
    let env_path = project_env_path(&dir, config);
    let files = compose_file_args(root_dir, config);
    Ok(Runner {
        root_dir: root_dir.to_string(),
        config: config.clone(),
        stack,
        env_path,
        files,
    })
}

fn load_profile(root_dir: &str, profile_id: &str) -> Result<JsonValue> {
    let file = join_path(
        &join_path(&join_path(root_dir, "profiles"), profile_id),
        "1.json",
    );
    let shown = display_path(root_dir, &file);
    let stat = match lstat(&file) {
        Some(s) => s,
        None => return fail(format!("profile file missing: {}", shown)),
    };
    if stat.file_type().is_symlink() || !stat.is_file() {
        return fail(format!("profile file must be a regular file: {}", shown));
    }
    let bytes = match fs::read(&file) {
        Ok(b) => b,
        Err(e) => return fail(format!("profile {} is invalid JSON: {}", shown, e)),
    };
    let text = String::from_utf8_lossy(&bytes);
    let body: JsonValue = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => return fail(format!("profile {} is invalid JSON: {}", shown, e)),
    };
    if !body.is_object() {
        return fail(format!("profile {} must be a JSON object", profile_id));
    }
    Ok(body)
}

fn has_controller(text: &str, controller: &str) -> bool {
    text.split_whitespace().any(|token| {
        let token = token.strip_prefix('+').unwrap_or(token);
        token == controller
    })
}

fn check_cgroup(env_values: &HashMap<String, String>, skip: bool) -> Result<Option<String>> {
    if skip {
        return Ok(None);
    }
    let from_env =
        |key: &str| -> Option<String> { env_values.get(key).filter(|v| !v.is_empty()).cloned() };
    let root = from_env("CI_CGROUP_ROOT")
        .or_else(|| {
            std::env::var("CI_CGROUP_ROOT")
                .ok()
                .filter(|v| !v.is_empty())
        })
        .unwrap_or_else(|| "/sys/fs/cgroup/agentic-heaven-ci".to_string());
    let stat = match lstat(&root) {
        Some(s) => s,
        None => {
            return fail(format!(
                "cgroup root {} is missing; run: sudo env CI_CGROUP_OWNER=0:0 bash deploy/setup-ci-cgroup.sh {}",
                root, root
            ))
        }
    };
    if stat.file_type().is_symlink() || !stat.is_dir() {
        return fail(format!("cgroup root {} must be a real directory", root));
    }
    for name in ["cgroup.controllers", "cgroup.subtree_control"] {
        let file = join_path(&root, name);
        let text = match fs::read_to_string(&file) {
            Ok(t) => t,
            Err(_) => {
                return fail(format!(
                    "cgroup root {} is missing {}; run deploy/setup-ci-cgroup.sh as root",
                    root, name
                ))
            }
        };
        for controller in ["cpu", "memory", "pids"] {
            if !has_controller(&text, controller) {
                return fail(format!(
                    "cgroup root {} does not delegate {}; run deploy/setup-ci-cgroup.sh as root",
                    root, controller
                ));
            }
        }
    }
    Ok(Some(root))
}

fn parse_json_output(result: &ExecResult, label: &str) -> Result<JsonValue> {
    let text = result.stdout.trim();
    match serde_json::from_str::<JsonValue>(text) {
        Ok(v) => Ok(v),
        Err(_) => {
            let shown = if text.is_empty() {
                "(empty output)".to_string()
            } else {
                slice_chars(text, 300)
            };
            fail(format!("{} returned invalid JSON: {}", label, shown))
        }
    }
}

fn call_tool(
    runner: &Runner,
    token: &str,
    name: &str,
    payload: &JsonValue,
    allow_failure: bool,
) -> Result<ExecResult> {
    let payload_text = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    let args = vec![
        "call-tool".to_string(),
        "--name".to_string(),
        name.to_string(),
        "--args-json".to_string(),
        payload_text,
    ];
    let result = runner.orch(&args, token, &[], allow_failure)?;
    if allow_failure {
        return Ok(result);
    }
    let _parsed = parse_json_output(&result, name)?;
    Ok(result)
}

fn call_tool_json(
    runner: &Runner,
    token: &str,
    name: &str,
    payload: &JsonValue,
) -> Result<JsonValue> {
    let payload_text = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    let args = vec![
        "call-tool".to_string(),
        "--name".to_string(),
        name.to_string(),
        "--args-json".to_string(),
        payload_text,
    ];
    let result = runner.orch(&args, token, &[], false)?;
    parse_json_output(&result, name)
}

fn result_text(result: &ExecResult) -> String {
    format!("{}\n{}", result.stderr, result.stdout)
        .trim()
        .to_string()
}

fn looks_unauthorized(result: &ExecResult) -> bool {
    let lower = result_text(result).to_lowercase();
    lower.contains("unauthorized")
        || lower.contains("unauthorised")
        || lower.contains("invalid token")
        || lower.contains("missing token")
        || lower.contains("401")
}

fn json_token_field(value: &JsonValue, key: &str) -> Option<String> {
    value
        .as_object()
        .and_then(|m| m.get(key))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

fn issue_admin_token(runner: &Runner) -> Result<String> {
    let result = runner.orch(&["issue-admin-token".to_string()], "", &[], false)?;
    let out = parse_json_output(&result, "issue-admin-token")?;
    match json_token_field(&out, "token") {
        Some(t) => Ok(t),
        None => fail("orchestrator returned no admin token"),
    }
}

fn issue_worker_token(
    runner: &Runner,
    project_id: &str,
    role: &str,
    worker_id: &str,
    agent_id: &str,
) -> Result<String> {
    let args = vec![
        "issue-worker-token".to_string(),
        "--project-id".to_string(),
        project_id.to_string(),
        "--worker-id".to_string(),
        worker_id.to_string(),
        "--agent-id".to_string(),
        agent_id.to_string(),
        "--role".to_string(),
        role.to_string(),
    ];
    let result = runner.orch(&args, "", &[], false)?;
    let out = parse_json_output(&result, "issue-worker-token")?;
    match json_token_field(&out, "token") {
        Some(t) => Ok(t),
        None => fail(format!("orchestrator returned no {} token", role)),
    }
}

fn issue_workspace_token(runner: &Runner) -> Result<String> {
    let args = vec![
        "issue-workspace-operator-token".to_string(),
        "--operator-id".to_string(),
        "owner".to_string(),
    ];
    let result = runner.orch(&args, "", &[], false)?;
    let out = parse_json_output(&result, "issue-workspace-operator-token")?;
    match json_token_field(&out, "token") {
        Some(t) => Ok(t),
        None => fail("orchestrator returned no workspace operator token"),
    }
}

fn env_truthy(values: &HashMap<String, String>, key: &str) -> bool {
    values.get(key).map(|v| !v.is_empty()).unwrap_or(false)
}

fn github_credentials_present(env_values: &HashMap<String, String>) -> bool {
    env_truthy(env_values, "GITHUB_APP_ID")
        && env_truthy(env_values, "GITHUB_APP_INSTALLATION_ID")
        && (env_truthy(env_values, "GITHUB_APP_PRIVATE_KEY_B64")
            || env_truthy(env_values, "GITHUB_APP_PRIVATE_KEY"))
}

fn sync_project_repo(
    runner: &Runner,
    config: &Config,
    env_values: &HashMap<String, String>,
    sync_flag: bool,
    warnings: &mut Vec<String>,
) -> Result<bool> {
    if !config.github_repo.is_empty() {
        if !github_credentials_present(env_values) {
            return fail(format!(
                "GitHub sync for {} needs GITHUB_APP_ID, GITHUB_APP_INSTALLATION_ID and GITHUB_APP_PRIVATE_KEY_B64 (or GITHUB_APP_PRIVATE_KEY) in {}; add them or pass --no-sync",
                config.github_repo, config.env_file
            ));
        }
        let args = vec![
            "sync-repo".to_string(),
            "--workspace-root".to_string(),
            "/data/workspace".to_string(),
            "--project-id".to_string(),
            config.project_id.clone(),
            "--base-branch".to_string(),
            config.base_branch.clone(),
            "--direction".to_string(),
            "pull".to_string(),
            "--github-repo".to_string(),
            config.github_repo.clone(),
        ];
        runner.orch(&args, "", &[], false)?;
        return Ok(true);
    }
    let source = &config.repo_path;
    let stat = lstat(source);
    let stat = match stat {
        Some(s) => s,
        None => {
            if sync_flag {
                return fail(format!(
                    "repo_path {} does not exist; cannot sync it",
                    source
                ));
            }
            warnings.push(format!(
                "repo_path {} does not exist yet; skipping initial repository sync",
                source
            ));
            return Ok(false);
        }
    };
    if stat.file_type().is_symlink() || !stat.is_dir() {
        return fail(format!("repo_path {} must be a real directory", source));
    }
    let git_mark = lstat(&join_path(source, ".git"))
        .map(|s| s.is_dir() || s.is_file())
        .unwrap_or(false);
    if !git_mark {
        if sync_flag {
            return fail(format!(
                "repo_path {} is not a git repository; cannot sync it",
                source
            ));
        }
        warnings.push(format!(
            "repo_path {} is not a git repository; skipping initial repository sync",
            source
        ));
        return Ok(false);
    }
    if source.contains(':') || source.contains(',') {
        return fail("repo_path containing ':' or ',' is not supported for local repository sync");
    }
    let args = vec![
        "sync-repo".to_string(),
        "--workspace-root".to_string(),
        "/data/workspace".to_string(),
        "--project-id".to_string(),
        config.project_id.clone(),
        "--base-branch".to_string(),
        config.base_branch.clone(),
        "--direction".to_string(),
        "pull".to_string(),
        "--source".to_string(),
        "/source".to_string(),
    ];
    let volumes = vec![format!("{}:/source:ro", source)];
    runner.orch(&args, "", &volumes, false)?;
    Ok(true)
}

struct CmdOptions {
    build: bool,
    sync: bool,
    no_sync: bool,
    reissue_tokens: bool,
    skip_cgroup_check: bool,
}

fn json_truthy(v: &JsonValue) -> bool {
    match v {
        JsonValue::Null => false,
        JsonValue::Bool(b) => *b,
        JsonValue::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        JsonValue::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn set_update(updates: &mut Vec<(String, String)>, key: &str, value: String) {
    if let Some(existing) = updates.iter_mut().find(|(k, _)| k == key) {
        existing.1 = value;
    } else {
        updates.push((key.to_string(), value));
    }
}

fn project_update_args(config: &Config) -> JsonValue {
    let mut map = Map::new();
    map.insert(
        "project_id".into(),
        JsonValue::String(config.project_id.clone()),
    );
    map.insert("ci_config".into(), json!({ "cmd": config.ci_cmd }));
    map.insert(
        "smoke_test_cmd".into(),
        JsonValue::String(config.smoke_test_cmd.clone()),
    );
    map.insert(
        "required_approvals".into(),
        json!(config.required_approvals),
    );
    map.insert(
        "ticket_ready_mode".into(),
        JsonValue::String(config.ticket_ready_mode.clone()),
    );
    map.insert(
        "human_approval_required".into(),
        JsonValue::Bool(config.human_approval_required),
    );
    map.insert("auto_merge".into(), JsonValue::Bool(config.auto_merge));
    map.insert(
        "repo_path".into(),
        JsonValue::String(config.repo_path.clone()),
    );
    if !config.github_repo.is_empty() {
        map.insert(
            "github_repo".into(),
            JsonValue::String(config.github_repo.clone()),
        );
    }
    JsonValue::Object(map)
}

struct BootstrapResult {
    runner: Runner,
    warnings: Vec<String>,
}

fn bootstrap_project(
    root_dir: &str,
    config: &Config,
    options: &CmdOptions,
) -> Result<BootstrapResult> {
    let dir = project_dir(root_dir, &config.project_id)?;
    ensure_env_file(&dir, config, &[], false, &[])?;
    let env_info = read_project_env(&dir, config)?;
    let runner = create_runner(root_dir, config, &env_info)?;
    let mut warnings: Vec<String> = Vec::new();
    let mut updates: Vec<(String, String)> = Vec::new();
    let mut force_keys: HashSet<String> = HashSet::new();

    let old_admin = env_info
        .values
        .get("ORCHESTRATOR_ADMIN_TOKEN")
        .cloned()
        .unwrap_or_default();
    let mut admin = old_admin.clone();
    let mut projects: Option<JsonValue> = None;
    let mut admin_was_reissued = false;
    if !admin.is_empty() {
        let check = call_tool(&runner, &admin, "list_projects", &json!({}), true)?;
        if check.status == 0 {
            projects = Some(parse_json_output(&check, "list_projects")?);
        } else if !looks_unauthorized(&check) {
            let detail = result_text(&check);
            return fail(format!(
                "cannot verify ORCHESTRATOR_ADMIN_TOKEN: {}",
                if detail.is_empty() {
                    "orchestrator command failed".to_string()
                } else {
                    detail
                }
            ));
        } else if !options.reissue_tokens {
            return fail(format!(
                "ORCHESTRATOR_ADMIN_TOKEN in {} was rejected by the orchestrator (database reset or different volume); re-run with --reissue-tokens to replace it",
                config.env_file
            ));
        }
    }
    let projects_arr: Vec<JsonValue> = match projects {
        Some(JsonValue::Array(arr)) => arr,
        _ => {
            admin_was_reissued = !old_admin.is_empty();
            admin = issue_admin_token(&runner)?;
            set_update(&mut updates, "ORCHESTRATOR_ADMIN_TOKEN", admin.clone());
            if !old_admin.is_empty() {
                force_keys.insert("ORCHESTRATOR_ADMIN_TOKEN".to_string());
            }
            let listed = call_tool_json(&runner, &admin, "list_projects", &json!({}))?;
            match listed {
                JsonValue::Array(arr) => arr,
                _ => return fail("list_projects returned an unexpected response"),
            }
        }
    };

    let project_id = config.project_id.clone();
    let existing = projects_arr
        .iter()
        .find(|item| {
            item.get("project_id")
                .and_then(|v| v.as_str())
                .map(|s| s == project_id)
                .unwrap_or(false)
        })
        .cloned();
    let mut created = false;
    if existing.is_none() {
        let args = project_update_args(config);
        call_tool(&runner, &admin, "register_project", &args, false)?;
        created = true;
    } else if let Some(existing) = existing {
        if let Some(status_val) = existing.get("status") {
            if json_truthy(status_val) && status_val.as_str() != Some("active") {
                let shown = status_val
                    .as_str()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| status_val.to_string());
                return fail(format!(
                    "project {} is {}; archived projects cannot be activated by deploy/ah",
                    project_id, shown
                ));
            }
        }
        call_tool(
            &runner,
            &admin,
            "update_project",
            &project_update_args(config),
            false,
        )?;
    }

    let profile = load_profile(root_dir, &config.profile)?;
    let mut profile_args = Map::new();
    profile_args.insert("project_id".into(), JsonValue::String(project_id.clone()));
    profile_args.insert(
        "profile_id".into(),
        JsonValue::String(config.profile.clone()),
    );
    profile_args.insert("version".into(), json!(1));
    let profile_args_val = JsonValue::Object(profile_args.clone());
    let mut register_profile = profile_args;
    register_profile.insert("profile".into(), profile);
    call_tool(
        &runner,
        &admin,
        "register_profile",
        &JsonValue::Object(register_profile),
        false,
    )?;
    call_tool(&runner, &admin, "approve_profile", &profile_args_val, false)?;
    call_tool(
        &runner,
        &admin,
        "select_project_profile",
        &profile_args_val,
        false,
    )?;

    let should_sync = options.sync || (created && !options.no_sync);
    let mut synced = false;
    if should_sync {
        synced = sync_project_repo(
            &runner,
            config,
            &env_info.values,
            options.sync,
            &mut warnings,
        )?;
    }
    if synced {
        call_tool(
            &runner,
            &admin,
            "update_project",
            &json!({ "project_id": project_id, "repo_path": config.repo_path, "refresh_stack": true }),
            false,
        )?;
    }

    let roles = [
        ("WORKER_TOKEN", "worker", "worker", "worker"),
        ("VALIDATOR_TOKEN", "validator", "validator-1", "validator-1"),
        ("REVIEWER_TOKEN", "reviewer", "reviewer-1", "reviewer-1"),
        ("PM_TOKEN", "pm", "pm-agent", "pm-agent"),
        ("OWNER_TOKEN", "owner", "owner", "owner"),
    ];
    for (key, role, worker_id, agent_id) in roles {
        let current = env_info.values.get(key).cloned().unwrap_or_default();
        if current.is_empty() || created || options.reissue_tokens {
            let token = issue_worker_token(&runner, &project_id, role, worker_id, agent_id)?;
            set_update(&mut updates, key, token);
            if !current.is_empty() {
                force_keys.insert(key.to_string());
            }
        }
    }
    let current_workspace = env_info
        .values
        .get("OPENBOT_WORKSPACE_TOKEN")
        .cloned()
        .unwrap_or_default();
    if current_workspace.is_empty() || admin_was_reissued || options.reissue_tokens {
        let token = issue_workspace_token(&runner)?;
        set_update(&mut updates, "OPENBOT_WORKSPACE_TOKEN", token);
        if !current_workspace.is_empty() {
            force_keys.insert("OPENBOT_WORKSPACE_TOKEN".to_string());
        }
    }
    let force_vec: Vec<String> = force_keys.into_iter().collect();
    ensure_env_file(&dir, config, &updates, false, &force_vec)?;
    let _ = read_project_env(&dir, config)?;
    Ok(BootstrapResult { runner, warnings })
}

fn start_project(root_dir: &str, config: &Config, cmd_options: &CmdOptions) -> Result<()> {
    let id = &config.project_id;
    let setup = validate_repo_setup(config)?;
    for warning in &setup.warnings {
        println!("warning: {}", warning);
    }
    let dir = project_dir(root_dir, id)?;
    ensure_env_file(&dir, config, &[], false, &[])?;
    let env_info = read_project_env(&dir, config)?;
    check_cgroup(&env_info.values, cmd_options.skip_cgroup_check)?;
    if cmd_options.build {
        let build_runner = create_runner(root_dir, config, &env_info)?;
        println!(
            "Building project {} stack ({})...",
            id,
            project_stack_name(config)
        );
        build_runner.compose(&["build".to_string()], &[], true)?;
    }
    let bootstrap = bootstrap_project(root_dir, config, cmd_options)?;
    for warning in &bootstrap.warnings {
        println!("warning: {}", warning);
    }
    let runner = bootstrap.runner;
    write_active(root_dir, id)?;
    let up_result = runner.compose(
        &["up".to_string(), "-d".to_string(), "--wait".to_string()],
        &[],
        true,
    );
    if let Err(error) = up_result {
        let _ = runner.compose(
            &[
                "down".to_string(),
                "--remove-orphans".to_string(),
                "-t".to_string(),
                "1".to_string(),
            ],
            &[],
            false,
        );
        let _ = clear_active(root_dir, Some(id));
        return Err(error);
    }
    let env_info = read_project_env(&dir, config)?;
    let openbot_port = env_info
        .values
        .get("OPENBOT_HOST_PORT")
        .filter(|v| !v.is_empty())
        .cloned()
        .unwrap_or_else(|| "8089".to_string());
    println!(
        "Active project {} is running (stack {})",
        id,
        project_stack_name(config)
    );
    println!(
        "  OpenBot: http://127.0.0.1:{}  Orchestrator: http://127.0.0.1:8765/health",
        openbot_port
    );
    println!(
        "  profile={} database={} visual={} memory={} MiB",
        config.profile, config.features.database, config.features.visual, config.memory_total
    );
    println!(
        "  Secrets are only in {} (0600); inspect with: deploy/ah config {}",
        display_path(root_dir, &project_env_path(&dir, config)),
        id
    );
    Ok(())
}

fn up_options_from_parsed(flags: &HashSet<String>) -> Result<CmdOptions> {
    if flags.contains("sync") && flags.contains("no-sync") {
        return fail("--sync and --no-sync are mutually exclusive");
    }
    Ok(CmdOptions {
        build: flags.contains("build"),
        sync: flags.contains("sync"),
        no_sync: flags.contains("no-sync"),
        reissue_tokens: flags.contains("reissue-tokens"),
        skip_cgroup_check: flags.contains("skip-cgroup-check"),
    })
}

fn configured_project_exists(root_dir: &str, id: &str) -> Result<bool> {
    project_id_or_fail(id)?;
    let path = join_path(&projects_dir(root_dir), id);
    Ok(match lstat(&path) {
        Some(stat) => stat.is_dir() && !stat.file_type().is_symlink(),
        None => false,
    })
}

fn add_args_from_parsed(
    id: &str,
    values: &HashMap<String, String>,
    flags: &HashSet<String>,
    allowed_flags: &[&str],
) -> Vec<String> {
    let mut args = vec![id.to_string()];
    for key in ADD_VALUE_KEYS {
        if let Some(value) = values.get(key) {
            args.push(format!("--{}", key));
            args.push(value.clone());
        } else if key == "env-file" {
            // ADD_VALUE_KEYS has "env-file" hyphen; handled by same name above.
        }
    }
    for flag in allowed_flags {
        if flags.contains(*flag) {
            args.push(format!("--{}", flag));
        }
    }
    args
}

fn up_command(root_dir: &str, argv: &[String]) -> Result<()> {
    let opts = parse_options(argv, &UP_VALUE_KEYS, &UP_FLAG_KEYS)?;
    if opts.positional.len() != 1 {
        return fail("usage: deploy/ah up <project_id> [--repo <path-or-github-url>] [--build] [--sync|--no-sync]");
    }
    let id = project_id_or_fail(&opts.positional[0])?;
    let cmd_options = up_options_from_parsed(&opts.flags)?;
    if !configured_project_exists(root_dir, &id)? {
        if !opts.values.contains_key("repo") {
            return fail(format!(
                "project {} is not configured; run: deploy/ah add {} --repo <path-or-github-url>",
                id, id
            ));
        }
        let add_args = add_args_from_parsed(&id, &opts.values, &opts.flags, &ADD_FLAG_KEYS);
        add_command(root_dir, &add_args)?;
    }
    let active = read_active(root_dir)?;
    if !active.is_empty() && active != id {
        return fail(format!(
            "project {} is active; one project runs at a time. Run: deploy/ah switch {}",
            active, id
        ));
    }
    let config = load_project_config(&project_dir(root_dir, &id)?)?;
    if config.project_id != id {
        return fail(format!(
            "project.toml project_id {} does not match directory {}",
            config.project_id, id
        ));
    }
    start_project(root_dir, &config, &cmd_options)
}

fn stop_project(root_dir: &str, id: &str, volumes: bool) -> Result<()> {
    let dir = project_dir(root_dir, id)?;
    let config = load_project_config(&dir)?;
    if config.project_id != id {
        return fail(format!(
            "project.toml project_id {} does not match directory {}",
            config.project_id, id
        ));
    }
    ensure_env_file(&dir, &config, &[], false, &[])?;
    let env_info = read_project_env(&dir, &config)?;
    let runner = create_runner(root_dir, &config, &env_info)?;
    let mut args = vec![
        "down".to_string(),
        "-t".to_string(),
        "1".to_string(),
        "--remove-orphans".to_string(),
    ];
    if volumes {
        args.push("-v".to_string());
    }
    runner.compose(&args, &[], true)?;
    clear_active(root_dir, Some(id))?;
    println!(
        "Stopped project {} stack ({}){}",
        id,
        project_stack_name(&config),
        if volumes {
            " and removed volumes"
        } else {
            "; volumes preserved"
        }
    );
    Ok(())
}

fn down_command(root_dir: &str, argv: &[String]) -> Result<()> {
    let opts = parse_options(argv, &[], &["volumes"])?;
    if opts.positional.len() > 1 {
        return fail("usage: deploy/ah down [project_id] [--volumes]");
    }
    let mut raw = opts.positional.first().cloned().unwrap_or_default();
    if raw.is_empty() {
        raw = read_active(root_dir)?;
    }
    if raw.is_empty() {
        return fail("no active project; usage: deploy/ah down <project_id>");
    }
    let id = project_id_or_fail(&raw)?;
    stop_project(root_dir, &id, opts.flags.contains("volumes"))
}

fn switch_command(root_dir: &str, argv: &[String]) -> Result<()> {
    let opts = parse_options(argv, &UP_VALUE_KEYS, &UP_FLAG_KEYS)?;
    if opts.positional.len() != 1 {
        return fail(
            "usage: deploy/ah switch <project_id> [--repo <path-or-github-url>] [--build]",
        );
    }
    let id = project_id_or_fail(&opts.positional[0])?;
    let cmd_options = up_options_from_parsed(&opts.flags)?;
    if !configured_project_exists(root_dir, &id)? {
        if !opts.values.contains_key("repo") {
            return fail(format!(
                "project {} is not configured; run: deploy/ah add {} --repo <path-or-github-url>",
                id, id
            ));
        }
        let add_args = add_args_from_parsed(&id, &opts.values, &opts.flags, &ADD_FLAG_KEYS);
        add_command(root_dir, &add_args)?;
    }
    let dir = project_dir(root_dir, &id)?;
    let config = load_project_config(&dir)?;
    if config.project_id != id {
        return fail(format!(
            "project.toml project_id {} does not match directory {}",
            config.project_id, id
        ));
    }
    validate_repo_setup(&config)?;
    let active = read_active(root_dir)?;
    if !active.is_empty() && active != id {
        stop_project(root_dir, &active, false)?;
    }
    start_project(root_dir, &config, &cmd_options)
}

#[derive(Serialize)]
struct StatusEmpty {
    active: String,
    projects: Vec<JsonValue>,
}

#[derive(Serialize)]
struct StatusOutput {
    active: String,
    project_id: String,
    stack: String,
    profile: String,
    repo_path: String,
    memory_mib: i64,
    compose_ps: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn status_command(root_dir: &str, argv: &[String]) -> Result<()> {
    let opts = parse_options(argv, &[], &["json"])?;
    if opts.positional.len() > 1 {
        return fail("usage: deploy/ah status [project_id] [--json]");
    }
    let active = read_active(root_dir)?;
    let id = match opts.positional.first() {
        Some(raw) => project_id_or_fail(raw)?,
        None => active.clone(),
    };
    if id.is_empty() {
        if opts.flags.contains("json") {
            let text = serde_json::to_string_pretty(&StatusEmpty {
                active: String::new(),
                projects: Vec::new(),
            })
            .unwrap_or_else(|_| "{}".to_string());
            println!("{}", text);
        } else {
            println!("No active project. Run: deploy/ah list");
        }
        return Ok(());
    }
    let config = load_project_config(&project_dir(root_dir, &id)?)?;
    let mut compose_ps = String::new();
    let mut ps_error = String::new();
    let ps_result: Result<()> = (|| {
        let dir = project_dir(root_dir, &id)?;
        let env_info = read_project_env(&dir, &config)?;
        let runner = create_runner(root_dir, &config, &env_info)?;
        let result = runner.compose(&["ps".to_string()], &[], false)?;
        compose_ps = result.stdout.trim().to_string();
        if result.status != 0 {
            let raw = if !result.stderr.is_empty() {
                result.stderr.as_str()
            } else {
                result.stdout.as_str()
            };
            ps_error = slice_chars(raw.trim(), 2000);
        }
        Ok(())
    })();
    if let Err(error) = ps_result {
        ps_error = error.0;
    }
    if opts.flags.contains("json") {
        let output = StatusOutput {
            active: active.clone(),
            project_id: id.clone(),
            stack: project_stack_name(&config),
            profile: config.profile.clone(),
            repo_path: config.repo_path.clone(),
            memory_mib: config.memory_total,
            compose_ps,
            error: if ps_error.is_empty() {
                None
            } else {
                Some(ps_error.clone())
            },
        };
        let text = serde_json::to_string_pretty(&output).unwrap_or_else(|_| "{}".to_string());
        println!("{}", text);
        return Ok(());
    }
    println!(
        "active: {}",
        if active.is_empty() { "none" } else { &active }
    );
    println!(
        "project: {} (stack {}, profile={}, memory={} MiB)",
        id,
        project_stack_name(&config),
        config.profile,
        config.memory_total
    );
    if !compose_ps.is_empty() {
        println!("{}", compose_ps);
    }
    if !ps_error.is_empty() {
        println!("warning: {}", ps_error);
    }
    Ok(())
}

#[derive(Serialize, Clone)]
struct EnvState {
    exists: bool,
    mode: Option<String>,
    missing_generated: Vec<String>,
    missing_bootstrap: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct ConfigSummary {
    project_dir: String,
    stack: String,
    active: bool,
    config: Config,
    setup_warnings: Vec<String>,
    env_file: String,
    env: EnvState,
    compose_files: Vec<String>,
}

fn config_command(root_dir: &str, argv: &[String]) -> Result<()> {
    let opts = parse_options(argv, &[], &["json", "toml"])?;
    if opts.positional.len() != 1 {
        return fail("usage: deploy/ah config <project_id> [--json|--toml]");
    }
    let id = project_id_or_fail(&opts.positional[0])?;
    let dir = project_dir(root_dir, &id)?;
    let config = load_project_config(&dir)?;
    let setup = validate_repo_setup(&config)?;
    let env_path = project_env_path(&dir, &config);
    let mut env_state = EnvState {
        exists: false,
        mode: None,
        missing_generated: required_secret_keys(&config, true),
        missing_bootstrap: required_secret_keys(&config, false),
        error: None,
    };
    match read_project_env(&dir, &config) {
        Ok(env_info) => {
            let generated = required_secret_keys(&config, true);
            let all = required_secret_keys(&config, false);
            let missing_generated = missing_secret_keys(&config, &env_info.values, true);
            let missing_bootstrap: Vec<String> = all
                .into_iter()
                .filter(|key| {
                    !generated.contains(key)
                        && !env_info
                            .values
                            .get(key)
                            .map(|v| !v.is_empty())
                            .unwrap_or(false)
                })
                .collect();
            env_state = EnvState {
                exists: true,
                mode: Some(format!("0{:o}", env_info.mode & 0o777)),
                missing_generated,
                missing_bootstrap,
                error: None,
            };
        }
        Err(error) => {
            env_state.error = Some(error.0);
        }
    }
    let compose_files: Vec<String> = compose_file_args(root_dir, &config)
        .into_iter()
        .enumerate()
        .filter(|(index, _)| index % 2 == 1)
        .map(|(_, item)| display_path(root_dir, &item))
        .collect();
    let summary = ConfigSummary {
        project_dir: display_path(root_dir, &dir),
        stack: project_stack_name(&config),
        active: read_active(root_dir)? == id,
        config: config.clone(),
        setup_warnings: setup.warnings,
        env_file: display_path(root_dir, &env_path),
        env: env_state.clone(),
        compose_files: compose_files.clone(),
    };
    if opts.flags.contains("json") {
        let text = serde_json::to_string_pretty(&summary).unwrap_or_else(|_| "{}".to_string());
        println!("{}", text);
        return Ok(());
    }
    if opts.flags.contains("toml") {
        println!("{}", render_config_toml(&config));
        return Ok(());
    }
    println!(
        "project: {}{}",
        config.project_id,
        if summary.active { " (active)" } else { "" }
    );
    println!(
        "stack: {}; profile={}; database={}; visual={}; memory={} MiB",
        summary.stack,
        config.profile,
        config.features.database,
        config.features.visual,
        config.memory_total
    );
    println!(
        "repo: {}{}",
        config.repo_path,
        if config.github_repo.is_empty() {
            String::new()
        } else {
            format!(" (GitHub {})", config.github_repo)
        }
    );
    println!("compose: {}", summary.compose_files.join(", "));
    println!(
        "env: {}{}",
        summary.env_file,
        if env_state.exists {
            format!(" (mode {})", env_state.mode.clone().unwrap_or_default())
        } else {
            " (missing)".to_string()
        }
    );
    if let Some(error) = &env_state.error {
        println!("  env note: {}", error);
    }
    if !env_state.missing_generated.is_empty() {
        println!(
            "  missing generated secrets (filled by deploy/ah up): {}",
            env_state.missing_generated.join(", ")
        );
    }
    if !env_state.missing_bootstrap.is_empty() {
        println!(
            "  missing bootstrap tokens (issued by deploy/ah up): {}",
            env_state.missing_bootstrap.join(", ")
        );
    }
    for warning in &summary.setup_warnings {
        println!("  warning: {}", warning);
    }
    Ok(())
}

fn init_command(root_dir: &str, argv: &[String]) -> Result<()> {
    if argv.is_empty() {
        let dir = ensure_projects_dir(root_dir)?;
        println!("Projects directory ready: {}", display_path(root_dir, &dir));
        return Ok(());
    }
    add_command(root_dir, argv)
}

const HELP_TEXT: &str = "Usage: deploy/ah <command> [options]

Commands:
  init [add-options]              Initialize projects dir or configure one project
  add <id> --repo <path|url>      Write deploy/projects/<id>/project.toml and 0600 .env
  up <id> [--repo ...] [--build]  Bootstrap and start the only active project stack
  switch <id>                     Stop the active stack (keep volumes), then start <id>
  down [<id>] [--volumes]         Stop a stack; volumes are preserved unless requested
  status [<id>] [--json]          Show active project and container status
  list [--json]                   List configured projects
  config <id> [--json|--toml]     Show non-secret config and missing env key names";

pub fn main(args: Vec<String>, root_dir: &str) -> i32 {
    let command = args
        .first()
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| "help".to_string());
    let rest: Vec<String> = if args.is_empty() {
        Vec::new()
    } else {
        args[1..].to_vec()
    };
    let result = match command.as_str() {
        "init" => init_command(root_dir, &rest),
        "add" => add_command(root_dir, &rest),
        "up" => up_command(root_dir, &rest),
        "switch" => switch_command(root_dir, &rest),
        "down" => down_command(root_dir, &rest),
        "status" => status_command(root_dir, &rest),
        "list" => list_command(root_dir, &rest),
        "config" => config_command(root_dir, &rest),
        "help" | "--help" | "-h" => {
            println!("{}", HELP_TEXT);
            Ok(())
        }
        _ => fail(format!("unknown command: {}", command)),
    };
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("error: {}", error.0);
            1
        }
    }
}
