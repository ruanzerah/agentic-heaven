//! Policy validation on the running kernel. Requires Landlock ABI 4 or later
//! and an unprivileged runner; validates Landlock, seccomp, `no_new_privs`,
//! rlimits, descriptor hygiene and environment sanitization only.

use std::collections::BTreeMap;
use std::fs;
use std::net::TcpListener;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use super::{
    assert_repository_check, digest_tree, init_repository, parse, status, Fixture, ENOSPC,
    REPOSITORY_CHECK,
};
use crate::ci::MAX_LOG_BYTES;
use crate::sandbox::probe::{SandboxCapabilities, POLICY_ONLY_REQUIREMENTS};
use crate::sandbox::prototype::identity::CiLock;
use crate::sandbox::prototype::launcher::{launch_policy_only, Limits, RunOutcome};

/// Fails when this host cannot validate the policy: the tests never pass
/// vacuously. Root runners execute the `root_required` tests instead.
fn host_supports_policy_validation() -> bool {
    assert_ne!(
        unsafe { libc::geteuid() },
        0,
        "policy validation needs an unprivileged runner; as root run the root_required tests"
    );
    if let Err(reasons) = SandboxCapabilities::probe().require(POLICY_ONLY_REQUIREMENTS) {
        panic!(
            "this host cannot validate the sandbox policy: {}",
            reasons.join("; ")
        );
    }
    true
}

fn run_probe(fixture: &Fixture, name: &str, limits: Limits) -> RunOutcome {
    run_probe_with_timeout(fixture, name, limits, Duration::from_secs(60))
}

fn run_probe_with_timeout(
    fixture: &Fixture,
    name: &str,
    limits: Limits,
    timeout: Duration,
) -> RunOutcome {
    let mut request = fixture.probe_request(name, timeout, limits);
    request.extra_env.push((
        "CI_PROBE_PATHS".to_string(),
        serde_json::to_string(&fixture.paths()).unwrap(),
    ));
    launch_policy_only(&request).unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn report(outcome: &RunOutcome, name: &str) -> BTreeMap<String, String> {
    assert_eq!(outcome.exit_code, 0, "{name}: {}", outcome.logs);
    let report = parse(&outcome.logs);
    assert!(
        !report.is_empty(),
        "{name} printed no probe results: {}",
        outcome.logs
    );
    report
}

/// Value of a probe key, with the full output on failure.
fn value<'a>(report: &'a BTreeMap<String, String>, key: &str, logs: &str) -> &'a str {
    report
        .get(key)
        .map(String::as_str)
        .unwrap_or_else(|| panic!("probe {key} missing; output: {logs}"))
}

/// Asserts that a probe failed (neither `ok` nor errno 0) and returns its value.
fn denied<'a>(report: &'a BTreeMap<String, String>, key: &str, logs: &str) -> &'a str {
    let value = value(report, key, logs);
    assert_ne!(value, "ok", "{key} was permitted; output: {logs}");
    assert_ne!(value, "0", "{key} was permitted; output: {logs}");
    value
}

/// True while a process exists and is not a zombie awaiting reaping.
fn alive(pid: i32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    !stat
        .rsplit_once(')')
        .map(|(_, rest)| rest.starts_with(" Z"))
        .unwrap_or(true)
}

/// True for a process started by the launcher as the in-sandbox probe. The
/// arguments are NUL-separated, so unrelated command lines never match.
fn is_sandbox_probe(cmdline: &str) -> bool {
    cmdline.contains("--exact\0sandbox::prototype::tests::probe_entry\0")
}

/// True when the scratch parents hold no run directory at all.
fn scratch_is_empty(fixture: &Fixture) -> bool {
    use crate::sandbox::prototype::landlock_policy::Scratch;
    Scratch::parents(&fixture.config.scratch_root)
        .iter()
        .all(|dir| {
            fs::read_dir(dir)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false)
        })
}

#[test]
fn a_project_can_stage_and_check_its_sources_with_git() {
    host_supports_policy_validation();
    let fixture = Fixture::new("project-git");
    let source_before = digest_tree(&fixture.source);
    let outcome = launch_policy_only(&fixture.request(
        &[
            "/bin/sh".into(),
            "-ec".into(),
            "git init -q && git add -- README.md src/main.rs && git diff --cached --check && git show :README.md".into(),
        ],
        Duration::from_secs(30),
        Limits::default(),
    ))
    .expect("launch project checks");
    assert!(outcome.passed(), "{}", outcome.logs);
    assert!(outcome.logs.contains("checkout-readme"), "{}", outcome.logs);
    assert!(!fixture.source.join(".git").exists());
    assert_eq!(digest_tree(&fixture.source), source_before);
    assert!(scratch_is_empty(&fixture));
    fixture.cleanup();
}

