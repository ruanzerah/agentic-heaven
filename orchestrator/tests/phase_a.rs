use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::util::random_hex;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    service: OrchestratorService,
    tmp: PathBuf,
    db_path: String,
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
            "orch-phase-a-{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("orchestrator.db").to_string_lossy().to_string();
        let service = OrchestratorService::new(&db_path).unwrap();
        let admin_token = service.issue_admin_token().unwrap();
        let admin = service.authenticate(Some(&admin_token)).unwrap();
        Self {
            service,
            tmp,
            db_path,
            admin,
        }
    }

    fn register_project(&self, project_id: &str, extra: Value) {
        let repo = self.tmp.join(project_id);
        fs::create_dir_all(&repo).unwrap();
        let mut args = json!({
            "project_id": project_id,
            "repo_path": repo.to_string_lossy(),
            "ci_config": {"cmd": "true"},
            "smoke_test_cmd": "true",
            "required_approvals": 1
        });
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        self.service
            .call_tool(&self.admin, "register_project", &args)
            .expect("register_project");
    }

    fn token(
        &self,
        project_id: &str,
        worker_id: &str,
        agent_id: &str,
        role: &str,
    ) -> (AuthContext, String) {
        let token = self
            .service
            .issue_worker_token(project_id, worker_id, agent_id, role, "")
            .expect("issue token");
        let ctx = self.service.authenticate(Some(&token)).expect("auth");
        (ctx, token)
    }

    fn ticket(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        title: &str,
        status: &str,
        extra: Value,
    ) -> Value {
        let mut payload = json!({
            "type": "feature",
            "title": title,
            "description": "desc",
            "acceptance_criteria": ["works"],
            "depends_on": [],
            "status": status
        });
        if let Some(extra) = extra.as_object() {
            for (k, v) in extra {
                payload[k] = v.clone();
            }
        }
        self.service
            .call_tool(
                ctx,
                "create_ticket",
                &json!({"project_id": project_id, "payload": payload}),
            )
            .expect("create_ticket")
    }

    fn raw_conn(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.db_path).unwrap()
    }
}

