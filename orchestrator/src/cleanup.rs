//! Rotina administrativa de limpeza de caches, temporarios e sobras.
//!
//! A limpeza e sempre por allowlist e pensada para rodar com seguranca em
//! rotina (cron/timer) ou sob demanda:
//! - temporarios `orchestrator-ci-*` no temp dir do sistema;
//! - cgroups `orchestrator-ci-*` esquecidos por crash do orchestrator;
//! - logs antigos em `workspace/ci-logs`;
//! - caches descartaveis dentro dos repositorios registrados (ex.: Exodus):
//!   `build/`, `client-exodus/`, `client-local/`, `generated/`, `engine/`,
//!   `tmp/`, `logs/`, `.cache/`, `node_modules/`, `__pycache__/`, `*.pyc`,
//!   `compile_commands.json`, `CMakeCache.txt` e diretorios de build CMake
//!   aninhados, sempre pulando arquivos versionados no git e symlinks;
//! - caches incrementais/tmp do `orchestrator/target` (o target inteiro so
//!   com `--include-infra-target`).
//!
//! Por padrao o comando apenas relata (`dry_run`); `--apply` executa.

use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use crate::cgroup::{self, CGROUP_RUN_PREFIX};

pub const CI_TEMP_PREFIX: &str = "orchestrator-ci-";

/// Diretorios de cache descartavel na raiz de um repositorio de projeto.
pub const REPO_CACHE_DIRS: [&str; 10] = [
    "build",
    "client-exodus",
    "client-local",
    "generated",
    "engine",
    ".cache",
    "node_modules",
    "__pycache__",
    "tmp",
    "logs",
];

/// Arquivos gerados na raiz do repositorio que sao apenas cache de build.
pub const REPO_CACHE_FILES: [&str; 2] = ["compile_commands.json", "CMakeCache.txt"];

#[derive(Debug, Clone)]
pub struct CleanupOptions {
    pub apply: bool,
    pub temp_dir: PathBuf,
    pub cgroup_root: Option<PathBuf>,
    pub workspace_root: Option<PathBuf>,
    pub repo_roots: Vec<PathBuf>,
    pub infra_root: Option<PathBuf>,
    pub min_age: Duration,
    pub log_max_age: Duration,
    pub include_infra_target: bool,
}

struct Report {
    apply: bool,
    matched_bytes: u64,
    matched_entries: u64,
    items: Vec<Value>,
    errors: Vec<Value>,
}

impl Report {
    fn new(apply: bool) -> Self {
        Self {
            apply,
            matched_bytes: 0,
            matched_entries: 0,
            items: Vec::new(),
            errors: Vec::new(),
        }
    }

    fn skip(&mut self, category: &str, path: &Path, reason: &str) {
        self.items.push(json!({
            "category": category,
            "path": path.to_string_lossy(),
            "action": "skipped",
            "reason": reason,
        }));
    }

    fn error(&mut self, category: &str, path: &Path, message: impl Into<String>) {
        self.errors.push(json!({
            "category": category,
            "path": path.to_string_lossy(),
            "error": message.into(),
        }));
    }

    fn remove_normal(&mut self, category: &str, path: &Path, reason: &str) {
        let (bytes, entries) = path_stats(path);
        if !self.apply {
            self.matched_bytes = self.matched_bytes.saturating_add(bytes);
            self.matched_entries = self.matched_entries.saturating_add(entries);
            self.items.push(json!({
                "category": category,
                "path": path.to_string_lossy(),
                "action": "would_remove",
                "bytes": bytes,
                "entries": entries,
                "reason": reason,
            }));
            return;
        }
        match remove_any(path) {
            Ok(()) => {
                self.matched_bytes = self.matched_bytes.saturating_add(bytes);
                self.matched_entries = self.matched_entries.saturating_add(entries);
                self.items.push(json!({
                    "category": category,
                    "path": path.to_string_lossy(),
                    "action": "removed",
                    "bytes": bytes,
                    "entries": entries,
                    "reason": reason,
                }));
            }
            Err(e) => self.error(category, path, format!("falha ao remover: {e}")),
        }
    }
}

fn path_stats(path: &Path) -> (u64, u64) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return (0, 0);
    };
    if meta.file_type().is_symlink() {
        return (0, 1);
    }
    if meta.is_dir() {
        let mut bytes = 0u64;
        let mut entries = 0u64;
        if let Ok(read) = fs::read_dir(path) {
            for entry in read.flatten() {
                let (b, e) = path_stats(&entry.path());
                bytes = bytes.saturating_add(b);
                entries = entries.saturating_add(e);
            }
        }
        return (bytes, entries);
    }
    (meta.len(), 1)
}