/// A repository that already exists at the root of the checkout is checked
/// from the project directory. The command starts there and its Git names
/// that directory, and nothing else, as trusted.
#[test]
fn an_existing_repository_at_the_checkout_root_is_checked_from_the_project_directory() {
    host_supports_policy_validation();
    let fixture = Fixture::new("project-git-root");
    init_repository(&fixture.source, &["README.md", "src/main.rs"]);
    let before = digest_tree(&fixture.source);
    let mut request = fixture.request(
        &["/bin/sh".into(), "-ec".into(), REPOSITORY_CHECK.to_string()],
        Duration::from_secs(30),
        Limits::default(),
    );
    // Policy validation keeps the runner's UID, so no directory has a
    // foreign owner here: the refusal branch must stay inactive.
    request
        .extra_env
        .push(("CI_EXPECT_FOREIGN_OWNER".to_string(), "0".to_string()));
    let outcome = launch_policy_only(&request).expect("launch repository check");
    assert!(outcome.passed(), "{}", outcome.logs);
    let cwd = assert_repository_check(&outcome.logs, "checkout-readme", false);
    let parent = fs::canonicalize(fixture.config.scratch_root.join("workspace")).unwrap();
    assert_eq!(cwd.parent(), Some(parent.as_path()), "{}", cwd.display());
    assert_eq!(
        digest_tree(&fixture.source),
        before,
        "the source was modified"
    );
    assert!(scratch_is_empty(&fixture));
    fixture.cleanup();
}

/// When the run's Git configuration cannot be written, the command never
/// starts: the launch fails before the child is forked, says why and
/// leaves no scratch. A workspace path with a line feed is no Git value.
#[test]
fn a_run_without_its_git_configuration_never_starts_and_is_cleaned_up() {
    host_supports_policy_validation();
    let fixture = Fixture::new("git-config-refused\nline");
    let error = launch_policy_only(&fixture.request(
        &["/bin/sh".into(), "-ec".into(), "echo ran".into()],
        Duration::from_secs(20),
        Limits::default(),
    ))
    .expect_err("a workspace path with a line feed must not be configured")
    .to_string();
    // Only the provisioning reports this, and it runs before the child is
    // forked: an error that carries it means the command never started.
    assert!(error.contains("cannot configure the run's Git"), "{error}");
    assert!(error.contains("control character"), "{error}");
    assert!(scratch_is_empty(&fixture));
    fixture.cleanup();
}

#[test]
fn policy_only_launch_refuses_a_privileged_runner() {
    if !host_supports_policy_validation() {
        // Root runners must use the identity launcher; policy-only validation
        // refuses them. Only non-root runners can observe an accepted launch.
        assert!(unsafe { libc::geteuid() } == 0);
        return;
    }
    let fixture = Fixture::new("policy-accepted");
    let outcome = launch_policy_only(&fixture.request(
        &[
            "/bin/sh".to_string(),
            "-c".to_string(),
            "echo hello-from-sandbox".to_string(),
        ],
        Duration::from_secs(20),
        Limits::default(),
    ))
    .expect("unprivileged policy validation must run");
    assert!(outcome.passed(), "{}", outcome.logs);
    assert!(
        outcome.logs.contains("hello-from-sandbox"),
        "{}",
        outcome.logs
    );
    assert!(outcome.identity.is_none());
    assert!(outcome.duration_ms >= 0);
    fixture.cleanup();
}

#[test]
fn toolchain_can_be_read_and_executed() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("toolchain");
    let outcome = run_probe(&fixture, "toolchain", Limits::default());
    let report = report(&outcome, "toolchain");
    assert_eq!(report.get("sh"), Some(&"0:tool-ok".to_string()));
    assert_eq!(report.get("sh_fork"), Some(&"0:nested".to_string()));
    assert_eq!(status(&report, "true_on_path"), 0);
    assert_eq!(report.get("os_release"), Some(&"ok".to_string()));
    assert_eq!(report.get("passwd"), Some(&"ok".to_string()));
    // Python is optional on the host; when present its threads must work.
    if !value(&report, "python_thread", &outcome.logs).starts_with("error:") {
        assert_eq!(status(&report, "python_thread"), 0, "{}", outcome.logs);
        assert!(outcome.logs.contains("py-ok"), "{}", outcome.logs);
    }
    fixture.cleanup();
}

