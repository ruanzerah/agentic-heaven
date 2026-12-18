use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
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
pub const DEFAULT_MEMORY_MB: u64 = 2048;
pub const DEFAULT_CPU_SECS: u64 = 300;
pub const DEFAULT_MAX_PROCESSES: u64 = 256;
pub const DEFAULT_MAX_FILE_MB: u64 = 256;
pub const DEFAULT_MAX_FILES: u64 = 1024;
/// Tmpfs minima do rootfs do sandbox (o restante vem de mounts read-only).
const ROOT_TMPFS_BYTES: u64 = 16 * 1024 * 1024;
/// Folga para threads transitorias do UID/startup do bubblewrap. O limite
/// exato de processos e aplicado dentro do user namespace pelo wrapper.
const NPROC_STARTUP_HEADROOM: u64 = 128;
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

#[derive(Debug, Clone, Copy)]
struct ResourceLimits {
    memory_mb: u64,
    cpu_secs: u64,
    max_processes: u64,
    max_file_mb: u64,
    max_files: u64,
}

impl ResourceLimits {
    fn from_config(ci_config: &Value) -> Result<Self, CIError> {
        let obj = ci_config.as_object();
        let get = |key: &str, default: u64, min: u64| -> Result<u64, CIError> {
            let Some(obj) = obj else {
                return Ok(default);
            };
            let Some(value) = obj.get(key) else {
                return Ok(default);
            };
            let Some(n) = value.as_u64() else {
                return Err(CIError(format!(
                    "ci_config.{key} deve ser um inteiro positivo"
                )));
            };
            if n < min {
                return Err(CIError(format!(
                    "ci_config.{key} deve ser >= {min} (recebido {n})"
                )));
            }
            Ok(n)
        };
        Ok(Self {
            memory_mb: get("memory_mb", DEFAULT_MEMORY_MB, 32)?,
            cpu_secs: get("cpu_secs", DEFAULT_CPU_SECS, 1)?,
            max_processes: get("max_processes", DEFAULT_MAX_PROCESSES, 4)?,
            max_file_mb: get("max_file_mb", DEFAULT_MAX_FILE_MB, 1)?,
            max_files: get("max_files", DEFAULT_MAX_FILES, 16)?,
        })
    }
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
        if command.is_empty() {
            return Err(CIError("ci_config.cmd nao pode ser lista vazia".into()));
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

/// Executa CI numa copia descartavel do checkout com ambiente sanitizado,
/// limites de recursos (RLIMIT_AS/CPU/NPROC/FSIZE/NOFILE/CORE + watchdog de RSS
/// agregado) e isolamento bubblewrap (namespaces sem rede, rootfs read-only,
/// sem /data, /home, /root, /run ou /proc do host; apenas a copia de trabalho e
/// um HOME/TMP vazios).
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
    let limits = ResourceLimits::from_config(ci_config)?;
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
        limits,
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

fn count_uid_tasks() -> u64 {
    let uid = unsafe { libc::getuid() };
    let mut count = 0u64;
    let Ok(entries) = fs::read_dir("/proc") else {
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let path = entry.path();
        let Ok(status) = fs::read_to_string(path.join("status")) else {
            continue;
        };
        let mut same_uid = false;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                same_uid = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u32>().ok())
                    == Some(uid);
                break;
            }
        }
        if same_uid {
            let tasks = fs::read_dir(path.join("task"))
                .map(|dir| dir.count() as u64)
                .unwrap_or(1)
                .max(1);
            count = count.saturating_add(tasks);
        }
    }
    count
}

fn set_rlimit(resource: libc::__rlimit_resource_t, soft: u64, hard: u64) -> io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: soft as libc::rlim_t,
        rlim_max: hard as libc::rlim_t,
    };
    if unsafe { libc::setrlimit(resource, &limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn apply_resource_limits(limits: ResourceLimits, nproc_limit: u64) -> io::Result<()> {
    let memory_bytes = limits.memory_mb.saturating_mul(1024 * 1024);
    set_rlimit(libc::RLIMIT_CORE, 0, 0)?;
    set_rlimit(libc::RLIMIT_AS, memory_bytes, memory_bytes)?;
    set_rlimit(
        libc::RLIMIT_CPU,
        limits.cpu_secs,
        limits.cpu_secs.saturating_add(1),
    )?;
    set_rlimit(libc::RLIMIT_NPROC, nproc_limit, nproc_limit)?;
    let file_bytes = limits.max_file_mb.saturating_mul(1024 * 1024);
    set_rlimit(libc::RLIMIT_FSIZE, file_bytes, file_bytes)?;
    set_rlimit(libc::RLIMIT_NOFILE, limits.max_files, limits.max_files)?;
    Ok(())
}

fn read_ppid(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rfind(')')?;
    let mut fields = stat[after_comm + 1..].split_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse().ok()
}

fn read_rss_kb(pid: u32) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

/// Soma o RSS de todos os descendentes do processo raiz (a arvore do sandbox
/// no namespace externo), o que limita o consumo agregado mesmo sem cgroup.
fn process_tree_rss_kb(root_pid: u32) -> u64 {
    let Ok(entries) = fs::read_dir("/proc") else {
        return 0;
    };
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if let Some(ppid) = read_ppid(pid) {
            children.entry(ppid).or_default().push(pid);
        }
    }
    let mut stack = vec![root_pid];
    let mut seen = HashSet::new();
    let mut rss = 0u64;
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        if let Some(kb) = read_rss_kb(pid) {
            rss = rss.saturating_add(kb);
        }
        if let Some(kids) = children.get(&pid) {
            stack.extend(kids.iter().copied());
        }
    }
    rss
}

