use orchestrator::errors::OrchestratorError;
use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::util::random_hex;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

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
            "orch-phase-u4e-two-project-{}-{}",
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

    fn call(&self, ctx: &AuthContext, tool: &str, args: &Value) -> Value {
        self.service.call_tool(ctx, tool, args).unwrap()
    }

    fn err(&self, ctx: &AuthContext, tool: &str, args: &Value) -> OrchestratorError {
        self.service
            .call_tool(ctx, tool, args)
            .expect_err("expected error")
    }

    fn register(&self, project_id: &str, extra: Value) -> Value {
        let repo = self.tmp.join(project_id);
        fs::create_dir_all(&repo).unwrap();
        let mut args = json!({
            "project_id": project_id,
            "repo_path": repo.to_string_lossy(),
            "ci_config": {"cmd": "true"},
            "smoke_test_cmd": "true",
            "required_approvals": 1,
            "human_approval_required": false
        });
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        self.call(&self.admin, "register_project", &args)
    }

    fn token(&self, project_id: &str, worker_id: &str, agent_id: &str, role: &str) -> AuthContext {
        let token = self
            .service
            .issue_worker_token(project_id, worker_id, agent_id, role, "")
            .expect("issue token");
        self.service.authenticate(Some(&token)).expect("auth")
    }

    fn ticket(&self, project_id: &str, title: &str, status: &str) -> String {
        let ticket = self.call(
            &self.admin,
            "create_ticket",
            &json!({
                "project_id": project_id,
                "payload": {
                    "type": "feature",
                    "title": title,
                    "description": "desc",
                    "acceptance_criteria": ["works"],
                    "depends_on": [],
                    "status": "backlog"
                }
            }),
        );
        let ticket_id = ticket["ticket_id"].as_str().unwrap().to_string();
        if status != "backlog" {
            self.call(
                &self.admin,
                "update_ticket_status",
                &json!({
                    "project_id": project_id,
                    "ticket_id": ticket_id,
                    "status": status
                }),
            );
        }
        ticket_id
    }
}

fn assert_cross_project(err: OrchestratorError, label: &str) {
    assert_eq!(err.code, "cross_project", "{label}: {err:?}");
    assert_eq!(err.status, 403, "{label}: {err:?}");
}

fn assert_error(err: OrchestratorError, code: &str, status: u16, label: &str) {
    assert_eq!(err.code, code, "{label}: {err:?}");
    assert_eq!(err.status, status, "{label}: {err:?}");
}

