use orchestrator::ci::{run_ci, run_ci_unconfined_for_tests};
use orchestrator::util::random_hex;
use orchestrator::workspace::{RemoteAuth, WorkspaceManager};
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[test]
fn separate_inboxes_cannot_replace_another_agents_bundle() {
    let f = fixture();
    let root = f.base.join("cache");
    let inboxes = f.base.join("inboxes");
    let make = |agent: &str| {
        WorkspaceManager::new(root.to_str().unwrap())
            .unwrap()
            .with_inbox(&inboxes, agent)
    };
    assert!(make("../other").is_err());
    for agent in ["one", "two"] {
        fs::create_dir_all(inboxes.join(agent)).unwrap();
        let incoming = inboxes.join(agent).join("incoming");
        assert!(!incoming.exists());
        let wm = make(agent).unwrap();
        assert!(incoming.is_dir());
        wm.ensure_worker_dirs("default").unwrap();
    }
    let first = make("one").unwrap();
    let project = inboxes.join("one/incoming/default");
    let other = inboxes.join("two/incoming/default");
    fs::remove_dir(&project).unwrap();
    std::os::unix::fs::symlink(&other, &project).unwrap();
    assert!(first.ensure_worker_dirs("default").is_err());
    assert!(first.import_worker_bundle("default", "feat/test").is_err());
    fs::remove_file(&project).unwrap();
    first.ensure_worker_dirs("default").unwrap();
    let bundle = first.incoming_bundle_path("default", "feat/test").unwrap();
    fs::write(bundle, "invalid").unwrap();
    assert!(first.import_worker_bundle("default", "feat/test").is_err());
    assert!(!make("two")
        .unwrap()
        .import_worker_bundle("default", "feat/test")
        .unwrap());
}

struct GitFixture {
    base: PathBuf,
    repo: PathBuf,
}

impl Drop for GitFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn fixture() -> GitFixture {
    let base = std::env::temp_dir().join(format!(
        "orch-rs-ws-{}-{}",
        std::process::id(),
        random_hex(6)
    ));
    let repo = base.join("source");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@localhost"]);
    fs::write(repo.join("app.txt"), "v1\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "init"]);
    GitFixture { base, repo }
}

fn cache_repo(wm: &WorkspaceManager, fx: &GitFixture, project: &str) -> String {
    let pull = wm
        .sync_repo_pull(project, &fx.repo.to_string_lossy(), "main")
        .unwrap();
    pull["path"].as_str().unwrap().to_string()
}

#[test]
fn worker_bundle_import_is_safe_and_rejects_untrusted_inputs() {
    use std::os::unix::fs::symlink;

    let fx = fixture();
    // Creates a branch with a new commit in the source repo and exports a bundle.
    git(&fx.repo, &["checkout", "-b", "feat/T-0001"]);
    fs::write(fx.repo.join("app.txt"), "v2\n").unwrap();
    git(&fx.repo, &["commit", "-am", "change app"]);
    let branch_sha = git(&fx.repo, &["rev-parse", "refs/heads/feat/T-0001"]);
    let bundle_src = fx.base.join("valid.bundle");
    git(
        &fx.repo,
        &[
            "bundle",
            "create",
            &bundle_src.to_string_lossy(),
            "refs/heads/feat/T-0001",
        ],
    );

    let state = fx.base.join("state");
    let wm = WorkspaceManager::new(&state.to_string_lossy()).unwrap();
    let cache = PathBuf::from(cache_repo(&wm, &fx, "project-a"));
    wm.ensure_worker_dirs("project-a").unwrap();
    let incoming = state.join("incoming").join("project-a");
    assert!(incoming.is_dir());
    let wt = state.join("worktrees").join("project-a");
    assert!(wt.is_dir());
    let mode = fs::metadata(&incoming).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode & 0o2770, 0o2770, "unexpected mode: {mode:o}");

    let bundle = wm.incoming_bundle_path("project-a", "feat/T-0001").unwrap();
    fs::write(&bundle, fs::read(&bundle_src).unwrap()).unwrap();
    assert!(wm.import_worker_bundle("project-a", "feat/T-0001").unwrap());
    assert_eq!(
        git(&cache, &["rev-parse", "refs/heads/feat/T-0001"]),
        branch_sha
    );
    assert!(bundle.exists(), "bundle must not be removed due to a race");

