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
use std::process::Command;
use std::time::Duration;

use sha2::{Digest, Sha256};

use super::landlock_policy::Scratch;
use super::launcher::{LaunchRequest, Limits, SandboxConfig};
use super::test_support::temp_dir;

mod live;
mod mounted_ci;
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
    /// A sibling run's directory and a file inside it; only present after
    /// [`Fixture::add_other_run`]. The identity launcher refuses scratch
    /// entries that belong to no reserved identity, so ordinary fixtures must
    /// not create one.
    other_run_dir: Option<PathBuf>,
}

const SECRET: &str = "CONTROL-PLANE-TOKEN-0f3a";

impl Fixture {
    fn new(label: &str) -> Self {
        let root = temp_dir(label);
        for dir in Scratch::parents(&root.join("scratch")) {
            fs::create_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(root.join("identities")).unwrap();
        let source = root.join("checkout");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::write(source.join("README.md"), "checkout-readme\n").unwrap();
        fs::write(source.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::os::unix::fs::symlink(root.join("control-plane/token"), source.join("escape-abs"))
            .unwrap();
        // Relative to the run's workspace: <root>/scratch/workspace/<run>/.
        std::os::unix::fs::symlink("../../../control-plane/token", source.join("escape-rel"))
            .unwrap();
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
            other_run_dir: None,
        }
    }

    /// Adds a sibling run directory under the workspace parent, owned by the
    /// runner and open to everyone: only Landlock keeps a sandboxed run out
    /// of it. Only for policy validation, which does not check the parents.
    fn add_other_run(&mut self) {
        let other_run = self
            .root
            .join("scratch")
            .join("workspace")
            .join("other-run");
        fs::create_dir_all(&other_run).unwrap();
        fs::set_permissions(&other_run, fs::Permissions::from_mode(0o777)).unwrap();
        let artifact = other_run.join("artifact");
        fs::write(&artifact, "other-run-artifact").unwrap();
        fs::set_permissions(&artifact, fs::Permissions::from_mode(0o666)).unwrap();
        self.other_run_dir = Some(other_run);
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

    /// Paths outside the allowlist, as a JSON object for the probes.
    fn paths(&self) -> BTreeMap<String, String> {
        let mut paths: BTreeMap<String, String> = [
            ("control_file", self.control_file.clone()),
            ("control_dir", self.control_dir.clone()),
            ("other_file", self.other_file.clone()),
            ("other_dir", self.other_file.parent().unwrap().to_path_buf()),
            ("source_file", self.source.join("README.md")),
            ("source_dir", self.source.clone()),
        ]
        .into_iter()
        .map(|(key, path)| (key.to_string(), path.to_string_lossy().into_owned()))
        .collect();
        if let Some(other_run) = &self.other_run_dir {
            paths.insert(
                "other_run_dir".to_string(),
                other_run.to_string_lossy().into_owned(),
            );
            paths.insert(
                "other_run_file".to_string(),
                other_run.join("artifact").to_string_lossy().into_owned(),
            );
        }
        paths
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

/// Content digest of a directory tree: names, kinds, modes and file contents.
fn digest_tree(path: &Path) -> Vec<(String, String)> {
    fn walk(path: &Path, prefix: &str, out: &mut Vec<(String, String)>) {
        let mut entries: Vec<_> = fs::read_dir(path).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let sub = entry.path();
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            let kind = entry.file_type().unwrap();
            let mode = entry.metadata().unwrap().permissions().mode() & 0o7777;
            if kind.is_symlink() {
                out.push((
                    name,
                    format!("link:{}", fs::read_link(&sub).unwrap().display()),
                ));
            } else if kind.is_dir() {
                out.push((name.clone(), format!("dir:{mode:o}")));
                walk(&sub, &format!("{name}/"), out);
            } else {
                out.push((
                    name,
                    format!("{mode:o}:{:x}", Sha256::digest(fs::read(&sub).unwrap())),
                ));
            }
        }
    }
    let mut out = Vec::new();
    walk(path, "", &mut out);
    out
}

/// The subject of the one commit of [`init_repository`].
const FIXTURE_COMMIT: &str = "fixture commit";

/// Turns `dir` into a repository with one commit of `paths`, using the local
/// Git. The fixture depends on no configuration of the runner: without this,
/// a global default branch, hook or signing setting would change it.
fn init_repository(dir: &Path, paths: &[&str]) {
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("GIT_CONFIG")
            .env_remove("GIT_CONFIG_SYSTEM")
            .env_remove("GIT_CONFIG_PARAMETERS")
            // Without a count, any inherited GIT_CONFIG_KEY_n is ignored.
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env("GIT_AUTHOR_NAME", "Agentic Heaven fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Agentic Heaven fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .output()
            .expect("git is available in PATH");
        assert!(
            output.status.success(),
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    let mut add = vec!["add", "--"];
    add.extend_from_slice(paths);
    git(&add);
    git(&["commit", "-q", "-m", FIXTURE_COMMIT]);
}

/// Checks a repository that already exists at the root of the checkout, from
/// the project directory itself: the command starts there and never changes
/// directory. The run's Git must name that directory as trusted, and nothing
/// else. With `CI_EXPECT_FOREIGN_OWNER=1` the launcher, not the run, owns the
/// run directories: Git must then still refuse a repository in the run's
/// temporary directory, which is owned the same way but is not named.
const REPOSITORY_CHECK: &str = r#"
git status --short --untracked-files=no
git log -1 --format=%s
git show HEAD:README.md
git diff --check
trusted=$(git config --global --get-all safe.directory)
echo "trusted=$trusted"
echo "pwd=$PWD"
test "$trusted" = "$PWD"
test "$(git rev-parse --show-toplevel)" = "$PWD"
git config --global --list --name-only
# The copy belongs to the run, even where the checkout was read-only.
chmod u+w src/main.rs
printf 'more\n' >> src/main.rs
git add -- src/main.rs
git diff --cached --check
if [ "${CI_EXPECT_FOREIGN_OWNER:-}" = 1 ]; then
    git -C "$TMPDIR" init -q
    if git -C "$TMPDIR" status >"$TMPDIR/status" 2>&1; then
        echo "unexpected: Git accepted a repository in the launcher-owned temporary directory"
        exit 3
    fi
    grep -q "detected dubious ownership" "$TMPDIR/status" || { cat "$TMPDIR/status"; exit 4; }
    echo "foreign-owner-refused"
fi
"#;

/// Verifies what [`REPOSITORY_CHECK`] printed and returns the working
/// directory it ran in. `readme` is the content the fixture committed.
fn assert_repository_check(logs: &str, readme: &str, foreign_owner: bool) -> PathBuf {
    let lines: Vec<&str> = logs.lines().collect();
    for line in [FIXTURE_COMMIT, readme, "safe.directory"] {
        assert!(
            lines.contains(&line),
            "{line:?} missing from the repository check: {logs}"
        );
    }
    // Exactly one protected entry, and it names the working directory.
    assert_eq!(
        lines
            .iter()
            .filter(|line| **line == "safe.directory")
            .count(),
        1,
        "the run's Git configuration holds more than safe.directory: {logs}"
    );
    let field = |key: &str| -> String {
        let mut values: Vec<String> = lines
            .iter()
            .filter_map(|line| line.strip_prefix(key))
            .map(str::to_string)
            .collect();
        assert_eq!(values.len(), 1, "{key} must be reported once: {logs}");
        values.remove(0)
    };
    let pwd = field("pwd=");
    assert_eq!(field("trusted="), pwd, "{logs}");
    assert_eq!(
        lines.contains(&"foreign-owner-refused"),
        foreign_owner,
        "{logs}"
    );
    PathBuf::from(pwd)
}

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

/// Launcher process for the parent-death test; started by that test only.
#[test]
#[ignore = "helper process for the parent-death test"]
fn launcher_helper() {
    let (Ok(root), Ok(token)) = (
        std::env::var("AH_LAUNCH_ROOT"),
        std::env::var("AH_LAUNCH_TOKEN"),
    ) else {
        return;
    };
    let root = PathBuf::from(root);
    let mut request = LaunchRequest {
        config: SandboxConfig::under(&root),
        limits: Limits::default(),
        source: root.join("checkout"),
        command: probe_command(),
        extra_env: vec![("CI_PROBE".to_string(), "sleep".to_string())],
        timeout: Duration::from_secs(600),
    };
    request.command.push(token);
    let _ = crate::sandbox::prototype::launcher::launch_policy_only(&request);
}

/// Launcher process for the root-required parent-death test; started by that
/// test only, as root.
#[test]
#[ignore = "helper process for the parent-death test"]
fn identity_launcher_helper() {
    let Ok(root) = std::env::var("AH_LAUNCH_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let request = LaunchRequest {
        config: SandboxConfig::under(&root),
        limits: Limits::default(),
        source: root.join("checkout"),
        command: probe_command(),
        extra_env: vec![("CI_PROBE".to_string(), "orphan".to_string())],
        timeout: Duration::from_secs(600),
    };
    // `AH_LAUNCH_COMMAND=sleep` runs a plain process that leaves no
    // descendant; anything else runs the orphan probe.
    let mut request = request;
    if std::env::var("AH_LAUNCH_COMMAND").as_deref() == Ok("sleep") {
        request.command = vec!["/bin/sleep".to_string(), "300".to_string()];
        request.extra_env.clear();
    }
    let _ = crate::sandbox::prototype::launcher::launch(&request);
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Also runs when a test panics, so a failing test leaves no state.
        let _ = fs::remove_dir_all(&self.root);
    }
}
