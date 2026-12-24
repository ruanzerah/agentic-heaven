//! Policy validation on the running kernel. Requires Landlock ABI 4 or later
//! and an unprivileged runner; validates Landlock, seccomp, `no_new_privs`,
//! rlimits, descriptor hygiene and environment sanitization only.

use std::collections::BTreeMap;
use std::fs;
use std::time::Duration;

use super::{parse, status, Fixture};
use crate::sandbox::probe::SandboxCapabilities;
use crate::sandbox::prototype::launcher::{launch_policy_only, Limits, RunOutcome};

fn host_supports_policy_validation() -> bool {
    let caps = SandboxCapabilities::probe();
    caps.landlock_abi.is_some_and(|abi| abi >= 4)
        && caps.ruleset_accepted
        && caps.seccomp_filters
        && unsafe { libc::geteuid() } != 0
}

fn run_probe(fixture: &Fixture, name: &str, limits: Limits) -> RunOutcome {
    let mut request = fixture.probe_request(name, Duration::from_secs(60), limits);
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

#[test]
fn policy_only_launch_refuses_a_privileged_runner() {
    if !host_supports_policy_validation() {
        // Root runners must use the identity launcher; policy-only validation
        // refuses them. This test can only assert something as non-root.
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
    assert_eq!(
        report.get("passwd"),
        Some(&"ok".to_string()),
        "{}",
        outcome.logs
    );
    fixture.cleanup();
}

#[test]
fn production_launch_fails_closed_without_privileges() {
    if unsafe { libc::geteuid() } == 0 {
        // Root runners execute the identity tests instead.
        return;
    }
    let fixture = Fixture::new("no-privileges");
    let marker = fixture.scratch().join("ci-home").join("marker");
    let request = fixture.request(
        &[
            "/bin/sh".to_string(),
            "-c".to_string(),
            format!("touch {}", marker.display()),
        ],
        Duration::from_secs(20),
        Limits::default(),
    );
    let error =
        crate::sandbox::prototype::launcher::launch(&request).expect_err("needs privileges");
    assert!(error.to_string().contains("CAP_"), "{error}");
    assert!(!marker.exists(), "the command ran without a sandbox");
    assert!(fs::read_dir(fixture.scratch().join("workspace"))
        .unwrap()
        .next()
        .is_none());
    fixture.cleanup();
}