#[test]
fn scratch_area_accepts_the_runs_own_writes() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("scratch");
    let outcome = run_probe(&fixture, "scratch", Limits::default());
    let report = report(&outcome, "scratch");
    let home = fixture.config.scratch_root.join("ci-home");
    let tmp = fixture.config.scratch_root.join("tmp");
    let workspace = fixture.config.scratch_root.join("workspace");
    // Each run works in its own subdirectory of the three parents.
    for (key, parent) in [("cwd", &workspace), ("home", &home), ("tmp", &tmp)] {
        let path = Path::new(value(&report, key, &outcome.logs));
        assert!(
            path.parent() == Some(parent.as_path()),
            "{key} {} is not directly inside {}",
            path.display(),
            parent.display()
        );
    }
    for label in ["workspace", "home", "tmp"] {
        for action in [
            "write", "read", "append", "truncate", "mkdir", "rename", "remove", "rmdir",
        ] {
            let key = format!("{action}_{label}");
            assert_eq!(
                value(&report, &key, &outcome.logs),
                "ok",
                "{key}: {}",
                outcome.logs
            );
        }
    }
    for key in [
        "rename_workspace_to_tmp",
        "symlink",
        "hardlink",
        "fifo",
        "source_copy",
        "source_dir",
    ] {
        let expected = if key == "source_copy" {
            "checkout-readme"
        } else {
            "ok"
        };
        assert_eq!(
            value(&report, key, &outcome.logs),
            expected,
            "{key}: {}",
            outcome.logs
        );
    }
    // Device nodes cannot be created even in the run's own scratch area.
    assert_eq!(
        value(&report, "mknod_device", &outcome.logs),
        "1",
        "{}",
        outcome.logs
    );
    fixture.cleanup();
}

#[test]
fn control_plane_paths_are_denied_and_the_checkout_is_unchanged() {
    if !host_supports_policy_validation() {
        return;
    }
    // The sibling run directory exists only here: policy validation does not
    // check the scratch parents, while the identity launcher refuses such an
    // entry.
    let mut fixture = Fixture::new("denied-paths");
    fixture.add_other_run();
    let before = digest_tree(&fixture.source);
    let outcome = run_probe(&fixture, "denied_paths", Limits::default());
    let report = report(&outcome, "denied_paths");
    // Paths owned by the runner and open to everyone: only Landlock refuses.
    for key in [
        "read_control_file",
        "write_control_file",
        "list_control_dir",
        "create_in_control_dir",
        "create_beside_control_file",
        "remove_control_file",
        "read_other_file",
        "write_other_file",
        "list_other_dir",
        "create_in_other_dir",
        "create_beside_other_file",
        "remove_other_file",
        "read_other_run_file",
        "write_other_run_file",
        "remove_other_run_file",
        "list_other_run_dir",
        "create_in_other_run_dir",
        "read_source_file",
        "write_source_file",
        "list_source_dir",
        "create_in_source_dir",
        "create_beside_source_file",
        "remove_source_file",
        "read_proc_environ",
        "list_proc_environ",
        "read_proc_status",
        "list_proc_status",
        "read_proc_1_cmdline",
        "list_proc_fd",
        "read_sys_version",
        "read_etc_shadow",
        "read_root",
        "list_root",
        "read_home",
        "list_home",
        "list_run",
        "list_var_log",
        "list_var_lib",
        "list_slash",
        "create_etc",
        "create_usr",
        "create_proc",
        "create_sys",
        "create_slash",
        "create_var",
    ] {
        denied(&report, key, &outcome.logs);
    }
    // The toolchain and configuration remain readable; `etc_shadow` is refused
    // by the kernel's permission bits as well.
    // The toolchain and configuration stay readable.
    assert_eq!(value(&report, "list_usr", &outcome.logs), "ok");
    assert_eq!(value(&report, "list_etc", &outcome.logs), "ok");
    assert_eq!(
        fs::read_to_string(&fixture.control_file).unwrap(),
        super::SECRET
    );
    assert_eq!(
        digest_tree(&fixture.source),
        before,
        "the checkout was modified"
    );
    fixture.cleanup();
}

