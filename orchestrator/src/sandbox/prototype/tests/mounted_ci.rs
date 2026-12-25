//! Opt-in functional check for a disposable container with static scratch mounts.

use super::{fs, Duration, LaunchRequest, Limits, Path, SandboxConfig, Scratch};
use crate::sandbox::prototype::launcher::{launch, launch_policy_only};
use crate::sandbox::prototype::scratch_mounts::{MountLimit, StaticScratch};
use std::os::unix::fs::PermissionsExt;

#[test]
#[ignore = "requires the disposable container from e2e/mounted-ci.sh"]
fn git_project_runs_twice_on_static_scratch() {
    let mode = std::env::var("AH_MOUNTED_CI_MODE").expect("run e2e/mounted-ci.sh");
    let launch = match mode.as_str() {
        "policy" => launch_policy_only,
        "identity" => launch,
        _ => panic!("unknown mounted CI mode: {mode}"),
    };
    let root = Path::new("/mounted-ci");
    let source = root.join("checkout");
    fs::create_dir(&source).unwrap();
    fs::create_dir(source.join("src")).unwrap();
    fs::write(source.join("README.md"), "mounted-project\n").unwrap();
    fs::write(source.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(source.join("check.sh"), "#!/bin/sh\necho workspace-exec\n").unwrap();
    for (path, mode) in [
        ("README.md", 0o444),
        ("src/main.rs", 0o444),
        ("check.sh", 0o555),
        ("src", 0o555),
        ("", 0o555),
    ] {
        fs::set_permissions(source.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
    fs::create_dir(root.join("identities")).unwrap();

    let mount = |mib, inodes| MountLimit {
        bytes: mib * 1024 * 1024,
        inodes,
    };
    let request = LaunchRequest {
        config: SandboxConfig::under(root).with_static_scratch(StaticScratch {
            workspace: mount(1u64, 256),
            home: mount(2u64, 512),
            tmp: mount(3u64, 768),
        }),
        source,
        limits: Limits::default(),
        command: vec![
            "/bin/sh".into(),
            "-ec".into(),
            // The unique-UID launcher owns the mount's run directory. Create
            // the repository under it with the Git caller's own UID.
            "printf 'home\n' > \"$HOME/check\"
             printf 'tmp\n' > \"$TMPDIR/check\"
             ./check.sh
             mkdir project
             mv README.md src project/
             cd project
             git init -q --template=
             git add -- README.md src/main.rs
             git diff --cached --check
             git show :README.md
             printf 'uid=%s gid=%s\n' \"$(id -u)\" \"$(id -g)\""
                .into(),
        ],
        extra_env: vec![],
        timeout: Duration::from_secs(30),
    };

    let mut previous = None;
    for run in 1..=2 {
        let outcome = launch(&request).unwrap_or_else(|error| panic!("{mode} run {run}: {error}"));
        assert!(outcome.passed(), "{mode} run {run}: {}", outcome.logs);
        assert!(outcome.logs.lines().any(|line| line == "mounted-project"));
        assert!(outcome.logs.lines().any(|line| line == "workspace-exec"));
        let caller = unsafe { (libc::geteuid(), libc::getegid()) };
        let (uid, gid) = if mode == "identity" {
            let pair = outcome.identity.expect("run identity");
            assert_ne!(pair.0, caller.0);
            assert_ne!(pair.1, caller.1);
            assert_ne!(Some(pair), previous);
            let reservation = request.config.registry_root.join(pair.0.to_string());
            assert!(
                !reservation.try_exists().unwrap(),
                "reservation was not released"
            );
            previous = Some(pair);
            pair
        } else {
            assert_eq!(outcome.identity, None);
            caller
        };
        let ids = format!("uid={uid} gid={gid}");
        assert!(
            outcome.logs.lines().any(|line| line == ids),
            "{}",
            outcome.logs
        );
        assert_eq!(
            fs::read_to_string(request.source.join("README.md")).unwrap(),
            "mounted-project\n"
        );
        assert!(request.source.join("src/main.rs").is_file());
        assert!(!request.source.join("project").try_exists().unwrap());
        for dir in Scratch::parents(&request.config.scratch_root) {
            assert!(
                fs::read_dir(&dir).unwrap().next().is_none(),
                "leftover scratch in {}",
                dir.display()
            );
        }
        println!("{mode} run {run}: Git checks passed ({ids}); scratch cleaned");
    }
}