    // Symlinks are never followed.
    fs::remove_file(&bundle).unwrap();
    symlink(&bundle_src, &bundle).unwrap();
    let err = wm
        .import_worker_bundle("project-a", "feat/T-0001")
        .unwrap_err();
    assert!(err.0.contains("symlink"), "unexpected error: {}", err.0);
    assert!(!err.0.is_empty());

    // A directory in place of the file is rejected.
    fs::remove_file(&bundle).unwrap();
    fs::create_dir(&bundle).unwrap();
    let err = wm
        .import_worker_bundle("project-a", "feat/T-0001")
        .unwrap_err();
    assert!(err.0.contains("regular"), "unexpected error: {}", err.0);
    fs::remove_dir(&bundle).unwrap();

    // An empty bundle is rejected without leaving a temporary file.
    fs::write(&bundle, b"").unwrap();
    let err = wm
        .import_worker_bundle("project-a", "feat/T-0001")
        .unwrap_err();
    assert!(err.0.contains("empty"), "unexpected error: {}", err.0);

    // A bundle over the limit is rejected before reading.
    {
        let f = fs::File::create(&bundle).unwrap();
        f.set_len(512 * 1024 * 1024 + 1).unwrap();
    }
    let err = wm
        .import_worker_bundle("project-a", "feat/T-0001")
        .unwrap_err();
    assert!(err.0.contains("limit"), "unexpected error: {}", err.0);

    // An invalid branch / one escaping the directory is refused when building the path.
    assert!(wm.incoming_bundle_path("project-a", "../escape").is_err());
    assert!(wm.incoming_bundle_path("project-a", "main").is_err());
}

