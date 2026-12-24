//! Root-required adversarial tests for the identity launcher.
//!
//! Each test needs the unique UID/GID drop, so it only runs for a root test
//! runner and is ignored otherwise. Run them explicitly:
//!
//! ```text
//! sudo -E env PATH="$PATH" cargo test --locked --lib \
//!   sandbox::prototype::tests::root_required -- --ignored --test-threads=1
//! ```
//!
//! They fail (not skip) when executed without root.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{parse, Fixture};
use crate::sandbox::prototype::identity::{scan_uid_tasks, IdentityRegistry};
use crate::sandbox::prototype::launcher::{
    launch, launch_policy_only, LaunchRequest, Limits, RunOutcome,
};

const EPERM: &str = "1";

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

fn registry_is_empty(fixture: &Fixture) -> bool {
    IdentityRegistry::new(&fixture.config.registry_root, 200000..201024, unsafe {
        (libc::getuid(), libc::getgid())
    })
    .and_then(|registry| Ok(registry.reservations()?.is_empty()))
    .unwrap_or(true)
}

/// Leaves a process running under `uid` that no launcher owns, as a crashed
/// orchestrator would.
fn leak_process_as(fixture: &Fixture, uid: u32) -> std::process::Child {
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
    child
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
        // Nothing outside the scratch area belongs to the run.
        assert_eq!(report.get("can_chown_etc_passwd"), Some(&EPERM.to_string()));
        assert_ne!(uid, 0);
        assert_ne!(uid, 10001);
        assert_eq!(uid, gid);
        assert!(!seen.contains(&uid), "UID {uid} was reused by a later run");
        seen.push(uid);
        assert!(registry_is_empty(&fixture));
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
    let fixture = Fixture::new("root-cross-run");
    let config = fixture.config.clone();
    let source = fixture.source.clone();
    let paths = serde_json::to_string(&fixture.paths()).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    // Run A stays alive in its own session until its timeout.
    std::thread::spawn(move || {
        let request = LaunchRequest {
            config,
            limits: Limits::default(),
            source,
            command: vec![
                "./probe".to_string(),
                "--exact".to_string(),
                "sandbox::prototype::tests::probe_entry".into(),
                "--ignored".into(),
                "--nocapture".into(),
                "--test-threads=1".into(),
            ],
            extra_env: vec![
                ("CI_PROBE".to_string(), "tree".to_string()),
                ("CI_PROBE_PATHS".to_string(), paths),
            ],
            timeout: Duration::from_secs(8),
        };
        let _ = tx.send(launch(&request));
    });
    let uid = {
        let deadline = Instant::now() + Duration::from_secs(20);
        let registry =
            IdentityRegistry::new(&fixture.config.registry_root, 200000..201024, (0, 0)).unwrap();
        loop {
            if let Some(uid) = registry.reservations().unwrap().first().map(|r| r.uid) {
                break uid;
            }
            assert!(
                Instant::now() < deadline,
                "run A did not reserve an identity"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    assert!(
        wait_until(deadline, || scan_uid_tasks(uid).unwrap().len() >= 4),
        "run A did not start its children: {:?}",
        scan_uid_tasks(uid).unwrap()
    );
    let targets: Vec<String> = scan_uid_tasks(uid)
        .unwrap()
        .iter()
        .map(|pid| pid.to_string())
        .collect();
    let mut request = fixture.probe_request("signal", Duration::from_secs(30), Limits::default());
    request
        .extra_env
        .push(("CI_TARGET_PIDS".to_string(), targets.join(",")));
    request.extra_env.push((
        "CI_ORCHESTRATOR_PID".to_string(),
        std::process::id().to_string(),
    ));
    let outcome = launch(&request).expect("run B");
    assert!(outcome.passed(), "{}", outcome.logs);
    let report = parse(&outcome.logs);
    for key in report.keys().filter(|k| k.starts_with("target_")) {
        // probe, signal and memory access: all EPERM (the processes exist).
        assert_eq!(
            report.get(key).map(String::as_str),
            Some("1,1,1,1"),
            "{key}: cross-run access was not refused: {}",
            outcome.logs
        );
    }
    assert!(
        report.keys().filter(|k| k.starts_with("target_")).count() >= 6,
        "{}",
        outcome.logs
    );
    assert!(
        report.get("orchestrator") == Some(&"1".to_string()),
        "{}",
        outcome.logs
    );
    // Run A was untouched by run B and ended by its own timeout.
    let outcome_a = rx.recv().unwrap().expect("run A");
    assert!(outcome_a.timed_out, "{}", outcome_a.logs);
    assert_eq!(outcome_a.identity, Some((uid, uid)));
    assert!(registry_is_empty(&fixture));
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
    let Ok(stat) = fs::read_to_string(format!("/proc/{orphan}/stat")) else {
        assert!(registry_is_empty(&fixture));
        fixture.cleanup();
        return;
    };
    let zombie = stat
        .rsplit_once(')')
        .map(|(_, rest)| rest.starts_with(" Z"))
        .unwrap_or(true);
    assert!(
        zombie || !wait_until(deadline, || !alive(orphan)),
        "reparented descendant {orphan} survived the run"
    );
    assert!(registry_is_empty(&fixture));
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
    let fixture = Fixture::new("root-nproc");
    let limits = Limits {
        max_processes: 8,
        ..Limits::default()
    };
    let outcome = run(&fixture, "fork_bomb", limits, Duration::from_secs(60));
    assert_eq!(outcome.exit_code, 0, "{}", outcome.logs);
    let report = parse(&outcome.logs);
    assert_eq!(
        report.get("forks"),
        Some(&"7".to_string()),
        "{}",
        outcome.logs
    );
    assert_eq!(report.get("fork_errno"), Some(&"11".to_string()));
    let (uid, _) = outcome.identity.expect("run identity");
    let deadline = Instant::now() + Duration::from_secs(5);
    assert!(
        wait_until(deadline, || scan_uid_tasks(uid).unwrap().is_empty()),
        "processes of the run survived"
    );
    assert!(registry_is_empty(&fixture));
    fixture.cleanup();
}

#[test]
#[ignore = "requires root: identity reclamation"]
fn launch_reclaims_an_identity_left_by_a_crashed_run() {
    require_root();
    let fixture = Fixture::new("root-reclaim");
    let mut leaked = leak_process_as(&fixture, 200000);
    let junk = fixture.config.scratch_root.join("tmp").join("stale");
    crate::sandbox::prototype::launcher::run_as_identity(200000, &|| {
        fs::create_dir_all(&junk)?;
        fs::set_permissions(&junk, fs::Permissions::from_mode(0o700))?;
        fs::write(junk.join("secret"), b"stale")?;
        Ok(())
    })
    .expect("seed stale files as the crashed identity");
    let outcome = launch(&fixture.request(
        &["/bin/true".to_string()],
        Duration::from_secs(20),
        Limits::default(),
    ))
    .expect("launch reclaims the identity");
    assert!(outcome.passed(), "{}", outcome.logs);
    // The leaked process is dead and the stale files are gone.
    assert!(wait_until(Instant::now() + Duration::from_secs(5), || {
        !alive(leaked.id() as i32)
    }));
    let _ = leaked.wait();
    assert!(!junk.exists());
    assert!(registry_is_empty(&fixture));
    fixture.cleanup();
}

#[test]
#[ignore = "requires root: identity exhaustion"]
fn launch_fails_closed_when_every_identity_is_in_use() {
    require_root();
    let mut fixture = Fixture::new("root-exhausted");
    fixture.config.id_range = 200000..200001;
    let marker = fixture.config.scratch_root.join("ci-home").join("marker");
    let mut leaked = leak_process_as(&fixture, 200000);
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
    assert!(alive(leaked.id() as i32), "an identity in use was touched");
    let _ = leaked.kill();
    let _ = leaked.wait();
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
    assert!(error.to_string().contains("host cannot run"), "{error}");
    fixture.cleanup();
}

#[test]
#[ignore = "requires root: identity registry"]
fn release_refuses_while_a_task_of_the_identity_is_alive() {
    require_root();
    let fixture = Fixture::new("root-release");
    let registry =
        IdentityRegistry::new(&fixture.config.registry_root, 200000..200001, (0, 0)).unwrap();
    let identity = registry.allocate().expect("identity");
    let mut leaked = leak_process_as(&fixture, identity.uid);
    let error = registry
        .release(identity.clone())
        .expect_err("live task must block release");
    assert!(error.contains("live tasks"), "{error}");
    assert!(registry
        .reservations()
        .unwrap()
        .iter()
        .any(|r| r.uid == identity.uid));
    let _ = leaked.kill();
    let _ = leaked.wait();
    let deadline = Instant::now() + Duration::from_secs(5);
    assert!(wait_until(deadline, || scan_uid_tasks(identity.uid)
        .unwrap()
        .is_empty()));
    registry
        .release(identity)
        .expect("release after the task is gone");
    assert!(registry.reservations().unwrap().is_empty());
    fixture.cleanup();
}
