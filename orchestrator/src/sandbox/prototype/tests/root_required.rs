//! Root-required adversarial tests for the identity launcher.
//!
//! Each test needs the unique UID/GID drop, so it is ignored by default and
//! must be started explicitly by a root test runner. With a matching test
//! binary (see `docs/testing.md`), run them in the contained harness:
//!
//! ```text
//! bash e2e/mounted-ci.sh root "$binary"
//! ```
//!
//! They fail (not skip) when executed without root.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{
    assert_repository_check, digest_tree, init_repository, parse, Fixture, REPOSITORY_CHECK,
};
use crate::sandbox::prototype::identity::{scan_uid_tasks, IdentityRegistry};
use crate::sandbox::prototype::landlock_policy::Scratch;
use crate::sandbox::prototype::launcher::create_run_dirs;
use crate::sandbox::prototype::launcher::{
    launch, launch_policy_only, LaunchRequest, Limits, RunOutcome,
};

fn require_root() {
    assert_eq!(
        unsafe { libc::geteuid() },
        0,
        "this test requires a root test runner (see the module documentation)"
    );
}

fn run(fixture: &Fixture, name: &str, limits: Limits, timeout: Duration) -> RunOutcome {
    let mut request = fixture.probe_request(name, timeout, limits);
    request.extra_env.push((
        "CI_PROBE_PATHS".to_string(),
        serde_json::to_string(&fixture.paths()).unwrap(),
    ));
    launch(&request).unwrap_or_else(|error| panic!("{name}: {error}"))
}

/// Identities still reserved for this fixture.
fn reserved_uids(fixture: &Fixture) -> Vec<u32> {
    IdentityRegistry::new(
        &fixture.config.registry_root,
        fixture.config.id_range.clone(),
        unsafe { (libc::getuid(), libc::getgid()) },
    )
    .expect("registry")
    .reservations()
    .expect("reservations")
    .into_iter()
    .map(|r| r.uid)
    .collect()
}

/// After a launch every identity of the fixture is released again.
fn assert_registry_empty(fixture: &Fixture) {
    assert!(
        reserved_uids(fixture).is_empty(),
        "reservations were not released"
    );
}

/// A process that no launcher owns. It is killed and reaped when the guard is
/// dropped, also when the test panics, so one failing test cannot leave a
/// process behind that makes another test's identity look like in use.
struct Leaked(std::process::Child);

impl Leaked {
    fn id(&self) -> i32 {
        self.0.id() as i32
    }