fn lease_fences(service: &OrchestratorService, project_id: &str, ticket_id: &str) -> (i64, String) {
    let conn = service.db.connect().unwrap();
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

fn open_pr(
    f: &Fixture,
    ctx: &AuthContext,
    project_id: &str,
    ticket_id: &str,
    branch: &str,
) -> Value {
    let (attempt, run_id) = lease_fences(&f.service, project_id, ticket_id);
    f.service
        .call_tool(
            ctx,
            "open_pr",
            &json!({
                "project_id": project_id,
                "ticket_id": ticket_id,
                "branch": branch,
                "title": format!("PR {ticket_id}"),
                "description": "desc",
                "expected_attempt": attempt,
                "expected_run_id": run_id
            }),
        )
        .expect("open_pr")
}

#[test]
fn auto_vs_manual_ready_mode() {
    let f = Fixture::new();
    f.register_project(
        "auto-proj",
        json!({"ticket_ready_mode": "auto", "human_approval_required": true}),
    );
    f.register_project("manual-proj", json!({"ticket_ready_mode": "manual"}));
    let (pm_auto, _) = f.token("auto-proj", "pm-1", "pm-auto", "pm");
    let (pm_manual, _) = f.token("manual-proj", "pm-1", "pm-manual", "pm");
    let (worker_auto, _) = f.token("auto-proj", "w-1", "worker-auto", "worker");

    let projects = f
        .service
        .call_tool(&f.admin, "list_projects", &json!({}))
        .unwrap();
    let auto = projects
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["project_id"] == "auto-proj")
        .unwrap();
    assert_eq!(auto["ticket_ready_mode"], "auto");
    assert_eq!(auto["human_approval_required"], true);
    assert_eq!(auto["github_repo"], "");
    assert_eq!(auto["ci_config"]["cmd"], "true");

    // PM in auto mode creates a ticket already ready, with priority/difficulty.
    let ready = f.ticket(
        &pm_auto,
        "auto-proj",
        "ready",
        "ready",
        json!({"priority": "urgent", "difficulty": "hard"}),
    );
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["priority"], "urgent");
    assert_eq!(ready["difficulty"], "hard");
    assert_eq!(ready["attempts"], 0);

    // PM in auto mode can also promote backlog -> ready.
    let backlog = f.ticket(&pm_auto, "auto-proj", "backlog", "backlog", json!({}));
    let promoted = f
        .service
        .call_tool(
            &pm_auto,
            "update_ticket_status",
            &json!({"project_id": "auto-proj", "ticket_id": backlog["ticket_id"], "status": "ready"}),
        )
        .unwrap();
    assert_eq!(promoted["status"], "ready");

    // Worker never creates ready nor promotes backlog, even in auto mode.
    let err = f
        .service
        .call_tool(
            &worker_auto,
            "create_ticket",
            &json!({
                "project_id": "auto-proj",
                "payload": {
                    "type": "feature", "title": "x", "description": "x",
                    "acceptance_criteria": ["x"], "depends_on": [], "status": "ready"
                }
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_state");

    // Manual mode: PM only creates backlog and does not promote; admin promotes.
    let err = f
        .service
        .call_tool(
            &pm_manual,
            "create_ticket",
            &json!({
                "project_id": "manual-proj",
                "payload": {
                    "type": "feature", "title": "x", "description": "x",
                    "acceptance_criteria": ["x"], "depends_on": [], "status": "ready"
                }
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_state");
    let manual_backlog = f.ticket(&pm_manual, "manual-proj", "manual", "backlog", json!({}));
    let err = f
        .service
        .call_tool(
            &pm_manual,
            "update_ticket_status",
            &json!({"project_id": "manual-proj", "ticket_id": manual_backlog["ticket_id"], "status": "ready"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_state");
    let promoted = f
        .service
        .call_tool(
            &f.admin,
            "update_ticket_status",
            &json!({"project_id": "manual-proj", "ticket_id": manual_backlog["ticket_id"], "status": "ready"}),
        )
        .unwrap();
    assert_eq!(promoted["status"], "ready");

    // update_project changes configuration (admin only).
    let err = f
        .service
        .call_tool(
            &pm_auto,
            "update_project",
            &json!({"project_id": "auto-proj", "ticket_ready_mode": "manual"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let updated = f
        .service
        .call_tool(
            &f.admin,
            "update_project",
            &json!({
                "project_id": "auto-proj",
                "ticket_ready_mode": "manual",
                "human_approval_required": false,
                "github_repo": "example/project"
            }),
        )
        .unwrap();
    assert_eq!(updated["ticket_ready_mode"], "manual");
    assert_eq!(updated["human_approval_required"], false);
    assert_eq!(updated["github_repo"], "example/project");
    let err = f
        .service
        .call_tool(
            &f.admin,
            "update_project",
            &json!({"project_id": "auto-proj"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");
}

#[test]
fn release_receipt_is_bound_to_the_exact_run() {
    let f = Fixture::new();
    f.register_project("proj", json!({"ticket_ready_mode":"auto"}));
    let (worker, _) = f.token("proj", "w-1", "a-1", "worker");
    let claim =
        |owner: &AuthContext, title| {
            let ticket = f.ticket(&f.admin, "proj", title, "ready", json!({}));
            f.service.call_tool(owner, "claim_ticket", &json!({
            "project_id":"proj","ticket_id":ticket["ticket_id"],"durable_task_id":"shared"
        })).unwrap()
        };
    let first = claim(&worker, "first");
    let (other, _) = f.token("proj", "w-2", "a-1", "worker");
    let second = claim(&other, "second");
    // Recreate a legacy overlap: both live runs have the same worker, agent,
    // attempt and durable ID. Only the ticket and run IDs distinguish them.
    let db = f.raw_conn();
    for sql in [
        "UPDATE leases SET worker_id='w-1' WHERE worker_id='w-2'",
        "UPDATE agent_runs SET worker_id='w-1' WHERE worker_id='w-2'",
    ] {
        assert_eq!(db.execute(sql, []).unwrap(), 1);
    }
    let mut args = json!({"project_id":"proj","ticket_id":first["ticket"]["ticket_id"],
        "expected_attempt":1,"expected_run_id":second["run"]["run_id"]});
    for tool in ["renew_lease", "release_lease"] {
        assert_eq!(
            f.service.call_tool(&worker, tool, &args).unwrap_err().code,
            "lease_expired"
        );
    }
    args["expected_run_id"] = first["run"]["run_id"].clone();
    args["final_status"] = json!("failed");
    args["request_id"] = json!("release:original");
    let release = || {
        f.service
            .call_tool(&worker, "release_lease", &args)
            .unwrap()
    };
    let receipt = release();
    assert_eq!(receipt["run_id"], first["run"]["run_id"]);
    assert_eq!(receipt["attempt"], 1);
    let retry = json!({"project_id":"proj","ticket_id":args["ticket_id"]});
    assert_eq!(
        f.service
            .call_tool(&worker, "claim_ticket", &retry)
            .unwrap_err()
            .code,
        "lease_active"
    );
    let second_receipt = f
        .service
        .call_tool(
            &worker,
            "release_lease",
            &json!({
                "project_id":"proj", "ticket_id":second["ticket"]["ticket_id"],
                "expected_attempt":1, "expected_run_id":second["run"]["run_id"]
            }),
        )
        .unwrap();
    assert_eq!(second_receipt["run_id"], second["run"]["run_id"]);
    let next = f
        .service
        .call_tool(&worker, "claim_ticket", &retry)
        .unwrap();
    assert_eq!(release(), receipt);
    args["request_id"] = json!("release:stale");
    assert!(f
        .service
        .call_tool(&worker, "release_lease", &args)
        .is_err());
    args["expected_run_id"] = next["run"]["run_id"].clone();
    args["expected_attempt"] = json!(2);
    f.raw_conn()
        .execute("UPDATE leases SET expires_at='2000-01-01T00:00:00Z'", [])
        .unwrap();
    assert_eq!(
        f.service
            .call_tool(&worker, "release_lease", &args)
            .unwrap_err()
            .code,
        "lease_expired"
    );
}

#[test]
fn bolt_generation_fences_reclaim_until_admin_reconciliation() {
    let f = Fixture::new();
    f.register_project("proj", json!({"ticket_ready_mode":"auto"}));
    let (w1, _) = f.token("proj", "w-1", "a-1", "worker");
    let (w2, _) = f.token("proj", "w-2", "a-2", "worker");
    let t = f.ticket(&f.admin, "proj", "bolt", "ready", json!({}));
    let args = json!({"project_id":"proj","ticket_id":t["ticket_id"]});
    let claim = f.service.call_tool(&w1, "claim_ticket", &args).unwrap();
    let mut begin = args.clone();
    begin["expected_attempt"] = json!(1);
    begin["expected_run_id"] = claim["run"]["run_id"].clone();
    begin["begin_bolt"] = json!(true);
    f.service.call_tool(&w1, "renew_lease", &begin).unwrap();
    assert_eq!(
        f.service
            .call_tool(&w1, "renew_lease", &begin)
            .unwrap_err()
            .code,
        "reconciliation_required"
    );
    let mut release = begin.clone();
    release.as_object_mut().unwrap().remove("begin_bolt");
    release["final_status"] = json!("completed");
    assert_eq!(
        f.service
            .call_tool(&w1, "release_lease", &release)
            .unwrap_err()
            .code,
        "reconciliation_required"
    );
    f.raw_conn()
        .execute("UPDATE leases SET expires_at='2000-01-01T00:00:00Z'", [])
        .unwrap();
    assert_eq!(
        f.service
            .call_tool(&w2, "claim_ticket", &args)
            .unwrap_err()
            .code,
        "reconciliation_required"
    );
    assert_eq!(
        f.service
            .call_tool(&w2, "claim_ticket", &json!({"project_id":"proj"}))
            .unwrap_err()
            .code,
        "no_ready_ticket"
    );
    let mut status = args.clone();
    status["status"] = json!("blocked");
    f.service
        .call_tool(&f.admin, "update_ticket_status", &status)
        .unwrap();
    status["status"] = json!("ready");
    assert!(f
        .service
        .call_tool(&w1, "update_ticket_status", &status)
        .is_err());
    f.service
        .call_tool(&f.admin, "update_ticket_status", &status)
        .unwrap();
    let second = f.service.call_tool(&w1, "claim_ticket", &args).unwrap();
    assert_eq!(second["lease"]["attempt"], 2);
    begin.as_object_mut().unwrap().remove("begin_bolt");
    for tool in ["renew_lease", "release_lease"] {
        assert_eq!(
            f.service.call_tool(&w1, tool, &begin).unwrap_err().code,
            "checkpoint_mismatch"
        );
    }
}

#[test]
fn claim_lease_renew_release_and_expired_reclaim() {
    let f = Fixture::new();
    f.register_project("proj", json!({"ticket_ready_mode": "auto"}));
    let (w1, _) = f.token("proj", "w-1", "agent-w1", "worker");
    let (w2, _) = f.token("proj", "w-2", "agent-w2", "worker");
    let (pm, _) = f.token("proj", "pm-1", "pm-agent", "pm");

    let t1 = f.ticket(
        &f.admin,
        "proj",
        "first",
        "ready",
        json!({"priority": "medium"}),
    );
    let t2 = f.ticket(
        &f.admin,
        "proj",
        "urgent dependent",
        "ready",
        json!({"priority": "urgent", "depends_on": [t1["ticket_id"]]}),
    );

    // At most one active claim per ticket; another worker gets no_ready_ticket
    // because the dependent ticket cannot run yet.
    let claim1 = f
        .service
        .call_tool(
            &w1,
            "claim_ticket",
            &json!({"project_id": "proj", "lease_seconds": 60}),
        )
        .unwrap();
    assert_eq!(claim1["ticket"]["ticket_id"], t1["ticket_id"]);
    assert_eq!(claim1["ticket"]["status"], "in_progress");
    assert_eq!(claim1["ticket"]["assignee"], "agent-w1");
    assert_eq!(claim1["ticket"]["attempts"], 1);
    assert_eq!(claim1["lease"]["worker_id"], "w-1");
    assert_eq!(
        claim1["lease"]["durable_task_id"],
        format!("proj/{}/attempt-1", t1["ticket_id"].as_str().unwrap())
    );
    assert_eq!(claim1["run"]["status"], "running");

    let err = f
        .service
        .call_tool(&w2, "claim_ticket", &json!({"project_id": "proj"}))
        .unwrap_err();
    assert_eq!(err.code, "no_ready_ticket");

    // Another worker cannot renew someone else's lease; the owner renews.
    let err = f
        .service
        .call_tool(
            &w2,
            "renew_lease",
            &json!({"project_id": "proj", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let renewed = f
        .service
        .call_tool(
            &w1,
            "renew_lease",
            &json!({
                "project_id": "proj",
                "ticket_id": t1["ticket_id"],
                "lease_seconds": 120,
                "expected_attempt": claim1["lease"]["attempt"],
                "expected_run_id": claim1["run"]["run_id"]
            }),
        )
        .unwrap();
    assert!(
        renewed["expires_at"].as_str().unwrap() >= claim1["lease"]["expires_at"].as_str().unwrap()
    );

    // Failure returns the ticket to ready and ends the run as failed.
    let released = f
        .service
        .call_tool(
            &w1,
            "release_lease",
            &json!({
                "project_id": "proj",
                "ticket_id": t1["ticket_id"],
                "final_status": "failed",
                "note": "test failed",
                "expected_attempt": claim1["lease"]["attempt"],
                "expected_run_id": claim1["run"]["run_id"]
            }),
        )
        .unwrap();
    assert_eq!(released["ticket_status"], "ready");
    let runs = f
        .service
        .call_tool(
            &f.admin,
            "list_agent_runs",
            &json!({"project_id": "proj", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap();
    assert_eq!(runs[0]["status"], "failed");
    assert!(runs[0]["finished_at"].is_string());

    // New claim (w2) increments attempts/attempt.
    let claim2 = f
        .service
        .call_tool(
            &w2,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap();
    assert_eq!(claim2["ticket"]["attempts"], 2);
    assert_eq!(claim2["lease"]["attempt"], 2);
    assert_eq!(claim2["run"]["run_id"], "RUN-0002");

    // Claiming a ticket with an active lease is explicitly refused.
    let err = f
        .service
        .call_tool(
            &w1,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap_err();
    assert_eq!(err.code, "lease_active");

    // Simulate crash: expired lease is reclaimed by another worker; old run becomes abandoned.
    {
        let conn = f.raw_conn();
        conn.execute(
            "UPDATE leases SET expires_at = '2000-01-01T00:00:00Z' WHERE project_id = 'proj' AND ticket_id = ?1",
            rusqlite::params![t1["ticket_id"].as_str().unwrap()],
        )
        .unwrap();
    }
    let claim3 = f
        .service
        .call_tool(
            &w1,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap();
    assert_eq!(claim3["ticket"]["attempts"], 3);
    assert_eq!(claim3["ticket"]["assignee"], "agent-w1");
    let runs = f
        .service
        .call_tool(
            &f.admin,
            "list_agent_runs",
            &json!({"project_id": "proj", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap();
    let runs = runs.as_array().unwrap();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[1]["status"], "abandoned");
    assert_eq!(runs[2]["status"], "running");

    // Release completed keeps the ticket in_progress (PR/merge gate decides the rest).
    let done = f
        .service
        .call_tool(
            &w1,
            "release_lease",
            &json!({
                "project_id": "proj",
                "ticket_id": t1["ticket_id"],
                "expected_attempt": claim3["lease"]["attempt"],
                "expected_run_id": claim3["run"]["run_id"]
            }),
        )
        .unwrap();
    assert_eq!(done["final_status"], "completed");
    assert_eq!(done["ticket_status"], "in_progress");
    let runs = f
        .service
        .call_tool(
            &f.admin,
            "list_agent_runs",
            &json!({"project_id": "proj", "ticket_id": t1["ticket_id"], "status": "completed"}),
        )
        .unwrap();
    assert_eq!(runs.as_array().unwrap().len(), 1);

    // PM/admin-only and project-scope.
    let err = f
        .service
        .call_tool(&pm, "claim_ticket", &json!({"project_id": "proj"}))
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let err = f
        .service
        .call_tool(&w1, "list_agent_runs", &json!({"project_id": "proj"}))
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let _ = t2;
}

#[test]
fn approval_queue_is_non_blocking_batch_and_bound_to_head() {
    let f = Fixture::new();
    f.register_project(
        "proj",
        json!({"ticket_ready_mode": "auto", "human_approval_required": true}),
    );
    let (worker, _) = f.token("proj", "w-1", "agent-w", "worker");
    let (reviewer, _) = f.token("proj", "r-1", "agent-rev", "reviewer");

    let t1 = f.ticket(&f.admin, "proj", "one", "ready", json!({}));
    let t2 = f.ticket(&f.admin, "proj", "two", "ready", json!({}));
    let t3 = f.ticket(&f.admin, "proj", "three", "ready", json!({}));
    let t4 = f.ticket(&f.admin, "proj", "four", "ready", json!({}));

    // Claim T1, open PR and pass CI/review.
    let claim1 = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap();
    let pr1 = open_pr(
        &f,
        &worker,
        "proj",
        t1["ticket_id"].as_str().unwrap(),
        "feat/t1",
    );
    let pr1_id = pr1["pr_id"].as_str().unwrap().to_string();

    // Without an observed head_sha, cannot enqueue approval yet.
    let err = f
        .service
        .call_tool(
            &f.admin,
            "request_approval",
            &json!({"project_id": "proj", "pr_id": pr1_id}),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_state");

    let push1 = f
        .service
        .push_observed(&f.admin, "proj", &pr1_id, "sha1", "diff1", false)
        .unwrap();
    let ci1 = push1["ci_id"].as_str().unwrap().to_string();
    f.service
        .complete_ci(&f.admin, "proj", &ci1, "pass", "ok")
        .unwrap();
    f.service
        .call_tool(
            &reviewer,
            "review_pr",
            &json!({
                "project_id": "proj", "pr_id": pr1_id, "reviewer_id": "agent-rev",
                "decision": "approve", "comments": []
            }),
        )
        .unwrap();

    // Human gate active: does not merge without approval.
    let err = f.service.merge_pr(&f.admin, "proj", &pr1_id).unwrap_err();
    assert_eq!(err.code, "human_approval_required");
    let ap1 = f
        .service
        .call_tool(
            &f.admin,
            "request_approval",
            &json!({"project_id": "proj", "pr_id": pr1_id}),
        )
        .unwrap();
    let ap1_id = ap1["approval_id"].as_str().unwrap().to_string();
    assert_eq!(ap1["status"], "pending");
    assert_eq!(ap1["head_sha"], "sha1");
    let err = f.service.merge_pr(&f.admin, "proj", &pr1_id).unwrap_err();
    assert_eq!(err.code, "approval_pending");

    // Queue does not block: while AP1 waits, T2/T3/T4 continue to be worked on.
    let release = |ticket: &Value, claim: &Value| {
        f.service
            .call_tool(
                &worker,
                "release_lease",
                &json!({
                    "project_id":"proj",
                    "ticket_id":ticket["ticket_id"],
                    "expected_attempt":claim["lease"]["attempt"],
                    "expected_run_id":claim["run"]["run_id"]
                }),
            )
            .unwrap();
    };
    release(&t1, &claim1);
    let claim2 = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": t2["ticket_id"]}),
        )
        .unwrap();
    let pr2 = open_pr(
        &f,
        &worker,
        "proj",
        t2["ticket_id"].as_str().unwrap(),
        "feat/t2",
    );
    let pr2_id = pr2["pr_id"].as_str().unwrap().to_string();
    let push2 = f
        .service
        .push_observed(&f.admin, "proj", &pr2_id, "sha2a", "diff2a", false)
        .unwrap();
    f.service
        .complete_ci(
            &f.admin,
            "proj",
            &push2["ci_id"].as_str().unwrap().to_string(),
            "pass",
            "ok",
        )
        .unwrap();
    f.service
        .call_tool(
            &reviewer,
            "review_pr",
            &json!({
                "project_id": "proj", "pr_id": pr2_id, "reviewer_id": "agent-rev",
                "decision": "approve", "comments": []
            }),
        )
        .unwrap();
    let ap2 = f
        .service
        .call_tool(
            &f.admin,
            "request_approval",
            &json!({"project_id": "proj", "pr_id": pr2_id}),
        )
        .unwrap();
    let ap2_id = ap2["approval_id"].as_str().unwrap().to_string();

    release(&t2, &claim2);
    let claim3 = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": t3["ticket_id"]}),
        )
        .unwrap();
    assert_eq!(claim3["ticket"]["status"], "in_progress");
    let _ = &claim2;

    // Duplicate request for the same head_sha is a conflict.
    let err = f
        .service
        .call_tool(
            &f.admin,
            "request_approval",
            &json!({"project_id": "proj", "pr_id": pr1_id}),
        )
        .unwrap_err();
    assert_eq!(err.code, "conflict");

    let pending = f
        .service
        .call_tool(
            &f.admin,
            "list_approvals",
            &json!({"project_id": "proj", "status": "pending"}),
        )
        .unwrap();
    assert_eq!(pending.as_array().unwrap().len(), 2);

    // Batch approval: worker cannot; admin approves both at once.
    let err = f
        .service
        .call_tool(
            &worker,
            "decide_approval",
            &json!({"project_id": "proj", "approval_ids": [ap1_id, ap2_id], "decision": "approve"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let batch = f
        .service
        .call_tool(
            &f.admin,
            "decide_approval",
            &json!({
                "project_id": "proj",
                "approval_ids": [ap1_id, ap2_id],
                "decision": "approve",
                "note": "batch ok"
            }),
        )
        .unwrap();
    let results = batch["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert!(results
        .iter()
        .all(|r| r["ok"] == true && r["status"] == "approved"));
    let merged1 = f.service.merge_pr(&f.admin, "proj", &pr1_id).unwrap();
    assert_eq!(merged1["status"], "merged");
    // Deciding again on an already-decided request has no effect.
    let again = f
        .service
        .call_tool(
            &f.admin,
            "decide_approval",
            &json!({"project_id": "proj", "approval_ids": [ap1_id], "decision": "reject"}),
        )
        .unwrap();
    assert_eq!(again["results"][0]["ok"], false);
    assert_eq!(again["results"][0]["error"], "not_pending");

    // New push on PR2 invalidates the approved approval (by head_sha) and reviews/CI.
    let push2b = f
        .service
        .push_observed(&f.admin, "proj", &pr2_id, "sha2b", "diff2b", false)
        .unwrap();
    assert_eq!(push2b["invalidated_approvals"], 1);
    let approvals = f
        .service
        .call_tool(
            &f.admin,
            "list_approvals",
            &json!({"project_id": "proj", "pr_id": pr2_id}),
        )
        .unwrap();
    assert_eq!(approvals[0]["status"], "stale");
    let err = f.service.merge_pr(&f.admin, "proj", &pr2_id).unwrap_err();
    assert_eq!(err.code, "ci_pending");

    // Revalidate new head; old request remains stale and cannot be decided.
    f.service
        .complete_ci(
            &f.admin,
            "proj",
            &push2b["ci_id"].as_str().unwrap().to_string(),
            "pass",
            "ok",
        )
        .unwrap();
    f.service
        .call_tool(
            &reviewer,
            "review_pr",
            &json!({
                "project_id": "proj", "pr_id": pr2_id, "reviewer_id": "agent-rev",
                "decision": "approve", "comments": []
            }),
        )
        .unwrap();
    let err = f.service.merge_pr(&f.admin, "proj", &pr2_id).unwrap_err();
    assert_eq!(err.code, "human_approval_required");

    let ap2_old = json!({
        "project_id": "proj",
        "approval_ids": [ap2_id],
        "decision": "reject"
    });
    let old = f
        .service
        .call_tool(&f.admin, "decide_approval", &ap2_old)
        .unwrap();
    assert_eq!(old["results"][0]["error"], "not_pending");

    let ap2_new = f
        .service
        .call_tool(
            &f.admin,
            "request_approval",
            &json!({"project_id": "proj", "pr_id": pr2_id}),
        )
        .unwrap();
    assert_eq!(ap2_new["head_sha"], "sha2b");
    let rejected = f
        .service
        .call_tool(
            &f.admin,
            "decide_approval",
            &json!({
                "project_id": "proj",
                "approval_ids": [ap2_new["approval_id"]],
                "decision": "reject",
                "note": "not now"
            }),
        )
        .unwrap();
    assert_eq!(rejected["results"][0]["status"], "rejected");
    let err = f.service.merge_pr(&f.admin, "proj", &pr2_id).unwrap_err();
    assert_eq!(err.code, "approval_rejected");

    // T4 remains ready for work even with PRs awaiting a decision.
    release(&t3, &claim3);
    let claim4 = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": t4["ticket_id"]}),
        )
        .unwrap();
    assert_eq!(claim4["ticket"]["status"], "in_progress");
}

#[test]
fn validations_artifacts_and_model_decisions() {
    let f = Fixture::new();
    f.register_project("proj", json!({"ticket_ready_mode": "auto"}));
    let (worker, _) = f.token("proj", "w-1", "agent-w", "worker");
    let (validator, _) = f.token("proj", "val-1", "agent-val", "validator");
    let (pm, _) = f.token("proj", "pm-1", "pm-agent", "pm");

    let t1 = f.ticket(&f.admin, "proj", "one", "ready", json!({}));
    let t2 = f.ticket(&f.admin, "proj", "two", "ready", json!({}));
    let claimed = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap();
    let pr = open_pr(
        &f,
        &worker,
        "proj",
        t1["ticket_id"].as_str().unwrap(),
        "feat/t1",
    );
    let pr_id = pr["pr_id"].as_str().unwrap().to_string();
    let _ = claimed;
    f.service
        .push_observed(&f.admin, "proj", &pr_id, "sha1", "diff1", false)
        .unwrap();

    // Worker does not create validation; admin creates it.
    let err = f
        .service
        .call_tool(
            &worker,
            "request_validation",
            &json!({"project_id": "proj", "pr_id": pr_id}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let val = f
        .service
        .call_tool(
            &f.admin,
            "request_validation",
            &json!({"project_id": "proj", "pr_id": pr_id}),
        )
        .unwrap();
    let val_id = val["validation_id"].as_str().unwrap().to_string();
    assert_eq!(val["status"], "pending");
    assert_eq!(val["head_sha"], "sha1");
    assert_eq!(val["ticket_id"], t1["ticket_id"]);

    // Worker does not record validation/artifact; validator does, after claim.
    let claimed_val = f
        .service
        .call_tool(
            &validator,
            "claim_validation",
            &json!({"project_id": "proj", "validation_id": val_id}),
        )
        .unwrap();
    assert_eq!(claimed_val["claimed"], true);
    assert_eq!(claimed_val["validation"]["status"], "running");
    let err = f
        .service
        .call_tool(
            &worker,
            "record_validation",
            &json!({"project_id": "proj", "validation_id": val_id, "status": "running"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let running = f
        .service
        .call_tool(
            &validator,
            "record_validation",
            &json!({
                "project_id": "proj",
                "validation_id": val_id,
                "status": "running",
                "phases": [
                    {"name": "build", "status": "pass"},
                    {"name": "visual", "status": "running"}
                ]
            }),
        )
        .unwrap();
    assert_eq!(running["status"], "running");
    assert!(running["started_at"].is_string());
    assert!(running["finished_at"].is_null());
    assert_eq!(running["phases"].as_array().unwrap().len(), 2);

    let passed = f
        .service
        .call_tool(
            &validator,
            "record_validation",
            &json!({
                "project_id": "proj",
                "validation_id": val_id,
                "status": "pass",
                "summary": "build+visual ok"
            }),
        )
        .unwrap();
    assert_eq!(passed["status"], "pass");
    assert_eq!(passed["summary"], "build+visual ok");
    assert!(passed["finished_at"].is_string());
    // Phases kept when omitted in the update.
    assert_eq!(passed["phases"].as_array().unwrap().len(), 2);

    let listed = f
        .service
        .call_tool(
            &validator,
            "list_validations",
            &json!({"project_id": "proj", "pr_id": pr_id}),
        )
        .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let filtered = f
        .service
        .call_tool(
            &worker,
            "list_validations",
            &json!({"project_id": "proj", "status": "pass"}),
        )
        .unwrap();
    assert_eq!(filtered.as_array().unwrap().len(), 1);

    // Artifacts: validates linkage and supports filters.
    let err = f
        .service
        .call_tool(
            &worker,
            "register_artifact",
            &json!({
                "project_id": "proj", "ticket_id": t1["ticket_id"],
                "kind": "screenshot", "path": "/tmp/x.png"
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let art = f
        .service
        .call_tool(
            &validator,
            "register_artifact",
            &json!({
                "project_id": "proj",
                "ticket_id": t1["ticket_id"],
                "pr_id": pr_id,
                "validation_id": val_id,
                "kind": "screenshot",
                "path": "/tmp/visual-01.png",
                "mime": "image/png",
                "metadata": {"size": [1280, 800], "std": 0.42}
            }),
        )
        .unwrap();
    let art_id = art["artifact_id"].as_str().unwrap();
    assert_eq!(art_id, "ART-0001");
    assert_eq!(art["metadata"]["std"], 0.42);
    // Validation from another ticket is refused.
    let err = f
        .service
        .call_tool(
            &validator,
            "register_artifact",
            &json!({
                "project_id": "proj", "ticket_id": t2["ticket_id"],
                "validation_id": val_id, "kind": "screenshot", "path": "/tmp/y.png"
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");
    let listed = f
        .service
        .call_tool(
            &worker,
            "list_artifacts",
            &json!({"project_id": "proj", "ticket_id": t1["ticket_id"], "kind": "screenshot"}),
        )
        .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["path"], "/tmp/visual-01.png");
    assert!(listed[0]["metadata"]["size"].is_array());
    let none = f
        .service
        .call_tool(
            &worker,
            "list_artifacts",
            &json!({"project_id": "proj", "ticket_id": t2["ticket_id"]}),
        )
        .unwrap();
    assert_eq!(none.as_array().unwrap().len(), 0);

    // Model decisions: admin records, project members read.
    let err = f
        .service
        .call_tool(
            &worker,
            "record_decision",
            &json!({
                "project_id": "proj", "role": "worker", "stage": "implement",
                "model_alias": "default", "effort": "medium", "rule_applied": "base"
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let decision = f
        .service
        .call_tool(
            &f.admin,
            "record_decision",
            &json!({
                "project_id": "proj",
                "ticket_id": t1["ticket_id"],
                "agent_id": "agent-w",
                "role": "worker",
                "stage": "implement",
                "model_alias": "default",
                "effort": "medium",
                "rule_applied": "base:difficulty=normal",
                "context_policy": "clean",
                "fallback_alias": "cheap",
                "details": {"attempt": 1, "diff_size": 0}
            }),
        )
        .unwrap();
    // claim_ticket already recorded the rule engine's automatic decision
    // (decision_id 1); the manual decisions below continue the sequence.
    assert_eq!(decision["decision_id"], 2);
    assert_eq!(decision["model_alias"], "default");
    assert_eq!(decision["details"]["attempt"], 1);
    f.service
        .call_tool(
            &f.admin,
            "record_decision",
            &json!({
                "project_id": "proj",
                "role": "reviewer",
                "stage": "review",
                "model_alias": "strong",
                "effort": "high",
                "rule_applied": "reviewer:always_strong"
            }),
        )
        .unwrap();
    let all = f
        .service
        .call_tool(&worker, "list_decisions", &json!({"project_id": "proj"}))
        .unwrap();
    assert_eq!(all.as_array().unwrap().len(), 3);
    assert_eq!(all[0]["rule_applied"], "worker_tier_fast");
    let filtered = f
        .service
        .call_tool(
            &pm,
            "list_decisions",
            &json!({"project_id": "proj", "role": "worker", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap();
    assert_eq!(filtered.as_array().unwrap().len(), 2);
    assert_eq!(filtered[0]["rule_applied"], "worker_tier_fast");
    assert_eq!(filtered[1]["rule_applied"], "base:difficulty=normal");

    // Cross-project scope still applies to the new tables.
    f.register_project("other", json!({}));
    let (other_worker, _) = f.token("other", "w-9", "agent-9", "worker");
    let err = f
        .service
        .call_tool(
            &other_worker,
            "list_decisions",
            &json!({"project_id": "proj"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "cross_project");
    let err = f
        .service
        .call_tool(
            &f.admin,
            "record_decision",
            &json!({
                "project_id": "proj", "ticket_id": "T-9999", "role": "worker",
                "stage": "implement", "model_alias": "default", "effort": "medium",
                "rule_applied": "x"
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "not_found");
}

fn git_in(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(repo)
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
fn merge_pr_git_merges_before_updating_state_and_fails_closed() {
    let f = Fixture::new();
    f.register_project(
        "gitproj",
        json!({"ticket_ready_mode": "auto", "human_approval_required": false}),
    );
    let repo = f.tmp.join("gitproj");
    init_git_project(&repo);
    git_in(&repo, &["checkout", "-b", "feat/t1"]);
    fs::write(repo.join("app.txt"), "v2\n").unwrap();
    git_in(&repo, &["commit", "-am", "feat"]);
    let feat_sha = git_in(&repo, &["rev-parse", "HEAD"]);
    git_in(&repo, &["checkout", "main"]);
    let main_before = git_in(&repo, &["rev-parse", "HEAD"]);

    let (worker, _) = f.token("gitproj", "w-1", "agent-w", "worker");
    let (reviewer, _) = f.token("gitproj", "r-1", "agent-rev", "reviewer");
    let t1 = f.ticket(&f.admin, "gitproj", "git merge", "ready", json!({}));
    f.service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "gitproj", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap();
    let pr1 = open_pr(
        &f,
        &worker,
        "gitproj",
        t1["ticket_id"].as_str().unwrap(),
        "feat/t1",
    );
    let pr1_id = pr1["pr_id"].as_str().unwrap().to_string();
    assert_eq!(pr1["head_sha"], feat_sha);
    let push = f
        .service
        .push_observed(&f.admin, "gitproj", &pr1_id, &feat_sha, "diff", false)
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
                "project_id": "gitproj", "pr_id": pr1_id, "reviewer_id": "agent-rev",
                "decision": "approve", "comments": []
            }),
        )
        .unwrap();
    let merged = f
        .service
        .merge_pr_git(&f.admin, "gitproj", &pr1_id)
        .unwrap();
    assert_eq!(merged["status"], "merged");
    assert_eq!(merged["git_merged"], true);
    assert!(merged["merge_commit"].as_str().unwrap().len() >= 40);
    assert_eq!(fs::read_to_string(repo.join("app.txt")).unwrap(), "v2\n");
    let subjects = git_in(&repo, &["log", "--merges", "-1", "--pretty=%s"]);
    assert!(
        subjects.contains("feat/t1"),
        "unexpected merge commit: {subjects}"
    );
    let tickets = f
        .service
        .call_tool(
            &f.admin,
            "get_tickets",
            &json!({"project_id": "gitproj", "filter": {"id": t1["ticket_id"]}}),
        )
        .unwrap();
    assert_eq!(tickets[0]["status"], "done");

    // Missing branch failure cannot mark PR/ticket as merged/done.
    f.register_project(
        "failproj",
        json!({"ticket_ready_mode": "auto", "human_approval_required": false}),
    );
    let fail_repo = f.tmp.join("failproj");
    init_git_project(&fail_repo);
    let fail_head_before = git_in(&fail_repo, &["rev-parse", "HEAD"]);
    let (worker2, _) = f.token("failproj", "w-1", "agent-w", "worker");
    let (reviewer2, _) = f.token("failproj", "r-1", "agent-rev", "reviewer");
    let t2 = f.ticket(&f.admin, "failproj", "no branch", "ready", json!({}));
    f.service
        .call_tool(
            &worker2,
            "claim_ticket",
            &json!({"project_id": "failproj", "ticket_id": t2["ticket_id"]}),
        )
        .unwrap();
    let pr2 = open_pr(
        &f,
        &worker2,
        "failproj",
        t2["ticket_id"].as_str().unwrap(),
        "feat/missing",
    );
    let pr2_id = pr2["pr_id"].as_str().unwrap().to_string();
    let push2 = f
        .service
        .push_observed(&f.admin, "failproj", &pr2_id, "dummy-sha", "diff", false)
        .unwrap();
    f.service
        .complete_ci(
            &f.admin,
            "failproj",
            push2["ci_id"].as_str().unwrap(),
            "pass",
            "ok",
        )
        .unwrap();
    f.service
        .call_tool(
            &reviewer2,
            "review_pr",
            &json!({
                "project_id": "failproj", "pr_id": pr2_id, "reviewer_id": "agent-rev",
                "decision": "approve", "comments": []
            }),
        )
        .unwrap();
    let err = f
        .service
        .merge_pr_git(&f.admin, "failproj", &pr2_id)
        .unwrap_err();
    assert_eq!(err.code, "branch_not_found");
    let prs = f
        .service
        .call_tool(&f.admin, "list_prs", &json!({"project_id": "failproj"}))
        .unwrap();
    assert_eq!(prs[0]["status"], "open");
    let tickets2 = f
        .service
        .call_tool(
            &f.admin,
            "get_tickets",
            &json!({"project_id": "failproj", "filter": {"id": t2["ticket_id"]}}),
        )
        .unwrap();
    assert_ne!(tickets2[0]["status"], "done");
    assert_eq!(git_in(&fail_repo, &["rev-parse", "HEAD"]), fail_head_before);
    let _ = main_before;
}

#[test]
fn claim_ticket_reclaim_checks_checkpoint_and_replays_only_exact_requests() {
    let f = Fixture::new();
    f.register_project("proj", json!({"ticket_ready_mode": "auto"}));
    let (worker, _) = f.token("proj", "w-1", "agent-w1", "worker");
    let ticket = f.ticket(&f.admin, "proj", "reclaim", "ready", json!({}));
    let call = |tool, args: &Value| f.service.call_tool(&worker, tool, args);
    let args = json!({"project_id":"proj", "ticket_id":ticket["ticket_id"],
        "claim_key":"reclaim-001", "expected_previous_attempt":1});
    for field in ["ticket_id", "claim_key"] {
        let mut invalid = args.clone();
        invalid.as_object_mut().unwrap().remove(field);
        assert_eq!(
            call("claim_ticket", &invalid).unwrap_err().code,
            "validation_error"
        );
    }
    for value in [json!(0), json!(1.5), json!("1")] {
        let mut invalid = args.clone();
        invalid["expected_previous_attempt"] = value;
        assert_eq!(
            call("claim_ticket", &invalid).unwrap_err().code,
            "validation_error"
        );
    }
    let legacy = json!({"project_id":"proj", "claim_key":"legacy-001"});
    call("claim_ticket", &legacy).unwrap();
    f.raw_conn()
        .execute("UPDATE leases SET expires_at = '2000-01-01T00:00:00Z'", [])
        .unwrap();
    let second = call("claim_ticket", &args).unwrap();
    assert_eq!(second["lease"]["attempt"], 2);
    for (field, value) in [
        ("ticket_id", json!("another")),
        ("expected_previous_attempt", json!(2)),
        ("durable_task_id", json!("different")),
        ("lease_seconds", json!(60)),
    ] {
        let mut changed = args.clone();
        changed[field] = value;
        assert_eq!(
            call("claim_ticket", &changed).unwrap_err().code,
            "checkpoint_mismatch"
        );
    }
    let mut unguarded = args.clone();
    unguarded
        .as_object_mut()
        .unwrap()
        .remove("expected_previous_attempt");
    assert_eq!(
        call("claim_ticket", &unguarded).unwrap_err().code,
        "checkpoint_mismatch"
    );
    assert_eq!(call("claim_ticket", &args).unwrap(), second);
    let db = f.raw_conn();
    db.execute("UPDATE leases SET expires_at = '2000-01-01T00:00:00Z'", [])
        .unwrap();
    let err = call("claim_ticket", &args).unwrap_err();
    assert_eq!(err.code, "checkpoint_mismatch");
    assert_eq!(err.status, 409);
    let runs: i64 = db
        .query_row("SELECT count(*) FROM agent_runs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(runs, 2);
}

#[test]
fn claim_ticket_reclaim_after_intervening_release_has_no_effect() {
    let f = Fixture::new();
    f.register_project("proj", json!({"ticket_ready_mode": "auto"}));
    let (worker, _) = f.token("proj", "w-1", "agent-w1", "worker");
    let ticket = f.ticket(&f.admin, "proj", "intervention", "ready", json!({}));
    let call = |tool, args: &Value| f.service.call_tool(&worker, tool, args);
    let args = json!({"project_id":"proj", "ticket_id":ticket["ticket_id"],
        "claim_key":"stale-001", "expected_previous_attempt":1});
    for attempt in 1..=2 {
        let claim = call(
            "claim_ticket",
            &json!({"project_id":"proj", "claim_key":"legacy-001"}),
        )
        .unwrap();
        assert_eq!(claim["lease"]["attempt"], attempt);
        call(
            "release_lease",
            &json!({
                "project_id":"proj",
                "ticket_id":ticket["ticket_id"],
                "final_status":"failed",
                "expected_attempt":claim["lease"]["attempt"],
                "expected_run_id":claim["run"]["run_id"]
            }),
        )
        .unwrap();
    }
    let db = f.raw_conn();
    let counts = || {
        db.query_row(
            "SELECT (SELECT count(*) FROM agent_runs),
        (SELECT count(*) FROM leases), (SELECT count(*) FROM claim_requests),
        (SELECT count(*) FROM decisions), (SELECT count(*) FROM audit_log)",
            [],
            |r| {
                Ok([
                    r.get::<_, i64>(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                ])
            },
        )
        .unwrap()
    };
    let before = counts();
    assert_eq!(&before[..3], &[2, 0, 0]);
    assert_eq!(
        call("claim_ticket", &args).unwrap_err().code,
        "checkpoint_mismatch"
    );
    assert_eq!(counts(), before);
    let row = db
        .query_row("SELECT status, attempts FROM tickets", [], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })
        .unwrap();
    assert_eq!(row, ("ready".into(), 2));

    // A legacy claim for the next attempt cannot stand in for a guarded claim.
    call(
        "claim_ticket",
        &json!({"project_id":"proj", "claim_key":"legacy-001"}),
    )
    .unwrap();
    let mut collision = args;
    collision["claim_key"] = json!("legacy-001");
    collision["expected_previous_attempt"] = json!(2);
    assert_eq!(
        call("claim_ticket", &collision).unwrap_err().code,
        "checkpoint_mismatch"
    );
}

#[test]
fn claim_ticket_claim_key_replays_same_claim_after_lost_response() {
    let f = Fixture::new();
    f.register_project("proj", json!({"ticket_ready_mode": "auto"}));
    let (w1, _) = f.token("proj", "w-1", "agent-w1", "worker");
    let (w2, _) = f.token("proj", "w-2", "agent-w2", "worker");

    let t1 = f.ticket(&f.admin, "proj", "t1", "ready", json!({}));
    let t2 = f.ticket(&f.admin, "proj", "t2", "ready", json!({}));
    let key = "retry-1234";

    let first = f
        .service
        .call_tool(
            &w1,
            "claim_ticket",
            &json!({"project_id": "proj", "lease_seconds": 60, "claim_key": key}),
        )
        .unwrap();
    assert_eq!(first["ticket"]["ticket_id"], t1["ticket_id"]);
    assert_eq!(first["run"]["status"], "running");

    // Identical retry (e.g. lost network response) returns the same claim,
    // without consuming the second ticket or incrementing attempts.
    let replay = f
        .service
        .call_tool(
            &w1,
            "claim_ticket",
            &json!({"project_id": "proj", "lease_seconds": 60, "claim_key": key}),
        )
        .unwrap();
    assert_eq!(replay["ticket"]["ticket_id"], t1["ticket_id"]);
    assert_eq!(replay["ticket"]["attempts"], 1);
    assert_eq!(replay["run"]["run_id"], first["run"]["run_id"]);
    assert_eq!(
        replay["lease"]["durable_task_id"],
        first["lease"]["durable_task_id"]
    );
    assert_eq!(replay["model_decision"], first["model_decision"]);

    let tickets = f
        .service
        .call_tool(
            &f.admin,
            "get_tickets",
            &json!({"project_id": "proj", "filter": {"id": t2["ticket_id"]}}),
        )
        .unwrap();
    assert_eq!(tickets[0]["status"], "ready");
    assert_eq!(tickets[0]["attempts"], 0);

    // Another worker cannot reuse the same key.
    let err = f
        .service
        .call_tool(
            &w2,
            "claim_ticket",
            &json!({"project_id": "proj", "claim_key": key}),
        )
        .unwrap_err();
    assert_eq!(err.code, "conflict");

    // After releasing the lease, the old key is discarded and a new
    // claim with the same key proceeds as a new operation.
    let released = f
        .service
        .call_tool(
            &w1,
            "release_lease",
            &json!({
                "project_id": "proj",
                "ticket_id": t1["ticket_id"],
                "final_status": "failed",
                "note": "test",
                "expected_attempt": first["lease"]["attempt"],
                "expected_run_id": first["run"]["run_id"]
            }),
        )
        .unwrap();
    assert_eq!(released["ticket_status"], "ready");
    let fresh = f
        .service
        .call_tool(
            &w1,
            "claim_ticket",
            &json!({"project_id": "proj", "claim_key": key}),
        )
        .unwrap();
    // T1 re-entered behind T2. The discarded key cannot override FIFO.
    assert_eq!(fresh["ticket"]["ticket_id"], t2["ticket_id"]);
    assert_eq!(fresh["ticket"]["attempts"], 1);
    assert_ne!(fresh["run"]["run_id"], first["run"]["run_id"]);
    let retry = f
        .service
        .call_tool(&w2, "claim_ticket", &json!({"project_id": "proj"}))
        .unwrap();
    assert_eq!(retry["ticket"]["ticket_id"], t1["ticket_id"]);
    assert_eq!(retry["ticket"]["attempts"], 2);
    assert_ne!(retry["run"]["run_id"], first["run"]["run_id"]);
}

#[test]
fn worker_lease_fences_are_required_and_rejections_do_not_mutate() {
    let f = Fixture::new();
    f.register_project("proj", json!({"ticket_ready_mode": "auto"}));
    let (worker, _) = f.token("proj", "w-1", "agent-w", "worker");
    let (other, _) = f.token("proj", "w-2", "agent-other", "worker");
    let ticket = f.ticket(&f.admin, "proj", "fenced", "ready", json!({}));
    let ticket_id = ticket["ticket_id"].as_str().unwrap().to_string();
    let claim = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": ticket_id, "lease_seconds": 60}),
        )
        .unwrap();
    let run_id = claim["run"]["run_id"].as_str().unwrap().to_string();
    let attempt = claim["lease"]["attempt"].clone();
    let wrong_attempt = json!(attempt.as_i64().unwrap() + 1);

    let snapshot = || {
        let db = f.raw_conn();
        let lease: (String, String, i64) = db
            .query_row(
                "SELECT expires_at, renewed_at, attempt FROM leases \
                 WHERE project_id='proj' AND ticket_id=?1",
                rusqlite::params![ticket_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        let run: (String, String, Option<String>) = db
            .query_row(
                "SELECT status, updated_at, finished_at FROM agent_runs \
                 WHERE project_id='proj' AND run_id=?1",
                rusqlite::params![run_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        let chats: i64 = db
            .query_row(
                "SELECT count(*) FROM chat_messages WHERE project_id='proj'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        (lease, run, chats)
    };
    let before = snapshot();

    let invalid = [
        (
            "renew_lease",
            json!({"project_id": "proj", "ticket_id": ticket_id, "expected_run_id": run_id}),
            "checkpoint_mismatch",
            409,
        ),
        (
            "renew_lease",
            json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "expected_attempt": wrong_attempt,
                "expected_run_id": run_id
            }),
            "checkpoint_mismatch",
            409,
        ),
        (
            "renew_lease",
            json!({"project_id": "proj", "ticket_id": ticket_id, "expected_attempt": attempt}),
            "lease_expired",
            409,
        ),
        (
            "renew_lease",
            json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "expected_attempt": attempt,
                "expected_run_id": ""
            }),
            "validation_error",
            400,
        ),
        (
            "renew_lease",
            json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "expected_attempt": attempt,
                "expected_run_id": "RUN-9999"
            }),
            "lease_expired",
            409,
        ),
        (
            "release_lease",
            json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "expected_run_id": run_id,
                "final_status": "completed"
            }),
            "checkpoint_mismatch",
            409,
        ),
        (
            "release_lease",
            json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "expected_attempt": wrong_attempt,
                "expected_run_id": run_id,
                "final_status": "completed"
            }),
            "checkpoint_mismatch",
            409,
        ),
        (
            "release_lease",
            json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "expected_attempt": attempt,
                "final_status": "completed"
            }),
            "lease_expired",
            409,
        ),
        (
            "release_lease",
            json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "expected_attempt": attempt,
                "expected_run_id": "",
                "final_status": "completed"
            }),
            "validation_error",
            400,
        ),
        (
            "release_lease",
            json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "expected_attempt": attempt,
                "expected_run_id": "RUN-9999",
                "final_status": "completed"
            }),
            "lease_expired",
            409,
        ),
        (
            "post_chat",
            json!({"project_id": "proj", "sender": "agent-w", "message": "unfenced"}),
            "lease_expired",
            409,
        ),
        (
            "post_chat",
            json!({
                "project_id": "proj",
                "sender": "agent-w",
                "message": "empty run",
                "expected_run_id": ""
            }),
            "validation_error",
            400,
        ),
        (
            "post_chat",
            json!({
                "project_id": "proj",
                "sender": "agent-w",
                "message": "stale run",
                "expected_run_id": "RUN-9999"
            }),
            "lease_expired",
            409,
        ),
        (
            "post_chat",
            json!({
                "project_id": "proj",
                "sender": "not-agent-w",
                "message": "spoofed sender",
                "expected_run_id": run_id
            }),
            "forbidden",
            403,
        ),
    ];
    for (tool, args, code, status) in invalid {
        let err = f.service.call_tool(&worker, tool, &args).unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.status),
            (code, status),
            "{tool} {args}"
        );
        assert_eq!(snapshot(), before, "{tool} {args}");
    }
    for tool in ["renew_lease", "release_lease"] {
        let mut args = json!({
            "project_id": "proj",
            "ticket_id": ticket_id,
            "expected_attempt": attempt,
            "expected_run_id": run_id
        });
        if tool == "renew_lease" {
            args["lease_seconds"] = json!(300);
        } else {
            args["final_status"] = json!("completed");
        }
        let err = f.service.call_tool(&other, tool, &args).unwrap_err();
        assert_eq!((err.code.as_str(), err.status), ("forbidden", 403));
        assert_eq!(snapshot(), before, "{tool} from non-owner");
    }
    let (pm, _) = f.token("proj", "pm-1", "pm", "pm");
    let err = f
        .service
        .call_tool(
            &pm,
            "post_chat",
            &json!({
                "project_id": "proj",
                "sender": "pm",
                "message": "non-worker run fence",
                "expected_run_id": run_id
            }),
        )
        .unwrap_err();
    assert_eq!((err.code.as_str(), err.status), ("forbidden", 403));
    assert_eq!(snapshot(), before, "non-worker post_chat with run fence");

    // The same operations succeed with matching attempt/run fences.
    let renewed = f
        .service
        .call_tool(
            &worker,
            "renew_lease",
            &json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "expected_attempt": attempt,
                "expected_run_id": run_id,
                "lease_seconds": 600
            }),
        )
        .unwrap();
    assert!(
        renewed["expires_at"].as_str().unwrap() > claim["lease"]["expires_at"].as_str().unwrap()
    );
    assert_ne!(snapshot(), before);

    let posted = f
        .service
        .call_tool(
            &worker,
            "post_chat",
            &json!({
                "project_id": "proj",
                "sender": "agent-w",
                "message": "fenced",
                "expected_run_id": run_id
            }),
        )
        .unwrap();
    assert_eq!(posted["sender"], "agent-w");
    assert_eq!(
        f.service
            .call_tool(&f.admin, "read_chat", &json!({"project_id": "proj"}))
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // An expired lease still rejects valid fenced calls without mutating state.
    {
        let db = f.raw_conn();
        db.execute(
            "UPDATE leases SET expires_at='2000-01-01T00:00:00Z' \
             WHERE project_id='proj' AND ticket_id=?1",
            rusqlite::params![ticket_id],
        )
        .unwrap();
    }
    let expired = snapshot();
    for (tool, args) in [
        (
            "renew_lease",
            json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "expected_attempt": attempt,
                "expected_run_id": run_id
            }),
        ),
        (
            "release_lease",
            json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "expected_attempt": attempt,
                "expected_run_id": run_id,
                "final_status": "completed"
            }),
        ),
        (
            "post_chat",
            json!({
                "project_id": "proj",
                "sender": "agent-w",
                "message": "expired",
                "expected_run_id": run_id
            }),
        ),
    ] {
        let err = f.service.call_tool(&worker, tool, &args).unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.status),
            ("lease_expired", 409),
            "{tool} {args}"
        );
        assert_eq!(snapshot(), expired, "{tool} {args}");
    }
    {
        let db = f.raw_conn();
        db.execute(
            "UPDATE leases SET expires_at='2999-01-01T00:00:00Z' \
             WHERE project_id='proj' AND ticket_id=?1",
            rusqlite::params![ticket_id],
        )
        .unwrap();
    }

    let released = f
        .service
        .call_tool(
            &worker,
            "release_lease",
            &json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "expected_attempt": attempt,
                "expected_run_id": run_id,
                "final_status": "completed"
            }),
        )
        .unwrap();
    assert_eq!(released["released"], true);
    assert_eq!(released["run_id"], run_id);
    let db = f.raw_conn();
    let leases: i64 = db
        .query_row(
            "SELECT count(*) FROM leases WHERE project_id='proj' AND ticket_id=?1",
            rusqlite::params![ticket_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(leases, 0);
}

#[test]
fn release_request_id_is_bound_to_the_exact_run_fence() {
    let f = Fixture::new();
    f.register_project("proj", json!({"ticket_ready_mode": "auto"}));
    let (worker, _) = f.token("proj", "w-1", "agent-w", "worker");
    let ticket = f.ticket(&f.admin, "proj", "release-fence", "ready", json!({}));
    let ticket_id = ticket["ticket_id"].as_str().unwrap().to_string();
    let claim = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": ticket_id}),
        )
        .unwrap();
    let first_run = claim["run"]["run_id"].clone();
    let first_attempt = claim["lease"]["attempt"].clone();
    let original = json!({
        "project_id": "proj",
        "ticket_id": ticket_id,
        "expected_attempt": first_attempt,
        "expected_run_id": first_run,
        "final_status": "failed",
        "request_id": "release-fence-001"
    });
    let receipt = f
        .service
        .call_tool(&worker, "release_lease", &original)
        .unwrap();
    assert_eq!(receipt["run_id"], first_run);

    let next = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": ticket_id}),
        )
        .unwrap();
    let next_run = next["run"]["run_id"].clone();
    let next_attempt = next["lease"]["attempt"].clone();
    assert_eq!(next_attempt, 2);

    // Exact replay returns the stored receipt for the original run.
    assert_eq!(
        f.service
            .call_tool(&worker, "release_lease", &original)
            .unwrap(),
        receipt
    );
    // Reusing the same request_id for the new run/attempt is a conflict.
    for (run, attempt) in [(&next_run, &next_attempt), (&first_run, &next_attempt)] {
        let conflict = f
            .service
            .call_tool(
                &worker,
                "release_lease",
                &json!({
                    "project_id": "proj",
                    "ticket_id": ticket_id,
                    "expected_attempt": attempt,
                    "expected_run_id": run,
                    "final_status": "failed",
                    "request_id": "release-fence-001"
                }),
            )
            .unwrap_err();
        assert_eq!((conflict.code.as_str(), conflict.status), ("conflict", 409));
    }

    // The rejected conflicts did not remove the second lease or change its run.
    let db = f.raw_conn();
    let leases: i64 = db
        .query_row(
            "SELECT count(*) FROM leases WHERE project_id='proj' AND ticket_id=?1 AND attempt=2",
            rusqlite::params![ticket_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(leases, 1);
    let run_status: String = db
        .query_row(
            "SELECT status FROM agent_runs WHERE project_id='proj' AND run_id=?1",
            rusqlite::params![next_run.as_str().unwrap()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(run_status, "running");

    f.service
        .call_tool(
            &worker,
            "release_lease",
            &json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "expected_attempt": next_attempt,
                "expected_run_id": next_run,
                "final_status": "completed",
                "request_id": "release-fence-002"
            }),
        )
        .unwrap();
}