#[test]
fn ci_checkout_exports_branch_from_trusted_cache() {
    let fx = fixture();
    // PR branch with content different from main.
    git(&fx.repo, &["checkout", "-b", "feat/T-0002"]);
    fs::write(fx.repo.join("app.txt"), "branch-v2\n").unwrap();
    git(&fx.repo, &["commit", "-am", "branch change"]);
    let branch_sha = git(&fx.repo, &["rev-parse", "refs/heads/feat/T-0002"]);
    let bundle_src = fx.base.join("ci.bundle");
    git(
        &fx.repo,
        &[
            "bundle",
            "create",
            &bundle_src.to_string_lossy(),
            "refs/heads/feat/T-0002",
        ],
    );

    let state = fx.base.join("state");
    let wm = WorkspaceManager::new(&state.to_string_lossy()).unwrap();
    let cache = cache_repo(&wm, &fx, "project-a");
    wm.ensure_worker_dirs("project-a").unwrap();
    let bundle = wm.incoming_bundle_path("project-a", "feat/T-0002").unwrap();
    fs::write(&bundle, fs::read(&bundle_src).unwrap()).unwrap();
    assert!(wm.import_worker_bundle("project-a", "feat/T-0002").unwrap());

    let checkout = wm
        .export_branch_checkout("project-a", "feat/T-0002", &branch_sha)
        .unwrap();
    assert_eq!(
        fs::read_to_string(checkout.join("app.txt")).unwrap(),
        "branch-v2\n"
    );
    assert!(checkout.join(".git/HEAD").is_file());
    assert_eq!(
        git(Path::new(&cache), &["rev-parse", "--abbrev-ref", "HEAD"]),
        "main",
        "the trusted cache must not switch branches for CI"
    );

    // A divergent head is refused and the temporary directory is removed.
    let bogus = "0".repeat(40);
    let err = wm
        .export_branch_checkout("project-a", "feat/T-0002", &bogus)
        .unwrap_err();
    assert!(err.0.contains("observed head"), "error: {}", err.0);
    let leftovers: Vec<_> = fs::read_dir(state.join("ci-checkouts").join("project-a"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with(&bogus[..12]))
        .collect();
    assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");

    fs::remove_dir_all(&checkout).unwrap();
}

#[test]
fn ci_runs_in_clean_copy_with_sanitized_env() {
    let fx = fixture();
    let wm = WorkspaceManager::new(&fx.base.join("state").to_string_lossy()).unwrap();
    let path = cache_repo(&wm, &fx, "project-a");

    std::env::set_var("BANSOS_KEY", "should-disappear");
    let ok = run_ci_unconfined_for_tests(
        &path,
        &json!({"cmd": "test -f app.txt && echo ci-ok"}),
        None,
        None,
    )
    .unwrap();
    assert_eq!(ok["status"], "pass");
    assert!(ok["logs"].as_str().unwrap().contains("ci-ok"));
    assert!(!ok["logs"].as_str().unwrap().contains("should-disappear"));
    let env_check = run_ci_unconfined_for_tests(
        &path,
        &json!({"cmd": "test -z \"$BANSOS_KEY\" && echo env-clean"}),
        None,
        None,
    )
    .unwrap();
    assert_eq!(env_check["status"], "pass");
    assert!(env_check["logs"].as_str().unwrap().contains("env-clean"));
    // Extra env only passes through CI_/PROJECT_ID.
    let mut extra = HashMap::new();
    extra.insert("CI_FOO".to_string(), "bar".to_string());
    extra.insert("SECRET".to_string(), "no".to_string());
    let extra_check = run_ci_unconfined_for_tests(
        &path,
        &json!({"cmd": "test \"$CI_FOO\" = bar && test -z \"$SECRET\" && echo extra-ok"}),
        None,
        Some(&extra),
    )
    .unwrap();
    assert_eq!(extra_check["status"], "pass");
    let fail =
        run_ci_unconfined_for_tests(&path, &json!({"cmd": "echo boom >&2; exit 7"}), None, None)
            .unwrap();
    assert_eq!(fail["status"], "fail");
    assert_eq!(fail["exit_code"], 7);
    assert!(fail["logs"].as_str().unwrap().contains("boom"));
    // An argument list is also accepted.
    let list = run_ci_unconfined_for_tests(
        &path,
        &json!({"cmd": ["/bin/sh", "-c", "echo list-ok"]}),
        None,
        None,
    )
    .unwrap();
    assert_eq!(list["status"], "pass");
    assert!(list["logs"].as_str().unwrap().contains("list-ok"));
    // No command: passes without executing anything.
    let empty = run_ci_unconfined_for_tests(&path, &json!({}), None, None).unwrap();
    assert_eq!(empty["status"], "pass");
    // Timeout kills the process and returns 124.
    let timeout_started = std::time::Instant::now();
    let timeout =
        run_ci_unconfined_for_tests(&path, &json!({"cmd": "sleep 5"}), Some(1), None).unwrap();
    assert!(
        timeout_started.elapsed() < std::time::Duration::from_secs(3),
        "timeout took too long"
    );
    assert_eq!(timeout["status"], "fail");
    assert_eq!(timeout["timed_out"], true);
    assert_eq!(timeout["exit_code"], 124);
    assert!(timeout["logs"]
        .as_str()
        .unwrap()
        .contains("TIMEOUT after 1s"));
    // A background descendant holding the pipes does not hang CI.
    let bg_started = std::time::Instant::now();
    let bg = run_ci_unconfined_for_tests(
        &path,
        &json!({"cmd": "sleep 30 & echo bg-ok"}),
        Some(10),
        None,
    )
    .unwrap();
    assert!(bg_started.elapsed() < std::time::Duration::from_secs(3));
    assert_eq!(bg["status"], "pass");
    assert!(bg["logs"].as_str().unwrap().contains("bg-ok"));
    // The CI copy does not modify the original checkout.
    assert!(!Path::new(&path)
        .parent()
        .unwrap()
        .join("ci-artifact")
        .exists());
    let _ = fs::remove_file(fx.base.join("does-not-exist"));
    std::env::remove_var("BANSOS_KEY");
}

#[test]
fn repo_sync_pull_and_push_keep_origin_fast_forward() {
    let fx = fixture();
    let state = fx.base.join("state");
    let wm = WorkspaceManager::new(&state.to_string_lossy()).unwrap();
    let origin = fx.repo.to_string_lossy().to_string();

    let pull = wm.sync_repo_pull("project-a", &origin, "main").unwrap();
    assert_eq!(pull["cloned"], true);
    let cache = PathBuf::from(pull["path"].as_str().unwrap());
    assert!(cache.join(".git").is_dir());
    assert_eq!(fs::read_to_string(cache.join("app.txt")).unwrap(), "v1\n");

    // Simulates the merge gate integrating a commit into the cache.
    fs::write(cache.join("app.txt"), "v2\n").unwrap();
    git(
        &cache,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@localhost",
            "commit",
            "-am",
            "merge v2",
        ],
    );
    let merge_sha = git(&cache, &["rev-parse", "HEAD"]);
    let push = wm.sync_repo_push("project-a", &origin, "main").unwrap();
    assert_eq!(push["origin_head_sha"], merge_sha);
    assert_eq!(git(&fx.repo, &["rev-parse", "HEAD"]), merge_sha);
    assert_eq!(fs::read_to_string(fx.repo.join("app.txt")).unwrap(), "v2\n");

    // An external commit advances the origin and the next pull updates the cache.
    fs::write(fx.repo.join("app.txt"), "v3\n").unwrap();
    git(&fx.repo, &["commit", "-am", "origin v3"]);
    let origin_head = git(&fx.repo, &["rev-parse", "HEAD"]);
    let pull2 = wm.sync_repo_pull("project-a", &origin, "main").unwrap();
    assert_eq!(pull2["cloned"], false);
    assert_eq!(pull2["head_sha"], origin_head);
    assert_eq!(fs::read_to_string(cache.join("app.txt")).unwrap(), "v3\n");
}