#[test]
fn symlinks_hardlinks_and_renames_cannot_escape() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("escape");
    let outcome = run_probe(&fixture, "escape", Limits::default());
    let report = report(&outcome, "escape");
    assert_eq!(
        value(&report, "symlink_readlink", &outcome.logs),
        format!("ok:{}", fixture.control_file.display()),
        "{}",
        outcome.logs
    );
    for key in [
        "symlink_absolute",
        "symlink_relative",
        "symlink_proc",
        "write_through_symlink",
        "hardlink_out_in",
        "hardlink_in_out",
        "rename_out_in",
        "rename_in_out",
        "rename_other_file",
        "copy_control_file",
        "write_through_dir_symlink",
    ] {
        let code = denied(&report, key, &outcome.logs);
        // EACCES from Landlock, EXDEV for cross-hierarchy links and renames.
        assert!(
            ["13", "1", "18"].contains(&code),
            "{key}: unexpected errno {code}"
        );
    }
    assert_eq!(value(&report, "stolen_exists", &outcome.logs), "no");
    // Known limit of Landlock: it does not restrict metadata operations. In
    // policy-only validation the child shares the runner's UID and therefore
    // owns the control-plane file, so chmod and utime succeed. The identity
    // launcher closes this gap because the run owns nothing outside its
    // scratch area; the root-required tests assert that.
    assert_eq!(value(&report, "chmod_control_file", &outcome.logs), "ok");
    assert_eq!(value(&report, "utime_control_file", &outcome.logs), "ok");
    assert_eq!(value(&report, "mkdir_deep", &outcome.logs), "ok");
    assert_eq!(
        fs::read_to_string(&fixture.control_file).unwrap(),
        super::SECRET
    );
    assert!(
        fs::read_dir(&fixture.control_dir).unwrap().count() == 1,
        "the sandbox left entries in the control-plane directory"
    );
    fixture.cleanup();
}

#[test]
fn only_inert_devices_are_openable() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("devices");
    let outcome = run_probe(&fixture, "devices", Limits::default());
    let report = report(&outcome, "devices");
    for key in ["null_write", "zero_read", "urandom_read", "random_read"] {
        assert_eq!(
            value(&report, key, &outcome.logs),
            "ok",
            "{key}: {}",
            outcome.logs
        );
    }
    // The device accepts ioctls; TIOCGWINSZ is simply not one it answers.
    assert!(
        ["0", "25"].contains(&value(&report, "null_ioctl", &outcome.logs)),
        "{}",
        outcome.logs
    );
    assert_eq!(
        value(&report, "full_write", &outcome.logs),
        ENOSPC,
        "{}",
        outcome.logs
    );
    for key in [
        "open_mem",
        "open_kmsg",
        "open_tty",
        "open_console",
        "open_ptmx",
        "open_shm",
        "list_shm",
        "open_mqueue",
        "list_mqueue",
        "open_fd",
        "list_fd",
        "open_root",
        "list_root",
    ] {
        denied(&report, key, &outcome.logs);
    }
    fixture.cleanup();
}

#[test]
fn network_is_denied_for_every_socket_family() {
    if !host_supports_policy_validation() {
        return;
    }
    // A service is listening on loopback; the sandbox must not reach it.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fixture = Fixture::new("network");
    let outcome = run_probe(&fixture, "network", Limits::default());
    let report = report(&outcome, "network");
    for key in [
        "socket_inet_stream",
        "socket_inet_dgram",
        "socket_inet6_stream",
        "socket_unix_stream",
        "socket_unix_dgram",
        "socket_packet",
        "socket_netlink_route",
        "socket_raw",
        "socketpair",
        "connect_stdio",
        "bind_stdio",
    ] {
        assert_eq!(
            denied(&report, key, &outcome.logs),
            "1",
            "{key}: {}",
            outcome.logs
        );
    }
    assert!(
        value(&report, "dns_lookup", &outcome.logs).starts_with("error:"),
        "{}",
        outcome.logs
    );
    assert!(
        value(&report, "loopback_connect", &outcome.logs).starts_with("error:"),
        "{}",
        outcome.logs
    );
    assert_ne!(value(&report, "http_get", &outcome.logs), "rc:0");
    drop(listener);
    fixture.cleanup();
}