fn remove_any(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn old_enough(path: &Path, min_age: Duration) -> bool {
    if min_age.is_zero() {
        return true;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .map(|age| age >= min_age)
        .unwrap_or(false)
}

fn cleanup_temp_dirs(options: &CleanupOptions, report: &mut Report) {
    let Ok(entries) = fs::read_dir(&options.temp_dir) else {
        return;
    };
    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with(CI_TEMP_PREFIX).then(|| entry.path())
        })
        .collect();
    candidates.sort();
    for path in candidates {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            report.skip("temp", &path, "symlink ignorado");
            continue;
        }
        if !old_enough(&path, options.min_age) {
            continue;
        }
        report.remove_normal("temp", &path, "temporario de CI esquecido");
    }
}

fn cleanup_cgroups(options: &CleanupOptions, report: &mut Report) {
    let root = match options.cgroup_root.clone() {
        Some(root) => root,
        None => match cgroup::discover_root() {
            Ok(root) => root,
            Err(e) => {
                report.items.push(json!({
                    "category": "cgroup",
                    "path": Value::Null,
                    "action": "skipped",
                    "reason": format!("cgroup v2 delegado indisponivel: {e}"),
                }));
                return;
            }
        },
    };
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            report.skip("cgroup", &root, "cgroup root nao existe");
            return;
        }
        Err(_) => {
            report.error("cgroup", &root, "nao consegui ler o cgroup root");
            return;
        }
    };
    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with(CGROUP_RUN_PREFIX).then(|| entry.path())
        })
        .collect();
    candidates.sort();
    for path in candidates {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        if !old_enough(&path, options.min_age) {
            continue;
        }
        let procs_path = path.join("cgroup.procs");
        let has_procs = fs::read_to_string(&procs_path)
            .map(|text| !text.trim().is_empty())
            .unwrap_or(false);
        if !report.apply {
            report.items.push(json!({
                "category": "cgroup",
                "path": path.to_string_lossy(),
                "action": "would_remove",
                "bytes": 0,
                "entries": 0,
                "reason": if has_procs {
                    "cgroup de CI esquecido com processos; seria morto e removido"
                } else {
                    "cgroup de CI esquecido"
                },
            }));
            continue;
        }
        if has_procs {
            if let Err(e) = fs::write(path.join("cgroup.kill"), "1\n") {
                report.error("cgroup", &path, format!("falha ao matar cgroup: {e}"));
                continue;
            }
            let started = std::time::Instant::now();
            while started.elapsed() < Duration::from_secs(2) {
                let empty = fs::read_to_string(&procs_path)
                    .map(|text| text.trim().is_empty())
                    .unwrap_or(true);
                if empty {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        match fs::remove_dir(&path) {
            Ok(()) => report.items.push(json!({
                "category": "cgroup",
                "path": path.to_string_lossy(),
                "action": "removed",
                "bytes": 0,
                "entries": 0,
                "reason": "cgroup de CI esquecido",
            })),
            Err(e) => report.error("cgroup", &path, format!("falha ao remover cgroup: {e}")),
        }
    }
}

fn cleanup_ci_logs(options: &CleanupOptions, report: &mut Report) {
    let Some(workspace) = &options.workspace_root else {
        return;
    };
    let logs_root = workspace.join("ci-logs");
    if !logs_root.is_dir() {
        return;
    }
    let mut stack = vec![logs_root];
    let mut candidates = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if old_enough(&path, options.log_max_age) {
                candidates.push(path);
            }
        }
    }
    candidates.sort();
    for path in candidates {
        report.remove_normal("ci-log", &path, "log de CI antigo");
    }
}

fn cleanup_infra(options: &CleanupOptions, report: &mut Report) {
    let Some(infra) = &options.infra_root else {
        return;
    };
    let target = infra.join("orchestrator").join("target");
    if options.include_infra_target && target.is_dir() {
        if old_enough(&target, options.min_age) {
            report.remove_normal("infra-target", &target, "build cache do orchestrator");
        }
    } else {
        for rel in ["tmp", "debug/incremental", "release/incremental"] {
            let path = target.join(rel);
            if path.is_dir() && old_enough(&path, options.min_age) {
                report.remove_normal("infra-cache", &path, "cache incremental/tmp do cargo");
            }
        }
    }
}