fn bwrap_available() -> bool {
    match Command::new("bwrap")
        .args([
            "--unshare-all",
            "--die-with-parent",
            "--ro-bind",
            "/",
            "/",
            "--",
            "/bin/true",
        ])
        .status()
    {
        Ok(status) => status.success(),
        Err(_) => false,
    }
}

fn require_bwrap() {
    assert!(
        bwrap_available(),
        "bubblewrap unavailable: production CI requires the sandbox (install bubblewrap and allow user namespaces)"
    );
}

fn process_with_marker(marker: &str) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(cmdline) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if cmdline
            .split(|b| *b == 0)
            .any(|arg| String::from_utf8_lossy(arg).contains(marker))
        {
            return true;
        }
    }
    false
}

fn wait_marker_gone(marker: &str) {
    let started = std::time::Instant::now();
    while started.elapsed() < std::time::Duration::from_secs(2) {
        if !process_with_marker(marker) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("marked process {marker} survived sandbox shutdown");
}

fn python_available() -> bool {
    Command::new("python3")
        .args(["-c", "pass"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[test]
fn ci_sandbox_hides_control_plane_and_limits_writes() {
    require_bwrap();
    let fx = fixture();
    let wm = WorkspaceManager::new(&fx.base.join("state").to_string_lossy()).unwrap();
    let path = cache_repo(&wm, &fx, "project-a");
    let secret = fx.base.join("control-plane-secret.txt");
    fs::write(&secret, "secret").unwrap();
    std::env::set_var("BANSOS_KEY", "should-disappear");
    let script = format!(
        "test -f app.txt && test -f /workspace/app.txt \
         && test ! -e {} && test ! -e /data && test ! -e /home && test ! -e /root \
         && test ! -e /run && test ! -e /proc && test ! -e /sys \
         && test -z \"$BANSOS_KEY\" \
         && if touch /usr/escape 2>/dev/null; then echo write-usr-failed; exit 9; fi \
         && if touch /etc/escape 2>/dev/null; then echo write-etc-failed; exit 10; fi \
         && if bash -c ': >/dev/udp/192.0.2.1/53' 2>/dev/null; then echo network-leaked; exit 11; fi \
         && echo ok > $HOME/local && test -f $HOME/local \
         && echo ok > /workspace/local && test -f /workspace/local \
         && echo sandbox-ok",
        secret.display()
    );
    let result = run_ci(&path, &json!({"cmd": script}), None, None).unwrap();
    std::env::remove_var("BANSOS_KEY");
    assert_eq!(
        result["status"], "pass",
        "sandbox failed: {}",
        result["logs"]
    );
    assert!(result["logs"].as_str().unwrap().contains("sandbox-ok"));
}

#[test]
fn ci_resource_limits_are_applied_and_kill_whole_sandbox() {
    require_bwrap();
    let fx = fixture();
    let wm = WorkspaceManager::new(&fx.base.join("state").to_string_lossy()).unwrap();
    let path = cache_repo(&wm, &fx, "project-a");

    // The limits declared in the configuration appear in the CI process.
    let limits = run_ci(
        &path,
        &json!({
            "cmd": "ulimit -v; ulimit -t; ulimit -f; ulimit -n; echo RLIMITS",
            "memory_mb": 128,
            "cpu_secs": 7,
            "max_file_mb": 5,
            "max_files": 64,
            "max_processes": 40
        }),
        None,
        None,
    )
    .unwrap();
    assert_eq!(limits["status"], "pass", "logs: {}", limits["logs"]);
    let out = limits["logs"].as_str().unwrap();
    assert!(out.contains("131072"), "expected ulimit -v 131072KB: {out}");
    assert!(out.lines().any(|l| l.trim() == "7"), "ulimit -t: {out}");
    assert!(out.contains("10240"), "expected ulimit -f 10240: {out}");
    assert!(out.contains("64"), "ulimit -n: {out}");
    assert_eq!(limits["limits"]["memory_mb"], 128);
    assert!(out.contains("RLIMITS"));

    // RLIMIT_CPU: an infinite loop is killed by the CPU limit (not the timeout).
    let cpu_started = std::time::Instant::now();
    let cpu = run_ci(
        &path,
        &json!({"cmd": "while :; do :; done", "cpu_secs": 1}),
        Some(10),
        None,
    )
    .unwrap();
    assert!(
        cpu_started.elapsed() < std::time::Duration::from_secs(5),
        "CPU limit did not terminate CI: {}",
        cpu["logs"]
    );
    assert_eq!(cpu["status"], "fail", "logs: {}", cpu["logs"]);
    assert_eq!(cpu["timed_out"], false);

    // A file larger than max_file_mb is rejected by the kernel.
    let fsize = run_ci(
        &path,
        &json!({"cmd": "dd if=/dev/zero of=big bs=1024 count=2048 2>/dev/null && echo SHOULD_NOT_FINISH", "max_file_mb": 1}),
        None,
        None,
    )
    .unwrap();
    assert_eq!(fsize["status"], "fail", "logs: {}", fsize["logs"]);

    // The sandbox tmpfs is bounded: /tmp cannot be filled without limit.
    let tmpfs = run_ci(
        &path,
        &json!({
            "cmd": "dd if=/dev/zero of=/tmp/big bs=1048576 count=20 2>/dev/null && echo SHOULD_NOT_FINISH",
            "memory_mb": 32,
            "max_file_mb": 32,
            "max_disk_mb": 32
        }),
        None,
        None,
    )
    .unwrap();
    assert_eq!(tmpfs["status"], "fail", "logs: {}", tmpfs["logs"]);

    // A background descendant holding the pipes does not hang CI.
    let bg_started = std::time::Instant::now();
    let bg = run_ci(
        &path,
        &json!({"cmd": "sleep 30 & echo bg-ok"}),
        Some(10),
        None,
    )
    .unwrap();
    assert!(bg_started.elapsed() < std::time::Duration::from_secs(3));
    assert_eq!(bg["status"], "pass");

    // Timeout shuts down the entire sandbox, including background descendants.
    let marker = format!("ci-timeout-marker-{}", random_hex(8));
    let cmd = format!("python3 -c 'import time; time.sleep(30)' {marker} & wait");
    let timeout_started = std::time::Instant::now();
    let timeout = run_ci(&path, &json!({"cmd": cmd}), Some(1), None).unwrap();
    assert!(timeout_started.elapsed() < std::time::Duration::from_secs(4));
    assert_eq!(timeout["status"], "fail");
    assert_eq!(timeout["timed_out"], true);
    wait_marker_gone(&marker);

    if !python_available() {
        return;
    }

    // RLIMIT_AS: an allocation larger than memory_mb fails.
    let single_mem = run_ci(
        &path,
        &json!({
            "cmd": "python3 -c 'x = b\"x\" * (200*1024*1024); print(len(x))'",
            "memory_mb": 128
        }),
        Some(10),
        None,
    )
    .unwrap();
    assert_eq!(single_mem["status"], "fail", "logs: {}", single_mem["logs"]);

    // Aggregate limit: two processes that together exceed memory_mb are
    // terminated by the watchdog (even if each is below its individual RLIMIT_AS).
    let agg_started = std::time::Instant::now();
    let agg = run_ci(
        &path,
        &json!({
            "cmd": "python3 -c 'import time; x = b\"x\" * (70*1024*1024); time.sleep(10)' & python3 -c 'import time; x = b\"x\" * (70*1024*1024); time.sleep(10)' & wait",
            "memory_mb": 128
        }),
        Some(15),
        None,
    )
    .unwrap();
    assert!(
        agg_started.elapsed() < std::time::Duration::from_secs(6),
        "memory watchdog took too long: {}",
        agg["logs"]
    );
    assert_eq!(agg["status"], "fail", "logs: {}", agg["logs"]);
    assert_eq!(agg["memory_exceeded"], true, "logs: {}", agg["logs"]);
    assert!(agg["logs"]
        .as_str()
        .unwrap()
        .contains("RESOURCE LIMIT EXCEEDED (memory"));

    // RLIMIT_NPROC: the process limit prevents mass forking and the sandbox is
    // terminated without leaving descendants.
    let fork_marker = format!("ci-fork-marker-{}", random_hex(8));
    let fork_cmd = format!(
        "python3 -c 'import os,time,sys\np=[]\ntry:\n while True:\n  pid=os.fork()\n  if pid==0:\n   time.sleep(10)\n   os._exit(0)\n  p.append(pid)\nexcept OSError:\n print(\"FORK_LIMIT\", len(p))\nsys.exit(0)' {fork_marker}"
    );
    let fork_started = std::time::Instant::now();
    let fork = run_ci(
        &path,
        &json!({"cmd": fork_cmd, "max_processes": 8}),
        Some(10),
        None,
    )
    .unwrap();
    assert!(
        fork_started.elapsed() < std::time::Duration::from_secs(5),
        "NPROC test took too long: {}",
        fork["logs"]
    );
    assert_eq!(fork["status"], "pass", "logs: {}", fork["logs"]);
    assert!(
        fork["logs"].as_str().unwrap().contains("FORK_LIMIT"),
        "logs: {}",
        fork["logs"]
    );
    wait_marker_gone(&fork_marker);

    // Aggregate CPU: two processes that together exceed cpu_secs are
    // terminated by the cgroup before either reaches RLIMIT_CPU.
    let agg_cpu = run_ci(
        &path,
        &json!({
            "cmd": "python3 -c 'while True: pass' & python3 -c 'while True: pass' & wait",
            "cpu_secs": 1
        }),
        Some(15),
        None,
    )
    .unwrap();
    assert_eq!(agg_cpu["status"], "fail", "logs: {}", agg_cpu["logs"]);
    assert_eq!(agg_cpu["timed_out"], false, "logs: {}", agg_cpu["logs"]);
    assert_eq!(
        agg_cpu["cpu_exceeded"], true,
        "aggregate CPU limit was not applied: {}",
        agg_cpu["logs"]
    );
}

#[test]
fn ci_disk_quotas_bound_writable_bytes_and_inodes() {
    require_bwrap();
    let fx = fixture();
    let wm = WorkspaceManager::new(&fx.base.join("state").to_string_lossy()).unwrap();
    let path = cache_repo(&wm, &fx, "project-a");
    let script = r#"set -e
test -f app.txt
test -f .git/HEAD
if dd if=/dev/zero of=/workspace/big bs=1048576 count=30 2>/dev/null; then echo WORK_BYTES_UNBOUNDED; exit 1; else echo WORK_BYTES_BOUNDED; fi
rm -f /workspace/big
count_files() {
  dir="$1"; prefix="$2"; n=0
  while touch "$dir/$prefix$n" 2>/dev/null; do n=$((n+1)); [ "$n" -gt 2000 ] && break; done
  echo "$n"
}
w=$(count_files /workspace w); echo WORK_FILES=$w; test "$w" -lt 2000
t=$(count_files /tmp t); echo TMP_FILES=$t; test "$t" -lt 2000
h=$(count_files "$HOME" h); echo HOME_FILES=$h; test "$h" -lt 2000
"#;
    let result = run_ci(
        &path,
        &json!({
            "cmd": script,
            "memory_mb": 128,
            "max_disk_mb": 32,
            "max_disk_files": 1024
        }),
        Some(15),
        None,
    )
    .unwrap();
    assert_eq!(result["status"], "pass", "logs: {}", result["logs"]);
    let logs = result["logs"].as_str().unwrap();
    assert!(logs.contains("WORK_BYTES_BOUNDED"), "logs: {logs}");
    assert!(logs.contains("WORK_FILES="), "logs: {logs}");
    assert!(logs.contains("TMP_FILES="), "logs: {logs}");
    assert!(logs.contains("HOME_FILES="), "logs: {logs}");
    assert_eq!(result["limits"]["max_disk_mb"], 32);
    assert_eq!(result["limits"]["max_disk_files"], 1024);
    // The original checkout was never mounted writable nor modified.
    assert!(!Path::new(&path).join("big").exists());
    assert!(!Path::new(&path).join("w0").exists());
}

#[test]
fn authenticated_git_rejects_unbound_caches_before_contacting_the_remote() {
    let fx = fixture();
    let wm = WorkspaceManager::new(fx.base.join("state").to_str().unwrap()).unwrap();
    let cache = PathBuf::from(cache_repo(&wm, &fx, "project-a"));
    git(&cache, &["branch", "feat/test"]);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!(
        "http://{}/owner/allowed.git",
        listener.local_addr().unwrap()
    );
    let other = url.replace("allowed", "other");
    let auth = RemoteAuth::for_url(&url, "Authorization: Basic fixture").unwrap();
    git(&cache, &["config", "http.lowSpeedLimit", "1"]);
    git(&cache, &["config", "http.lowSpeedTime", "1"]);
    let reject = |auth: &RemoteAuth| {
        let before = fs::read(cache.join(".git/config")).unwrap();
        let expected = "authenticated git operation refused";
        assert_eq!(
            wm.sync_remote_pull("project-a", &url, "main", Some(auth))
                .unwrap_err()
                .0,
            expected
        );
        assert_eq!(
            wm.fetch_remote_branch("project-a", "feat/test", &url, Some(auth))
                .unwrap_err()
                .0,
            expected
        );
        assert_eq!(
            wm.push_branch_to_remote("project-a", "feat/test", &url, Some(auth))
                .unwrap_err()
                .0,
            expected
        );
        assert_eq!(
            wm.push_base_branch_to_remote("project-a", "main", &url, Some(auth))
                .unwrap_err()
                .0,
            expected
        );
        assert_eq!(fs::read(cache.join(".git/config")).unwrap(), before);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    };
    git(&cache, &["remote", "set-url", "origin", &other]);
    reject(&auth);
    git(&cache, &["config", "--unset", "remote.origin.url"]);
    reject(&auth);
    git(&cache, &["config", "remote.origin.url", &url]);
    reject(&RemoteAuth::for_url(&other, "Authorization: Basic fixture").unwrap());
    git(&cache, &["config", "remote.origin.pushurl", &other]);
    reject(&auth);
    git(&cache, &["config", "--unset", "remote.origin.pushurl"]);
    git(&cache, &["config", "--add", "remote.origin.url", &other]);
    reject(&auth);
    git(
        &cache,
        &["config", "--replace-all", "remote.origin.url", &url],
    );
    git(&cache, &["config", &format!("url.{other}.insteadOf"), &url]);
    reject(&auth);
    git(
        &cache,
        &["config", "--unset", &format!("url.{other}.insteadOf")],
    );
    git(&cache, &["config", "remote.origin.pushurl", &url]);
    git(
        &cache,
        &["config", &format!("url.{other}.pushInsteadOf"), &url],
    );
    reject(&auth);
}

#[test]
fn fetch_remote_branch_fetches_branch_over_http() {
    use std::net::{TcpListener, TcpStream};
    use std::process::Stdio;
    use std::thread;
    use std::time::Duration;

    let fx = fixture();
    let wm = WorkspaceManager::new(&fx.base.join("state").to_string_lossy()).unwrap();
    wm.sync_repo_pull("project-a", &fx.repo.to_string_lossy(), "main")
        .unwrap();
    let cache = wm.repo_cache_path("project-a").unwrap();

    git(&fx.repo, &["checkout", "-b", "feat/T-0001"]);
    fs::write(fx.repo.join("app.txt"), "remote-v2\n").unwrap();
    git(&fx.repo, &["commit", "-am", "remote change"]);
    let remote_sha = git(&fx.repo, &["rev-parse", "HEAD"]);

    let bare = fx.base.join("served.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--bare", "-b", "main"]);
    let bare_str = bare.to_string_lossy().to_string();
    git(&fx.repo, &["push", &bare_str, "refs/heads/*:refs/heads/*"]);
    git(&bare, &["update-server-info"]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut server = Command::new("python3")
        .args([
            "-m",
            "http.server",
            &port.to_string(),
            "--bind",
            "127.0.0.1",
            "--directory",
            &bare_str,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("python3 http.server");
    let mut ready = false;
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(ready, "local HTTP server did not start");

    let url = format!("http://127.0.0.1:{port}");
    let fetched = wm.fetch_remote_branch("project-a", "feat/T-0001", &url, None);
    let auth = RemoteAuth::for_url(&url, "Authorization: Basic fixture").unwrap();
    let clone = wm.sync_remote_pull("project-b", &url, "main", Some(&auth));
    let pull = wm.sync_remote_pull("project-b", &url, "main", Some(&auth));
    let branch = wm.fetch_remote_branch("project-b", "feat/T-0001", &url, Some(&auth));
    // The static server supports an up-to-date push without writing objects.
    let push = wm.push_base_branch_to_remote("project-b", "main", &url, Some(&auth));
    let missing = wm.fetch_remote_branch("project-b", "feat/missing", &url, Some(&auth));
    let failed_clone = wm.sync_remote_pull("project-c", &url, "missing", Some(&auth));
    let _ = server.kill();
    let _ = server.wait();
    assert_eq!(clone.unwrap()["cloned"], true);
    assert_eq!(pull.unwrap()["cloned"], false);
    assert_eq!(branch.unwrap(), remote_sha);
    let bound = wm.repo_cache_path("project-b").unwrap();
    let refs = git(&bound, &["show-ref"]);
    let checkout = fs::read(bound.join("app.txt")).unwrap();
    git(&fx.repo, &["branch", "-f", "main", "HEAD"]);
    assert!(wm
        .sync_repo_pull("project-b", &fx.repo.to_string_lossy(), "main")
        .is_err());
    assert_eq!(git(&bound, &["show-ref"]), refs);
    assert_eq!(fs::read(bound.join("app.txt")).unwrap(), checkout);
    let pushed = push.unwrap();
    assert_eq!(pushed["branch"], "main");
    assert!(!pushed.to_string().contains(&url));
    assert_eq!(
        failed_clone.unwrap_err().0,
        "authenticated git operation refused"
    );
    assert_eq!(
        missing.unwrap_err().0,
        "authenticated git operation refused"
    );
    let sha = fetched.expect("fetch of remote branch over HTTP");
    assert_eq!(sha, remote_sha);
    assert_eq!(
        git(&cache, &["rev-parse", "refs/heads/feat/T-0001"]),
        remote_sha
    );
    assert_eq!(
        git(&cache, &["rev-parse", "refs/remotes/origin/feat/T-0001"]),
        remote_sha
    );
}
