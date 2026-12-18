use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::Read;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::util::random_hex;

pub const DEFAULT_TIMEOUT_SECS: u64 = 300;
pub const MAX_LOG_BYTES: usize = 256 * 1024;
/// Nunca passar segredos/ambiente do operador para a CI.
pub const SAFE_ENV_KEYS: [&str; 4] = ["PATH", "LANG", "LC_ALL", "TERM"];

#[derive(Debug, Clone)]
pub struct CIError(pub String);

impl fmt::Display for CIError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for CIError {}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_symlink() {
            let target = fs::read_link(&from)?;
            symlink(target, &to)?;
        } else if file_type.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn command_from_config(ci_config: &Value) -> Result<Option<Vec<String>>, CIError> {
    let Some(obj) = ci_config.as_object() else {
        return Ok(None);
    };
    let raw = obj.get("cmd").or_else(|| obj.get("command"));
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    if let Some(text) = raw.as_str() {
        return Ok(Some(vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            text.to_string(),
        ]));
    }
    if let Some(items) = raw.as_array() {
        let mut command = Vec::with_capacity(items.len());
        for item in items {
            let Some(text) = item.as_str() else {
                return Err(CIError(
                    "ci_config.cmd deve ser texto ou lista de strings".into(),
                ));
            };
            command.push(text.to_string());
        }
        return Ok(Some(command));
    }
    Err(CIError(
        "ci_config.cmd deve ser texto ou lista de strings".into(),
    ))
}

fn truncate_tail(logs: String) -> String {
    if logs.len() <= MAX_LOG_BYTES {
        return logs;
    }
    let mut start = logs.len() - MAX_LOG_BYTES;
    while start < logs.len() && !logs.is_char_boundary(start) {
        start += 1;
    }
    logs[start..].to_string()
}

/// Executa CI numa copia descartavel do checkout com ambiente sanitizado.
pub fn run_ci(
    checkout_path: &str,
    ci_config: &Value,
    timeout_secs: Option<u64>,
    extra_env: Option<&HashMap<String, String>>,
) -> Result<Value, CIError> {
    let source = Path::new(checkout_path);
    if !source.is_dir() {
        return Err(CIError(format!(
            "checkout nao existe: {}",
            source.display()
        )));
    }
    let Some(command) = command_from_config(ci_config)? else {
        return Ok(json!({
            "status": "pass",
            "exit_code": 0,
            "timed_out": false,
            "logs": "ci_config sem comando; nada a executar",
            "duration_ms": 0,
        }));
    };
    let timeout = timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
    let temp_root = std::env::temp_dir().join(format!(
        "orchestrator-ci-{}-{}",
        std::process::id(),
        random_hex(6)
    ));
    let result = run_ci_inner(source, &command, &temp_root, timeout, extra_env);
    let _ = fs::remove_dir_all(&temp_root);
    result
}

fn run_ci_inner(
    source: &Path,
    command: &[String],
    temp_root: &Path,
    timeout: u64,
    extra_env: Option<&HashMap<String, String>>,
) -> Result<Value, CIError> {
    let work = temp_root.join("workspace");
    let home = temp_root.join("home");
    let tmp = temp_root.join("tmp");
    fs::create_dir_all(&home)
        .and_then(|_| fs::create_dir_all(&tmp))
        .map_err(|e| CIError(format!("falha ao preparar temp dir da CI: {e}")))?;
    // Copia inclusive .git para diff/build consistentes, sem tocar no checkout do worker.
    copy_tree(source, &work)
        .map_err(|e| CIError(format!("falha ao copiar checkout para CI: {e}")))?;

    let mut env: Vec<(String, String)> = Vec::new();
    for key in SAFE_ENV_KEYS {
        if let Ok(val) = std::env::var(key) {
            if !val.is_empty() {
                env.push((key.to_string(), val));
            }
        }
    }
    if !env.iter().any(|(k, _)| k == "PATH") {
        env.push(("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()));
    }
    env.push(("HOME".into(), home.to_string_lossy().to_string()));
    env.push(("TMPDIR".into(), tmp.to_string_lossy().to_string()));
    if let Some(extra) = extra_env {
        for (key, value) in extra {
            if key.starts_with("CI_") || key == "PROJECT_ID" {
                env.push((key.clone(), value.clone()));
            }
        }
    }

    let started = Instant::now();
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .current_dir(&work)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CIError(format!("falha ao executar CI: {e}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| CIError("stdout da CI indisponivel".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| CIError("stderr da CI indisponivel".into()))?;
    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut pipe = stdout;
        let _ = pipe.read_to_end(&mut buf);
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut pipe = stderr;
        let _ = pipe.read_to_end(&mut buf);
        buf
    });

    let mut timed_out = false;
    let exit_code: i32;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code().unwrap_or(-1);
                break;
            }
            Ok(None) => {
                if started.elapsed() >= Duration::from_secs(timeout) {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    exit_code = 124;
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CIError(format!("falha ao aguardar CI: {e}")));
            }
        }
    }
    let out_bytes = out_handle.join().unwrap_or_default();
    let err_bytes = err_handle.join().unwrap_or_default();
    let mut logs = String::from_utf8_lossy(&out_bytes).into_owned();
    logs.push_str(&String::from_utf8_lossy(&err_bytes));
    if timed_out {
        logs.push_str(&format!("\nTIMEOUT after {timeout}s"));
    }
    let logs = truncate_tail(logs);
    let status = if exit_code == 0 && !timed_out {
        "pass"
    } else {
        "fail"
    };
    Ok(json!({
        "status": status,
        "exit_code": exit_code,
        "timed_out": timed_out,
        "logs": logs,
        "duration_ms": started.elapsed().as_millis() as i64,
    }))
}