fn git_tracked_files(root: &Path) -> Result<HashSet<String>, String> {
    if !root.join(".git").exists() {
        return Err("repo root nao e um repositorio git (arquivo .git ausente)".into());
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .env_clear()
        .env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into()),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "safe.directory")
        .env("GIT_CONFIG_VALUE_0", "*")
        .output()
        .map_err(|e| format!("falha ao executar git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git ls-files falhou: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let mut tracked = HashSet::new();
    for raw in out.stdout.split(|b| *b == 0) {
        if raw.is_empty() {
            continue;
        }
        tracked.insert(String::from_utf8_lossy(raw).to_string());
    }
    Ok(tracked)
}

fn has_tracked(tracked: &HashSet<String>, rel: &str) -> bool {
    if tracked.is_empty() {
        return false;
    }
    let prefix = format!("{rel}/");
    tracked.iter().any(|p| p == rel || p.starts_with(&prefix))
}

fn rel_string(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(p) => parts.push(p.to_string_lossy().to_string()),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

fn cleanup_repo_root(root: &Path, report: &mut Report) {
    if !root.is_dir() {
        report.error(
            "repo-cache",
            root,
            "repo root nao existe ou nao e diretorio",
        );
        return;
    }
    let root = match fs::canonicalize(root) {
        Ok(p) => p,
        Err(e) => {
            report.error(
                "repo-cache",
                root,
                format!("falha ao resolver repo root: {e}"),
            );
            return;
        }
    };
    let tracked = match git_tracked_files(&root) {
        Ok(t) => t,
        Err(e) => {
            report.error("repo-cache", &root, e);
            return;
        }
    };

    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    let mut handled_dirs: Vec<PathBuf> = Vec::new();

    for name in REPO_CACHE_DIRS {
        let path = root.join(name);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            report.skip("repo-cache", &path, "symlink ignorado");
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        handled_dirs.push(path.clone());
        let rel = name.to_string();
        if has_tracked(&tracked, &rel) {
            report.skip(
                "repo-cache",
                &path,
                "diretorio contem arquivos versionados; nao removido",
            );
            continue;
        }
        candidates.push((path, format!("cache descartavel {name}/")));
    }

    for name in REPO_CACHE_FILES {
        let path = root.join(name);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            report.skip("repo-cache", &path, "symlink ignorado");
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let rel = name.to_string();
        if has_tracked(&tracked, &rel) {
            report.skip("repo-cache", &path, "arquivo versionado; nao removido");
            continue;
        }
        candidates.push((path, format!("artefato de build {name}")));
    }

    // Varredura recursiva (sem seguir symlinks) para __pycache__, *.pyc/*.pyo
    // e builds CMake aninhados. Diretorios de cache da raiz ja tratados nao
    // sao percorridos; .git nunca e tocado.
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy().to_string();
            if meta.is_dir() {
                if name == ".git" {
                    continue;
                }
                if handled_dirs.iter().any(|p| p == &path) {
                    continue;
                }
                let is_pycache = name == "__pycache__";
                let is_cmake_build = name == "build"
                    && (path.join("CMakeCache.txt").is_file() || path.join("CMakeFiles").is_dir());
                if is_pycache || is_cmake_build {
                    if let Some(rel) = rel_string(&root, &path) {
                        if has_tracked(&tracked, &rel) {
                            report.skip(
                                "repo-cache",
                                &path,
                                "diretorio contem arquivos versionados; nao removido",
                            );
                        } else {
                            candidates.push((
                                path,
                                if is_pycache {
                                    "cache Python __pycache__".to_string()
                                } else {
                                    "build CMake aninhado".to_string()
                                },
                            ));
                        }
                    }
                    continue;
                }
                stack.push(path);
            } else if meta.is_file() && matches!(name.rsplit('.').next(), Some("pyc" | "pyo")) {
                if let Some(rel) = rel_string(&root, &path) {
                    if has_tracked(&tracked, &rel) {
                        continue;
                    }
                    candidates.push((path, "bytecode Python compilado".to_string()));
                }
            }
        }
    }

    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    for (path, reason) in candidates {
        report.remove_normal("repo-cache", &path, &reason);
    }
}

/// Executa a rotina de limpeza e devolve o relatorio JSON.
pub fn run_cleanup(options: &CleanupOptions) -> Value {
    let mut report = Report::new(options.apply);
    cleanup_temp_dirs(options, &mut report);
    cleanup_cgroups(options, &mut report);
    cleanup_ci_logs(options, &mut report);
    cleanup_infra(options, &mut report);
    let mut roots = options.repo_roots.clone();
    roots.sort();
    roots.dedup();
    for root in roots {
        cleanup_repo_root(&root, &mut report);
    }
    json!({
        "dry_run": !options.apply,
        "applied": options.apply,
        "matched_bytes": report.matched_bytes,
        "matched_entries": report.matched_entries,
        "freed_bytes": if options.apply { report.matched_bytes } else { 0 },
        "items": report.items,
        "errors": report.errors,
    })
}