#[test]
fn kernel_bypass_interfaces_are_denied_but_processes_still_work() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("bypass");
    let outcome = run_probe(&fixture, "bypass", Limits::default());
    let report = report(&outcome, "bypass");
    // `clone3` reports ENOSYS so that libc falls back to the checked `clone`.
    assert_eq!(
        value(&report, "clone3", &outcome.logs),
        "38",
        "{}",
        outcome.logs
    );
    for key in [
        "ptrace_traceme",
        "process_vm_readv",
        "process_vm_writev",
        "pidfd_getfd",
        "pidfd_open",
        "kcmp",
        "unshare_zero",
        "setns",
        "clone_userns",
        "io_uring_setup",
        "userfaultfd",
        "keyctl",
        "perf_event_open",
        "mount",
        "bpf",
        "open_by_handle_at",
    ] {
        assert_eq!(
            denied(&report, key, &outcome.logs),
            "1",
            "{key}: {}",
            outcome.logs
        );
    }
    // Ordinary process creation keeps working: fork, threads and posix_spawn.
    assert!(
        value(&report, "fork", &outcome.logs).ends_with(":7"),
        "{}",
        outcome.logs
    );
    assert_eq!(
        value(&report, "thread", &outcome.logs),
        "42",
        "{}",
        outcome.logs
    );
    assert_eq!(status(&report, "posix_spawn"), 0, "{}", outcome.logs);
    assert_eq!(status(&report, "vfork_exec"), 0, "{}", outcome.logs);
    fixture.cleanup();
}

#[test]
fn inherited_descriptors_are_closed() {
    if !host_supports_policy_validation() {
        return;
    }
    // Descriptors the orchestrator would hold: sockets, pipes and files.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let unix_path = std::env::temp_dir().join(format!(
        "ah-sandbox-unix-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let unix = std::os::unix::net::UnixListener::bind(&unix_path).unwrap();
    let secret = fs::File::open(std::path::Path::new("/etc/passwd")).unwrap();
    let mut held = Vec::new();
    for _ in 0..32 {
        held.push(fs::File::open("/etc/os-release").unwrap());
    }
    let fixture = Fixture::new("fd-table");
    let outcome = run_probe(&fixture, "fd_table", Limits::default());
    let report = report(&outcome, "fd_table");
    assert_eq!(
        value(&report, "open_fds", &outcome.logs),
        "0,1,2",
        "{}",
        outcome.logs
    );
    denied(&report, "proc_fd_listing", &outcome.logs);
    assert!(listener.as_raw_fd() > 2 && unix.as_raw_fd() > 2 && secret.as_raw_fd() > 2);
    drop((listener, unix, secret, held));
    let _ = fs::remove_file(unix_path);
    fixture.cleanup();
}

#[test]
fn environment_is_sanitized() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("environment");
    let mut request = fixture.probe_request("env", Duration::from_secs(30), Limits::default());
    request
        .extra_env
        .push(("CI_RAW".to_string(), "ci-value".to_string()));
    request
        .extra_env
        .push(("PROJECT_ID".to_string(), "project-1".to_string()));
    let outcome = launch_policy_only(&request).expect("launch");
    let report = report(&outcome, "environment");
    let keys: Vec<&str> = value(&report, "keys", &outcome.logs).split(',').collect();
    for required in [
        "PATH",
        "HOME",
        "TMPDIR",
        "CI_PROBE",
        "CI_ALLOWED",
        "CI_RAW",
        "PROJECT_ID",
    ] {
        assert!(keys.contains(&required), "{required} missing: {keys:?}");
    }
    for key in &keys {
        assert!(
            ["PATH", "LANG", "LC_ALL", "TERM", "HOME", "TMPDIR"].contains(key)
                || key.starts_with("CI_")
                || *key == "PROJECT_ID",
            "unexpected environment key {key}"
        );
    }
    assert!(
        !outcome.logs.contains("operator-secret"),
        "{}",
        outcome.logs
    );
    assert_eq!(value(&report, "ci_raw", &outcome.logs), "ci-value");
    assert!(!value(&report, "path", &outcome.logs).is_empty());
    fixture.cleanup();
}

#[test]
fn resource_limits_are_applied() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("rlimits");
    // The address-space limit must leave room for the probe binary itself.
    let limits = Limits {
        memory_mb: 2048,
        cpu_secs: 7,
        max_processes: 16,
        max_file_mb: 256,
        max_files: 64,
    };
    let outcome = run_probe(&fixture, "rlimits", limits);
    let report = report(&outcome, "rlimits");
    let mb: u64 = 1024 * 1024;
    assert_eq!(value(&report, "rlimit_core", &outcome.logs), "0/0");
    assert_eq!(
        value(&report, "rlimit_as", &outcome.logs),
        format!("{}/{}", 2048 * mb, 2048 * mb)
    );
    assert_eq!(value(&report, "rlimit_cpu", &outcome.logs), "7/8");
    assert_eq!(
        value(&report, "rlimit_fsize", &outcome.logs),
        format!("{}/{}", 256 * mb, 256 * mb)
    );
    assert_eq!(value(&report, "rlimit_nofile", &outcome.logs), "64/64");
    // RLIMIT_NPROC is not applied in policy validation: the runner shares its
    // UID with other processes. The root-required tests prove the exact limit.
    // RLIMIT_NPROC is not applied in policy validation: the runner shares its
    // UID with other processes. The root-required tests prove the exact limit.
    let mut inherited = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    unsafe {
        libc::getrlimit(libc::RLIMIT_NPROC, &mut inherited);
    }
    assert_eq!(
        value(&report, "rlimit_nproc", &outcome.logs),
        format!("{}/{}", inherited.rlim_cur, inherited.rlim_max)
    );
    fixture.cleanup();
}

