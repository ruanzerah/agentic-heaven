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
            "orch-phase-f-{}-{}",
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

    fn register_project(&self, project_id: &str, extra: Value) -> Value {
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
            .expect("register_project")
    }

    fn token(&self, project_id: &str, worker_id: &str, agent_id: &str, role: &str) -> AuthContext {
        let token = self
            .service
            .issue_worker_token(project_id, worker_id, agent_id, role, "")
            .expect("issue token");
        self.service.authenticate(Some(&token)).expect("auth")
    }

    fn ticket(&self, project_id: &str, title: &str, extra: Value) -> Value {
        let mut payload = json!({
            "type": "feature",
            "title": title,
            "description": "desc",
            "acceptance_criteria": ["works"],
            "depends_on": [],
            "status": "ready"
        });
        if let Some(extra) = extra.as_object() {
            for (k, v) in extra {
                payload[k] = v.clone();
            }
        }
        self.service
            .call_tool(
                &self.admin,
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

fn git_in(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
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
    fs::write(repo.join("base.txt"), "base\n").unwrap();
    git_in(repo, &["add", "."]);
    git_in(repo, &["commit", "-m", "init"]);
}

fn make_branch(repo: &Path, branch: &str, file: &str, content: &str) -> String {
    git_in(repo, &["checkout", "main"]);
    git_in(repo, &["checkout", "-b", branch]);
    fs::write(repo.join(file), content).unwrap();
    git_in(repo, &["add", "."]);
    git_in(repo, &["commit", "-m", branch]);
    let sha = git_in(repo, &["rev-parse", "HEAD"]);
    git_in(repo, &["checkout", "main"]);
    sha
}

fn release_ticket(
    f: &Fixture,
    worker: &AuthContext,
    project_id: &str,
    ticket: &Value,
    claim: &Value,
) {
    f.service
        .call_tool(
            worker,
            "release_lease",
            &json!({
                "project_id": project_id,
                "ticket_id": ticket["ticket_id"],
                "expected_attempt": claim["lease"]["attempt"],
                "expected_run_id": claim["run"]["run_id"]
            }),
        )
        .unwrap();
}

fn prepare_pr_with_review(
    f: &Fixture,
    worker: &AuthContext,
    reviewer: &AuthContext,
    project_id: &str,
    ticket: &Value,
    branch: &str,
    sha: &str,
) -> String {
    let claim = f
        .service
        .call_tool(
            worker,
            "claim_ticket",
            &json!({"project_id": project_id, "ticket_id": ticket["ticket_id"]}),
        )
        .expect("claim");
    let pr = open_pr(
        f,
        worker,
        project_id,
        ticket["ticket_id"].as_str().unwrap(),
        branch,
    );
    release_ticket(f, worker, project_id, ticket, &claim);
    let pr_id = pr["pr_id"].as_str().unwrap().to_string();
    let push = f
        .service
        .push_observed(&f.admin, project_id, &pr_id, sha, "diff", false)
        .unwrap();
    f.service
        .complete_ci(
            &f.admin,
            project_id,
            push["ci_id"].as_str().unwrap(),
            "pass",
            "ok",
        )
        .unwrap();
    let reviewer_id = reviewer.agent_id.clone();
    f.service
        .call_tool(
            reviewer,
            "review_pr",
            &json!({
                "project_id": project_id,
                "pr_id": pr_id,
                "reviewer_id": reviewer_id,
                "decision": "approve",
                "comments": []
            }),
        )
        .expect("review approve");
    pr_id
}

#[test]
fn review_queue_claim_complete_resume_model_decision_and_staleness() {
    let f = Fixture::new();
    f.register_project(
        "proj",
        json!({"ticket_ready_mode": "auto", "human_approval_required": false}),
    );
    let worker = f.token("proj", "w-1", "agent-w", "worker");
    let reviewer = f.token("proj", "r-1", "agent-rev", "reviewer");
    let reviewer2 = f.token("proj", "r-2", "agent-rev2", "reviewer");
    let worker_self = f.token("proj", "w-2", "agent-self", "worker");
    let reviewer_self = f.token("proj", "r-3", "agent-self", "reviewer");

    let t1 = f.ticket("proj", "first", json!({}));
    f.service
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
    // Missing branch: head_sha pending -> no review task yet.
    let none = f
        .service
        .call_tool(
            &f.admin,
            "list_review_tasks",
            &json!({"project_id": "proj", "status": "pending"}),
        )
        .unwrap();
    assert_eq!(none.as_array().unwrap().len(), 0);

    let push1 = f
        .service
        .push_observed(&f.admin, "proj", &pr1_id, "sha1", "diff1", false)
        .unwrap();
    assert_eq!(push1["review_task"]["status"], "pending");
    assert_eq!(push1["review_task"]["head_sha"], "sha1");
    let task1_id = push1["review_task"]["review_task_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(task1_id, "RT-0001");

    // Worker cannot claim a review.
    let err = f
        .service
        .call_tool(&worker, "claim_review", &json!({"project_id": "proj"}))
        .unwrap_err();
    assert_eq!(err.code, "forbidden");

    let claim = f
        .service
        .call_tool(&reviewer, "claim_review", &json!({"project_id": "proj"}))
        .unwrap();
    assert_eq!(claim["claimed"], true);
    assert_eq!(claim["resumed"], false);
    assert_eq!(claim["task"]["review_task_id"], task1_id);
    assert_eq!(claim["task"]["status"], "claimed");
    assert_eq!(claim["task"]["attempt"], 1);
    assert_eq!(claim["task"]["claimed_by"], "agent-rev");
    assert_eq!(claim["head_sha"], "sha1");
    assert_eq!(claim["diff"], "diff1");
    assert_eq!(claim["ticket"]["ticket_id"], t1["ticket_id"]);
    assert!(claim["pr"]["pr_id"].as_str().is_some());
    assert!(claim["model_decision"]["decision_id"].as_i64().is_some());
    assert_eq!(claim["model_decision"]["role"], "reviewer");
    assert_eq!(claim["model_decision"]["model_alias"], "reviewer");
    assert_eq!(claim["model_decision"]["effort"], "high");
    assert!(claim["validations"].is_array());
    assert!(claim["artifacts"].is_array());
    assert!(claim["task"]["run_id"]
        .as_str()
        .unwrap()
        .starts_with("RUN-"));

    // Idempotent resume by the same reviewer; another reviewer cannot steal it.
    let resumed = f
        .service
        .call_tool(&reviewer, "claim_review", &json!({"project_id": "proj"}))
        .unwrap();
    assert_eq!(resumed["claimed"], true);
    assert_eq!(resumed["resumed"], true);
    assert_eq!(resumed["task"]["review_task_id"], task1_id);
    let other = f
        .service
        .call_tool(&reviewer2, "claim_review", &json!({"project_id": "proj"}))
        .unwrap();
    assert_eq!(other["claimed"], false);

    // A PR whose author is the reviewer themself is not eligible for them.
    let t_self = f.ticket("proj", "self", json!({}));
    f.service
        .call_tool(
            &worker_self,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": t_self["ticket_id"]}),
        )
        .unwrap();
    let pr_self = open_pr(
        &f,
        &worker_self,
        "proj",
        t_self["ticket_id"].as_str().unwrap(),
        "feat/self",
    );
    let pr_self_id = pr_self["pr_id"].as_str().unwrap().to_string();
    let push_self = f
        .service
        .push_observed(
            &f.admin,
            "proj",
            &pr_self_id,
            "sha-self",
            "diff-self",
            false,
        )
        .unwrap();
    let task_self_id = push_self["review_task"]["review_task_id"]
        .as_str()
        .unwrap()
        .to_string();
    let self_claim = f
        .service
        .call_tool(
            &reviewer_self,
            "claim_review",
            &json!({"project_id": "proj"}),
        )
        .unwrap();
    assert_eq!(self_claim["claimed"], false);
    let err = f
        .service
        .call_tool(
            &reviewer_self,
            "claim_review",
            &json!({"project_id": "proj", "review_task_id": task_self_id}),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_state");
    let err = f
        .service
        .call_tool(
            &reviewer_self,
            "review_pr",
            &json!({
                "project_id": "proj", "pr_id": pr_self_id,
                "reviewer_id": "agent-self", "decision": "approve", "comments": []
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_state");

    // Reviewer2 claims the task for the self PR; the original reviewer cannot
    // complete someone else's task.
    let claim2 = f
        .service
        .call_tool(&reviewer2, "claim_review", &json!({"project_id": "proj"}))
        .unwrap();
    assert_eq!(claim2["claimed"], true);
    assert_eq!(claim2["task"]["review_task_id"], task_self_id);
    let err = f
        .service
        .call_tool(
            &reviewer,
            "review_pr",
            &json!({
                "project_id": "proj", "pr_id": pr_self_id,
                "reviewer_id": "agent-rev", "decision": "approve", "comments": [],
                "review_task_id": task_self_id
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");

    // Completes task1 via review_pr with review_task_id.
    let review = f
        .service
        .call_tool(
            &reviewer,
            "review_pr",
            &json!({
                "project_id": "proj", "pr_id": pr1_id,
                "reviewer_id": "agent-rev", "decision": "approve", "comments": [],
                "review_task_id": task1_id
            }),
        )
        .unwrap();
    assert_eq!(review["decision"], "approve");
    let tasks = f
        .service
        .call_tool(
            &f.admin,
            "list_review_tasks",
            &json!({"project_id": "proj", "pr_id": pr1_id, "status": "completed"}),
        )
        .unwrap();
    let tasks = tasks.as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["review_task_id"], task1_id);
    assert_eq!(
        tasks[0]["completed_review_id"].as_i64(),
        review["review_id"].as_i64()
    );
    let runs = f
        .service
        .call_tool(
            &f.admin,
            "list_agent_runs",
            &json!({"project_id": "proj", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap();
    assert!(runs
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["role"] == "reviewer" && r["status"] == "completed"));

    // A new push invalidates pending/claimed tasks and creates a new task.
    let push2 = f
        .service
        .push_observed(&f.admin, "proj", &pr1_id, "sha2", "diff2", false)
        .unwrap();
    let task2_id = push2["review_task"]["review_task_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(task2_id, "RT-0003");
    let claim3 = f
        .service
        .call_tool(&reviewer, "claim_review", &json!({"project_id": "proj"}))
        .unwrap();
    assert_eq!(claim3["task"]["review_task_id"], task2_id);
    assert_eq!(claim3["resumed"], false);

    let push3 = f
        .service
        .push_observed(&f.admin, "proj", &pr1_id, "sha3", "diff3", false)
        .unwrap();
    let tasks_stale = f
        .service
        .call_tool(
            &f.admin,
            "list_review_tasks",
            &json!({"project_id": "proj", "pr_id": pr1_id, "status": "stale"}),
        )
        .unwrap();
    assert_eq!(tasks_stale.as_array().unwrap().len(), 1);
    assert_eq!(tasks_stale[0]["review_task_id"], task2_id);
    let err = f
        .service
        .call_tool(
            &reviewer,
            "claim_review",
            &json!({"project_id": "proj", "review_task_id": task2_id}),
        )
        .unwrap_err();
    assert_eq!(err.code, "stale");
    let err = f
        .service
        .call_tool(
            &reviewer,
            "review_pr",
            &json!({
                "project_id": "proj", "pr_id": pr1_id,
                "reviewer_id": "agent-rev", "decision": "approve", "comments": [],
                "review_task_id": task2_id
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "stale");
    let task3_id = push3["review_task"]["review_task_id"]
        .as_str()
        .unwrap()
        .to_string();

    // release pending -> claimable again, with a new attempt/decision.
    let claim4 = f
        .service
        .call_tool(&reviewer, "claim_review", &json!({"project_id": "proj"}))
        .unwrap();
    assert_eq!(claim4["task"]["review_task_id"], task3_id);
    assert_eq!(claim4["task"]["attempt"], 1);
    let released = f
        .service
        .call_tool(
            &reviewer,
            "release_review",
            &json!({
                "project_id": "proj", "review_task_id": task3_id,
                "status": "pending", "reason": "retry"
            }),
        )
        .unwrap();
    assert_eq!(released["status"], "pending");
    assert_eq!(released["claimed_by"], "");
    let claim5 = f
        .service
        .call_tool(&reviewer, "claim_review", &json!({"project_id": "proj"}))
        .unwrap();
    assert_eq!(claim5["task"]["review_task_id"], task3_id);
    assert_eq!(claim5["task"]["attempt"], 2);
    assert_eq!(claim5["model_decision"]["model_alias"], "reviewer-deep");
    assert_eq!(claim5["model_decision"]["effort"], "high");

    // Reviewer model decisions registered.
    let decisions = f
        .service
        .call_tool(
            &f.admin,
            "list_decisions",
            &json!({"project_id": "proj", "role": "reviewer"}),
        )
        .unwrap();
    let decisions = decisions.as_array().unwrap();
    assert!(decisions.len() >= 3);
    assert!(decisions
        .iter()
        .all(|d| d["role"] == "reviewer" && d["effort"] == "high"));
    // An explicit failure ends the task as failed.
    let failed = f
        .service
        .call_tool(
            &reviewer,
            "release_review",
            &json!({
                "project_id": "proj", "review_task_id": task3_id,
                "status": "failed", "reason": "model-error"
            }),
        )
        .unwrap();
    assert_eq!(failed["status"], "failed");
}

#[test]
fn merge_queue_default_off_manual_sequential_merge() {
    let f = Fixture::new();
    let project = f.register_project(
        "gitproj",
        json!({"ticket_ready_mode": "auto", "human_approval_required": false}),
    );
    assert_eq!(project["auto_merge"], false);
    let repo = f.tmp.join("gitproj");
    init_git_project(&repo);
    let sha1 = make_branch(&repo, "feat/t1", "a.txt", "one\n");
    let sha2 = make_branch(&repo, "feat/t2", "b.txt", "two\n");

    let worker = f.token("gitproj", "w-1", "agent-w", "worker");
    let reviewer = f.token("gitproj", "r-1", "agent-rev", "reviewer");
    let t1 = f.ticket("gitproj", "one", json!({}));
    let t2 = f.ticket("gitproj", "two", json!({}));
    let pr1_id = prepare_pr_with_review(&f, &worker, &reviewer, "gitproj", &t1, "feat/t1", &sha1);
    let pr2_id = prepare_pr_with_review(&f, &worker, &reviewer, "gitproj", &t2, "feat/t2", &sha2);

    // Without auto_merge there is no automatic entry; explicit state remains.
    let queue = f
        .service
        .call_tool(
            &f.admin,
            "list_merge_queue",
            &json!({"project_id": "gitproj"}),
        )
        .unwrap();
    assert_eq!(queue.as_array().unwrap().len(), 0);

    // Worker cannot enqueue/process.
    let err = f
        .service
        .call_tool(
            &worker,
            "enqueue_merge",
            &json!({"project_id": "gitproj", "pr_id": pr1_id}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let err = f
        .service
        .call_tool(
            &worker,
            "process_merge_queue",
            &json!({"project_id": "gitproj"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");

    let e1 = f
        .service
        .call_tool(
            &f.admin,
            "enqueue_merge",
            &json!({"project_id": "gitproj", "pr_id": pr1_id}),
        )
        .unwrap();
    assert_eq!(e1["created"], true);
    assert_eq!(e1["entry"]["status"], "queued");
    assert_eq!(e1["entry"]["head_sha"], sha1);
    assert_eq!(e1["entry"]["queue_id"], 1);
    let dup = f
        .service
        .call_tool(
            &f.admin,
            "enqueue_merge",
            &json!({"project_id": "gitproj", "pr_id": pr1_id}),
        )
        .unwrap();
    assert_eq!(dup["created"], false);
    assert_eq!(dup["existing"], true);
    assert_eq!(dup["entry"]["queue_id"], 1);
    let e2 = f
        .service
        .call_tool(
            &f.admin,
            "enqueue_merge",
            &json!({"project_id": "gitproj", "pr_id": pr2_id}),
        )
        .unwrap();
    assert_eq!(e2["entry"]["queue_id"], 2);

    let processed = f
        .service
        .call_tool(
            &f.admin,
            "process_merge_queue",
            &json!({"project_id": "gitproj"}),
        )
        .unwrap();
    let actions = processed["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0]["queue_id"], 1);
    assert_eq!(actions[0]["status"], "merged");
    assert_eq!(actions[1]["queue_id"], 2);
    assert_eq!(actions[1]["status"], "merged");
    let queue = f
        .service
        .call_tool(
            &f.admin,
            "list_merge_queue",
            &json!({"project_id": "gitproj"}),
        )
        .unwrap();
    let queue = queue.as_array().unwrap();
    assert_eq!(queue.len(), 2);
    assert!(queue.iter().all(|e| e["status"] == "merged"));
    assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "one\n");
    assert_eq!(fs::read_to_string(repo.join("b.txt")).unwrap(), "two\n");
    let tickets = f
        .service
        .call_tool(
            &f.admin,
            "get_tickets",
            &json!({"project_id": "gitproj", "filter": {"id": t1["ticket_id"]}}),
        )
        .unwrap();
    assert_eq!(tickets[0]["status"], "done");
}

#[test]
fn merge_queue_auto_enqueue_tick_invalidation_and_gate_recheck() {
    let f = Fixture::new();
    let project = f.register_project(
        "gitproj",
        json!({
            "ticket_ready_mode": "auto",
            "human_approval_required": false,
            "auto_merge": true
        }),
    );
    assert_eq!(project["auto_merge"], true);
    let repo = f.tmp.join("gitproj");
    init_git_project(&repo);
    let sha1 = make_branch(&repo, "feat/t1", "a.txt", "one\n");
    let sha2 = make_branch(&repo, "feat/t2", "b.txt", "two\n");
    let sha3 = make_branch(&repo, "feat/t3", "c.txt", "three\n");
    let sha4 = make_branch(&repo, "feat/t4", "d.txt", "four\n");

    let worker = f.token("gitproj", "w-1", "agent-w", "worker");
    let reviewer = f.token("gitproj", "r-1", "agent-rev", "reviewer");

    // PR1: auto-enqueue on review approve and auto-process on tick.
    let t1 = f.ticket("gitproj", "one", json!({}));
    let claim1 = f
        .service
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
    let push = f
        .service
        .push_observed(&f.admin, "gitproj", &pr1_id, &sha1, "diff", false)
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
    let review = f
        .service
        .call_tool(
            &reviewer,
            "review_pr",
            &json!({
                "project_id": "gitproj", "pr_id": pr1_id,
                "reviewer_id": "agent-rev", "decision": "approve", "comments": []
            }),
        )
        .unwrap();
    assert_eq!(review["merge_queue"]["status"], "queued");
    assert_eq!(review["merge_queue"]["head_sha"], sha1);
    let tick = f.service.tick(&f.admin, "gitproj", Some(30)).unwrap();
    assert!(tick["actions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["action"] == "merge_queue" && a["status"] == "merged"));
    assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "one\n");

    // PR2: automatically enqueued, a new push makes the entry stale.
    release_ticket(&f, &worker, "gitproj", &t1, &claim1);
    let t2 = f.ticket("gitproj", "two", json!({}));
    let claim2 = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "gitproj", "ticket_id": t2["ticket_id"]}),
        )
        .unwrap();
    let pr2 = open_pr(
        &f,
        &worker,
        "gitproj",
        t2["ticket_id"].as_str().unwrap(),
        "feat/t2",
    );
    let pr2_id = pr2["pr_id"].as_str().unwrap().to_string();
    release_ticket(&f, &worker, "gitproj", &t2, &claim2);
    let push2 = f
        .service
        .push_observed(&f.admin, "gitproj", &pr2_id, &sha2, "diff", false)
        .unwrap();
    f.service
        .complete_ci(
            &f.admin,
            "gitproj",
            push2["ci_id"].as_str().unwrap(),
            "pass",
            "ok",
        )
        .unwrap();
    let review2 = f
        .service
        .call_tool(
            &reviewer,
            "review_pr",
            &json!({
                "project_id": "gitproj", "pr_id": pr2_id,
                "reviewer_id": "agent-rev", "decision": "approve", "comments": []
            }),
        )
        .unwrap();
    assert_eq!(review2["merge_queue"]["status"], "queued");
    f.service
        .push_observed(&f.admin, "gitproj", &pr2_id, &sha4, "diff-new", false)
        .unwrap();
    let queue2 = f
        .service
        .call_tool(
            &f.admin,
            "list_merge_queue",
            &json!({"project_id": "gitproj", "pr_id": pr2_id}),
        )
        .unwrap();
    assert_eq!(queue2[0]["status"], "stale");
    assert_eq!(queue2[0]["reason"], "head_changed");

    // PR3 enqueued but with a broken gate (CI altered) -> blocked, and the
    // following PR4 is still processed and merged.
    let t3 = f.ticket("gitproj", "three", json!({}));
    let t4 = f.ticket("gitproj", "four", json!({}));
    let pr3_id = prepare_pr_with_review(&f, &worker, &reviewer, "gitproj", &t3, "feat/t3", &sha3);
    let pr4_id = prepare_pr_with_review(&f, &worker, &reviewer, "gitproj", &t4, "feat/t4", &sha4);
    let queue3 = f
        .service
        .call_tool(
            &f.admin,
            "list_merge_queue",
            &json!({"project_id": "gitproj", "pr_id": pr3_id}),
        )
        .unwrap();
    assert_eq!(queue3[0]["status"], "queued");
    let queue4 = f
        .service
        .call_tool(
            &f.admin,
            "list_merge_queue",
            &json!({"project_id": "gitproj", "pr_id": pr4_id}),
        )
        .unwrap();
    assert_eq!(queue4[0]["status"], "queued");
    {
        let conn = f.raw_conn();
        conn.execute(
            "UPDATE prs SET ci_status = 'fail' WHERE project_id = 'gitproj' AND pr_id = ?1",
            rusqlite::params![pr3_id],
        )
        .unwrap();
    }
    let processed = f
        .service
        .call_tool(
            &f.admin,
            "process_merge_queue",
            &json!({"project_id": "gitproj"}),
        )
        .unwrap();
    let actions = processed["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0]["pr_id"], pr3_id);
    assert_eq!(actions[0]["status"], "blocked");
    assert_eq!(actions[0]["reason"], "ci_pending");
    assert_eq!(actions[1]["pr_id"], pr4_id);
    assert_eq!(actions[1]["status"], "merged");
    assert_eq!(fs::read_to_string(repo.join("c.txt")).is_err(), true);
    assert_eq!(fs::read_to_string(repo.join("d.txt")).unwrap(), "four\n");
}

#[test]
fn auto_merge_enqueues_after_human_approval_and_validation() {
    let f = Fixture::new();
    f.register_project(
        "gitproj",
        json!({
            "ticket_ready_mode": "auto",
            "human_approval_required": true,
            "validation_config": {"required": true, "phases": [{"name": "build", "kind": "build", "cmd": "true"}]},
            "auto_merge": true
        }),
    );
    let repo = f.tmp.join("gitproj");
    init_git_project(&repo);
    let sha = make_branch(&repo, "feat/v1", "v.txt", "v\n");
    let worker = f.token("gitproj", "w-1", "agent-w", "worker");
    let reviewer = f.token("gitproj", "r-1", "agent-rev", "reviewer");
    let t = f.ticket("gitproj", "validated", json!({}));
    let pr_id = prepare_pr_with_review(&f, &worker, &reviewer, "gitproj", &t, "feat/v1", &sha);

    // Review approved, but human/validation gates pending: no entry yet.
    let queue = f
        .service
        .call_tool(
            &f.admin,
            "list_merge_queue",
            &json!({"project_id": "gitproj"}),
        )
        .unwrap();
    assert_eq!(queue.as_array().unwrap().len(), 0);

    let ap = f
        .service
        .call_tool(
            &f.admin,
            "request_approval",
            &json!({"project_id": "gitproj", "pr_id": pr_id}),
        )
        .unwrap();
    let ap_id = ap["approval_id"].as_str().unwrap().to_string();
    let batch = f
        .service
        .call_tool(
            &f.admin,
            "decide_approval",
            &json!({
                "project_id": "gitproj", "approval_ids": [ap_id],
                "decision": "approve"
            }),
        )
        .unwrap();
    // Required validation still missing -> still not enqueued.
    assert!(batch["results"][0].get("merge_queue").is_none());

    let val = f
        .service
        .call_tool(
            &f.admin,
            "request_validation",
            &json!({"project_id": "gitproj", "pr_id": pr_id}),
        )
        .unwrap();
    let val_id = val["validation_id"].as_str().unwrap().to_string();
    let validator = f.token("gitproj", "val-1", "agent-val", "validator");
    let claim = f
        .service
        .call_tool(
            &validator,
            "claim_validation",
            &json!({"project_id": "gitproj"}),
        )
        .unwrap();
    assert_eq!(claim["validation"]["validation_id"], val_id);
    // Still pending/running: gate blocks enqueuing.
    let record = f
        .service
        .call_tool(
            &validator,
            "record_validation",
            &json!({
                "project_id": "gitproj", "validation_id": val_id,
                "status": "pass", "phases": [], "summary": "ok"
            }),
        )
        .unwrap();
    assert_eq!(record["status"], "pass");
    assert_eq!(record["merge_queue"]["status"], "queued");
    let processed = f
        .service
        .call_tool(
            &f.admin,
            "process_merge_queue",
            &json!({"project_id": "gitproj"}),
        )
        .unwrap();
    assert_eq!(processed["actions"][0]["status"], "merged");
}

#[test]
fn merge_queue_recovers_expired_processing_entries() {
    let f = Fixture::new();
    f.register_project(
        "gitproj",
        json!({"ticket_ready_mode": "auto", "human_approval_required": false}),
    );
    let repo = f.tmp.join("gitproj");
    init_git_project(&repo);
    let sha1 = make_branch(&repo, "feat/t1", "a.txt", "one\n");
    let sha2 = make_branch(&repo, "feat/t2", "b.txt", "two\n");
    let worker = f.token("gitproj", "w-1", "agent-w", "worker");
    let reviewer = f.token("gitproj", "r-1", "agent-rev", "reviewer");
    let t1 = f.ticket("gitproj", "one", json!({}));
    let t2 = f.ticket("gitproj", "two", json!({}));
    let pr1_id = prepare_pr_with_review(&f, &worker, &reviewer, "gitproj", &t1, "feat/t1", &sha1);
    let pr2_id = prepare_pr_with_review(&f, &worker, &reviewer, "gitproj", &t2, "feat/t2", &sha2);
    let e1 = f
        .service
        .call_tool(
            &f.admin,
            "enqueue_merge",
            &json!({"project_id": "gitproj", "pr_id": pr1_id}),
        )
        .unwrap();
    let q1 = e1["entry"]["queue_id"].as_i64().unwrap();
    let e2 = f
        .service
        .call_tool(
            &f.admin,
            "enqueue_merge",
            &json!({"project_id": "gitproj", "pr_id": pr2_id}),
        )
        .unwrap();
    let q2 = e2["entry"]["queue_id"].as_i64().unwrap();

    // Simulates a crash after marking processing: a recent lease has not expired yet.
    {
        let conn = f.raw_conn();
        conn.execute(
            "UPDATE merge_queue SET status = 'processing', started_at = ?1 \
             WHERE project_id = 'gitproj' AND queue_id = ?2",
            rusqlite::params![orchestrator::util::now_utc(), q1],
        )
        .unwrap();
    }
    let processed = f
        .service
        .call_tool(
            &f.admin,
            "process_merge_queue",
            &json!({"project_id": "gitproj"}),
        )
        .unwrap();
    assert_eq!(processed["processed"], 0);
    let queue = f
        .service
        .call_tool(
            &f.admin,
            "list_merge_queue",
            &json!({"project_id": "gitproj"}),
        )
        .unwrap();
    assert_eq!(queue[0]["status"], "processing");

    // Lease expired: process_merge_queue recovers the entry and completes the merge.
    {
        let conn = f.raw_conn();
        conn.execute(
            "UPDATE merge_queue SET started_at = '2000-01-01T00:00:00Z' \
             WHERE project_id = 'gitproj' AND queue_id = ?1",
            rusqlite::params![q1],
        )
        .unwrap();
    }
    let processed = f
        .service
        .call_tool(
            &f.admin,
            "process_merge_queue",
            &json!({"project_id": "gitproj"}),
        )
        .unwrap();
    let actions = processed["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0]["queue_id"], q1);
    assert_eq!(actions[0]["status"], "merged");
    assert_eq!(actions[1]["queue_id"], q2);
    assert_eq!(actions[1]["status"], "merged");
    assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "one\n");
    assert_eq!(fs::read_to_string(repo.join("b.txt")).unwrap(), "two\n");

    // enqueue_merge only observes the existing processing entry (does not recover
    // outside the lock); process_merge_queue recovers and completes the merge.
    let sha3 = make_branch(&repo, "feat/t3", "c.txt", "three\n");
    let t3 = f.ticket("gitproj", "three", json!({}));
    let pr3_id = prepare_pr_with_review(&f, &worker, &reviewer, "gitproj", &t3, "feat/t3", &sha3);
    let e3 = f
        .service
        .call_tool(
            &f.admin,
            "enqueue_merge",
            &json!({"project_id": "gitproj", "pr_id": pr3_id}),
        )
        .unwrap();
    let q3 = e3["entry"]["queue_id"].as_i64().unwrap();
    {
        let conn = f.raw_conn();
        conn.execute(
            "UPDATE merge_queue SET status = 'processing', started_at = '2000-01-01T00:00:00Z' \
             WHERE project_id = 'gitproj' AND queue_id = ?1",
            rusqlite::params![q3],
        )
        .unwrap();
    }
    let existing = f
        .service
        .call_tool(
            &f.admin,
            "enqueue_merge",
            &json!({"project_id": "gitproj", "pr_id": pr3_id}),
        )
        .unwrap();
    assert_eq!(existing["created"], false);
    assert_eq!(existing["existing"], true);
    assert_eq!(existing["entry"]["queue_id"], q3);
    assert_eq!(existing["entry"]["status"], "processing");
    let processed = f
        .service
        .call_tool(
            &f.admin,
            "process_merge_queue",
            &json!({"project_id": "gitproj"}),
        )
        .unwrap();
    assert_eq!(processed["actions"][0]["status"], "merged");
    assert_eq!(fs::read_to_string(repo.join("c.txt")).unwrap(), "three\n");
}

#[test]
fn merge_queue_finalize_requires_claim_ownership() {
    let f = Fixture::new();
    f.register_project(
        "gitproj",
        json!({"ticket_ready_mode": "auto", "human_approval_required": false}),
    );
    let repo = f.tmp.join("gitproj");
    init_git_project(&repo);
    let sha = make_branch(&repo, "feat/t1", "a.txt", "one\n");
    let worker = f.token("gitproj", "w-1", "agent-w", "worker");
    let reviewer = f.token("gitproj", "r-1", "agent-rev", "reviewer");
    let t1 = f.ticket("gitproj", "one", json!({}));
    let pr_id = prepare_pr_with_review(&f, &worker, &reviewer, "gitproj", &t1, "feat/t1", &sha);
    let enq = f
        .service
        .call_tool(
            &f.admin,
            "enqueue_merge",
            &json!({"project_id": "gitproj", "pr_id": pr_id}),
        )
        .unwrap();
    let qid = enq["entry"]["queue_id"].as_i64().unwrap();

    // Hook holds the merge until the test simulates loss of ownership (a different
    // claim_token owner) before finalization.
    let sentinel = f.tmp.join("release-merge");
    let started = f.tmp.join("merge-started");
    let hook = repo.join(".git/hooks/post-merge");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\ntouch \"{}\"\ni=0\nwhile [ ! -f \"{}\" ] && [ $i -lt 1000 ]; do sleep 0.05; i=$((i+1)); done\n",
            started.to_string_lossy(),
            sentinel.to_string_lossy()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let result = std::thread::scope(|scope| {
        let handle = scope.spawn(|| {
            f.service.call_tool(
                &f.admin,
                "process_merge_queue",
                &json!({"project_id": "gitproj"}),
            )
        });
        // Waits for the entry to be claimed (processing) and the merge to reach the
        // post-merge hook; only then swaps the claim_token owner, simulating
        // loss of ownership after the git effect has already started.
        let mut claimed = false;
        for _ in 0..500 {
            let conn = f.raw_conn();
            let status: Option<String> = conn
                .query_row(
                    "SELECT status FROM merge_queue WHERE project_id = 'gitproj' AND queue_id = ?1",
                    rusqlite::params![qid],
                    |r| r.get(0),
                )
                .ok();
            if status.as_deref() == Some("processing") {
                claimed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(claimed, "entry did not enter processing");
        for _ in 0..500 {
            if started.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            started.exists(),
            "merge did not reach the post-merge hook before the ownership swap"
        );
        {
            let conn = f.raw_conn();
            conn.execute(
                "UPDATE merge_queue SET claim_token = 'hijacked' WHERE project_id = 'gitproj' AND queue_id = ?1",
                rusqlite::params![qid],
            )
            .unwrap();
        }
        fs::write(&sentinel, "go").unwrap();
        let outcome = handle.join().unwrap();
        outcome
    });
    let err = result.expect_err("finalization without ownership should fail");
    assert_eq!(err.code, "claim_lost");
    let conn = f.raw_conn();
    let (status, token): (String, String) = conn
        .query_row(
            "SELECT status, claim_token FROM merge_queue WHERE project_id = 'gitproj' AND queue_id = ?1",
            rusqlite::params![qid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "processing");
    assert_eq!(token, "hijacked");
}

#[test]
fn merge_queue_file_lock_fences_active_processing_after_lease_expiry() {
    let f = Fixture::new();
    f.register_project(
        "gitproj",
        json!({"ticket_ready_mode": "auto", "human_approval_required": false}),
    );
    let repo = f.tmp.join("gitproj");
    init_git_project(&repo);
    let sha = make_branch(&repo, "feat/t1", "a.txt", "one\n");
    let worker = f.token("gitproj", "w-1", "agent-w", "worker");
    let reviewer = f.token("gitproj", "r-1", "agent-rev", "reviewer");
    let t1 = f.ticket("gitproj", "one", json!({}));
    let pr_id = prepare_pr_with_review(&f, &worker, &reviewer, "gitproj", &t1, "feat/t1", &sha);
    let enq = f
        .service
        .call_tool(
            &f.admin,
            "enqueue_merge",
            &json!({"project_id": "gitproj", "pr_id": pr_id}),
        )
        .unwrap();
    let qid = enq["entry"]["queue_id"].as_i64().unwrap();

    let sentinel = f.tmp.join("release-merge");
    let hook = repo.join(".git/hooks/post-merge");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\ni=0\nwhile [ ! -f \"{}\" ] && [ $i -lt 1000 ]; do sleep 0.05; i=$((i+1)); done\n",
            sentinel.to_string_lossy()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }

    std::thread::scope(|scope| {
        let handle = scope.spawn(|| {
            f.service.call_tool(
                &f.admin,
                "process_merge_queue",
                &json!({"project_id": "gitproj"}),
            )
        });
        let mut processing = false;
        for _ in 0..500 {
            let conn = f.raw_conn();
            let row: Option<String> = conn
                .query_row(
                    "SELECT status FROM merge_queue WHERE project_id = 'gitproj' AND queue_id = ?1",
                    rusqlite::params![qid],
                    |r| r.get(0),
                )
                .ok();
            if row.as_deref() == Some("processing") {
                processing = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(processing, "entry did not enter processing");
        // Simulates an expired lease while the merge is still active and tries to
        // process again; the exclusive flock must prevent recovery/claim.
        {
            let conn = f.raw_conn();
            conn.execute(
                "UPDATE merge_queue SET started_at = '2000-01-01T00:00:00Z' \
                 WHERE project_id = 'gitproj' AND queue_id = ?1",
                rusqlite::params![qid],
            )
            .unwrap();
        }
        let concurrent = f
            .service
            .call_tool(
                &f.admin,
                "process_merge_queue",
                &json!({"project_id": "gitproj"}),
            )
            .unwrap();
        assert_eq!(concurrent["processed"], 0);
        {
            let conn = f.raw_conn();
            let status: String = conn
                .query_row(
                    "SELECT status FROM merge_queue WHERE project_id = 'gitproj' AND queue_id = ?1",
                    rusqlite::params![qid],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status, "processing");
        }
        fs::write(&sentinel, "go").unwrap();
        let outcome = handle.join().unwrap().unwrap();
        assert_eq!(outcome["actions"][0]["status"], "merged");
    });
    let queue = f
        .service
        .call_tool(
            &f.admin,
            "list_merge_queue",
            &json!({"project_id": "gitproj"}),
        )
        .unwrap();
    assert_eq!(queue[0]["status"], "merged");
    assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "one\n");
}

#[test]
fn manual_merge_pr_git_serializes_with_merge_queue_lock() {
    let f = Fixture::new();
    f.register_project(
        "gitproj",
        json!({"ticket_ready_mode": "auto", "human_approval_required": false}),
    );
    let repo = f.tmp.join("gitproj");
    init_git_project(&repo);
    let sha = make_branch(&repo, "feat/t1", "a.txt", "one\n");
    let worker = f.token("gitproj", "w-1", "agent-w", "worker");
    let reviewer = f.token("gitproj", "r-1", "agent-rev", "reviewer");
    let t1 = f.ticket("gitproj", "one", json!({}));
    let pr_id = prepare_pr_with_review(&f, &worker, &reviewer, "gitproj", &t1, "feat/t1", &sha);
    f.service
        .call_tool(
            &f.admin,
            "enqueue_merge",
            &json!({"project_id": "gitproj", "pr_id": pr_id}),
        )
        .unwrap();

    let sentinel = f.tmp.join("release-merge");
    let hook = repo.join(".git/hooks/post-merge");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\ni=0\nwhile [ ! -f \"{}\" ] && [ $i -lt 1000 ]; do sleep 0.05; i=$((i+1)); done\n",
            sentinel.to_string_lossy()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let service = &f.service;
    let admin = &f.admin;
    std::thread::scope(|scope| {
        let queue_handle = scope.spawn(move || {
            service.call_tool(
                admin,
                "process_merge_queue",
                &json!({"project_id": "gitproj"}),
            )
        });
        let mut processing = false;
        for _ in 0..500 {
            let conn = f.raw_conn();
            let status: Option<String> = conn
                .query_row(
                    "SELECT status FROM merge_queue WHERE project_id = 'gitproj' AND pr_id = ?1",
                    rusqlite::params![pr_id],
                    |r| r.get(0),
                )
                .ok();
            if status.as_deref() == Some("processing") {
                processing = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(processing, "entry did not enter processing");
        // Gives the merge time to reach the hook and then tries the manual merge.
        std::thread::sleep(std::time::Duration::from_millis(100));
        let (tx, rx) = std::sync::mpsc::channel();
        let manual_handle = scope.spawn(move || {
            let res = service.merge_pr_git(admin, "gitproj", &pr_id);
            let _ = tx.send(res.is_err());
            res
        });
        // While the queue merge is active, the manual merge waits on the lock.
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "manual merge should not complete while the queue is processing"
        );
        fs::write(&sentinel, "go").unwrap();
        let queue_out = queue_handle.join().unwrap().unwrap();
        assert_eq!(queue_out["actions"][0]["status"], "merged");
        let manual_err = manual_handle
            .join()
            .unwrap()
            .expect_err("late manual merge should fail with the PR already merged");
        assert_eq!(manual_err.code, "invalid_state");
    });
    let queue = f
        .service
        .call_tool(
            &f.admin,
            "list_merge_queue",
            &json!({"project_id": "gitproj"}),
        )
        .unwrap();
    assert_eq!(queue[0]["status"], "merged");
    assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "one\n");
    let log = git_in(&repo, &["log", "--oneline", "--merges"]);
    assert!(log.contains("feat/t1"), "merge commit missing: {log}");
}