    /// Kills the process and reaps it, so no task of its identity remains.
    fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Leaked {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Leaves a process running under `uid` that no launcher owns, as a crashed
/// orchestrator would.
fn leak_process_as(fixture: &Fixture, uid: u32) -> Leaked {
    let mut child = Command::new("/bin/sleep");
    child
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        child.pre_exec(move || {
            if libc::setgroups(0, std::ptr::null()) != 0
                || libc::setgid(uid) != 0
                || libc::setuid(uid) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = child.spawn().expect("spawn leaked process");
    fs::create_dir_all(fixture.config.registry_root.join(uid.to_string())).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while scan_uid_tasks(uid).unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !scan_uid_tasks(uid).unwrap().is_empty(),
        "the leaked process did not start"
    );
    Leaked(child)
}

fn wait_until(deadline: Instant, condition: impl Fn() -> bool) -> bool {
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    condition()
}

#[test]
#[ignore = "requires root: performs the unique UID/GID drop"]
fn launch_drops_to_a_unique_uid_without_groups_or_capabilities() {
    require_root();
    let fixture = Fixture::new("root-identity");
    let mut seen = Vec::new();
    for _ in 0..2 {
        let outcome = run(
            &fixture,
            "identity",
            Limits::default(),
            Duration::from_secs(60),
        );
        assert!(outcome.passed(), "{}", outcome.logs);
        let (uid, gid) = outcome.identity.expect("run identity");
        let report = parse(&outcome.logs);
        assert_eq!(
            report.get("uid"),
            Some(&uid.to_string()),
            "{}",
            outcome.logs
        );
        assert_eq!(report.get("euid"), Some(&uid.to_string()));
        assert_eq!(report.get("gid"), Some(&gid.to_string()));
        assert_eq!(report.get("groups"), Some(&String::new()));
        assert_eq!(report.get("file_owner"), Some(&format!("{uid}:{gid}")));
        // A read-only /etc can reject chown before the permission check. A
        // file the run just created on writable scratch must still give EPERM.
        let chown_errno = |key| report.get(key).and_then(|value| value.parse::<i32>().ok());
        assert!(
            matches!(
                chown_errno("can_chown_etc_passwd"),
                Some(libc::EPERM | libc::EROFS)
            ),
            "{}",
            outcome.logs
        );
        assert_eq!(
            chown_errno("can_chown_workspace_file"),
            Some(libc::EPERM),
            "{}",
            outcome.logs
        );
        assert_ne!(uid, 0);
        assert_ne!(uid, 10001);
        assert_eq!(uid, gid);
        assert!(!seen.contains(&uid), "UID {uid} was reused by a later run");
        seen.push(uid);
        assert!(
            reserved_uids(&fixture).is_empty(),
            "identity {uid} was not released"
        );
    }
    // A directory the run made private to itself is cleaned by the launcher.
    let outcome = launch(&fixture.request(
        &[
            "/bin/sh".to_string(),
            "-c".to_string(),
            "mkdir -m 700 private && echo x > private/f".to_string(),
        ],
        Duration::from_secs(20),
        Limits::default(),
    ))
    .expect("launch");
    assert!(outcome.passed(), "{}", outcome.logs);
    for dir in ["workspace", "ci-home", "tmp"] {
        let dir = fixture.config.scratch_root.join(dir);
        assert!(
            fs::read_dir(&dir).unwrap().next().is_none(),
            "{} not cleaned",
            dir.display()
        );
    }
    fixture.cleanup();
}

#[test]
#[ignore = "requires root: cross-run isolation depends on unique UIDs"]
fn launch_denies_cross_run_signals_and_memory_access() {
    require_root();
    let mut fixture = Fixture::new("root-cross-run");
    // A range no other test uses. The launcher runs one CI at a time and
    // reclaims identities it reserved itself, so two of its own runs never
    // coexist. What can coexist with a run is a process under an identity the
    // launcher did not reserve (here: an entry without its marker): the run
    // must not be able to see, signal or read it, and the launcher must leave
    // it alone.
    fixture.config.id_range = 200400..200402;
    let foreign = 200400;
    let mut leaked = leak_process_as(&fixture, foreign);
    let targets: Vec<i32> = scan_uid_tasks(foreign).unwrap();
    assert!(!targets.is_empty(), "the foreign identity has no process");
    let mut request = fixture.probe_request("signal", Duration::from_secs(30), Limits::default());
    request.extra_env.push((
        "CI_TARGET_PIDS".to_string(),
        targets
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join(","),
    ));
    request.extra_env.push((
        "CI_ORCHESTRATOR_PID".to_string(),
        std::process::id().to_string(),
    ));
    let outcome = launch(&request).expect("the new run");
    assert!(outcome.passed(), "{}", outcome.logs);
    assert_eq!(outcome.identity, Some((200401, 200401)));
    assert!(
        outcome.logs.contains("not written by this launcher"),
        "the foreign identity must be left untouched: {}",
        outcome.logs
    );
    let report = parse(&outcome.logs);
    for key in report.keys().filter(|k| k.starts_with("target_")) {
        // probe, SIGKILL, SIGSTOP and process_vm_readv: all EPERM, because the
        // processes exist and belong to another identity.
        assert_eq!(
            report.get(key).map(String::as_str),
            Some("1,1,1,1"),
            "{key}: cross-run access was not refused: {}",
            outcome.logs
        );
    }
    assert_eq!(
        report.keys().filter(|k| k.starts_with("target_")).count(),
        targets.len()
    );
    assert_eq!(
        report.get("orchestrator"),
        Some(&"1".to_string()),
        "{}",
        outcome.logs
    );
    // The foreign process is untouched; only the new run's reservation remains
    // next to the foreign entry.
    assert!(
        alive(leaked.id()),
        "the new run signalled the foreign process"
    );
    leaked.stop();
    assert!(wait_until(Instant::now() + Duration::from_secs(5), || {
        scan_uid_tasks(foreign).unwrap().is_empty()
    }));
    // The entry of the foreign identity is the test's own; remove it, then
    // nothing stays reserved.
    fs::remove_dir(fixture.config.registry_root.join("200400")).unwrap();
    assert!(reserved_uids(&fixture).is_empty());
    fixture.cleanup();
}

#[test]
#[ignore = "requires root: identity-scoped termination of orphans"]
fn launch_terminates_reparented_descendants_before_releasing_the_identity() {
    require_root();
    let fixture = Fixture::new("root-orphan");
    let outcome = run(
        &fixture,
        "orphan",
        Limits::default(),
        Duration::from_secs(2),
    );
    assert!(outcome.timed_out, "{}", outcome.logs);
    let orphan: i32 = parse(&outcome.logs)
        .get("orphan")
        .and_then(|pid| pid.parse().ok())
        .expect("orphan pid in probe output");
    let deadline = Instant::now() + Duration::from_secs(5);
    if fs::read_to_string(format!("/proc/{orphan}/stat")).is_err() {
        assert_registry_empty(&fixture);
        fixture.cleanup();
        return;
    };
    // The descendant must be gone (a zombie counts as gone) before the
    // identity is released.
    assert!(
        wait_until(deadline, || !alive(orphan)),
        "reparented descendant {orphan} survived the run"
    );
    assert_registry_empty(&fixture);
    fixture.cleanup();
}

fn alive(pid: i32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|stat| {
            !stat
                .rsplit_once(')')
                .map(|(_, rest)| rest.starts_with(" Z"))
                .unwrap_or(true)
        })
        .unwrap_or(false)
}

#[test]
#[ignore = "requires root: exact RLIMIT_NPROC needs a per-run UID"]
fn launch_enforces_an_exact_process_limit() {
    require_root();
    // The probe binary is the test harness: besides its main thread it runs
    // the probe on a second thread, so a fresh run owns two tasks before it
    // forks. RLIMIT_NPROC counts tasks, so the run can create exactly
    // `limit - 2` children. Two limits show the relation is exact.
    for (max_processes, expected) in [(8u64, 6u64), (12, 10)] {
        let fixture = Fixture::new("root-nproc");
        let limits = Limits {
            max_processes,
            ..Limits::default()
        };
        let outcome = run(&fixture, "fork_bomb", limits, Duration::from_secs(60));
        assert_eq!(outcome.exit_code, 0, "{}", outcome.logs);
        let report = parse(&outcome.logs);
        assert_eq!(
            report.get("forks"),
            Some(&expected.to_string()),
            "limit {max_processes}: {}",
            outcome.logs
        );
        assert_eq!(report.get("fork_errno"), Some(&"11".to_string()));
        let (uid, _) = outcome.identity.expect("run identity");
        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(
            wait_until(deadline, || scan_uid_tasks(uid).unwrap().is_empty()),
            "processes of the run survived"
        );
        assert_registry_empty(&fixture);
        fixture.cleanup();
    }
}

/// A reservation with the launcher's marker, a leaked process and stale files
/// in the run's directories, as a crashed orchestrator leaves them.
fn seed_crashed_run(fixture: &Fixture, uid: u32) -> (Leaked, Scratch) {
    let registry = IdentityRegistry::new(
        &fixture.config.registry_root,
        fixture.config.id_range.clone(),
        (0, 0),
    )
    .expect("registry");
    let identity = registry
        .allocate_with(
            &|_| Ok(0),
            &crate::sandbox::prototype::identity::LocalAccounts::load().expect("account source"),
        )
        .expect("identity");
    assert_eq!(identity.uid, uid);
    let run = Scratch::under(&fixture.config.scratch_root, &uid.to_string());
    create_run_dirs(&identity, &run).expect("run directories of the crashed run");
    let mut leaked = leak_process_as(fixture, uid);
    let seeded = crate::sandbox::prototype::launcher::run_as_identity(uid, &|| {
        fs::create_dir_all(run.tmp.join("private"))?;
        fs::set_permissions(run.tmp.join("private"), fs::Permissions::from_mode(0o700))?;
        fs::write(run.tmp.join("private").join("secret"), b"stale")?;
        Ok(())
    });
    if let Err(error) = seeded {
        leaked.stop();
        panic!("could not seed stale files as identity {uid}: {error}");
    }
    (leaked, run)
}

#[test]
#[ignore = "requires root: identity reclamation"]
fn launch_reclaims_an_identity_left_by_a_crashed_run() {
    require_root();
    let fixture = Fixture::new("root-reclaim");
    let (mut leaked, run) = seed_crashed_run(&fixture, 200000);
    let stale = run.tmp.join("private").join("secret");
    crate::sandbox::prototype::launcher::run_as_identity(200000, &|| {
        assert_eq!(fs::read(&stale)?, b"stale");
        Ok(())
    })
    .expect("verify the stale file as its owner");
    let outcome = launch(&fixture.request(
        &["/bin/true".to_string()],
        Duration::from_secs(20),
        Limits::default(),
    ))
    .expect("launch reclaims the identity");
    assert!(outcome.passed(), "{}", outcome.logs);
    // The leaked process is dead and the stale files are gone.
    assert!(wait_until(Instant::now() + Duration::from_secs(5), || {
        !alive(leaked.id())
    }));
    leaked.stop();
    assert!(
        !run.tmp.try_exists().unwrap(),
        "run directory of the crashed run survived"
    );
    assert_registry_empty(&fixture);
    assert!(scratch_parents_are_empty(&fixture));
    fixture.cleanup();
}

/// A registry entry without the launcher's marker is not ours: its identity
/// is neither signalled nor cleaned, and the entry stays as it is.
#[test]
#[ignore = "requires root: forged registry entries"]
fn launch_leaves_forged_registry_entries_and_their_processes_alone() {
    require_root();
    let mut fixture = Fixture::new("root-forged");
    fixture.config.id_range = 200200..200202;
    // No marker file: indistinguishable from an entry planted by someone else.
    let mut leaked = leak_process_as(&fixture, 200200);
    let forged = fixture.config.registry_root.join("200200");
    let outcome = launch(&fixture.request(
        &["/bin/true".to_string()],
        Duration::from_secs(20),
        Limits::default(),
    ))
    .expect("launch");
    assert!(outcome.passed(), "{}", outcome.logs);
    assert_eq!(
        outcome.identity,
        Some((200201, 200201)),
        "a forged identity was used"
    );
    assert!(
        outcome.logs.contains("not written by this launcher"),
        "{}",
        outcome.logs
    );
    assert!(
        alive(leaked.id()),
        "a process of a forged entry was signalled"
    );
    assert!(forged.is_dir(), "the forged entry was removed");
    assert!(!forged.join("run-identity").exists());
    leaked.stop();
    fixture.cleanup();
}

/// Data inside the scratch parents that belongs to no reserved identity
/// blocks the launch instead of being removed or used.
#[test]
#[ignore = "requires root: scratch ownership"]
fn launch_refuses_scratch_entries_of_no_reserved_identity() {
    require_root();
    let fixture = Fixture::new("root-stray");
    let stray = fixture.config.scratch_root.join("workspace").join("stray");
    fs::write(&stray, b"x").unwrap();
    let marker = fixture.control_dir.join("marker");
    let request = LaunchRequest {
        config: fixture.config.clone(),
        limits: Limits::default(),
        source: fixture.source.clone(),
        command: vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            format!("touch {}", marker.display()),
        ],
        extra_env: Vec::new(),
        timeout: Duration::from_secs(20),
    };
    let error = launch(&request).expect_err("stray entry must block the launch");
    assert!(
        error
            .to_string()
            .contains("belongs to no reserved identity"),
        "{error}"
    );
    assert!(!marker.exists(), "the command ran");
    assert_eq!(
        fs::read_to_string(&stray).unwrap(),
        "x",
        "the stray entry was changed"
    );
    fs::remove_file(&stray).unwrap();
    assert!(
        launch(&request).is_ok(),
        "launch works once the stray entry is gone"
    );
    fixture.cleanup();
}

/// When the orchestrator dies, reparented descendants keep running, confined,
/// under their reserved identity until the next launch reclaims it. This is the
/// documented residual risk of parent death; the test pins the recovery.
#[test]
#[ignore = "requires root: parent death recovery"]
fn a_killed_launcher_is_cleaned_up_by_the_next_launch() {
    require_root();
    let fixture = Fixture::new("root-launcher-death");
    let mut helper = Command::new(std::env::current_exe().unwrap());
    helper
        .args([
            "--exact",
            "sandbox::prototype::tests::identity_launcher_helper",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("AH_LAUNCH_ROOT", &fixture.root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut helper = helper.spawn().expect("spawn launcher helper");
    let registry = IdentityRegistry::new(
        &fixture.config.registry_root,
        fixture.config.id_range.clone(),
        (0, 0),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let uid = loop {
        if let Some(uid) = registry
            .reservations()
            .unwrap_or_default()
            .first()
            .map(|r| r.uid)
        {
            if scan_uid_tasks(uid).map(|t| t.len() >= 2).unwrap_or(false) {
                break uid;
            }
        }
        assert!(Instant::now() < deadline, "the orphan never started");
        std::thread::sleep(Duration::from_millis(50));
    };
    // The orchestrator dies without cleanup.
    helper.kill().unwrap();
    helper.wait().unwrap();
    assert!(
        wait_until(Instant::now() + Duration::from_secs(5), || {
            !scan_uid_tasks(uid).unwrap().is_empty()
        }),
        "expected the orphan to survive the launcher"
    );
    let outcome = launch(&fixture.request(
        &["/bin/true".to_string()],
        Duration::from_secs(20),
        Limits::default(),
    ))
    .expect("the next launch reclaims the identity");
    assert!(outcome.passed(), "{}", outcome.logs);
    assert!(
        wait_until(Instant::now() + Duration::from_secs(5), || {
            scan_uid_tasks(uid).unwrap().is_empty()
        }),
        "the orphan survived the next launch"
    );
    assert_registry_empty(&fixture);
    assert!(scratch_parents_are_empty(&fixture));
    fixture.cleanup();
}

fn scratch_parents_are_empty(fixture: &Fixture) -> bool {
    Scratch::parents(&fixture.config.scratch_root)
        .iter()
        .all(|dir| {
            fs::read_dir(dir)
                .map(|mut d| d.next().is_none())
                .unwrap_or(false)
        })
}

#[test]
#[ignore = "requires root: identity exhaustion"]
fn launch_fails_closed_when_every_identity_is_in_use() {
    require_root();
    let mut fixture = Fixture::new("root-exhausted");
    // A range no other test uses, so a stray process cannot change the result.
    fixture.config.id_range = 200100..200101;
    let marker = fixture.control_dir.join("marker");
    let mut leaked = leak_process_as(&fixture, 200100);
    let request = LaunchRequest {
        config: fixture.config.clone(),
        limits: Limits::default(),
        source: fixture.source.clone(),
        command: vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            format!("touch {}", marker.display()),
        ],
        extra_env: Vec::new(),
        timeout: Duration::from_secs(20),
    };
    let error = launch(&request).expect_err("the only identity is in use");
    assert!(error.to_string().contains("exhausted"), "{error}");
    assert!(!marker.exists(), "the command ran without a fresh identity");
    assert!(alive(leaked.id()), "an identity in use was touched");
    leaked.stop();
    fixture.cleanup();
}

#[test]
#[ignore = "requires root: policy-only validation must refuse root"]
fn policy_only_validation_refuses_a_root_runner() {
    require_root();
    let fixture = Fixture::new("root-policy-only-refused");
    let error = launch_policy_only(&fixture.request(
        &["/bin/true".to_string()],
        Duration::from_secs(20),
        Limits::default(),
    ))
    .expect_err("policy-only validation must refuse root");
    // Preflight probes may fork; the parent refuses before taking the CI lock or starting the job.
    assert!(
        error
            .to_string()
            .contains("host cannot run policy validation"),
        "{error}"
    );
    assert!(error.to_string().contains("root"), "{error}");
    assert!(!fixture
        .config
        .scratch_root
        .join("workspace")
        .join("policy-x")
        .exists());
    fixture.cleanup();
}

#[test]
#[ignore = "requires root: identity registry"]
fn release_refuses_while_a_task_of_the_identity_is_alive() {
    require_root();
    let fixture = Fixture::new("root-release");
    let registry =
        IdentityRegistry::new(&fixture.config.registry_root, 200300..200301, (0, 0)).unwrap();
    let identity = registry.allocate().expect("identity");
    let mut leaked = leak_process_as(&fixture, identity.uid);
    let error = registry
        .release(identity.clone())
        .expect_err("live task must block release");
    assert!(error.contains("live task"), "{error}");
    assert!(registry
        .reservations()
        .unwrap()
        .iter()
        .any(|r| r.uid == identity.uid));
    leaked.stop();
    let deadline = Instant::now() + Duration::from_secs(5);
    assert!(wait_until(deadline, || scan_uid_tasks(identity.uid)
        .unwrap()
        .is_empty()));
    let tasks = scan_uid_tasks(identity.uid);
    registry
        .release(identity)
        .unwrap_or_else(|error| panic!("release after the task is gone ({tasks:?}): {error}"));
    assert!(registry.reservations().unwrap().is_empty());
    fixture.cleanup();
}

/// The launcher dies while a run without descendants is executing: the whole
/// run ends with it, without a new launch, because the child's parent-death
/// signal is armed again after the identity drop.
#[test]
#[ignore = "requires root: parent-death signal after the identity drop"]
fn a_killed_launcher_ends_the_run_without_a_new_launch() {
    require_root();
    let fixture = Fixture::new("root-parent-death");
    let mut helper = Command::new(std::env::current_exe().unwrap());
    helper
        .args([
            "--exact",
            "sandbox::prototype::tests::identity_launcher_helper",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("AH_LAUNCH_ROOT", &fixture.root)
        .env("AH_LAUNCH_COMMAND", "sleep")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut helper = helper.spawn().expect("spawn launcher helper");
    let registry = IdentityRegistry::new(
        &fixture.config.registry_root,
        fixture.config.id_range.clone(),
        (0, 0),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let uid = loop {
        if let Some(uid) = registry
            .reservations()
            .unwrap_or_default()
            .first()
            .map(|r| r.uid)
        {
            if scan_uid_tasks(uid).map(|t| !t.is_empty()).unwrap_or(false) {
                break uid;
            }
        }
        assert!(Instant::now() < deadline, "the run never started");
        std::thread::sleep(Duration::from_millis(50));
    };
    // The orchestrator dies without cleanup.
    helper.kill().unwrap();
    helper.wait().unwrap();
    assert!(
        wait_until(Instant::now() + Duration::from_secs(10), || {
            scan_uid_tasks(uid).unwrap().is_empty()
        }),
        "the run survived its launcher"
    );
    // The identity stays reserved until the next launch reclaims it; that
    // launch succeeds and leaves nothing behind.
    let outcome = launch(&fixture.request(
        &["/bin/true".to_string()],
        Duration::from_secs(20),
        Limits::default(),
    ))
    .expect("the next launch reclaims the identity");
    assert!(outcome.passed(), "{}", outcome.logs);
    assert_registry_empty(&fixture);
    assert!(scratch_parents_are_empty(&fixture));
    fixture.cleanup();
}

/// A spawn failure in identity mode must not touch a process of another
/// identity that is a child of the caller.
#[test]
#[ignore = "requires root: spawn-failure cleanup scope"]
fn a_failed_spawn_in_identity_mode_leaves_other_processes_alive() {
    require_root();
    let mut fixture = Fixture::new("root-spawn-failure");
    fixture.config.id_range = 200500..200502;
    let foreign = 200500;
    let mut unrelated = leak_process_as(&fixture, foreign);
    // A command with a NUL byte cannot be executed, so the launch fails before
    // anything is forked for the run.
    let request = LaunchRequest {
        config: fixture.config.clone(),
        limits: Limits::default(),
        source: fixture.source.clone(),
        command: vec!["/bin/sh\0".to_string()],
        extra_env: Vec::new(),
        timeout: Duration::from_secs(20),
    };
    let error = launch(&request).expect_err("a NUL command cannot run");
    assert!(error.to_string().contains("NUL"), "{error}");
    assert!(
        alive(unrelated.id()),
        "the spawn failure killed an unrelated process"
    );
    unrelated.stop();
    assert!(scratch_parents_are_empty(&fixture));
    assert_eq!(reserved_uids(&fixture), vec![foreign]);
    fixture.cleanup();
}

/// The checkout is read by the launcher, not by the run: a source tree that
/// the run identity cannot read is still copied, and the run cannot read the
/// original.
#[test]
#[ignore = "requires root: checkout transfer"]
fn the_checkout_is_copied_without_the_run_reading_the_source() {
    require_root();
    let fixture = Fixture::new("root-checkout");
    // Only root may enter the source tree.
    fs::set_permissions(&fixture.source, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(
        fixture.source.join("README.md"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let before = digest_tree(&fixture.source);
    let outcome = run(
        &fixture,
        "scratch",
        Limits::default(),
        Duration::from_secs(60),
    );
    let report = parse(&outcome.logs);
    assert_eq!(
        report.get("source_copy"),
        Some(&"checkout-readme".to_string())
    );
    assert_eq!(
        digest_tree(&fixture.source),
        before,
        "the source was modified"
    );
    assert_eq!(
        fs::symlink_metadata(&fixture.source)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700,
        "the source permissions were relaxed"
    );
    assert_registry_empty(&fixture);
    assert!(scratch_parents_are_empty(&fixture));
    fixture.cleanup();
}

/// The launcher owns the run directories, so under a unique run UID Git
/// refuses a repository in any directory the run did not create. The one at
/// the root of the checkout, where the command starts, is named for Git by
/// the launcher; Git must still refuse a repository in the run's temporary
/// directory, which is owned the same way.
#[test]
#[ignore = "requires root: performs the unique UID/GID drop"]
fn a_repository_at_the_checkout_root_is_trusted_exactly_in_its_run() {
    require_root();
    let fixture = Fixture::new("root-git-root");
    init_repository(&fixture.source, &["README.md", "src/main.rs"]);
    let before = digest_tree(&fixture.source);
    let mut request = fixture.request(
        &[
            "/bin/sh".to_string(),
            "-ec".to_string(),
            REPOSITORY_CHECK.to_string(),
        ],
        Duration::from_secs(30),
        Limits::default(),
    );
    request
        .extra_env
        .push(("CI_EXPECT_FOREIGN_OWNER".to_string(), "1".to_string()));
    let parent = fs::canonicalize(fixture.config.scratch_root.join("workspace")).unwrap();
    let mut seen = Vec::new();
    for _ in 0..2 {
        let outcome = launch(&request).expect("launch repository check");
        assert!(outcome.passed(), "{}", outcome.logs);
        let (uid, _) = outcome.identity.expect("run identity");
        assert!(!seen.contains(&uid), "UID {uid} was reused by a later run");
        seen.push(uid);
        let cwd = assert_repository_check(&outcome.logs, "checkout-readme", true);
        assert_eq!(cwd, parent.join(uid.to_string()), "{}", cwd.display());
        assert_eq!(
            digest_tree(&fixture.source),
            before,
            "the source was modified"
        );
        assert_registry_empty(&fixture);
        assert!(scratch_parents_are_empty(&fixture));
    }
    fixture.cleanup();
}

/// When the run's Git configuration cannot be written, the command never
/// starts and the identity is released with its scratch, as after any
/// failure before the child is forked. A workspace path with a line feed
/// is no Git value.
#[test]
#[ignore = "requires root: performs the unique UID/GID drop"]
fn a_run_without_its_git_configuration_never_starts_and_releases_its_identity() {
    require_root();
    let fixture = Fixture::new("root-git-config-refused\nline");
    let error = launch(&fixture.request(
        &[
            "/bin/sh".to_string(),
            "-ec".to_string(),
            "echo ran".to_string(),
        ],
        Duration::from_secs(20),
        Limits::default(),
    ))
    .expect_err("a workspace path with a line feed must not be configured")
    .to_string();
    // Only the provisioning reports this, and it runs before the child is
    // forked: an error that carries it means the command never started.
    assert!(error.contains("cannot configure the run's Git"), "{error}");
    assert_registry_empty(&fixture);
    assert!(scratch_parents_are_empty(&fixture));
    fixture.cleanup();
}