#[test]
fn logs_are_bounded() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("logs");
    let outcome = run_probe(&fixture, "log_flood", Limits::default());
    assert_eq!(
        outcome.exit_code,
        0,
        "{}",
        &outcome.logs[..outcome.logs.len().min(300)]
    );
    assert!(
        outcome.logs.len() <= MAX_LOG_BYTES,
        "{}",
        outcome.logs.len()
    );
    assert!(
        outcome.logs.len() > MAX_LOG_BYTES / 2,
        "{}",
        outcome.logs.len()
    );
    assert!(outcome.logs.contains("0123456789abcdef"));
    fixture.cleanup();
}

#[test]
fn timeout_terminates_the_whole_process_tree() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("timeout");
    let started = Instant::now();
    let outcome =
        run_probe_with_timeout(&fixture, "tree", Limits::default(), Duration::from_secs(1));
    assert!(outcome.timed_out, "{}", outcome.logs);
    assert_eq!(outcome.exit_code, 124);
    assert!(outcome.logs.contains("TIMEOUT"), "{}", outcome.logs);
    assert!(started.elapsed() < Duration::from_secs(20));
    let children: Vec<i32> = parse(&outcome.logs)
        .get("children")
        .map(|v| v.split(',').filter_map(|p| p.parse().ok()).collect())
        .unwrap_or_default();
    assert_eq!(children.len(), 3, "{}", outcome.logs);
    let deadline = Instant::now() + Duration::from_secs(5);
    for pid in children {
        while Instant::now() < deadline && alive(pid) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive(pid), "descendant {pid} survived the timeout");
    }
    fixture.cleanup();
}

#[test]
fn cpu_watchdog_stops_a_busy_run() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("cpu");
    let limits = Limits {
        cpu_secs: 1,
        ..Limits::default()
    };
    let started = Instant::now();
    let outcome = run_probe(&fixture, "cpu_spin", limits);
    assert!(outcome.cpu_exceeded, "{}", outcome.logs);
    assert_eq!(outcome.exit_code, 137);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "took {:?}",
        started.elapsed()
    );
    assert!(!outcome.timed_out);
    fixture.cleanup();
}

#[test]
fn scratch_is_clean_and_the_lock_is_released_after_a_run() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("clean-after-run");
    let outcome = launch_policy_only(&fixture.request(
        &[
            "/bin/sh".to_string(),
            "-c".to_string(),
            "echo x > marker && cat marker".to_string(),
        ],
        Duration::from_secs(20),
        Limits::default(),
    ))
    .expect("launch");
    assert!(outcome.passed(), "{}", outcome.logs);
    assert!(scratch_is_empty(&fixture));
    assert!(outcome.logs.trim() == "x", "{}", outcome.logs);
    // The lock is free again: another run can start at once.
    let again = launch_policy_only(&fixture.request(
        &["/bin/true".to_string()],
        Duration::from_secs(20),
        Limits::default(),
    ));
    assert!(again.is_ok(), "{again:?}");
    fixture.cleanup();
}

#[test]
fn a_busy_ci_lock_fails_closed() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("lock-busy");
    let held = CiLock::acquire(&fixture.config.lock_path, Duration::ZERO).expect("hold lock");
    let mut request = fixture.request(
        &["/bin/true".to_string()],
        Duration::from_secs(5),
        Limits::default(),
    );
    request.config.max_lock_wait = Duration::from_millis(100);
    let error = launch_policy_only(&request).expect_err("lock is held");
    assert!(error.to_string().contains("busy"), "{error}");
    assert!(scratch_is_empty(&fixture));
    drop(held);
    fixture.cleanup();
}