fn spawn_confined(
    command: &[String],
    work: &Path,
    home: &Path,
    env: &[(String, String)],
    confinement: Confinement,
    limits: ResourceLimits,
) -> Result<Child, CIError> {
    let nproc_limit = count_uid_tasks()
        .saturating_add(limits.max_processes)
        .saturating_add(NPROC_STARTUP_HEADROOM);
    let mut cmd = match confinement {
        Confinement::Bubblewrap => {
            // O rootfs do sandbox e /tmp sao tmpfs: limitar o tamanho evita que
            // codigo nao confiavel encha a memoria/swap do host com arquivos.
            let root_tmpfs = ROOT_TMPFS_BYTES.to_string();
            let tmp_tmpfs = (limits.memory_mb.saturating_mul(1024 * 1024) / 2).to_string();
            let mut cmd = Command::new("bwrap");
            cmd.args([
                "--unshare-all",
                "--die-with-parent",
                "--new-session",
                "--cap-drop",
                "ALL",
                "--size",
            ]);
            cmd.arg(&root_tmpfs);
            cmd.args([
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
                // Sem /proc: o kernel recente recusa montar procfs num user
                // namespace dentro do container (mount_too_revealing) e expor
                // o /proc externo vazaria os processos/mounts do control plane.
                "--dev",
                "/dev",
                "--size",
            ]);
            cmd.arg(&tmp_tmpfs);
            cmd.args(["--tmpfs", "/tmp", "--bind"]);
            cmd.arg(work);
            cmd.args(["/workspace", "--bind"]);
            cmd.arg(home);
            cmd.args(["/ci-home", "--chdir", "/workspace", "--clearenv"]);
            for (key, value) in env {
                cmd.args(["--setenv", key, value]);
            }
            // RLIMIT_NPROC e por UID: fora do user namespace ele incluiria os
            // processos do operador/servidor. O wrapper baixa soft+hard para
            // max_processes ja dentro do namespace do sandbox, antes de exec.
            let nproc = limits.max_processes.to_string();
            cmd.arg("--");
            cmd.arg("/bin/bash").args([
                "-c",
                "ulimit -S -u \"$1\" || exit 125; ulimit -H -u \"$1\" || exit 125; shift; exec -- \"$@\"",
                "sandbox-nproc",
            ]);
            cmd.arg(&nproc);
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
        cmd.pre_exec(move || {
            // Novo grupo/sessao para matar tambem descendentes no timeout.
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            apply_resource_limits(limits, nproc_limit)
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
    limits: ResourceLimits,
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
    let mut child = spawn_confined(command, &work, &home, &env, confinement, limits)?;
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
    let mut memory_exceeded = false;
    let mut exit_code = 0;
    let mut child_exited = false;
    let mut drain_deadline: Option<Instant> = None;
    let limit = Duration::from_secs(timeout);
    let memory_limit_kb = limits.memory_mb.saturating_mul(1024);
    let mut last_memory_check = started;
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
                    let now = Instant::now();
                    let elapsed = now.duration_since(started);
                    if elapsed >= limit {
                        timed_out = true;
                        exit_code = 124;
                        child_exited = true;
                        kill_process_group(child_pid);
                        let _ = child.kill();
                        let _ = child.wait();
                        drain_deadline = Some(now + Duration::from_millis(300));
                    } else if now.duration_since(last_memory_check) >= Duration::from_millis(50) {
                        last_memory_check = now;
                        if process_tree_rss_kb(child_pid) > memory_limit_kb {
                            memory_exceeded = true;
                            exit_code = 137;
                            child_exited = true;
                            kill_process_group(child_pid);
                            let _ = child.kill();
                            let _ = child.wait();
                            drain_deadline = Some(now + Duration::from_millis(300));
                        } else {
                            let remaining = (limit - elapsed).as_millis().min(50) as i32;
                            poll_pipes(&mut [&mut out_slot, &mut err_slot], remaining.max(1));
                            continue;
                        }
                    } else {
                        let remaining = (limit - elapsed).as_millis().min(20) as i32;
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
    if memory_exceeded {
        logs.push_str(&format!(
            "\nRESOURCE LIMIT EXCEEDED (memory > {} MB); sandbox encerrada",
            limits.memory_mb
        ));
    }
    let logs = truncate_tail(logs);
    let status = if exit_code == 0 && !timed_out && !memory_exceeded {
        "pass"
    } else {
        "fail"
    };
    Ok(json!({
        "status": status,
        "exit_code": exit_code,
        "timed_out": timed_out,
        "memory_exceeded": memory_exceeded,
        "logs": logs,
        "duration_ms": started.elapsed().as_millis() as i64,
        "limits": {
            "memory_mb": limits.memory_mb,
            "cpu_secs": limits.cpu_secs,
            "max_processes": limits.max_processes,
            "max_file_mb": limits.max_file_mb,
            "max_files": limits.max_files,
        },
    }))
}
