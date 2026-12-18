use orchestrator::cleanup::{run_cleanup, CleanupOptions};
use orchestrator::util::random_hex;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

struct Fixture {
    base: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn fixture() -> Fixture {
    let base = std::env::temp_dir().join(format!(
        "orch-rs-cleanup-{}-{}",
        std::process::id(),
        random_hex(6)
    ));
    fs::create_dir_all(&base).unwrap();
    Fixture { base }
}

fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?} falhou: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn options(base: &Path) -> CleanupOptions {
    CleanupOptions {
        apply: false,
        temp_dir: base.join("tmp-system"),
        cgroup_root: Some(base.join("cgroups")),
        workspace_root: None,
        repo_roots: Vec::new(),
        infra_root: None,
        min_age: Duration::ZERO,
        log_max_age: Duration::ZERO,
        include_infra_target: false,
    }
}

fn make_repo(base: &Path) -> (PathBuf, PathBuf) {
    let repo = base.join("exodus");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("world")).unwrap();
    // __pycache__ versionado nunca pode ser removido.
    fs::create_dir_all(repo.join("tracked/__pycache__")).unwrap();
    fs::write(repo.join("src/main.c"), "int main(){}\n").unwrap();
    fs::write(repo.join("world/map.otbm"), "mapa\n").unwrap();
    fs::write(repo.join("tracked/__pycache__/keep.pyc"), "versionado\n").unwrap();
    fs::write(
        repo.join(".gitignore"),
        "build/\nclient-exodus/\ngenerated/\n__pycache__/\n*.pyc\ncompile_commands.json\n",
    )
    .unwrap();
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@localhost"]);
    git(&repo, &["add", "."]);
    git(&repo, &["add", "-f", "tracked/__pycache__/keep.pyc"]);
    git(&repo, &["commit", "-m", "init"]);

    // Caches e artefatos ignorados, criados depois do commit.
    fs::create_dir_all(repo.join("build")).unwrap();
    fs::create_dir_all(repo.join("client-exodus")).unwrap();
    fs::create_dir_all(repo.join("generated")).unwrap();
    fs::create_dir_all(repo.join("tools/__pycache__")).unwrap();
    fs::create_dir_all(repo.join("server/build")).unwrap();
    fs::write(repo.join("build/server"), "binario\n").unwrap();
    fs::write(repo.join("client-exodus/otclient_linux"), "binario\n").unwrap();
    fs::write(repo.join("generated/assets.bin"), "cache\n").unwrap();
    fs::write(repo.join("tools/__pycache__/mod.pyc"), "pyc\n").unwrap();
    fs::write(repo.join("tools/mod.pyc"), "pyc\n").unwrap();
    fs::write(repo.join("compile_commands.json"), "{}\n").unwrap();
    fs::write(repo.join("server/build/CMakeCache.txt"), "cmake\n").unwrap();

    // Symlink para fora nunca e seguido nem removido.
    let external = base.join("external");
    fs::create_dir_all(&external).unwrap();
    fs::write(external.join("sentinela.txt"), "nao apagar\n").unwrap();
    std::os::unix::fs::symlink(&external, repo.join("client-local")).unwrap();
    (repo, external)
}

