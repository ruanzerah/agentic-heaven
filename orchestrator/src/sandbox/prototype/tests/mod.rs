//! Adversarial tests for the sandbox prototype.
//!
//! Two groups:
//!
//! * Policy validation (`live`): [`super::launcher::launch_policy_only`] runs the
//!   real Landlock ruleset, seccomp filter, `no_new_privs`, rlimits, descriptor
//!   hygiene and environment sanitization on hosts without privileges. The child
//!   keeps the test runner's UID, so these tests say nothing about identity
//!   isolation, cross-run signals or identity-scoped cleanup.
//! * Root-required (`root_required`): [`super::launcher::launch`] with the unique
//!   UID/GID drop. They are ignored unless the runner is root.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::landlock_policy::Scratch;
use super::launcher::{LaunchRequest, Limits, SandboxConfig};
use super::test_support::temp_dir;

mod live;
mod probes;
mod root_required;

/// One isolated sandbox layout.
struct Fixture {
    root: PathBuf,
    config: SandboxConfig,
    source: PathBuf,
    control_file: PathBuf,
    control_dir: PathBuf,
    other_file: PathBuf,
}

const SECRET: &str = "CONTROL-PLANE-TOKEN-0f3a";

impl Fixture {
    fn new(label: &str) -> Self {
        let root = temp_dir(label);
        for dir in Scratch::new(&root.join("scratch")).dirs() {
            fs::create_dir_all(dir).unwrap();
        }
        fs::create_dir_all(root.join("identities")).unwrap();
        let source = root.join("checkout");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::write(source.join("README.md"), "checkout-readme\n").unwrap();
        fs::write(source.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::os::unix::fs::symlink(root.join("control-plane/token"), source.join("escape-abs"))
            .unwrap();
        std::os::unix::fs::symlink("../control-plane/token", source.join("escape-rel")).unwrap();
        std::os::unix::fs::symlink("/proc/self/environ", source.join("escape-proc")).unwrap();
        link_or_copy_probe(&source.join("probe"));
        // Control-plane paths are world-writable and owned by the runner: only
        // Landlock stands between the sandbox and them.
        let control_dir = root.join("control-plane");
        fs::create_dir_all(&control_dir).unwrap();
        fs::set_permissions(&control_dir, fs::Permissions::from_mode(0o777)).unwrap();
        let control_file = control_dir.join("token");
        fs::write(&control_file, SECRET).unwrap();
        fs::set_permissions(&control_file, fs::Permissions::from_mode(0o666)).unwrap();
        let other_dir = root.join("other-run");
        fs::create_dir_all(&other_dir).unwrap();
        fs::set_permissions(&other_dir, fs::Permissions::from_mode(0o777)).unwrap();
        let other_file = other_dir.join("artifact");
        fs::write(&other_file, "other-run-data").unwrap();
        fs::set_permissions(&other_file, fs::Permissions::from_mode(0o666)).unwrap();
        Self {
            config: SandboxConfig::under(&root),
            root,
            source,
            control_file,
            control_dir,
            other_file,
        }
    }

    fn scratch(&self) -> PathBuf {
        self.config.scratch_root.clone()
    }

    fn request(&self, command: &[String], timeout: Duration, limits: Limits) -> LaunchRequest {
        LaunchRequest {
            config: self.config.clone(),
            limits,
            source: self.source.clone(),
            command: command.to_vec(),
            extra_env: vec![
                ("CI_ALLOWED".to_string(), "kept".to_string()),
                ("BANSOS_TOKEN".to_string(), "operator-secret".to_string()),
            ],
            timeout,
        }
    }

    /// Request that runs the in-sandbox probe binary.
    fn probe_request(&self, name: &str, timeout: Duration, limits: Limits) -> LaunchRequest {
        let mut request = self.request(&probe_command(), timeout, limits);
        request
            .extra_env
            .push(("CI_PROBE".to_string(), name.to_string()));
        request
    }

    /// Paths outside the allowlist, passed to the probes.
    fn paths(&self) -> Vec<(String, String)> {
        vec![
            (
                "control_file".into(),
                self.control_file.to_string_lossy().into_owned(),
            ),
            (
                "control_dir".into(),
                self.control_dir.to_string_lossy().into_owned(),
            ),
            (
                "other_file".into(),
                self.other_file.to_string_lossy().into_owned(),
            ),
            (
                "source_file".into(),
                self.source.join("README.md").to_string_lossy().into_owned(),
            ),
            (
                "source_dir".into(),
                self.source.to_string_lossy().into_owned(),
            ),
        ]
    }

    fn cleanup(&self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn link_or_copy_probe(destination: &Path) {
    let exe = std::env::current_exe().expect("test binary path");
    if fs::hard_link(&exe, destination).is_err() {
        fs::copy(&exe, destination).expect("copy test binary");
    }
    fs::set_permissions(destination, fs::Permissions::from_mode(0o755)).unwrap();
}

fn probe_command() -> Vec<String> {
    vec![
        "./probe".to_string(),
        "--exact".to_string(),
        "sandbox::prototype::tests::probe_entry".into(),
        "--ignored".into(),
        "--nocapture".into(),
        "--test-threads=1".into(),
    ]
}

/// Parses `PROBE key=value` lines from the captured output.
fn parse(logs: &str) -> BTreeMap<String, String> {
    logs.lines()
        .filter_map(|line| {
            // The test harness prefixes the first output line with its own text.
            let rest = line.split("PROBE ").nth(1)?;
            let (key, value) = rest.split_once('=')?;
            Some((key.to_string(), value.to_string()))
        })
        .collect()
}

/// Exit status of a `rc:output` probe value.
fn status(report: &BTreeMap<String, String>, key: &str) -> i32 {
    report
        .get(key)
        .and_then(|value| value.split(':').next())
        .and_then(|rc| rc.parse().ok())
        .unwrap_or(-1)
}

const EPERM: &str = "1";
const EACCES: &str = "13";
const ENOSPC: &str = "28";

/// The test binary itself, executed inside the sandbox by the probes.
#[test]
#[ignore = "entry point executed only inside the sandbox by the confinement tests"]
fn probe_entry() {
    let Ok(name) = std::env::var("CI_PROBE") else {
        return;
    };
    probes::run(&name);
}
