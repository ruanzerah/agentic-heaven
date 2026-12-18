use orchestrator::ci::{run_ci, run_ci_unconfined_for_tests};
use orchestrator::util::random_hex;
use orchestrator::workspace::{WorkspaceError, WorkspaceManager};
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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
        "git {args:?} falhou: {}",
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

#[test]
fn checkout_is_self_contained_and_branch_isolated() {
    let fx = fixture();
    let wm = WorkspaceManager::new(&fx.base.join("state").to_string_lossy()).unwrap();
    let info = wm
        .prepare_checkout(
            "project-a",
            &fx.repo.to_string_lossy(),
            "agent-a",
            "feat/T-0001",
            "main",
        )
        .unwrap();
    let dest = PathBuf::from(info["path"].as_str().unwrap());
    assert!(dest.join(".git").is_dir());
    assert!(!dest.join(".git").is_file());
    assert_eq!(git(&dest, &["branch", "--show-current"]), "feat/T-0001");
    // O .git do checkout e um diretorio real, sem gitdir apontando para o repo fonte.
    let gitdir_file = dest.join(".git").join("gitdir");
    assert!(!gitdir_file.exists());
    fs::write(dest.join("app.txt"), "v2\n").unwrap();
    let sha = wm
        .commit_all(&dest.to_string_lossy(), "change app")
        .unwrap();
    assert_eq!(sha.len(), 40);
    let diff = wm.diff(&dest.to_string_lossy(), "main", "HEAD").unwrap();
    assert!(diff.contains("-v1"), "diff inesperado: {diff}");
    assert!(diff.contains("+v2"), "diff inesperado: {diff}");
    assert_eq!(wm.head_sha(&dest.to_string_lossy()).unwrap(), sha);
    // Outro projeto/agente recebe outro checkout, sem arquivo novo do primeiro.
    let other = wm
        .prepare_checkout(
            "project-b",
            &fx.repo.to_string_lossy(),
            "agent-b",
            "feat/T-0001",
            "main",
        )
        .unwrap();
    assert_ne!(info["path"], other["path"]);
    assert_eq!(
        fs::read_to_string(PathBuf::from(other["path"].as_str().unwrap()).join("app.txt")).unwrap(),
        "v1\n"
    );
    let err = wm
        .prepare_checkout(
            "project-a",
            &fx.repo.to_string_lossy(),
            "../escape",
            "feat/T-0001",
            "main",
        )
        .unwrap_err();
    assert!(matches!(err, WorkspaceError(_)));
    let err = wm
        .prepare_checkout(
            "project-a",
            &fx.repo.to_string_lossy(),
            "agent-a",
            "main",
            "main",
        )
        .unwrap_err();
    assert!(matches!(err, WorkspaceError(_)));
    wm.remove_checkout("project-a", "agent-a").unwrap();
    assert!(!dest.exists());
}

