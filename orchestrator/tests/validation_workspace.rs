use orchestrator::service::OrchestratorService;
use orchestrator::util::random_hex;
use orchestrator::workspace::WorkspaceManager;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    base: PathBuf,
    workspace: PathBuf,
    source: PathBuf,
    service: OrchestratorService,
    admin: orchestrator::service::AuthContext,
}

impl Drop for Fixture {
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

fn setup() -> Fixture {
    let base = std::env::temp_dir().join(format!(
        "orch-val-ws-{}-{}",
        std::process::id(),
        random_hex(6)
    ));
    fs::create_dir_all(&base).unwrap();
    let source = base.join("source");
    fs::create_dir_all(&source).unwrap();
    git(&source, &["init", "-b", "main"]);
    git(&source, &["config", "user.name", "Test"]);
    git(&source, &["config", "user.email", "test@localhost"]);
    fs::write(source.join("app.txt"), "v1\n").unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "init"]);
    git(&source, &["checkout", "-b", "feat/t1"]);
    fs::write(source.join("app.txt"), "v2\n").unwrap();
    git(&source, &["commit", "-am", "feat"]);
    let feat_sha = git(&source, &["rev-parse", "HEAD"]);
    git(&source, &["checkout", "main"]);

    let workspace = base.join("workspace");
    std::env::set_var("ORCHESTRATOR_WORKSPACE_ROOT", &workspace);
    let wm = WorkspaceManager::new(&workspace.to_string_lossy()).unwrap();
    let cache = wm.repo_cache_path("default").unwrap();
    // Populates the trusted cache with the source repo (without using worktrees).
    fs::create_dir_all(&cache).unwrap();
    git(&cache, &["init", "--bare"]);
    // Uses sync_repo_pull for the base state and then fetches the feat/t1 branch.
    wm.sync_repo_pull("default", &source.to_string_lossy(), "main")
        .unwrap();
    git(
        &cache,
        &[
            "fetch",
            &source.to_string_lossy(),
            "refs/heads/feat/t1:refs/heads/feat/t1",
        ],
    );
    assert_eq!(git(&cache, &["rev-parse", "refs/heads/feat/t1"]), feat_sha);

    let db_path = base.join("orchestrator.db").to_string_lossy().to_string();
    let service = OrchestratorService::new(&db_path).unwrap();
    let token = service.issue_admin_token().unwrap();
    let admin = service.authenticate(Some(&token)).unwrap();
    Fixture {
        base,
        workspace,
        source,
        service,
        admin,
    }
}

