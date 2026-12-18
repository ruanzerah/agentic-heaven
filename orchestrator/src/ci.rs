use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Confinement {
    /// Produção: exige bubblewrap com namespaces, sem rede e sem acesso aos
    /// volumes/segredos do control plane. Falha fechado se não for possível.
    Bubblewrap,
    /// Somente testes/ferramentas locais confiáveis. Nunca é usado pelo
    /// servidor MCP nem pelo runner automático de CI.
    UnconfinedForTests,
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_symlink() {
            let target = fs::read_link(&from)?;
            std::os::unix::fs::symlink(target, &to)?;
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

fn append_bounded(buf: &mut Vec<u8>, data: &[u8]) {
    if data.is_empty() {
        return;
    }
    if data.len() >= MAX_LOG_BYTES {
        buf.clear();
        buf.extend_from_slice(&data[data.len() - MAX_LOG_BYTES..]);
        return;
    }
    buf.extend_from_slice(data);
    if buf.len() > MAX_LOG_BYTES {
        let excess = buf.len() - MAX_LOG_BYTES;
        buf.drain(..excess);
    }
}

/// Executa CI numa copia descartavel do checkout com ambiente sanitizado e
/// isolamento bubblewrap (namespaces sem rede, rootfs read-only, sem /data,
/// /home, /root ou /run; apenas a copia de trabalho e um HOME/TMP vazios).
pub fn run_ci(
    checkout_path: &str,
    ci_config: &Value,
    timeout_secs: Option<u64>,
    extra_env: Option<&HashMap<String, String>>,
) -> Result<Value, CIError> {
    run_ci_with(
        checkout_path,
        ci_config,
        timeout_secs,
        extra_env,
        Confinement::Bubblewrap,
    )
}

/// Variante sem bubblewrap, somente para testes de mecanica de comandos.
/// Nunca use para codigo nao confiavel nem no servidor MCP.
#[doc(hidden)]
pub fn run_ci_unconfined_for_tests(
    checkout_path: &str,
    ci_config: &Value,
    timeout_secs: Option<u64>,
    extra_env: Option<&HashMap<String, String>>,
) -> Result<Value, CIError> {
    run_ci_with(
        checkout_path,
        ci_config,
        timeout_secs,
        extra_env,
        Confinement::UnconfinedForTests,
    )
}

fn run_ci_with(
    checkout_path: &str,
    ci_config: &Value,
    timeout_secs: Option<u64>,
    extra_env: Option<&HashMap<String, String>>,
    confinement: Confinement,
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
    let result = run_ci_inner(
        source,
        &command,
        &temp_root,
        timeout,
        extra_env,
        confinement,
    );
    let _ = fs::remove_dir_all(&temp_root);
    result
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn kill_process_group(pid: u32) {
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

fn spawn_confined(
    command: &[String],
    work: &Path,
    home: &Path,
    env: &[(String, String)],
    confinement: Confinement,
) -> Result<Child, CIError> {
    let mut cmd = match confinement {
        Confinement::Bubblewrap => {
            let mut cmd = Command::new("bwrap");
            cmd.args([
                "--unshare-all",
                "--die-with-parent",
                "--new-session",
                "--cap-drop",
                "ALL",
                "--tmpfs",
                "/",
                "--ro-bind",
                "/usr",
                "/usr",
                "--ro-bind-try",
                "/lib",
                "/lib",
                "--ro-bind-try",
                "/lib64",
                "/lib64",
                "--ro-bind-try",
                "/bin",
                "/bin",
                "--ro-bind-try",
                "/sbin",
                "/sbin",
                "--ro-bind-try",
                "/etc",
                "/etc",
                "--ro-bind-try",
                "/opt",
                "/opt",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--tmpfs",
                "/tmp",
                "--bind",
            ]);
            cmd.arg(work);
            cmd.args(["/workspace", "--bind"]);
            cmd.arg(home);
            cmd.args(["/ci-home", "--chdir", "/workspace", "--clearenv"]);
            for (key, value) in env {
                cmd.args(["--setenv", key, value]);
            }
            cmd.arg("--");
            cmd.arg(&command[0]).args(&command[1..]);
            cmd.env_clear();
            cmd
        }
        Confinement::UnconfinedForTests => {
            let mut cmd = Command::new(&command[0]);
            cmd.args(&command[1..])
                .current_dir(work)
                .env_clear()
                .envs(env.iter().cloned());
            cmd
        }
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        cmd.pre_exec(|| {
            // Novo grupo/sessao para matar tambem descendentes no timeout.
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().map_err(|e| match confinement {
        Confinement::Bubblewrap => CIError(format!(
            "falha ao iniciar sandbox bubblewrap (CI exige isolamento): {e}"
        )),
        Confinement::UnconfinedForTests => CIError(format!("falha ao executar CI: {e}")),
    })
}

struct PipeSlot {
    fd: RawFd,
    closed: bool,
    buf: Vec<u8>,
}

impl PipeSlot {
    fn new(fd: RawFd) -> Result<Self, CIError> {
        set_nonblocking(fd).map_err(|e| CIError(format!("falha ao configurar pipe da CI: {e}")))?;
        Ok(Self {
            fd,
            closed: false,
            buf: Vec::new(),
        })
    }

    fn drain(&mut self) {
        if self.closed {
            return;
        }
        let mut chunk = [0u8; 8192];
        loop {
            let n = unsafe { libc::read(self.fd, chunk.as_mut_ptr() as *mut _, chunk.len()) };
            if n > 0 {
                append_bounded(&mut self.buf, &chunk[..n as usize]);
            } else if n == 0 {
                self.closed = true;
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::Interrupted
                    || err.raw_os_error() == Some(libc::EAGAIN)
                {
                    break;
                }
                self.closed = true;
                break;
            }
        }
    }
}

fn poll_pipes(slots: &mut [&mut PipeSlot], timeout_ms: i32) {
    let mut fds: Vec<libc::pollfd> = slots
        .iter()
        .filter(|slot| !slot.closed)
        .map(|slot| libc::pollfd {
            fd: slot.fd,
            events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
            revents: 0,
        })
        .collect();
    if fds.is_empty() {
        if timeout_ms > 0 {
            std::thread::sleep(Duration::from_millis(timeout_ms as u64));
        }
        return;
    }
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    if rc > 0 {
        for slot in slots.iter_mut() {
            if !slot.closed {
                slot.drain();
            }
        }
    }
}

fn run_ci_inner(
    source: &Path,
    command: &[String],
    temp_root: &Path,
    timeout: u64,
    extra_env: Option<&HashMap<String, String>>,
    confinement: Confinement,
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
    let home_dir = match confinement {
        Confinement::Bubblewrap => "/ci-home".to_string(),
        Confinement::UnconfinedForTests => home.to_string_lossy().to_string(),
    };
    let tmp_dir = match confinement {
        Confinement::Bubblewrap => "/tmp".to_string(),
        Confinement::UnconfinedForTests => tmp.to_string_lossy().to_string(),
    };
    env.push(("HOME".into(), home_dir));
    env.push(("TMPDIR".into(), tmp_dir));
    if let Some(extra) = extra_env {
        for (key, value) in extra {
            if key.starts_with("CI_") || key == "PROJECT_ID" {
                env.push((key.clone(), value.clone()));
            }
        }
    }

    let started = Instant::now();
    let mut child = spawn_confined(command, &work, &home, &env, confinement)?;
    let child_pid = child.id();
    let setup = (|| -> Result<(PipeSlot, PipeSlot, std::process::ChildStdout, std::process::ChildStderr), CIError> {
        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| CIError("stdout da CI indisponivel".into()))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| CIError("stderr da CI indisponivel".into()))?;
        let out_slot = PipeSlot::new(stdout_pipe.as_raw_fd())?;
        let err_slot = PipeSlot::new(stderr_pipe.as_raw_fd())?;
        Ok((out_slot, err_slot, stdout_pipe, stderr_pipe))
    })();
    let (mut out_slot, mut err_slot, _stdout_keepalive, _stderr_keepalive) = match setup {
        Ok(v) => v,
        Err(e) => {
            kill_process_group(child_pid);
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };

    let mut timed_out = false;
    let mut exit_code = 0;
    let mut child_exited = false;
    let mut drain_deadline: Option<Instant> = None;
    loop {
        if !child_exited {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit_code = status.code().unwrap_or(-1);
                    child_exited = true;
                    // Encerra descendentes que tenham ficado no grupo.
                    kill_process_group(child_pid);
                    drain_deadline = Some(Instant::now() + Duration::from_millis(300));
                }
                Ok(None) => {
                    let elapsed = started.elapsed();
                    let limit = Duration::from_secs(timeout);
                    if elapsed >= limit {
                        timed_out = true;
                        exit_code = 124;
                        child_exited = true;
                        kill_process_group(child_pid);
                        let _ = child.kill();
                        let _ = child.wait();
                        drain_deadline = Some(Instant::now() + Duration::from_millis(300));
                    } else {
                        let remaining = (limit - elapsed).as_millis().min(50) as i32;
                        poll_pipes(&mut [&mut out_slot, &mut err_slot], remaining.max(1));
                        continue;
                    }
                }
                Err(e) => {
                    kill_process_group(child_pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(CIError(format!("falha ao aguardar CI: {e}")));
                }
            }
        }
        if out_slot.closed && err_slot.closed {
            break;
        }
        let deadline = drain_deadline.unwrap_or_else(Instant::now);
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let wait = (deadline - now).as_millis().min(20) as i32;
        poll_pipes(&mut [&mut out_slot, &mut err_slot], wait.max(1));
        if out_slot.closed && err_slot.closed {
            break;
        }
    }
    // Garante que nenhum descendente sobreviva mesmo em erro de drenagem.
    kill_process_group(child_pid);
    let _ = child.try_wait();

    let mut logs = String::from_utf8_lossy(&out_slot.buf).into_owned();
    logs.push_str(&String::from_utf8_lossy(&err_slot.buf));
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
