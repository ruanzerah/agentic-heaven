use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::util::random_hex;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    service: OrchestratorService,
    tmp: PathBuf,
    admin: AuthContext,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

impl Fixture {
    fn new() -> Self {
        let tmp = std::env::temp_dir().join(format!(
            "orch-phase-b-{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("orchestrator.db").to_string_lossy().to_string();
        let service = OrchestratorService::new(&db_path).unwrap();
        let token = service.issue_admin_token().unwrap();
        let admin = service.authenticate(Some(&token)).unwrap();
        Self {
            service,
            tmp,
            admin,
        }
    }

    fn register_project(&self, project_id: &str, github_repo: &str) {
        let repo = self.tmp.join(project_id);
        fs::create_dir_all(&repo).unwrap();
        self.service
            .call_tool(
                &self.admin,
                "register_project",
                &json!({
                    "project_id": project_id,
                    "repo_path": repo.to_string_lossy(),
                    "ci_config": {"cmd": "true"},
                    "smoke_test_cmd": "true",
                    "required_approvals": 1,
                    "ticket_ready_mode": "auto",
                    "human_approval_required": true,
                    "github_repo": github_repo,
                }),
            )
            .expect("register_project");
    }

    fn token(&self, project_id: &str, agent_id: &str, role: &str) -> AuthContext {
        let token = self
            .service
            .issue_worker_token(project_id, agent_id, agent_id, role, "")
            .expect("issue token");
        self.service.authenticate(Some(&token)).expect("auth")
    }

    fn ready_ticket(&self, worker: &AuthContext, project_id: &str) -> String {
        let ticket = self
            .service
            .call_tool(
                &self.admin,
                "create_ticket",
                &json!({
                    "project_id": project_id,
                    "payload": {
                        "type": "feature",
                        "title": "feature github",
                        "description": "desc",
                        "acceptance_criteria": ["works"],
                        "depends_on": [],
                        "status": "ready"
                    }
                }),
            )
            .unwrap();
        let ticket_id = ticket["ticket_id"].as_str().unwrap().to_string();
        self.service
            .call_tool(
                worker,
                "claim_ticket",
                &json!({"project_id": project_id, "ticket_id": ticket_id}),
            )
            .unwrap();
        ticket_id
    }

    fn lease_fences(&self, project_id: &str, ticket_id: &str) -> (i64, String) {
        let conn = self.service.db.connect().unwrap();
        conn.query_row(
            "SELECT l.attempt, r.run_id FROM leases l JOIN agent_runs r \
             ON r.project_id=l.project_id AND r.ticket_id=l.ticket_id \
             AND r.attempt=l.attempt AND r.agent_id=l.agent_id \
             AND r.worker_id=l.worker_id AND r.durable_task_id=l.durable_task_id \
             WHERE l.project_id=?1 AND l.ticket_id=?2 AND r.status='running'",
            rusqlite::params![project_id, ticket_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }
}

fn git_in(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", repo)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_git_project(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    git_in(repo, &["init", "-b", "main"]);
    git_in(repo, &["config", "user.name", "Test"]);
    git_in(repo, &["config", "user.email", "test@localhost"]);
    fs::write(repo.join("app.txt"), "v1\n").unwrap();
    git_in(repo, &["add", "."]);
    git_in(repo, &["commit", "-m", "init"]);
}

#[test]
fn migrate_adds_github_columns_to_existing_db() {
    let tmp = std::env::temp_dir().join(format!(
        "orch-phase-b-mig-{}-{}",
        std::process::id(),
        random_hex(6)
    ));
    fs::create_dir_all(&tmp).unwrap();
    let db_path = tmp.join("old.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE prs (
                project_id TEXT NOT NULL,
                pr_id TEXT NOT NULL,
                ticket_id TEXT NOT NULL,
                author_agent_id TEXT NOT NULL,
                branch TEXT NOT NULL,
                base_branch TEXT NOT NULL DEFAULT 'main',
                head_sha TEXT NOT NULL,
                diff_text TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL,
                ci_status TEXT NOT NULL DEFAULT 'pending',
                merge_conflict INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (project_id, pr_id)
            );
            CREATE TABLE ci_runs (
                project_id TEXT NOT NULL,
                ci_id TEXT NOT NULL,
                pr_id TEXT NOT NULL,
                head_sha TEXT NOT NULL,
                status TEXT NOT NULL,
                logs_text TEXT NOT NULL DEFAULT '',
                logs_path TEXT,
                started_at TEXT NOT NULL,
                finished_at TEXT,
                PRIMARY KEY (project_id, ci_id)
            );",
        )
        .unwrap();
    }
    let _service = OrchestratorService::new(&db_path.to_string_lossy()).unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let columns = |table: &str| -> Vec<String> {
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    let pr_cols = columns("prs");
    for expected in ["title", "description", "github_pr_number", "github_pr_url"] {
        assert!(
            pr_cols.iter().any(|c| c == expected),
            "column {expected} missing in prs: {pr_cols:?}"
        );
    }
    let ci_cols = columns("ci_runs");
    assert!(ci_cols.iter().any(|c| c == "github_check_run_id"));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn open_pr_local_only_marks_github_sync_local_only_and_persists_title() {
    let f = Fixture::new();
    f.register_project("localproj", "");
    let worker = f.token("localproj", "agent-w", "worker");
    let ticket_id = f.ready_ticket(&worker, "localproj");
    let (attempt, run_id) = f.lease_fences("localproj", &ticket_id);
    let pr = f
        .service
        .call_tool(
            &worker,
            "open_pr",
            &json!({
                "project_id": "localproj",
                "ticket_id": ticket_id,
                "branch": "feat/T-0001",
                "title": "Local Title",
                "description": "Local Description",
                "expected_attempt": attempt,
                "expected_run_id": run_id
            }),
        )
        .expect("open_pr");
    assert_eq!(pr["github_sync"]["status"], "local_only");
    assert!(pr["github_pr_number"].is_null());
    assert!(pr["github_pr_url"].is_null());
    assert_eq!(pr["title"], "Local Title");
    assert_eq!(pr["description"], "Local Description");
}

#[test]
fn checkpoint_requires_exact_local_head_before_open_pr() {
    check_local_head(false);
    check_local_head(true);
}

fn check_local_head(bolt: bool) {
    let f = Fixture::new();
    f.register_project("localproj", "");
    let repo = f.tmp.join("localproj");
    init_git_project(&repo);
    git_in(&repo, &["branch", "feat/T-0001"]);
    let head = git_in(&repo, &["rev-parse", "HEAD"]);
    let worker = f.token("localproj", "agent-w", "worker");
    let ticket_id = f.ready_ticket(&worker, "localproj");
    let runs = f
        .service
        .call_tool(
            &f.admin,
            "list_agent_runs",
            &json!({"project_id":"localproj"}),
        )
        .unwrap();
    let run = &runs[0]["run_id"];
    if bolt {
        f.service
            .call_tool(
                &worker,
                "renew_lease",
                &json!({
                    "project_id": "localproj",
                    "ticket_id": ticket_id,
                    "begin_bolt": true,
                    "expected_run_id": run,
                    "expected_attempt": 1
                }),
            )
            .unwrap();
    }
    let mut args = json!({
        "project_id": "localproj",
        "ticket_id": ticket_id,
        "branch": "feat/T-0001",
        "title": "checkpoint",
        "description": "local",
        "expected_local_head": "a".repeat(40),
        "expected_attempt": 1,
        "expected_run_id": run.clone()
    });
    if bolt {
        args["bolt_checkpoint"] = json!(true);
    }
    let err = f.service.call_tool(&worker, "open_pr", &args).unwrap_err();
    assert_eq!(err.code, "checkpoint_mismatch");
    args["expected_local_head"] = json!(head);
    args["expected_attempt"] = json!(2);
    let err = f.service.call_tool(&worker, "open_pr", &args).unwrap_err();
    assert_eq!(err.code, "checkpoint_mismatch");
    let prs = f
        .service
        .call_tool(&worker, "list_prs", &json!({"project_id": "localproj"}))
        .unwrap();
    assert_eq!(prs, json!([]));
    args["expected_attempt"] = json!(1);
    let mut wrong = args.clone();
    wrong["bolt_checkpoint"] = json!(!bolt);
    assert_eq!(
        f.service
            .call_tool(&worker, "open_pr", &wrong)
            .unwrap_err()
            .code,
        "checkpoint_mismatch"
    );
    wrong = args.clone();
    wrong["expected_run_id"] = json!("wrong-run");
    assert_eq!(
        f.service
            .call_tool(&worker, "open_pr", &wrong)
            .unwrap_err()
            .code,
        "lease_expired"
    );
    let pr = f.service.call_tool(&worker, "open_pr", &args).unwrap();
    assert_eq!(pr["head_sha"], head);
}

#[test]
fn open_pr_requires_worker_lease_fences_before_any_mutation() {
    let f = Fixture::new();
    f.register_project("localproj", "");
    let worker = f.token("localproj", "agent-w", "worker");
    let ticket_id = f.ready_ticket(&worker, "localproj");
    let (attempt, run_id) = f.lease_fences("localproj", &ticket_id);
    let base = json!({
        "project_id": "localproj",
        "ticket_id": ticket_id,
        "branch": "feat/T-0001",
        "title": "fenced q",
        "description": "local"
    });
    let mut cases = Vec::new();
    cases.push(("unfenced", base.clone(), "checkpoint_mismatch"));
    let mut missing_attempt = base.clone();
    missing_attempt["expected_run_id"] = json!(run_id);
    cases.push(("missing attempt", missing_attempt, "checkpoint_mismatch"));
    let mut missing_run = base.clone();
    missing_run["expected_attempt"] = json!(attempt);
    cases.push(("missing run", missing_run, "checkpoint_mismatch"));
    let mut stale_attempt = base.clone();
    stale_attempt["expected_attempt"] = json!(attempt + 1);
    stale_attempt["expected_run_id"] = json!(run_id);
    cases.push(("stale attempt", stale_attempt, "checkpoint_mismatch"));
    let mut stale_run = base;
    stale_run["expected_attempt"] = json!(attempt);
    stale_run["expected_run_id"] = json!("stale-run");
    cases.push(("stale run", stale_run, "lease_expired"));
    for (label, args, code) in cases {
        let err = f.service.call_tool(&worker, "open_pr", &args).unwrap_err();
        assert_eq!(err.code, code, "{label}");
        assert_eq!(err.status, 409, "{label}");
        let prs = f
            .service
            .call_tool(&f.admin, "list_prs", &json!({"project_id": "localproj"}))
            .unwrap();
        assert_eq!(prs, json!([]), "{label}: no PR persisted");
        let tickets = f
            .service
            .call_tool(
                &f.admin,
                "get_tickets",
                &json!({"project_id": "localproj", "filter": {"id": ticket_id}}),
            )
            .unwrap();
        assert_eq!(tickets[0]["status"], "in_progress", "{label}");
        assert_eq!(
            f.lease_fences("localproj", &ticket_id),
            (attempt, run_id.clone()),
            "{label}: lease remains active on the same run"
        );
    }
}

#[test]
fn open_pr_q_fence_without_local_head_requires_active_lease_and_run() {
    let f = Fixture::new();
    f.register_project("localproj", "");
    let worker = f.token("localproj", "agent-w", "worker");
    let ticket_id = f.ready_ticket(&worker, "localproj");
    let runs = f
        .service
        .call_tool(
            &f.admin,
            "list_agent_runs",
            &json!({"project_id":"localproj"}),
        )
        .unwrap();
    let run = runs[0]["run_id"].clone();
    let args = json!({
        "project_id": "localproj",
        "ticket_id": ticket_id,
        "branch": "feat/T-0001",
        "title": "fenced q",
        "description": "local",
        "expected_attempt": 1,
        "expected_run_id": run
    });
    assert!(args.get("expected_local_head").is_none());
    assert!(args.get("bolt_checkpoint").is_none());

    let mut wrong_attempt = args.clone();
    wrong_attempt["expected_attempt"] = json!(2);
    let err = f
        .service
        .call_tool(&worker, "open_pr", &wrong_attempt)
        .unwrap_err();
    assert_eq!(err.code, "checkpoint_mismatch");
    assert_eq!(err.status, 409);

    let mut wrong_run = args.clone();
    wrong_run["expected_run_id"] = json!("wrong-run");
    let err = f
        .service
        .call_tool(&worker, "open_pr", &wrong_run)
        .unwrap_err();
    assert_eq!(err.code, "lease_expired");
    assert_eq!(err.status, 409);

    {
        let db = rusqlite::Connection::open(f.tmp.join("orchestrator.db")).unwrap();
        db.execute("UPDATE leases SET expires_at = '2000-01-01T00:00:00Z'", [])
            .unwrap();
    }
    let err = f.service.call_tool(&worker, "open_pr", &args).unwrap_err();
    assert_eq!(err.code, "checkpoint_mismatch");
    assert_eq!(err.status, 409);
    {
        let db = rusqlite::Connection::open(f.tmp.join("orchestrator.db")).unwrap();
        db.execute("UPDATE leases SET expires_at = '2999-01-01T00:00:00Z'", [])
            .unwrap();
    }

    let pr = f.service.call_tool(&worker, "open_pr", &args).unwrap();
    assert_eq!(pr["status"], "open");
    assert_eq!(pr["github_sync"]["status"], "local_only");
}

#[test]
fn open_pr_q_fence_prevalidates_before_github_and_keeps_checkpoint_rejection() {
    let f = Fixture::new();
    f.register_project("ghproj", "example/project");
    let worker = f.token("ghproj", "agent-w", "worker");
    let ticket_id = f.ready_ticket(&worker, "ghproj");
    let runs = f
        .service
        .call_tool(&f.admin, "list_agent_runs", &json!({"project_id":"ghproj"}))
        .unwrap();
    let run = runs[0]["run_id"].clone();
    let args = json!({
        "project_id": "ghproj",
        "ticket_id": ticket_id,
        "branch": "feat/T-0001",
        "title": "fenced q",
        "description": "github",
        "expected_attempt": 1,
        "expected_run_id": run
    });
    let mut wrong_attempt = args.clone();
    wrong_attempt["expected_attempt"] = json!(2);
    let err = f
        .service
        .call_tool(&worker, "open_pr", &wrong_attempt)
        .unwrap_err();
    assert_eq!(err.code, "checkpoint_mismatch");
    assert_eq!(err.status, 409);
    let mut wrong_run = args.clone();
    wrong_run["expected_run_id"] = json!("wrong-run");
    let err = f
        .service
        .call_tool(&worker, "open_pr", &wrong_run)
        .unwrap_err();
    assert_eq!(err.code, "lease_expired");
    assert_eq!(err.status, 409);
    for field in ["expected_attempt", "expected_run_id"] {
        let mut unfenced = args.clone();
        unfenced.as_object_mut().unwrap().remove(field);
        let err = f
            .service
            .call_tool(&worker, "open_pr", &unfenced)
            .unwrap_err();
        assert_eq!(err.code, "checkpoint_mismatch", "missing {field}");
        assert_eq!(err.status, 409, "missing {field}");
    }
    let prs = f
        .service
        .call_tool(&f.admin, "list_prs", &json!({"project_id": "ghproj"}))
        .unwrap();
    assert_eq!(prs, json!([]));
    let mut checkpoint = args.clone();
    checkpoint["expected_local_head"] = json!("a".repeat(40));
    let err = f
        .service
        .call_tool(&worker, "open_pr", &checkpoint)
        .unwrap_err();
    assert_eq!(err.code, "checkpoint_mismatch");
    assert_eq!(err.status, 409);
}

#[test]
fn open_pr_with_github_repo_fails_closed_without_credentials() {
    // Test environment without App configured (empty values count as absent).
    std::env::set_var("GITHUB_APP_ID", "");
    std::env::set_var("GITHUB_APP_INSTALLATION_ID", "");
    std::env::set_var("GITHUB_APP_PRIVATE_KEY", "");
    std::env::set_var("GITHUB_APP_PRIVATE_KEY_B64", "");
    let f = Fixture::new();
    f.register_project("ghproj", "example/project");
    let worker = f.token("ghproj", "agent-w", "worker");
    let ticket_id = f.ready_ticket(&worker, "ghproj");
    let (attempt, run_id) = f.lease_fences("ghproj", &ticket_id);
    let err = f
        .service
        .call_tool(
            &worker,
            "open_pr",
            &json!({
                "project_id": "ghproj",
                "ticket_id": ticket_id,
                "branch": "feat/T-0001",
                "title": "Title",
                "description": "desc",
                "expected_attempt": attempt,
                "expected_run_id": run_id
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "github_not_configured");
    assert_eq!(err.status, 503);
    // Nothing was written locally (no orphan PR and ticket stays in_progress).
    let prs = f
        .service
        .call_tool(&f.admin, "list_prs", &json!({"project_id": "ghproj"}))
        .unwrap();
    assert_eq!(prs.as_array().unwrap().len(), 0);
    let tickets = f
        .service
        .call_tool(
            &f.admin,
            "get_tickets",
            &json!({"project_id": "ghproj", "filter": {"id": ticket_id}}),
        )
        .unwrap();
    assert_eq!(tickets[0]["status"], "in_progress");
}

#[test]
fn github_admin_sync_requires_github_repo_and_credentials() {
    std::env::set_var("GITHUB_APP_ID", "");
    std::env::set_var("GITHUB_APP_INSTALLATION_ID", "");
    std::env::set_var("GITHUB_APP_PRIVATE_KEY", "");
    std::env::set_var("GITHUB_APP_PRIVATE_KEY_B64", "");
    let f = Fixture::new();
    f.register_project("localproj2", "");
    let worker = f.token("localproj2", "agent-w", "worker");
    let ticket_id = f.ready_ticket(&worker, "localproj2");
    let (attempt, run_id) = f.lease_fences("localproj2", &ticket_id);
    let pr = f
        .service
        .call_tool(
            &worker,
            "open_pr",
            &json!({
                "project_id": "localproj2",
                "ticket_id": ticket_id,
                "branch": "feat/T-0001",
                "title": "Title",
                "description": "desc",
                "expected_attempt": attempt,
                "expected_run_id": run_id
            }),
        )
        .unwrap();
    let pr_id = pr["pr_id"].as_str().unwrap();
    let err = f
        .service
        .github_sync_pr(&f.admin, "localproj2", pr_id)
        .unwrap_err();
    assert_eq!(err.code, "validation_error");
    assert!(err.message.contains("without github_repo"));
    let err = f
        .service
        .github_pr_status(&f.admin, "localproj2", pr_id)
        .unwrap_err();
    assert_eq!(err.code, "validation_error");
    // Ensures the credential check did not leak into the local flow.
    let prs = f
        .service
        .call_tool(&f.admin, "list_prs", &json!({"project_id": "localproj2"}))
        .unwrap();
    assert_eq!(prs[0]["status"], "open");
}

#[test]
fn merge_pr_git_rejects_branch_commits_after_review() {
    let f = Fixture::new();
    f.register_project("gitproj", "");
    let repo = f.tmp.join("gitproj");
    fs::remove_dir_all(&repo).unwrap();
    init_git_project(&repo);
    git_in(&repo, &["checkout", "-b", "feat/t1"]);
    fs::write(repo.join("app.txt"), "v2\n").unwrap();
    git_in(&repo, &["commit", "-am", "feat"]);
    let feat_sha = git_in(&repo, &["rev-parse", "HEAD"]);
    git_in(&repo, &["checkout", "main"]);
    let main_before = git_in(&repo, &["rev-parse", "HEAD"]);

    // Set human_approval_required to false (local dev).
    f.service
        .call_tool(
            &f.admin,
            "update_project",
            &json!({"project_id": "gitproj", "human_approval_required": false}),
        )
        .unwrap();
    let worker = f.token("gitproj", "agent-w", "worker");
    let reviewer = f.token("gitproj", "agent-rev", "reviewer");
    let ticket_id = f.ready_ticket(&worker, "gitproj");
    let (attempt, run_id) = f.lease_fences("gitproj", &ticket_id);
    let pr = f
        .service
        .call_tool(
            &worker,
            "open_pr",
            &json!({
                "project_id": "gitproj",
                "ticket_id": ticket_id,
                "branch": "feat/t1",
                "title": "feat",
                "description": "desc",
                "expected_attempt": attempt,
                "expected_run_id": run_id
            }),
        )
        .unwrap();
    assert_eq!(pr["head_sha"], feat_sha);
    let pr_id = pr["pr_id"].as_str().unwrap().to_string();
    let push = f
        .service
        .push_observed(&f.admin, "gitproj", &pr_id, &feat_sha, "diff", false)
        .unwrap();
    f.service
        .complete_ci(
            &f.admin,
            "gitproj",
            push["ci_id"].as_str().unwrap(),
            "pass",
            "ok",
        )
        .unwrap();
    f.service
        .call_tool(
            &reviewer,
            "review_pr",
            &json!({
                "project_id": "gitproj",
                "pr_id": pr_id,
                "reviewer_id": "agent-rev",
                "decision": "approve",
                "comments": []
            }),
        )
        .unwrap();

    // New commit on the branch without tick/review: merge must fail closed.
    git_in(&repo, &["checkout", "feat/t1"]);
    fs::write(repo.join("app.txt"), "v3\n").unwrap();
    git_in(&repo, &["commit", "-am", "unreviewed"]);
    git_in(&repo, &["checkout", "main"]);
    let err = f
        .service
        .merge_pr_git(&f.admin, "gitproj", &pr_id)
        .unwrap_err();
    assert_eq!(err.code, "head_mismatch");
    assert_eq!(git_in(&repo, &["rev-parse", "HEAD"]), main_before);
    let prs = f
        .service
        .call_tool(&f.admin, "list_prs", &json!({"project_id": "gitproj"}))
        .unwrap();
    assert_eq!(prs[0]["status"], "open");
}