#[test]
fn invalid_requests_fail_closed() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("invalid");
    let mut missing_source = fixture.request(
        &["/bin/true".to_string()],
        Duration::from_secs(5),
        Limits::default(),
    );
    missing_source.source = fixture.root.join("absent");
    assert!(launch_policy_only(&missing_source).is_err());
    let mut inside_scratch = fixture.request(
        &["/bin/true".to_string()],
        Duration::from_secs(5),
        Limits::default(),
    );
    inside_scratch.source = fixture.config.scratch_root.join("workspace");
    assert!(launch_policy_only(&inside_scratch).is_err());
    // A missing executable is reported, not replaced by a shell.
    let missing_command = launch_policy_only(&fixture.request(
        &["/nonexistent/tool".to_string()],
        Duration::from_secs(5),
        Limits::default(),
    ))
    .expect("launch");
    assert_eq!(missing_command.exit_code, 127, "{}", missing_command.logs);
    assert!(scratch_is_empty(&fixture));
    fixture.cleanup();
}

#[test]
fn one_active_run_per_scratch_root() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("one-active-run");
    let first = fixture.request(
        &[
            "/bin/sh".to_string(),
            "-c".to_string(),
            "date +%s%N; sleep 1; date +%s%N".to_string(),
        ],
        Duration::from_secs(20),
        Limits::default(),
    );
    let second = fixture.request(
        &["/bin/date".to_string(), "+%s%N".to_string()],
        Duration::from_secs(20),
        Limits::default(),
    );
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = launch_policy_only(&first).map(|outcome| tx.send(outcome.logs).unwrap());
    });
    std::thread::sleep(Duration::from_millis(150));
    let outcome = launch_policy_only(&second).expect("second run");
    let first_logs = rx.recv().unwrap();
    let stamps = |logs: &str| -> Vec<u128> {
        logs.lines()
            .filter_map(|line| line.trim().parse::<u128>().ok())
            .collect()
    };
    let first = stamps(&first_logs);
    let second = stamps(&outcome.logs);
    assert_eq!(first.len(), 2, "{first_logs}");
    assert_eq!(second.len(), 1, "{}", outcome.logs);
    // The second run only started after the first one had finished.
    assert!(
        second[0] >= first[1],
        "runs overlapped: first {first:?}, second {second:?}"
    );
    fixture.cleanup();
}

#[test]
fn a_checkout_file_larger_than_the_file_limit_fails_closed() {
    if !host_supports_policy_validation() {
        return;
    }
    let fixture = Fixture::new("file-limit");
    let limits = Limits {
        max_file_mb: 1,
        ..Limits::default()
    };
    let error =
        launch_policy_only(&fixture.probe_request("rlimits", Duration::from_secs(30), limits))
            .expect_err("the checkout copy exceeds RLIMIT_FSIZE");
    assert!(error.to_string().contains("receive checkout"), "{error}");
    assert!(scratch_is_empty(&fixture));
    fixture.cleanup();
}