#[test]
fn claim_validation_exports_trusted_checkout_source_not_worktree() {
    let f = setup();
    f.service
        .call_tool(
            &f.admin,
            "register_project",
            &json!({
                "project_id": "default",
                "repo_path": f.source.to_string_lossy(),
                "ci_config": {"cmd": "true"},
                "smoke_test_cmd": "true",
                "required_approvals": 1,
                "ticket_ready_mode": "auto",
                "human_approval_required": false,
                "validation_config": {
                    "required": true,
                    "phases": [
                        {"name": "build", "kind": "build", "cmd": "true"},
                        {"name": "smoke", "kind": "smoke", "cmd": ["true"]}
                    ]
                }
            }),
        )
        .unwrap();
    let worker_token = f
        .service
        .issue_worker_token("default", "w-1", "agent-w", "worker", "")
        .unwrap();
    let worker = f.service.authenticate(Some(&worker_token)).unwrap();
    let validator_token = f
        .service
        .issue_worker_token("default", "val-1", "agent-val", "validator", "")
        .unwrap();
    let validator = f.service.authenticate(Some(&validator_token)).unwrap();

    let ticket = f
        .service
        .call_tool(
            &f.admin,
            "create_ticket",
            &json!({
                "project_id": "default",
                "payload": {
                    "type": "feature",
                    "title": "validation",
                    "description": "d",
                    "acceptance_criteria": ["ok"],
                    "depends_on": [],
                    "status": "ready"
                }
            }),
        )
        .unwrap();
    let claim = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "default", "ticket_id": ticket["ticket_id"]}),
        )
        .unwrap();
    let pr = f
        .service
        .call_tool(
            &worker,
            "open_pr",
            &json!({
                "project_id": "default",
                "ticket_id": ticket["ticket_id"],
                "branch": "feat/t1",
                "title": "PR",
                "description": "d",
                "expected_attempt": claim["lease"]["attempt"],
                "expected_run_id": claim["run"]["run_id"]
            }),
        )
        .unwrap();
    let pr_id = pr["pr_id"].as_str().unwrap();
    let pr_sha = pr["head_sha"].as_str().unwrap();
    assert_eq!(pr_sha.len(), 40);

    let validation = f
        .service
        .call_tool(
            &f.admin,
            "request_validation",
            &json!({"project_id": "default", "pr_id": pr_id}),
        )
        .unwrap();
    assert_eq!(validation["head_sha"], pr_sha);
    let claimed = f
        .service
        .call_tool(
            &validator,
            "claim_validation",
            &json!({"project_id": "default"}),
        )
        .unwrap();
    assert_eq!(claimed["claimed"], true);
    assert_eq!(claimed["checkout_source"], "repos/default");
    assert_eq!(claimed["checkout_source_relative"], true);
    assert_eq!(claimed["head_sha"], pr_sha);
    assert_eq!(claimed["branch"], "feat/t1");
    let cache = f.workspace.join("repos").join("default");
    assert_eq!(claimed["repo_path"], cache.to_string_lossy().as_ref());
    assert!(!claimed["repo_path"]
        .as_str()
        .unwrap()
        .contains("/worktrees/"));
    assert_eq!(
        claimed["validation"]["validation_id"],
        validation["validation_id"]
    );
    assert_eq!(claimed["validation"]["status"], "running");

    // The trusted repo remains in the cache and does not appear in worktrees.
    assert_eq!(git(&cache, &["rev-parse", "refs/heads/feat/t1"]), pr_sha);
    // Validation without a trusted cache fails closed instead of falling back
    // to the potentially writable repo_path.
    let other_repo = f.base.join("other-source");
    fs::create_dir_all(&other_repo).unwrap();
    git(&other_repo, &["init", "-b", "main"]);
    git(&other_repo, &["config", "user.name", "Test"]);
    git(&other_repo, &["config", "user.email", "test@localhost"]);
    fs::write(other_repo.join("a.txt"), "x\n").unwrap();
    git(&other_repo, &["add", "."]);
    git(&other_repo, &["commit", "-m", "init"]);
    f.service
        .call_tool(
            &f.admin,
            "register_project",
            &json!({
                "project_id": "other",
                "repo_path": other_repo.to_string_lossy(),
                "ci_config": {"cmd": "true"},
                "smoke_test_cmd": "true",
                "required_approvals": 1,
                "ticket_ready_mode": "auto",
                "human_approval_required": false
            }),
        )
        .unwrap();
    let other_ticket = f
        .service
        .call_tool(
            &f.admin,
            "create_ticket",
            &json!({
                "project_id": "other",
                "payload": {
                    "type": "feature", "title": "x", "description": "d",
                    "acceptance_criteria": ["ok"], "depends_on": [], "status": "ready"
                }
            }),
        )
        .unwrap();
    let other_worker_token = f
        .service
        .issue_worker_token("other", "w-2", "agent-w2", "worker", "")
        .unwrap();
    let other_worker = f.service.authenticate(Some(&other_worker_token)).unwrap();
    let other_validator_token = f
        .service
        .issue_worker_token("other", "val-2", "agent-val2", "validator", "")
        .unwrap();
    let other_validator = f
        .service
        .authenticate(Some(&other_validator_token))
        .unwrap();
    let other_claim = f
        .service
        .call_tool(
            &other_worker,
            "claim_ticket",
            &json!({"project_id": "other", "ticket_id": other_ticket["ticket_id"]}),
        )
        .unwrap();
    // Without a branch in the cache the PR opens with a pending head;
    // request_validation refuses earlier; we create an observed head directly
    // to exercise claim.
    let other_pr = f
        .service
        .call_tool(
            &other_worker,
            "open_pr",
            &json!({
                "project_id": "other", "ticket_id": other_ticket["ticket_id"],
                "branch": "feat/x", "title": "P", "description": "d",
                "expected_attempt": other_claim["lease"]["attempt"],
                "expected_run_id": other_claim["run"]["run_id"]
            }),
        )
        .unwrap();
    let other_pr_id = other_pr["pr_id"].as_str().unwrap();
    f.service
        .push_observed(&f.admin, "other", other_pr_id, "sha1", "diff", false)
        .unwrap();
    let other_val = f
        .service
        .call_tool(
            &f.admin,
            "request_validation",
            &json!({"project_id": "other", "pr_id": other_pr_id}),
        )
        .unwrap();
    assert_eq!(other_val["status"], "pending");
    let err = f
        .service
        .call_tool(
            &other_validator,
            "claim_validation",
            &json!({"project_id": "other"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "workspace_not_configured");
    let listed: Value = f
        .service
        .call_tool(
            &f.admin,
            "list_validations",
            &json!({"project_id": "other"}),
        )
        .unwrap();
    assert_eq!(listed[0]["status"], "pending");
}
