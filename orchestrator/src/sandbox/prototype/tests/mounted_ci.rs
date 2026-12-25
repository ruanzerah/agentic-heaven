//! Opt-in functional checks for a disposable container with static scratch
//! mounts, provisioned by `e2e/mounted-ci.sh`.

use std::os::unix::fs::PermissionsExt;

use super::{
    assert_repository_check, digest_tree, fs, init_repository, Duration, LaunchRequest, Limits,
    Path, PathBuf, SandboxConfig, Scratch, REPOSITORY_CHECK,
};
use crate::sandbox::prototype::launcher::{launch, launch_policy_only, RunOutcome};
use crate::sandbox::prototype::scratch_mounts::{MountLimit, StaticScratch};

const ROOT: &str = "/mounted-ci";
const README: &str = "mounted-project";

/// A checkout with an executable script, locked read-only at the end; the
/// copy must still be the run's own. `build` may turn it into a repository
/// first, as only its owner can.
fn checkout(name: &str, build: impl FnOnce(&Path)) -> PathBuf {
    let source = Path::new(ROOT).join(name);
    fs::create_dir(&source).unwrap();
    fs::create_dir(source.join("src")).unwrap();
    fs::write(source.join("README.md"), format!("{README}\n")).unwrap();
    fs::write(source.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(source.join("check.sh"), "#!/bin/sh\necho workspace-exec\n").unwrap();
    build(&source);
    for (path, mode) in [
        ("README.md", 0o444),
        ("src/main.rs", 0o444),
        ("check.sh", 0o555),
        ("src", 0o555),
        ("", 0o555),
    ] {
        fs::set_permissions(source.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
    source
}

/// Capacities `e2e/mounted-ci.sh` provisions for the three scratch mounts.
fn mounted_request(source: PathBuf, command: &str) -> LaunchRequest {
    let mount = |mib, inodes| MountLimit {
        bytes: mib * 1024 * 1024,
        inodes,
    };
    LaunchRequest {
        config: SandboxConfig::under(Path::new(ROOT)).with_static_scratch(StaticScratch {
            workspace: mount(1u64, 256),
            home: mount(2u64, 512),
            tmp: mount(3u64, 768),
        }),
        source,
        limits: Limits::default(),
        command: vec!["/bin/sh".into(), "-ec".into(), command.into()],
        extra_env: Vec::new(),
        timeout: Duration::from_secs(30),
    }
}

/// The mode selected by `e2e/mounted-ci.sh` and the identities used so far.
struct Mounted {
    mode: &'static str,
    previous: Option<(u32, u32)>,
}

impl Mounted {
    fn new() -> Self {
        let mode = match std::env::var("AH_MOUNTED_CI_MODE").as_deref() {
            Ok("policy") => "policy",
            Ok("identity") => "identity",
            other => panic!("unknown mounted CI mode: {other:?}"),
        };
        fs::create_dir_all(Path::new(ROOT).join("identities")).unwrap();
        Self {
            mode,
            previous: None,
        }
    }

    /// True when the launcher, not the run, owns the run directories.
    fn foreign_owner(&self) -> bool {
        self.mode == "identity"
    }

    /// One launcher run in the selected mode, with the UID/GID the command
    /// ran as. Every run gets an identity of its own, releases it, leaves
    /// the checkout as it was and empties all three scratch parents.
    fn run(
        &mut self,
        label: &str,
        request: &LaunchRequest,
        checkout_before: &[(String, String)],
        run: u32,
    ) -> (RunOutcome, (u32, u32)) {
        let launched = match self.mode {
            "policy" => launch_policy_only(request),
            _ => launch(request),
        };
        let named = format!("{} {label} run {run}", self.mode);
        let outcome = launched.unwrap_or_else(|error| panic!("{named}: {error}"));
        assert!(outcome.passed(), "{named}: {}", outcome.logs);
        let caller = unsafe { (libc::geteuid(), libc::getegid()) };
        let (uid, gid) = if self.foreign_owner() {
            let pair = outcome.identity.expect("run identity");
            assert_ne!(pair.0, caller.0);
            assert_ne!(pair.1, caller.1);
            assert_ne!(Some(pair), self.previous, "{named}: identity reused");
            self.previous = Some(pair);
            pair
        } else {
            assert_eq!(outcome.identity, None);
            caller
        };
        assert!(
            !request
                .config
                .registry_root
                .join(uid.to_string())
                .try_exists()
                .unwrap(),
            "{named}: the reservation of UID {uid} was not released"
        );
        assert_eq!(
            digest_tree(&request.source),
            *checkout_before,
            "{named}: the checkout changed"
        );
        for dir in Scratch::parents(&request.config.scratch_root) {
            assert!(
                fs::read_dir(&dir).unwrap().next().is_none(),
                "{named}: leftover scratch in {}",
                dir.display()
            );
        }
        println!("{named}: passed (uid={uid} gid={gid}); checkout unchanged; scratch cleaned");
        (outcome, (uid, gid))
    }
}

/// A project that has no repository yet creates one in its own working
/// directory, the root of the checkout, and stages its sources there.
#[test]
#[ignore = "requires the disposable container from e2e/mounted-ci.sh"]
fn git_project_runs_twice_on_static_scratch() {
    let source = checkout("checkout", |_| {});
    let request = mounted_request(
        source.clone(),
        "printf 'home\n' > \"$HOME/check\"
         printf 'tmp\n' > \"$TMPDIR/check\"
         ./check.sh
         git init -q --template=
         git add -- README.md src/main.rs
         git diff --cached --check
         git show :README.md
         printf 'uid=%s gid=%s\n' \"$(id -u)\" \"$(id -g)\"",
    );
    let before = digest_tree(&source);
    let mut mounted = Mounted::new();
    for run in 1..=2 {
        let (outcome, (uid, gid)) = mounted.run("git project", &request, &before, run);
        let ids = format!("uid={uid} gid={gid}");
        for line in [README, "workspace-exec", ids.as_str()] {
            assert!(
                outcome.logs.lines().any(|found| found == line),
                "{line:?} missing: {}",
                outcome.logs
            );
        }
    }
}

/// A project that is a repository already is checked from the project
/// directory itself. The command starts in the root of the checkout and
/// never changes directory: the launcher, not the run, owns that directory.
#[test]
#[ignore = "requires the disposable container from e2e/mounted-ci.sh"]
fn existing_repository_at_the_checkout_root_runs_from_the_project_directory() {
    let source = checkout("checkout-repository", |source| {
        init_repository(source, &["README.md", "src/main.rs"]);
    });
    let mut mounted = Mounted::new();
    let mut request = mounted_request(source.clone(), REPOSITORY_CHECK);
    if mounted.foreign_owner() {
        request
            .extra_env
            .push(("CI_EXPECT_FOREIGN_OWNER".to_string(), "1".to_string()));
    }
    let before = digest_tree(&source);
    let mut previous_cwd = PathBuf::new();
    for run in 1..=2 {
        let (outcome, _) = mounted.run("repository check", &request, &before, run);
        let cwd = assert_repository_check(&outcome.logs, README, mounted.foreign_owner());
        assert_ne!(cwd, previous_cwd, "two runs shared a working directory");
        previous_cwd = cwd.clone();
        assert_eq!(
            cwd.parent(),
            Some(Path::new(ROOT).join("scratch/workspace").as_path()),
            "{}",
            cwd.display()
        );
    }
}