#[test]
fn two_projects_switch_and_keep_resources_and_mutations_project_scoped() {
    let f = Fixture::new();
    f.register(
        "alpha",
        json!({"ci_config": {"cmd": "alpha-ci"}, "smoke_test_cmd": "alpha-smoke"}),
    );
    f.register(
        "beta",
        json!({
            "ci_config": {"cmd": "beta-ci"},
            "smoke_test_cmd": "beta-smoke",
            "ticket_ready_mode": "auto"
        }),
    );

    // Configuration updates stay local to the selected project.
    let updated = f.call(
        &f.admin,
        "update_project",
        &json!({"project_id": "beta", "smoke_test_cmd": "beta-smoke-2"}),
    );
    assert_eq!(updated["smoke_test_cmd"], "beta-smoke-2");
    assert_eq!(
        f.call(&f.admin, "get_project", &json!({"project_id": "alpha"}))["smoke_test_cmd"],
        "alpha-smoke"
    );
    let active = f.call(&f.admin, "list_projects", &json!({"status": "active"}));
    let ids: Vec<&str> = active
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["project_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["alpha", "beta"]);

    // Equal ticket IDs are deliberately used in both projects.
    let alpha_ticket = f.ticket("alpha", "alpha ticket", "ready");
    let beta_ticket = f.ticket("beta", "beta ticket", "ready");
    assert_eq!(alpha_ticket, beta_ticket);

    let worker_a = f.token("alpha", "worker-1", "agent-1", "worker");
    let worker_b = f.token("beta", "worker-1", "agent-1", "worker");
    let pm_a = f.token("alpha", "pm-1", "pm-agent", "pm");
    let pm_b = f.token("beta", "pm-1", "pm-agent", "pm");
    assert_eq!(worker_a.project_id.as_deref(), Some("alpha"));
    assert_eq!(worker_b.project_id.as_deref(), Some("beta"));

    // Wrong-project worker attempts are rejected before touching the foreign project.
    for (tool, args) in [
        ("get_tickets", json!({"project_id": "beta"})),
        (
            "claim_ticket",
            json!({"project_id": "beta", "ticket_id": beta_ticket}),
        ),
        (
            "renew_lease",
            json!({"project_id": "beta", "ticket_id": beta_ticket}),
        ),
        (
            "release_lease",
            json!({"project_id": "beta", "ticket_id": beta_ticket}),
        ),
        (
            "post_chat",
            json!({"project_id": "beta", "sender": "agent-1", "message": "foreign"}),
        ),
    ] {
        assert_cross_project(f.err(&worker_a, tool, &args), tool);
    }
    for (tool, args) in [
        (
            "create_ticket",
            json!({
                "project_id": "beta",
                "payload": {
                    "type": "feature", "title": "foreign", "description": "d",
                    "acceptance_criteria": ["x"], "depends_on": [], "status": "backlog"
                }
            }),
        ),
        (
            "update_ticket",
            json!({
                "project_id": "beta", "ticket_id": beta_ticket,
                "changes": {"title": "foreign edit"}
            }),
        ),
        (
            "update_ticket_status",
            json!({"project_id": "beta", "ticket_id": beta_ticket, "status": "blocked"}),
        ),
        (
            "post_chat",
            json!({"project_id": "beta", "sender": "pm", "message": "foreign"}),
        ),
    ] {
        assert_cross_project(f.err(&pm_a, tool, &args), tool);
    }

    // Simulate switching the single active project to alpha and claiming there.
    let claim_a = f.call(
        &worker_a,
        "claim_ticket",
        &json!({
            "project_id": "alpha",
            "ticket_id": alpha_ticket,
            "durable_task_id": "alpha-job-1"
        }),
    );
    for field in ["ticket", "lease", "run"] {
        assert_eq!(claim_a[field]["project_id"], "alpha", "{field}");
        assert_eq!(claim_a[field]["ticket_id"], alpha_ticket, "{field}");
    }
    assert_eq!(claim_a["lease"]["durable_task_id"], "alpha-job-1");
    assert_eq!(claim_a["run"]["durable_task_id"], "alpha-job-1");
    assert_eq!(claim_a["run"]["attempt"], 1);
    let run_a = claim_a["run"]["run_id"].clone();
    let msg_a = f.call(
        &worker_a,
        "post_chat",
        &json!({
            "project_id": "alpha",
            "sender": "agent-1",
            "message": "alpha only",
            "expected_run_id": run_a
        }),
    );
    assert_eq!(msg_a["project_id"], "alpha");
    assert!(f
        .call(&f.admin, "read_chat", &json!({"project_id": "beta"}))
        .as_array()
        .unwrap()
        .is_empty());

    // PM mutations in alpha do not leak into beta.
    let alpha_extra = f.call(
        &pm_a,
        "create_ticket",
        &json!({
            "project_id": "alpha",
            "payload": {
                "type": "feature", "title": "alpha extra", "description": "d",
                "acceptance_criteria": ["x"], "depends_on": [], "status": "backlog"
            }
        }),
    );
    assert_eq!(alpha_extra["project_id"], "alpha");
    let beta_tickets = f.call(&pm_b, "get_tickets", &json!({"project_id": "beta"}));
    let beta_titles: Vec<&str> = beta_tickets
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["title"].as_str().unwrap())
        .collect();
    assert_eq!(beta_titles, vec!["beta ticket"]);
    let alpha_titles: Vec<String> = f
        .call(&pm_a, "get_tickets", &json!({"project_id": "alpha"}))
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["title"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(alpha_titles, vec!["alpha ticket", "alpha extra"]);

    let release_args_a = json!({
        "project_id": "alpha",
        "ticket_id": alpha_ticket,
        "expected_run_id": run_a,
        "expected_attempt": 1,
        "final_status": "completed",
        "request_id": "release-alpha-001"
    });
    let released_a = f.call(&worker_a, "release_lease", &release_args_a);
    assert_eq!(released_a["project_id"], "alpha");
    assert_eq!(released_a["released"], true);
    assert_eq!(
        f.call(&worker_a, "release_lease", &release_args_a),
        released_a
    );
    assert_error(
        f.err(
            &worker_a,
            "renew_lease",
            &json!({
                "project_id": "alpha", "ticket_id": alpha_ticket,
                "expected_run_id": run_a, "expected_attempt": 1
            }),
        ),
        "not_found",
        404,
        "stale alpha lease after release",
    );

    // Switch the active project context to beta and claim there.
    let claim_b = f.call(
        &worker_b,
        "claim_ticket",
        &json!({
            "project_id": "beta",
            "ticket_id": beta_ticket,
            "durable_task_id": "beta-job-1"
        }),
    );
    for field in ["ticket", "lease", "run"] {
        assert_eq!(claim_b[field]["project_id"], "beta", "{field}");
        assert_eq!(claim_b[field]["ticket_id"], beta_ticket, "{field}");
    }
    assert_eq!(claim_b["lease"]["durable_task_id"], "beta-job-1");
    assert_eq!(claim_b["run"]["durable_task_id"], "beta-job-1");
    assert_eq!(claim_b["run"]["attempt"], 1);
    let run_b = claim_b["run"]["run_id"].clone();
    let msg_b = f.call(
        &worker_b,
        "post_chat",
        &json!({
            "project_id": "beta",
            "sender": "agent-1",
            "message": "beta only",
            "expected_run_id": run_b
        }),
    );
    assert_eq!(msg_b["project_id"], "beta");
    let chat_a: Vec<String> = f
        .call(&f.admin, "read_chat", &json!({"project_id": "alpha"}))
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["message"].as_str().unwrap().to_string())
        .collect();
    let chat_b: Vec<String> = f
        .call(&f.admin, "read_chat", &json!({"project_id": "beta"}))
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["message"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(chat_a, vec!["alpha only"]);
    assert_eq!(chat_b, vec!["beta only"]);

    let released_b = f.call(
        &worker_b,
        "release_lease",
        &json!({
            "project_id": "beta",
            "ticket_id": beta_ticket,
            "expected_run_id": run_b,
            "expected_attempt": 1,
            "final_status": "completed",
            "request_id": "release-beta-0001"
        }),
    );
    assert_eq!(released_b["project_id"], "beta");
    assert_eq!(released_b["released"], true);

    // Durable runs remain visible only under their own project.
    let runs_a = f.call(
        &f.admin,
        "list_agent_runs",
        &json!({"project_id": "alpha", "ticket_id": alpha_ticket}),
    );
    let runs_b = f.call(
        &f.admin,
        "list_agent_runs",
        &json!({"project_id": "beta", "ticket_id": beta_ticket}),
    );
    assert_eq!(runs_a.as_array().unwrap().len(), 1);
    assert_eq!(runs_a[0]["project_id"], "alpha");
    assert_eq!(runs_a[0]["run_id"], run_a);
    assert_eq!(runs_a[0]["status"], "completed");
    assert_eq!(runs_b.as_array().unwrap().len(), 1);
    assert_eq!(runs_b[0]["project_id"], "beta");
    assert_eq!(runs_b[0]["run_id"], run_b);
    assert_eq!(runs_b[0]["status"], "completed");
}

#[test]
fn worker_release_then_project_switch_gets_fresh_context_and_rejects_stale_operations() {
    let f = Fixture::new();
    f.register("alpha", json!({}));
    f.register("beta", json!({}));
    let t_a1 = f.ticket("alpha", "alpha one", "ready");
    let t_a2 = f.ticket("alpha", "alpha two", "ready");
    let t_b1 = f.ticket("beta", "beta one", "ready");
    assert_eq!(t_a1, t_b1);

    // The same physical worker identity has one project-scoped token per project.
    let worker_a = f.token("alpha", "worker-1", "agent-1", "worker");
    let worker_b = f.token("beta", "worker-1", "agent-1", "worker");

    // First job in alpha, released as failed so the ticket returns to ready.
    let claim_a1 = f.call(
        &worker_a,
        "claim_ticket",
        &json!({
            "project_id": "alpha",
            "ticket_id": t_a1,
            "claim_key": "switch-claim-0001",
            "lease_seconds": 300
        }),
    );
    let run_a1 = claim_a1["run"]["run_id"].clone();
    assert_eq!(run_a1, "RUN-0001");
    assert_eq!(claim_a1["run"]["attempt"], 1);
    assert_eq!(
        claim_a1["run"]["durable_task_id"],
        format!("alpha/{t_a1}/attempt-1")
    );
    let alpha_chat = f.call(
        &worker_a,
        "post_chat",
        &json!({
            "project_id": "alpha",
            "sender": "agent-1",
            "message": "alpha conversation",
            "expected_run_id": run_a1,
            "request_id": "alpha-chat-00001"
        }),
    );
    assert_eq!(alpha_chat["project_id"], "alpha");
    let rel_a1 = f.call(
        &worker_a,
        "release_lease",
        &json!({
            "project_id": "alpha",
            "ticket_id": t_a1,
            "expected_run_id": run_a1,
            "expected_attempt": 1,
            "final_status": "failed",
            "request_id": "switch-release-a1"
        }),
    );
    assert_eq!(rel_a1["ticket_status"], "ready");
    assert_eq!(rel_a1["run_id"], run_a1);

    // A second alpha job advances alpha's durable run counter to RUN-0002.
    let claim_a2 = f.call(
        &worker_a,
        "claim_ticket",
        &json!({
            "project_id": "alpha",
            "ticket_id": t_a2,
            "claim_key": "switch-claim-0002",
            "lease_seconds": 300
        }),
    );
    let run_a2 = claim_a2["run"]["run_id"].clone();
    assert_eq!(run_a2, "RUN-0002");
    let rel_a2 = f.call(
        &worker_a,
        "release_lease",
        &json!({
            "project_id": "alpha",
            "ticket_id": t_a2,
            "expected_run_id": run_a2,
            "expected_attempt": 1,
            "final_status": "completed",
            "request_id": "switch-release-a2"
        }),
    );
    assert_eq!(rel_a2["project_id"], "alpha");

    // Switch the active project from alpha to beta: the claim gets fresh
    // project-local lease/run/context identifiers instead of replaying alpha.
    let claim_b = f.call(
        &worker_b,
        "claim_ticket",
        &json!({
            "project_id": "beta",
            "ticket_id": t_b1,
            "claim_key": "switch-claim-b001",
            "lease_seconds": 300
        }),
    );
    let run_b = claim_b["run"]["run_id"].clone();
    assert_eq!(run_b, "RUN-0001");
    assert_ne!(run_b, run_a2);
    for field in ["ticket", "lease", "run"] {
        assert_eq!(claim_b[field]["project_id"], "beta", "{field}");
        assert_eq!(claim_b[field]["ticket_id"], t_b1, "{field}");
    }
    assert_eq!(
        claim_b["run"]["durable_task_id"],
        format!("beta/{t_b1}/attempt-1")
    );
    assert_ne!(
        claim_b["run"]["durable_task_id"],
        claim_a1["run"]["durable_task_id"]
    );

    // Stale alpha run identifiers and stale alpha project arguments cannot be
    // used against the active beta lease/conversation.
    assert_error(
        f.err(
            &worker_b,
            "post_chat",
            &json!({
                "project_id": "beta",
                "sender": "agent-1",
                "message": "stale alpha run",
                "expected_run_id": run_a2,
                "request_id": "stale-chat-b0001"
            }),
        ),
        "lease_expired",
        409,
        "stale alpha run chat in beta",
    );
    assert_error(
        f.err(
            &worker_b,
            "renew_lease",
            &json!({
                "project_id": "beta",
                "ticket_id": t_b1,
                "expected_run_id": run_a2,
                "expected_attempt": 1
            }),
        ),
        "lease_expired",
        409,
        "stale alpha run renewal in beta",
    );
    assert_error(
        f.err(
            &worker_b,
            "release_lease",
            &json!({
                "project_id": "beta",
                "ticket_id": t_b1,
                "expected_run_id": run_a2,
                "expected_attempt": 1,
                "final_status": "completed",
                "request_id": "stale-release-b1"
            }),
        ),
        "lease_expired",
        409,
        "stale alpha run release in beta",
    );
    for (tool, args) in [
        ("get_tickets", json!({"project_id": "alpha"})),
        (
            "claim_ticket",
            json!({"project_id": "alpha", "ticket_id": t_a1}),
        ),
        (
            "renew_lease",
            json!({"project_id": "alpha", "ticket_id": t_a2}),
        ),
        (
            "release_lease",
            json!({"project_id": "alpha", "ticket_id": t_a2}),
        ),
        (
            "post_chat",
            json!({"project_id": "alpha", "sender": "agent-1", "message": "wrong"}),
        ),
    ] {
        assert_cross_project(f.err(&worker_b, tool, &args), tool);
    }

    // Beta has its own conversation; alpha's chat is not visible there.
    assert!(f
        .call(&f.admin, "read_chat", &json!({"project_id": "beta"}))
        .as_array()
        .unwrap()
        .is_empty());
    let beta_chat = f.call(
        &worker_b,
        "post_chat",
        &json!({
            "project_id": "beta",
            "sender": "agent-1",
            "message": "beta conversation",
            "expected_run_id": run_b,
            "request_id": "beta-chat-000001"
        }),
    );
    assert_eq!(beta_chat["project_id"], "beta");
    let renewed = f.call(
        &worker_b,
        "renew_lease",
        &json!({
            "project_id": "beta",
            "ticket_id": t_b1,
            "expected_run_id": run_b,
            "expected_attempt": 1,
            "lease_seconds": 600
        }),
    );
    assert_eq!(renewed["project_id"], "beta");
    let beta_messages: Vec<String> = f
        .call(&f.admin, "read_chat", &json!({"project_id": "beta"}))
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["message"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(beta_messages, vec!["beta conversation"]);

    // Finishing in beta leaves no lease behind for stale recovery calls.
    let rel_b = f.call(
        &worker_b,
        "release_lease",
        &json!({
            "project_id": "beta",
            "ticket_id": t_b1,
            "expected_run_id": run_b,
            "expected_attempt": 1,
            "final_status": "completed",
            "request_id": "switch-release-b1"
        }),
    );
    assert_eq!(rel_b["project_id"], "beta");
    assert_error(
        f.err(
            &worker_b,
            "renew_lease",
            &json!({
                "project_id": "beta", "ticket_id": t_b1,
                "expected_run_id": run_b, "expected_attempt": 1
            }),
        ),
        "not_found",
        404,
        "beta renewal after release",
    );
    assert_error(
        f.err(
            &worker_b,
            "post_chat",
            &json!({
                "project_id": "beta",
                "sender": "agent-1",
                "message": "post release",
                "expected_run_id": run_b,
                "request_id": "stale-chat-b0002"
            }),
        ),
        "lease_expired",
        409,
        "beta chat after release",
    );

    // Switch back to alpha: the re-claim is a fresh attempt/run, and stale
    // alpha run/attempt identifiers are isolated from the new lease.
    let claim_a3 = f.call(
        &worker_a,
        "claim_ticket",
        &json!({
            "project_id": "alpha",
            "ticket_id": t_a1,
            "claim_key": "switch-claim-a003",
            "lease_seconds": 300
        }),
    );
    let run_a3 = claim_a3["run"]["run_id"].clone();
    assert_eq!(run_a3, "RUN-0003");
    assert_ne!(run_a3, run_a1);
    assert_eq!(claim_a3["ticket"]["attempts"], 2);
    assert_eq!(claim_a3["lease"]["attempt"], 2);
    assert_eq!(claim_a3["run"]["attempt"], 2);
    assert_eq!(
        claim_a3["run"]["durable_task_id"],
        format!("alpha/{t_a1}/attempt-2")
    );
    assert_error(
        f.err(
            &worker_a,
            "renew_lease",
            &json!({
                "project_id": "alpha",
                "ticket_id": t_a1,
                "expected_run_id": run_a1,
                "expected_attempt": 2
            }),
        ),
        "lease_expired",
        409,
        "old run id on new alpha lease",
    );
    assert_error(
        f.err(
            &worker_a,
            "release_lease",
            &json!({
                "project_id": "alpha",
                "ticket_id": t_a1,
                "expected_run_id": run_a1,
                "expected_attempt": 2,
                "final_status": "completed",
                "request_id": "stale-release-a3"
            }),
        ),
        "lease_expired",
        409,
        "old run id release on new alpha lease",
    );
    assert_error(
        f.err(
            &worker_a,
            "post_chat",
            &json!({
                "project_id": "alpha",
                "sender": "agent-1",
                "message": "old run chat",
                "expected_run_id": run_a1,
                "request_id": "stale-chat-a0001"
            }),
        ),
        "lease_expired",
        409,
        "old run id chat on new alpha lease",
    );
    assert_error(
        f.err(
            &worker_a,
            "release_lease",
            &json!({
                "project_id": "alpha",
                "ticket_id": t_a1,
                "expected_run_id": run_a3,
                "expected_attempt": 1,
                "final_status": "completed",
                "request_id": "stale-release-a4"
            }),
        ),
        "checkpoint_mismatch",
        409,
        "old attempt on new alpha lease",
    );
    let rel_a3 = f.call(
        &worker_a,
        "release_lease",
        &json!({
            "project_id": "alpha",
            "ticket_id": t_a1,
            "expected_run_id": run_a3,
            "expected_attempt": 2,
            "final_status": "completed",
            "request_id": "switch-release-a3"
        }),
    );
    assert_eq!(rel_a3["project_id"], "alpha");
    assert_eq!(rel_a3["attempt"], 2);
    assert_eq!(rel_a3["runs_updated"], 1);

    let alpha_messages: Vec<String> = f
        .call(&f.admin, "read_chat", &json!({"project_id": "alpha"}))
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["message"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(alpha_messages, vec!["alpha conversation"]);
}

#[test]
fn two_projects_scope_idempotency_keys_and_lease_recovery() {
    let f = Fixture::new();
    f.register("alpha", json!({}));
    f.register("beta", json!({}));
    let t_a1 = f.ticket("alpha", "alpha claim", "ready");
    let t_b1 = f.ticket("beta", "beta claim", "ready");
    assert_eq!(t_a1, t_b1);

    let worker_a = f.token("alpha", "worker-1", "agent-1", "worker");
    let worker_a2 = f.token("alpha", "worker-2", "agent-2", "worker");
    let worker_b = f.token("beta", "worker-1", "agent-1", "worker");
    let worker_b2 = f.token("beta", "worker-2", "agent-2", "worker");

    // The same claim_key is scoped per project and is idempotent within its
    // project. Another worker in the same project still gets a conflict.
    let shared_claim_key = "shared-claim-key-0001";
    let claim_a = f.call(
        &worker_a,
        "claim_ticket",
        &json!({
            "project_id": "alpha",
            "ticket_id": t_a1,
            "claim_key": shared_claim_key,
            "lease_seconds": 300
        }),
    );
    let run_a = claim_a["run"]["run_id"].clone();
    let replay_a = f.call(
        &worker_a,
        "claim_ticket",
        &json!({
            "project_id": "alpha",
            "ticket_id": t_a1,
            "claim_key": shared_claim_key,
            "lease_seconds": 300
        }),
    );
    assert_eq!(replay_a["ticket"], claim_a["ticket"]);
    assert_eq!(replay_a["lease"], claim_a["lease"]);
    assert_eq!(replay_a["run"], claim_a["run"]);
    let alpha_runs = f.call(
        &f.admin,
        "list_agent_runs",
        &json!({"project_id": "alpha", "ticket_id": t_a1}),
    );
    assert_eq!(alpha_runs.as_array().unwrap().len(), 1);
    let wrong_worker_a = f.err(
        &worker_a2,
        "claim_ticket",
        &json!({
            "project_id": "alpha",
            "ticket_id": t_a1,
            "claim_key": shared_claim_key
        }),
    );
    assert_error(wrong_worker_a, "conflict", 409, "claim_key reuse in alpha");

    let claim_b = f.call(
        &worker_b,
        "claim_ticket",
        &json!({
            "project_id": "beta",
            "ticket_id": t_b1,
            "claim_key": shared_claim_key,
            "lease_seconds": 300
        }),
    );
    let run_b = claim_b["run"]["run_id"].clone();
    // Run numbers restart per project, but the lease/run rows stay scoped.
    assert_eq!(run_b, run_a);
    assert_eq!(claim_a["lease"]["project_id"], "alpha");
    assert_eq!(claim_b["lease"]["project_id"], "beta");
    assert_eq!(
        claim_a["lease"]["durable_task_id"],
        format!("alpha/{t_a1}/attempt-1")
    );
    assert_eq!(
        claim_b["lease"]["durable_task_id"],
        format!("beta/{t_b1}/attempt-1")
    );
    let wrong_worker_b = f.err(
        &worker_b2,
        "claim_ticket",
        &json!({
            "project_id": "beta",
            "ticket_id": t_b1,
            "claim_key": shared_claim_key
        }),
    );
    assert_error(wrong_worker_b, "conflict", 409, "claim_key reuse in beta");

    // Chat request_id dedupe is scoped per project: the same request_id works
    // in beta with beta's content and replays only within its own project.
    let shared_chat_req = "shared-chat-request-0001";
    let alpha_chat_args = json!({
        "project_id": "alpha",
        "sender": "agent-1",
        "message": "alpha hello",
        "expected_run_id": run_a,
        "request_id": shared_chat_req
    });
    let alpha_chat = f.call(&worker_a, "post_chat", &alpha_chat_args);
    assert_eq!(f.call(&worker_a, "post_chat", &alpha_chat_args), alpha_chat);
    let alpha_chat_conflict = f.err(
        &worker_a,
        "post_chat",
        &json!({
            "project_id": "alpha",
            "sender": "agent-1",
            "message": "alpha changed",
            "expected_run_id": run_a,
            "request_id": shared_chat_req
        }),
    );
    assert_error(
        alpha_chat_conflict,
        "conflict",
        409,
        "chat request_id different args in alpha",
    );

    let beta_chat_args = json!({
        "project_id": "beta",
        "sender": "agent-1",
        "message": "beta hello",
        "expected_run_id": run_b,
        "request_id": shared_chat_req
    });
    let beta_chat = f.call(&worker_b, "post_chat", &beta_chat_args);
    assert_eq!(beta_chat["project_id"], "beta");
    assert_eq!(beta_chat["message"], "beta hello");
    assert_eq!(f.call(&worker_b, "post_chat", &beta_chat_args), beta_chat);

    let alpha_msgs = f.call(&f.admin, "read_chat", &json!({"project_id": "alpha"}));
    let beta_msgs = f.call(&f.admin, "read_chat", &json!({"project_id": "beta"}));
    assert_eq!(alpha_msgs.as_array().unwrap().len(), 1);
    assert_eq!(alpha_msgs[0]["project_id"], "alpha");
    assert_eq!(alpha_msgs[0]["message"], "alpha hello");
    assert_eq!(beta_msgs.as_array().unwrap().len(), 1);
    assert_eq!(beta_msgs[0]["project_id"], "beta");
    assert_eq!(beta_msgs[0]["message"], "beta hello");

    // Reusing alpha's chat request_id on another alpha mutation conflicts
    // without releasing or mutating alpha's active lease.
    let cross_tool = f.err(
        &worker_a,
        "release_lease",
        &json!({
            "project_id": "alpha",
            "ticket_id": t_a1,
            "expected_run_id": run_a,
            "expected_attempt": 1,
            "final_status": "completed",
            "request_id": shared_chat_req
        }),
    );
    assert_error(
        cross_tool,
        "conflict",
        409,
        "chat request_id reused by release_lease",
    );
    let renewed_a = f.call(
        &worker_a,
        "renew_lease",
        &json!({
            "project_id": "alpha",
            "ticket_id": t_a1,
            "expected_run_id": run_a,
            "expected_attempt": 1,
            "lease_seconds": 300
        }),
    );
    assert_eq!(renewed_a["project_id"], "alpha");

    // PM mutation request_id is also scoped per project: create_ticket and
    // update_ticket replay only inside their project and never cross-reuse.
    let pm_a = f.token("alpha", "pm-1", "pm-1", "pm");
    let pm_b = f.token("beta", "pm-1", "pm-1", "pm");
    let shared_create_req = "shared-create-request-1";
    let alpha_create = json!({
        "project_id": "alpha",
        "request_id": shared_create_req,
        "payload": {
            "type": "feature",
            "title": "alpha pm ticket",
            "description": "d",
            "acceptance_criteria": ["x"],
            "depends_on": [],
            "status": "backlog"
        }
    });
    let created_a = f.call(&pm_a, "create_ticket", &alpha_create);
    assert_eq!(f.call(&pm_a, "create_ticket", &alpha_create), created_a);
    assert_eq!(created_a["project_id"], "alpha");
    assert_eq!(created_a["ticket_id"], "T-0002");
    assert_eq!(created_a["title"], "alpha pm ticket");

    let beta_create = json!({
        "project_id": "beta",
        "request_id": shared_create_req,
        "payload": {
            "type": "feature",
            "title": "beta pm ticket",
            "description": "d",
            "acceptance_criteria": ["x"],
            "depends_on": [],
            "status": "backlog"
        }
    });
    let created_b = f.call(&pm_b, "create_ticket", &beta_create);
    assert_eq!(f.call(&pm_b, "create_ticket", &beta_create), created_b);
    assert_eq!(created_b["project_id"], "beta");
    assert_eq!(created_b["ticket_id"], "T-0002");
    assert_eq!(created_b["title"], "beta pm ticket");

    let alpha_create_changed = json!({
        "project_id": "alpha",
        "request_id": shared_create_req,
        "payload": {
            "type": "feature",
            "title": "alpha pm changed",
            "description": "d",
            "acceptance_criteria": ["x"],
            "depends_on": [],
            "status": "backlog"
        }
    });
    let create_conflict = f.err(&pm_a, "create_ticket", &alpha_create_changed);
    assert_error(
        create_conflict,
        "conflict",
        409,
        "create_ticket request_id different args in alpha",
    );
    assert_eq!(
        f.call(&pm_a, "get_tickets", &json!({"project_id": "alpha"}))
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        f.call(&pm_b, "get_tickets", &json!({"project_id": "beta"}))
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let shared_update_req = "shared-update-request1";
    let alpha_update = json!({
        "project_id": "alpha",
        "ticket_id": "T-0002",
        "request_id": shared_update_req,
        "changes": {"title": "alpha renamed"}
    });
    let updated_a = f.call(&pm_a, "update_ticket", &alpha_update);
    assert_eq!(f.call(&pm_a, "update_ticket", &alpha_update), updated_a);
    let beta_update = json!({
        "project_id": "beta",
        "ticket_id": "T-0002",
        "request_id": shared_update_req,
        "changes": {"title": "beta renamed"}
    });
    let updated_b = f.call(&pm_b, "update_ticket", &beta_update);
    assert_eq!(f.call(&pm_b, "update_ticket", &beta_update), updated_b);
    assert_eq!(updated_a["title"], "alpha renamed");
    assert_eq!(updated_b["title"], "beta renamed");
    let update_conflict = f.err(
        &pm_a,
        "update_ticket",
        &json!({
            "project_id": "alpha",
            "ticket_id": "T-0002",
            "request_id": shared_update_req,
            "changes": {"title": "alpha renamed again"}
        }),
    );
    assert_error(
        update_conflict,
        "conflict",
        409,
        "update_ticket request_id different args in alpha",
    );

    // Deterministic lease recovery in alpha: expiring alpha's lease leaves
    // beta's lease usable, and alpha can be re-claimed with a fresh identity.
    {
        let db = rusqlite::Connection::open(&f.db_path).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE leases SET expires_at = '2000-01-01T00:00:00Z' WHERE project_id = 'alpha' AND ticket_id = ?1",
                rusqlite::params![t_a1]
            )
            .unwrap(),
            1
        );
        let beta_leases: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM leases WHERE project_id = 'beta' AND ticket_id = ?1",
                rusqlite::params![t_b1],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(beta_leases, 1);
    }
    assert_error(
        f.err(
            &worker_a,
            "renew_lease",
            &json!({
                "project_id": "alpha",
                "ticket_id": t_a1,
                "expected_run_id": run_a,
                "expected_attempt": 1
            }),
        ),
        "lease_expired",
        409,
        "renew expired alpha lease before recovery",
    );

    // Beta is unaffected by alpha's expiry.
    let renewed_b = f.call(
        &worker_b,
        "renew_lease",
        &json!({
            "project_id": "beta",
            "ticket_id": t_b1,
            "expected_run_id": run_b,
            "expected_attempt": 1,
            "lease_seconds": 300
        }),
    );
    assert_eq!(renewed_b["project_id"], "beta");
    let beta_runs = f.call(
        &f.admin,
        "list_agent_runs",
        &json!({"project_id": "beta", "ticket_id": t_b1}),
    );
    assert_eq!(beta_runs.as_array().unwrap().len(), 1);
    assert_eq!(beta_runs[0]["status"], "running");
    assert_eq!(beta_runs[0]["run_id"], run_b);

    // A fresh claim in alpha sweeps only alpha's expired lease, abandons the
    // old alpha run and creates a new attempt/run/durable identity.
    let claim_a2 = f.call(
        &worker_a,
        "claim_ticket",
        &json!({
            "project_id": "alpha",
            "ticket_id": t_a1,
            "claim_key": "recover-claim-0001",
            "lease_seconds": 300
        }),
    );
    let run_a2 = claim_a2["run"]["run_id"].clone();
    assert_eq!(claim_a2["lease"]["project_id"], "alpha");
    assert_eq!(claim_a2["lease"]["attempt"], 2);
    assert_eq!(claim_a2["run"]["attempt"], 2);
    assert_eq!(
        claim_a2["run"]["durable_task_id"],
        format!("alpha/{t_a1}/attempt-2")
    );
    assert_eq!(run_a2, "RUN-0002");

    let alpha_runs = f.call(
        &f.admin,
        "list_agent_runs",
        &json!({"project_id": "alpha", "ticket_id": t_a1}),
    );
    let alpha_runs = alpha_runs.as_array().unwrap();
    assert_eq!(alpha_runs.len(), 2);
    assert_eq!(alpha_runs[0]["run_id"], run_a);
    assert_eq!(alpha_runs[0]["status"], "abandoned");
    assert_eq!(alpha_runs[1]["run_id"], run_a2);
    assert_eq!(alpha_runs[1]["status"], "running");

    assert_error(
        f.err(
            &worker_a,
            "renew_lease",
            &json!({
                "project_id": "alpha",
                "ticket_id": t_a1,
                "expected_run_id": run_a,
                "expected_attempt": 2
            }),
        ),
        "lease_expired",
        409,
        "old alpha run cannot renew recovered lease",
    );
    assert_error(
        f.err(
            &worker_a,
            "post_chat",
            &json!({
                "project_id": "alpha",
                "sender": "agent-1",
                "message": "old run recovery chat",
                "expected_run_id": run_a,
                "request_id": "recover-old-chat-01"
            }),
        ),
        "lease_expired",
        409,
        "old alpha run cannot chat after recovery",
    );
}

#[test]
fn chat_replay_after_lease_recovery_returns_original_receipt() {
    let f = Fixture::new();
    f.register("alpha", json!({}));
    f.register("beta", json!({}));
    let t_a = f.ticket("alpha", "alpha chat recovery", "ready");
    let t_b = f.ticket("beta", "beta chat scoping", "ready");
    let worker_a = f.token("alpha", "worker-1", "agent-1", "worker");
    let worker_b = f.token("beta", "worker-1", "agent-1", "worker");

    let claim_a1 = f.call(
        &worker_a,
        "claim_ticket",
        &json!({
            "project_id": "alpha",
            "ticket_id": t_a,
            "claim_key": "chat-recover-claim-1",
            "lease_seconds": 300
        }),
    );
    let run_a1 = claim_a1["run"]["run_id"].clone();
    let request_id = "recover-chat-request-1";
    let first_args = json!({
        "project_id": "alpha",
        "sender": "agent-1",
        "message": "durable chat message",
        "expected_run_id": run_a1,
        "request_id": request_id
    });
    let first = f.call(&worker_a, "post_chat", &first_args);
    assert_eq!(first["project_id"], "alpha");
    assert_eq!(first["sender"], "agent-1");
    assert_eq!(first["message"], "durable chat message");

    // Response to the committed post_chat is lost; the lease expires and the
    // ticket is recovered as a new attempt with a new run_id.
    {
        let db = rusqlite::Connection::open(&f.db_path).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE leases SET expires_at = '2000-01-01T00:00:00Z' \
                 WHERE project_id = 'alpha' AND ticket_id = ?1",
                rusqlite::params![t_a]
            )
            .unwrap(),
            1
        );
    }
    let claim_a2 = f.call(
        &worker_a,
        "claim_ticket",
        &json!({
            "project_id": "alpha",
            "ticket_id": t_a,
            "claim_key": "chat-recover-claim-2",
            "lease_seconds": 300
        }),
    );
    let run_a2 = claim_a2["run"]["run_id"].clone();
    assert_ne!(run_a2, run_a1);
    assert_eq!(claim_a2["run"]["attempt"], 2);

    // The durable child replays the same request_id/message; the supervisor
    // injects the new active run fence. It must receive the original receipt.
    let replay_args = json!({
        "project_id": "alpha",
        "sender": "agent-1",
        "message": "durable chat message",
        "expected_run_id": run_a2,
        "request_id": request_id
    });
    let replay = f.call(&worker_a, "post_chat", &replay_args);
    assert_eq!(replay, first);

    // Replaying with the old (now inactive) run_id also returns the original
    // receipt before the active-run check.
    assert_eq!(f.call(&worker_a, "post_chat", &first_args), first);

    let alpha_messages = f.call(&f.admin, "read_chat", &json!({"project_id": "alpha"}));
    assert_eq!(alpha_messages.as_array().unwrap().len(), 1);
    assert_eq!(alpha_messages[0]["message_id"], first["message_id"]);

    // Real argument changes still conflict while project scope remains intact.
    let changed_message = json!({
        "project_id": "alpha",
        "sender": "agent-1",
        "message": "changed chat message",
        "expected_run_id": run_a2,
        "request_id": request_id
    });
    assert_error(
        f.err(&worker_a, "post_chat", &changed_message),
        "conflict",
        409,
        "changed message with same request_id",
    );
    // A worker token cannot impersonate another sender, even to probe an
    // existing request_id; the identity fence is checked before replay.
    let changed_sender = json!({
        "project_id": "alpha",
        "sender": "agent-2",
        "message": "durable chat message",
        "request_id": request_id
    });
    assert_error(
        f.err(&worker_a, "post_chat", &changed_sender),
        "forbidden",
        403,
        "changed sender with same request_id",
    );

    let claim_b = f.call(
        &worker_b,
        "claim_ticket",
        &json!({
            "project_id": "beta",
            "ticket_id": t_b,
            "claim_key": "chat-recover-claim-b",
            "lease_seconds": 300
        }),
    );
    let run_b = claim_b["run"]["run_id"].clone();
    let beta_chat = f.call(
        &worker_b,
        "post_chat",
        &json!({
            "project_id": "beta",
            "sender": "agent-1",
            "message": "durable chat message",
            "expected_run_id": run_b,
            "request_id": request_id
        }),
    );
    assert_eq!(beta_chat["project_id"], "beta");
    let beta_messages = f.call(&f.admin, "read_chat", &json!({"project_id": "beta"}));
    assert_eq!(beta_messages.as_array().unwrap().len(), 1);
    assert_eq!(beta_messages[0]["message"], "durable chat message");
    assert_cross_project(
        f.err(
            &worker_b,
            "post_chat",
            &json!({
                "project_id": "alpha",
                "sender": "agent-1",
                "message": "durable chat message",
                "expected_run_id": run_a2,
                "request_id": request_id
            }),
        ),
        "cross-project chat replay",
    );
    assert_eq!(
        f.call(&f.admin, "read_chat", &json!({"project_id": "alpha"}))
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