#[test]
fn cleanup_repo_caches_is_allowlisted_and_preserves_tracked_files() {
    let fx = fixture();
    let (repo, external) = make_repo(&fx.base);
    let opts = CleanupOptions {
        repo_roots: vec![repo.clone()],
        ..options(&fx.base)
    };

    let dry = run_cleanup(&opts);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["applied"], false);
    assert_eq!(dry["freed_bytes"], 0);
    assert!(dry["errors"].as_array().unwrap().is_empty(), "{dry}");
    assert!(dry["matched_bytes"].as_u64().unwrap() > 0);
    assert!(repo.join("build").exists());
    assert!(repo.join("client-exodus").exists());

    let apply = CleanupOptions {
        apply: true,
        ..opts
    };
    let result = run_cleanup(&apply);
    assert_eq!(result["applied"], true);
    assert!(result["errors"].as_array().unwrap().is_empty(), "{result}");
    assert!(result["freed_bytes"].as_u64().unwrap() > 0);

    for gone in [
        "build",
        "client-exodus",
        "generated",
        "tools/__pycache__",
        "tools/mod.pyc",
        "compile_commands.json",
        "server/build",
    ] {
        assert!(
            !repo.join(gone).exists(),
            "{gone} deveria ter sido removido"
        );
    }
    for kept in [
        "src/main.c",
        "world/map.otbm",
        "tracked/__pycache__/keep.pyc",
        ".git",
    ] {
        assert!(
            repo.join(kept).exists(),
            "{kept} deveria ter sido preservado"
        );
    }
    // Symlink e o alvo externo continuam intactos.
    assert!(fs::symlink_metadata(repo.join("client-local"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(external.join("sentinela.txt").exists());
}

#[test]
fn cleanup_handles_temp_logs_cgroups_and_infra_caches() {
    let fx = fixture();
    let temp = fx.base.join("tmp-system");
    fs::create_dir_all(temp.join("orchestrator-ci-old")).unwrap();
    fs::write(temp.join("orchestrator-ci-old/file"), "x").unwrap();
    fs::write(temp.join("nao-mexer.txt"), "x").unwrap();
    let workspace = fx.base.join("workspace");
    fs::create_dir_all(workspace.join("ci-logs/sub")).unwrap();
    fs::write(workspace.join("ci-logs/sub/old.log"), "log").unwrap();
    let cgroups = fx.base.join("cgroups");
    fs::create_dir_all(cgroups.join("orchestrator-ci-esquecido")).unwrap();
    fs::create_dir_all(cgroups.join("orchestrator-ci-ativo")).unwrap();
    fs::write(
        cgroups.join("orchestrator-ci-ativo/cgroup.procs"),
        "12345\n",
    )
    .unwrap();
    fs::create_dir_all(cgroups.join("outro")).unwrap();
    let infra = fx.base.join("infra");
    fs::create_dir_all(infra.join("orchestrator/target/tmp")).unwrap();
    fs::write(infra.join("orchestrator/target/tmp/lixo"), "x").unwrap();
    fs::create_dir_all(infra.join("orchestrator/target/debug/incremental")).unwrap();
    fs::write(infra.join("orchestrator/target/debug/incremental/x"), "x").unwrap();
    fs::create_dir_all(infra.join("orchestrator/target/release")).unwrap();
    fs::write(
        infra.join("orchestrator/target/release/orchestrator"),
        "binario",
    )
    .unwrap();

    let opts = CleanupOptions {
        apply: true,
        temp_dir: temp.clone(),
        cgroup_root: Some(cgroups.clone()),
        workspace_root: Some(workspace.clone()),
        repo_roots: Vec::new(),
        infra_root: Some(infra.clone()),
        min_age: Duration::ZERO,
        log_max_age: Duration::ZERO,
        include_infra_target: false,
    };
    let result = run_cleanup(&opts);
    assert!(result["errors"].as_array().unwrap().is_empty(), "{result}");
    assert!(!temp.join("orchestrator-ci-old").exists());
    assert!(temp.join("nao-mexer.txt").exists());
    assert!(!workspace.join("ci-logs/sub/old.log").exists());
    assert!(!cgroups.join("orchestrator-ci-esquecido").exists());
    assert!(cgroups.join("orchestrator-ci-ativo").exists());
    assert!(result["items"].as_array().unwrap().iter().any(|item| {
        item["category"] == "cgroup"
            && item["action"] == "skipped"
            && item["path"]
                .as_str()
                .unwrap()
                .ends_with("orchestrator-ci-ativo")
    }));
    assert!(cgroups.join("outro").exists());
    assert!(!infra.join("orchestrator/target/tmp").exists());
    assert!(!infra.join("orchestrator/target/debug/incremental").exists());
    assert!(infra
        .join("orchestrator/target/release/orchestrator")
        .exists());

    // Sem --include-infra-target o target e preservado; com a flag some tudo.
    let full = CleanupOptions {
        include_infra_target: true,
        ..opts
    };
    let result = run_cleanup(&full);
    assert!(result["errors"].as_array().unwrap().is_empty(), "{result}");
    assert!(!infra.join("orchestrator/target").exists());

    // Min-age maior que a idade dos temporarios preserva o que e recente.
    let recent = fx.base.join("recent-temp");
    fs::create_dir_all(recent.join("orchestrator-ci-active")).unwrap();
    let recent_opts = CleanupOptions {
        apply: true,
        temp_dir: recent.clone(),
        cgroup_root: Some(fx.base.join("empty-cgroups")),
        min_age: Duration::from_secs(3600),
        ..options(&fx.base)
    };
    let _ = run_cleanup(&recent_opts);
    assert!(recent.join("orchestrator-ci-active").exists());
}

#[test]
fn cleanup_cli_defaults_to_dry_run_and_does_not_create_db() {
    let fx = fixture();
    let (repo, external) = make_repo(&fx.base);
    let temp = fx.base.join("tmp-system");
    fs::create_dir_all(&temp).unwrap();
    let cgroups = fx.base.join("cgroups");
    fs::create_dir_all(&cgroups).unwrap();
    let workspace = fx.base.join("workspace");
    fs::create_dir_all(workspace.join("ci-logs")).unwrap();
    let infra = fx.base.join("infra");
    fs::create_dir_all(infra.join("orchestrator")).unwrap();
    let db = fx.base.join("inexistente.db");
    let bin = env!("CARGO_BIN_EXE_orchestrator");

    let base_args = [
        "--db",
        db.to_str().unwrap(),
        "cleanup",
        "--temp-dir",
        temp.to_str().unwrap(),
        "--cgroup-root",
        cgroups.to_str().unwrap(),
        "--workspace-root",
        workspace.to_str().unwrap(),
        "--repo-root",
        repo.to_str().unwrap(),
        "--infra-root",
        infra.to_str().unwrap(),
        "--min-age-secs",
        "0",
        "--log-max-age-secs",
        "0",
    ];
    let out = Command::new(bin).args(base_args).output().expect("bin");
    assert!(
        out.status.success(),
        "cleanup dry-run falhou: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dry: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(dry["dry_run"], true);
    assert!(!db.exists(), "cleanup nao deve criar banco");
    assert!(repo.join("build").exists());

    let mut apply_args = base_args.to_vec();
    apply_args.push("--apply");
    let out = Command::new(bin).args(&apply_args).output().expect("bin");
    assert!(
        out.status.success(),
        "cleanup --apply falhou: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let applied: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(applied["applied"], true);
    assert!(
        applied["errors"].as_array().unwrap().is_empty(),
        "{applied}"
    );
    assert!(!repo.join("build").exists());
    assert!(repo.join("src/main.c").exists());
    assert!(external.join("sentinela.txt").exists());
    assert!(!db.exists(), "cleanup nao deve criar banco");
}