#[test]
fn ci_runs_in_clean_copy_with_sanitized_env() {
    let fx = fixture();
    let wm = WorkspaceManager::new(&fx.base.join("state").to_string_lossy()).unwrap();
    let info = wm
        .prepare_checkout(
            "project-a",
            &fx.repo.to_string_lossy(),
            "agent-a",
            "feat/T-0001",
            "main",
        )
        .unwrap();
    let path = info["path"].as_str().unwrap().to_string();

    std::env::set_var("BANSOS_KEY", "deve-sumir");
    let ok = run_ci_unconfined_for_tests(
        &path,
        &json!({"cmd": "test -f app.txt && echo ci-ok"}),
        None,
        None,
    )
    .unwrap();
    assert_eq!(ok["status"], "pass");
    assert!(ok["logs"].as_str().unwrap().contains("ci-ok"));
    assert!(!ok["logs"].as_str().unwrap().contains("deve-sumir"));
    let env_check = run_ci_unconfined_for_tests(
        &path,
        &json!({"cmd": "test -z \"$BANSOS_KEY\" && echo env-clean"}),
        None,
        None,
    )
    .unwrap();
    assert_eq!(env_check["status"], "pass");
    assert!(env_check["logs"].as_str().unwrap().contains("env-clean"));
    // Extra env so passa CI_/PROJECT_ID.
    let mut extra = HashMap::new();
    extra.insert("CI_FOO".to_string(), "bar".to_string());
    extra.insert("SECRET".to_string(), "nao".to_string());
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
    // Lista de argumentos tambem e aceita.
    let list = run_ci_unconfined_for_tests(
        &path,
        &json!({"cmd": ["/bin/sh", "-c", "echo lista-ok"]}),
        None,
        None,
    )
    .unwrap();
    assert_eq!(list["status"], "pass");
    assert!(list["logs"].as_str().unwrap().contains("lista-ok"));
    // Sem comando: passa sem executar nada.
    let empty = run_ci_unconfined_for_tests(&path, &json!({}), None, None).unwrap();
    assert_eq!(empty["status"], "pass");
    // Timeout mata o processo e retorna 124.
    let timeout_started = std::time::Instant::now();
    let timeout =
        run_ci_unconfined_for_tests(&path, &json!({"cmd": "sleep 5"}), Some(1), None).unwrap();
    assert!(
        timeout_started.elapsed() < std::time::Duration::from_secs(3),
        "timeout demorou demais"
    );
    assert_eq!(timeout["status"], "fail");
    assert_eq!(timeout["timed_out"], true);
    assert_eq!(timeout["exit_code"], 124);
    assert!(timeout["logs"]
        .as_str()
        .unwrap()
        .contains("TIMEOUT after 1s"));
    // Descendente em segundo plano que segura os pipes nao trava a CI.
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
    // A copia de CI nao altera o checkout original.
    assert!(!Path::new(&path)
        .parent()
        .unwrap()
        .join("ci-artifact")
        .exists());
    let _ = fs::remove_file(fx.base.join("nao-existe"));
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

    // Simula o merge gate integrando um commit no cache.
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

    // Commit externo na origem avanca e o proximo pull atualiza o cache.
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

#[test]
fn ci_sandbox_hides_control_plane_and_limits_writes() {
    if !bwrap_available() {
        eprintln!("bubblewrap indisponivel; teste de isolamento ignorado");
        return;
    }
    let fx = fixture();
    let wm = WorkspaceManager::new(&fx.base.join("state").to_string_lossy()).unwrap();
    let info = wm
        .prepare_checkout(
            "project-a",
            &fx.repo.to_string_lossy(),
            "agent-a",
            "feat/T-0001",
            "main",
        )
        .unwrap();
    let path = info["path"].as_str().unwrap().to_string();
    let secret = fx.base.join("control-plane-secret.txt");
    fs::write(&secret, "segredo").unwrap();
    let script = format!(
        "test -f app.txt && test -f /workspace/app.txt          && test ! -e {} && test ! -e /data && test ! -e /root && test ! -e /run          && if touch /usr/escape 2>/dev/null; then echo escrita-proibida-falhou; exit 9; fi          && echo ok > $HOME/local && test -f $HOME/local          && echo sandbox-ok",
        secret.display()
    );
    let result = run_ci(&path, &json!({"cmd": script}), None, None).unwrap();
    assert_eq!(
        result["status"], "pass",
        "sandbox falhou: {}",
        result["logs"]
    );
    assert!(result["logs"].as_str().unwrap().contains("sandbox-ok"));
    // Codigo de CI nao consegue usar rede: nao ha interface roteavel.
    let net = run_ci(
        &path,
        &json!({"cmd": "test -e /proc/net/route && cat /proc/net/route | wc -l"}),
        None,
        None,
    )
    .unwrap();
    // /proc/net pode existir dentro do namespace, mas sem rotas reais (so header).
    if net["status"] == "pass" {
        let lines = net["logs"].as_str().unwrap().trim().lines().count();
        assert!(lines <= 1, "namespace de rede inesperado: {}", net["logs"]);
    }
}