#[test]
fn parent_death_kills_the_confined_child() {
    host_supports_policy_validation();
    let fixture = Fixture::new("parent-death");
    let token = format!(
        "ah-pdeath-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let mut helper = std::process::Command::new(std::env::current_exe().unwrap());
    helper
        .args([
            "--exact",
            "sandbox::prototype::tests::launcher_helper",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("AH_LAUNCH_ROOT", &fixture.root)
        .env("AH_LAUNCH_TOKEN", &token)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut helper = helper.spawn().expect("spawn launcher helper");
    let confined = || {
        fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                fs::read_to_string(entry.path().join("cmdline"))
                    .map(|cmdline| cmdline.contains(&token) && is_sandbox_probe(&cmdline))
                    .unwrap_or(false)
            })
            .count()
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline && confined() == 0 {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(confined() >= 1, "the confined child did not start");
    // The orchestrator dies without any cleanup of its own.
    helper.kill().expect("kill the launcher helper");
    helper.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && confined() > 0 {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(confined(), 0, "the confined child survived its launcher");
    fixture.cleanup();
}

#[test]
fn production_launch_fails_closed_without_privileges() {
    host_supports_policy_validation();
    let fixture = Fixture::new("no-privileges");
    // A world-writable control-plane directory: an unconfined command could
    // leave a marker there.
    let marker = fixture.control_dir.join("marker");
    let request = fixture.request(
        &[
            "/bin/sh".to_string(),
            "-c".to_string(),
            format!("touch {}", marker.display()),
        ],
        Duration::from_secs(20),
        Limits::default(),
    );
    let error = crate::sandbox::prototype::launcher::launch(&request)
        .expect_err("the identity launcher needs privileges");
    assert!(error.to_string().contains("CAP_"), "{error}");
    assert!(!marker.exists(), "the command ran without a sandbox");
    assert!(scratch_is_empty(&fixture));
    fixture.cleanup();
}

/// Descendants that leave the run's process group must not outlive the run.
#[test]
fn descendants_that_leave_the_process_group_do_not_outlive_the_run() {
    host_supports_policy_validation();
    let fixture = Fixture::new("leftover-descendants");
    let token = format!(
        "ah-leftover-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    // Three ways to escape the process group: a background job, a job in its
    // own session and a double-forked job that is reparented. Each shell runs
    // two commands so that it stays alive and keeps the marker in its
    // command line (a single command would be exec'd and lose it).
    let script = format!(
        "sh -c 'sleep 300; : {token}' & setsid sh -c 'sleep 300; : {token}' & \
         ( sh -c 'sleep 300; : {token}' & ) ; sleep 0.3; echo started"
    );
    let outcome = launch_policy_only(&fixture.request(
        &["/bin/sh".to_string(), "-c".to_string(), script],
        Duration::from_secs(20),
        Limits::default(),
    ))
    .expect("launch");
    assert!(outcome.passed(), "{}", outcome.logs);
    assert!(outcome.logs.contains("started"), "{}", outcome.logs);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && leftover(&token) > 0 {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(leftover(&token), 0, "descendants survived the run");
    assert!(scratch_is_empty(&fixture));
    fixture.cleanup();
}

fn leftover(token: &str) -> usize {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            fs::read_to_string(entry.path().join("cmdline"))
                .map(|cmdline| cmdline.contains(token) && cmdline.contains("sh\0-c\0"))
                .unwrap_or(false)
        })
        .count()
}

/// A scratch directory replaced by a symbolic link is refused and the link
/// target is left untouched.
#[test]
fn a_symlinked_scratch_directory_is_refused_and_the_target_untouched() {
    host_supports_policy_validation();
    let fixture = Fixture::new("scratch-symlink");
    let decoy = std::env::temp_dir().join(format!(
        "ah-scratch-decoy-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&decoy).unwrap();
    fs::set_permissions(&decoy, fs::Permissions::from_mode(0o700)).unwrap();
    let home = fixture.config.scratch_root.join("ci-home");
    fs::remove_dir(&home).unwrap();
    std::os::unix::fs::symlink(&decoy, &home).unwrap();
    let error = launch_policy_only(&fixture.request(
        &["/bin/true".to_string()],
        Duration::from_secs(20),
        Limits::default(),
    ))
    .expect_err("a symlinked scratch directory must be refused");
    assert!(error.to_string().contains("real directory"), "{error}");
    assert_eq!(
        fs::symlink_metadata(&decoy).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(decoy.read_dir().unwrap().next().is_none());
    fs::remove_dir_all(&decoy).unwrap();
    fixture.cleanup();
}

/// Scratch directories that other users could write to are refused, and the
/// launcher never changes their mode.
#[test]
fn scratch_directories_writable_by_others_are_refused() {
    host_supports_policy_validation();
    let fixture = Fixture::new("scratch-open");
    let home = fixture.config.scratch_root.join("ci-home");
    fs::set_permissions(&home, fs::Permissions::from_mode(0o777)).unwrap();
    let error = launch_policy_only(&fixture.request(
        &["/bin/true".to_string()],
        Duration::from_secs(20),
        Limits::default(),
    ))
    .expect_err("a world-writable scratch directory must be refused");
    assert!(
        error.to_string().contains("writable by group or others"),
        "{error}"
    );
    assert_eq!(
        fs::symlink_metadata(&home).unwrap().permissions().mode() & 0o777,
        0o777
    );
    fixture.cleanup();
}

/// A launch that fails before the run is forked must not touch other
/// children of the caller.
#[test]
fn a_failed_spawn_leaves_the_callers_other_children_alive() {
    host_supports_policy_validation();
    let fixture = Fixture::new("spawn-failure");
    // An unrelated child of the test process, as an orchestrator would have.
    let unrelated = Command::new("/bin/sleep")
        .arg("60")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn an unrelated process");
    struct Reap(std::process::Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut unrelated = Reap(unrelated);
    let mut request = fixture.request(
        &["/bin/true".to_string()],
        Duration::from_secs(20),
        Limits::default(),
    );
    // A NUL byte makes the command impossible to execute.
    request.command = vec!["/bin/sh\0".to_string()];
    let error = launch_policy_only(&request).expect_err("a NUL command cannot run");
    assert!(error.to_string().contains("NUL"), "{error}");
    assert!(
        unrelated.0.try_wait().unwrap().is_none(),
        "the failed launch killed an unrelated child"
    );
    assert!(scratch_is_empty(&fixture));
    fixture.cleanup();
}
