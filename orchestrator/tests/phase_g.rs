use base64::Engine as _;
use orchestrator::schemas::TOOL_NAMES;
use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::util::random_hex;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

static ARTIFACTS_ENV_LOCK: Mutex<()> = Mutex::new(());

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
            "orch-phase-g-{}-{}",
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

    fn ticket(&self, ctx: &AuthContext, project_id: &str, title: &str, extra: Value) -> Value {
        let mut payload = json!({
            "type": "feature",
            "title": title,
            "description": "desc",
            "acceptance_criteria": ["works"],
            "depends_on": [],
            "status": "backlog"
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
}

struct EnvGuard {
    key: &'static str,
    old: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: Option<&str>) -> Self {
        let old = std::env::var(key).ok();
        match value {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        Self { key, old }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.old {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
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

#[test]
fn pm_can_edit_tickets_and_role_surface_is_closed() {
    let f = Fixture::new();
    f.register_project(
        "proj",
        json!({"ticket_ready_mode": "auto", "human_approval_required": false}),
    );
    let pm = f.token("proj", "pm-1", "pm-agent", "pm");
    let worker = f.token("proj", "w-1", "agent-w", "worker");
    let reviewer = f.token("proj", "r-1", "agent-rev", "reviewer");
    let owner = f.token("proj", "owner-1", "owner", "owner");

    let dep = f.ticket(&pm, "proj", "dependency", json!({}));
    let dep_id = dep["ticket_id"].as_str().unwrap().to_string();
    let ticket = f.ticket(&pm, "proj", "old title", json!({"priority": "low"}));
    let ticket_id = ticket["ticket_id"].as_str().unwrap().to_string();

    let updated = f
        .service
        .call_tool(
            &pm,
            "update_ticket",
            &json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "changes": {
                    "title": "new title",
                    "description": "revised description",
                    "acceptance_criteria": ["a", "b"],
                    "priority": "high",
                    "difficulty": "hard",
                    "target_files": ["server/src/x.lua"],
                    "contracts": {"api": "v1"},
                    "depends_on": [dep_id]
                }
            }),
        )
        .unwrap();
    assert_eq!(updated["title"], "new title");
    assert_eq!(updated["description"], "revised description");
    assert_eq!(updated["acceptance_criteria"], json!(["a", "b"]));
    assert_eq!(updated["priority"], "high");
    assert_eq!(updated["difficulty"], "hard");
    assert_eq!(updated["target_files"], json!(["server/src/x.lua"]));
    assert_eq!(updated["contracts"], json!({"api": "v1"}));
    assert_eq!(updated["depends_on"], json!([dep_id]));

    // empty changes, unknown field, self-dependency and nonexistent
    // dependency are rejected.
    let err = f
        .service
        .call_tool(
            &pm,
            "update_ticket",
            &json!({"project_id": "proj", "ticket_id": ticket_id, "changes": {}}),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");
    let err = f
        .service
        .call_tool(
            &pm,
            "update_ticket",
            &json!({
                "project_id": "proj", "ticket_id": ticket_id,
                "changes": {"status": "ready"}
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");
    let err = f
        .service
        .call_tool(
            &pm,
            "update_ticket",
            &json!({
                "project_id": "proj", "ticket_id": ticket_id,
                "changes": {"depends_on": [ticket_id]}
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");
    let err = f
        .service
        .call_tool(
            &pm,
            "update_ticket",
            &json!({
                "project_id": "proj", "ticket_id": ticket_id,
                "changes": {"depends_on": ["T-9999"]}
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");

    // Only admin/PM can edit; owner/worker/reviewer cannot.
    for ctx in [&worker, &reviewer, &owner] {
        let err = f
            .service
            .call_tool(
                ctx,
                "update_ticket",
                &json!({
                    "project_id": "proj", "ticket_id": ticket_id,
                    "changes": {"title": "hack"}
                }),
            )
            .unwrap_err();
        assert_eq!(err.code, "forbidden");
    }

    // PM can select a model for its own role and log a decision.
    let decision = f
        .service
        .call_tool(
            &pm,
            "select_model",
            &json!({"project_id": "proj", "role": "pm", "stage": "plan"}),
        )
        .unwrap();
    assert_eq!(decision["model_alias"], "planner");
    assert_eq!(decision["effort"], "high");
    assert_eq!(decision["rule_applied"], "planner_baseline");
    let private_note = f
        .service
        .call_tool(
            &pm,
            "log_private_note",
            &json!({
                "project_id": "proj", "agent_id": "pm-agent",
                "turn_phase": "plan", "note": "draft"
            }),
        )
        .unwrap();
    assert_eq!(private_note["agent_id"], "pm-agent");

    // PM surface is closed: does not implement, review, or approve.
    for name in [
        "open_pr",
        "review_pr",
        "claim_ticket",
        "claim_review",
        "decide_approval",
        "request_validation",
        "claim_validation",
        "register_artifact",
        "enqueue_merge",
        "process_merge_queue",
        "register_project",
        "update_project",
    ] {
        let err = f
            .service
            .call_tool(
                &pm,
                name,
                &json!({"project_id": "proj", "pr_id": "PR-0001"}),
            )
            .unwrap_err();
        assert_eq!(err.code, "forbidden", "PM should be blocked on {name}");
    }
    for name in ["create_ticket", "update_ticket", "select_model"] {
        let err = f
            .service
            .call_tool(&owner, name, &json!({"project_id": "proj"}))
            .unwrap_err();
        assert_eq!(err.code, "forbidden", "owner should be blocked on {name}");
    }

    // An in-progress ticket cannot be edited by the PM.
    let promoted = f
        .service
        .call_tool(
            &pm,
            "update_ticket_status",
            &json!({"project_id": "proj", "ticket_id": dep_id, "status": "ready"}),
        )
        .unwrap();
    assert_eq!(promoted["status"], "ready");
    f.service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": dep_id}),
        )
        .unwrap();
    let err = f
        .service
        .call_tool(
            &pm,
            "update_ticket",
            &json!({
                "project_id": "proj", "ticket_id": dep_id,
                "changes": {"title": "during execution"}
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_state");
    let err = f
        .service
        .call_tool(
            &pm,
            "update_ticket_status",
            &json!({"project_id": "proj", "ticket_id": dep_id, "status": "blocked"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_state");

    assert!(TOOL_NAMES.contains(&"update_ticket"));
    assert!(TOOL_NAMES.contains(&"read_artifact"));

    // deterministic request_id makes PM mutations idempotent (retry after a
    // lost response returns the same result without duplicating).
    let req = "pm:turn-1:create-0";
    let first = f
        .service
        .call_tool(
            &pm,
            "create_ticket",
            &json!({
                "project_id": "proj",
                "request_id": req,
                "payload": {
                    "type": "feature", "title": "idem", "description": "d",
                    "acceptance_criteria": ["ok"], "depends_on": []
                }
            }),
        )
        .unwrap();
    let again = f
        .service
        .call_tool(
            &pm,
            "create_ticket",
            &json!({
                "project_id": "proj",
                "request_id": req,
                "payload": {
                    "type": "feature", "title": "idem", "description": "d",
                    "acceptance_criteria": ["ok"], "depends_on": []
                }
            }),
        )
        .unwrap();
    assert_eq!(first, again);
    // The same request_id cannot be reused on another tool (avoids silently
    // returning the wrong response).
    let reused = f
        .service
        .call_tool(
            &pm,
            "update_ticket",
            &json!({
                "project_id": "proj",
                "ticket_id": first["ticket_id"],
                "request_id": req,
                "changes": {"title": "other"}
            }),
        )
        .unwrap_err();
    assert_eq!(reused.code, "conflict");
    // The same request_id on the same tool with different arguments also conflicts
    // (the idempotent record is bound to the call arguments).
    let req_diff_args = "pm:turn-1:create-diff";
    f.service
        .call_tool(
            &pm,
            "create_ticket",
            &json!({
                "project_id": "proj",
                "request_id": req_diff_args,
                "payload": {
                    "type": "feature", "title": "first", "description": "d",
                    "acceptance_criteria": ["ok"], "depends_on": []
                }
            }),
        )
        .unwrap();
    let diff_args = f
        .service
        .call_tool(
            &pm,
            "create_ticket",
            &json!({
                "project_id": "proj",
                "request_id": req_diff_args,
                "payload": {
                    "type": "feature", "title": "second", "description": "d",
                    "acceptance_criteria": ["ok"], "depends_on": []
                }
            }),
        )
        .unwrap_err();
    assert_eq!(diff_args.code, "conflict");
    let all = f
        .service
        .call_tool(&pm, "get_tickets", &json!({"project_id": "proj"}))
        .unwrap();
    let titled: Vec<&Value> = all
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["title"] == "idem")
        .collect();
    assert_eq!(titled.len(), 1);

    let chat_req = "pm:turn-1:chat-0";
    let msg1 = f
        .service
        .call_tool(
            &pm,
            "post_chat",
            &json!({
                "project_id": "proj", "sender": "pm", "message": "hi",
                "request_id": chat_req
            }),
        )
        .unwrap();
    let msg2 = f
        .service
        .call_tool(
            &pm,
            "post_chat",
            &json!({
                "project_id": "proj", "sender": "pm", "message": "hi",
                "request_id": chat_req
            }),
        )
        .unwrap();
    assert_eq!(msg1, msg2);
    let chat = f
        .service
        .call_tool(&pm, "read_chat", &json!({"project_id": "proj"}))
        .unwrap();
    assert_eq!(
        chat.as_array()
            .unwrap()
            .iter()
            .filter(|m| m["sender"] == "pm" && m["message"] == "hi")
            .count(),
        1
    );
}

#[test]
fn bolt_chat_replays_receipt_but_rejects_new_messages_after_release() {
    let f = Fixture::new();
    f.register_project("proj", json!({}));
    let worker = f.token("proj", "w-1", "agent-w", "worker");
    let ticket = f.ticket(&f.admin, "proj", "chat", json!({"status":"ready"}));
    let args = json!({"project_id":"proj","ticket_id":ticket["ticket_id"]});
    let claim = f.service.call_tool(&worker, "claim_ticket", &args).unwrap();
    let mut msg = json!({"project_id":"proj","sender":"agent-w","message":"ok",
        "expected_run_id":claim["run"]["run_id"],"request_id":"bolt-chat:1"});
    let post = |body: &Value| f.service.call_tool(&worker, "post_chat", body);
    let receipt = post(&msg).unwrap();
    f.service
        .call_tool(
            &worker,
            "release_lease",
            &json!({
                "project_id": "proj",
                "ticket_id": ticket["ticket_id"],
                "expected_attempt": claim["lease"]["attempt"],
                "expected_run_id": claim["run"]["run_id"]
            }),
        )
        .unwrap();
    assert_eq!(post(&msg).unwrap(), receipt);
    msg["request_id"] = json!("bolt-chat:2");
    assert_eq!(post(&msg).unwrap_err().code, "lease_expired");
    msg["sender"] = json!("another");
    assert_eq!(post(&msg).unwrap_err().code, "forbidden");
}

#[test]
fn owner_console_role_decides_approvals_and_manual_ready() {
    let f = Fixture::new();
    f.register_project(
        "proj",
        json!({"ticket_ready_mode": "manual", "human_approval_required": true}),
    );
    f.register_project("other", json!({"ticket_ready_mode": "manual"}));
    let repo = f.tmp.join("proj");
    init_git_project(&repo);
    let worker = f.token("proj", "w-1", "agent-w", "worker");
    let pm = f.token("proj", "pm-1", "pm-agent", "pm");
    let owner = f.token("proj", "owner-1", "owner", "owner");
    let owner_other = f.token("other", "owner-2", "owner", "owner");

    // Owner (Console) fulfills the manual backlog -> ready gate, but does not
    // perform other transitions.
    let backlog = f.ticket(&f.admin, "proj", "manual", json!({}));
    let backlog_id = backlog["ticket_id"].as_str().unwrap().to_string();
    let promoted = f
        .service
        .call_tool(
            &owner,
            "update_ticket_status",
            &json!({"project_id": "proj", "ticket_id": backlog_id, "status": "ready"}),
        )
        .unwrap();
    assert_eq!(promoted["status"], "ready");
    let err = f
        .service
        .call_tool(
            &owner,
            "update_ticket_status",
            &json!({"project_id": "proj", "ticket_id": backlog_id, "status": "in_progress"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_state");

    // Creates a technically approved PR and requests human approval.
    let ticket = f.ticket(&f.admin, "proj", "pr", json!({"status": "ready"}));
    let ticket_id = ticket["ticket_id"].as_str().unwrap().to_string();
    let claim = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": ticket_id}),
        )
        .unwrap();
    let pr = f
        .service
        .call_tool(
            &worker,
            "open_pr",
            &json!({
                "project_id": "proj", "ticket_id": ticket_id,
                "branch": "feat/owner", "title": "PR owner", "description": "d",
                "expected_attempt": claim["lease"]["attempt"],
                "expected_run_id": claim["run"]["run_id"]
            }),
        )
        .unwrap();
    let pr_id = pr["pr_id"].as_str().unwrap().to_string();
    f.service
        .push_observed(&f.admin, "proj", &pr_id, "owner-sha", "diff", false)
        .unwrap();
    let ap = f
        .service
        .call_tool(
            &f.admin,
            "request_approval",
            &json!({"project_id": "proj", "pr_id": pr_id}),
        )
        .unwrap();
    let ap_id = ap["approval_id"].as_str().unwrap().to_string();
    let list = f
        .service
        .call_tool(
            &owner,
            "list_approvals",
            &json!({"project_id": "proj", "status": "pending"}),
        )
        .unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    let decided = f
        .service
        .call_tool(
            &owner,
            "decide_approval",
            &json!({
                "project_id": "proj", "approval_ids": [ap_id],
                "decision": "approve", "note": "ok by Console"
            }),
        )
        .unwrap();
    assert_eq!(decided["results"][0]["status"], "approved");
    let err = f
        .service
        .call_tool(
            &owner_other,
            "decide_approval",
            &json!({
                "project_id": "proj", "approval_ids": [ap_id],
                "decision": "reject"
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "cross_project");

    // Chat: owner can only post as owner; agents cannot forge owner.
    let msg = f
        .service
        .call_tool(
            &owner,
            "post_chat",
            &json!({"project_id": "proj", "sender": "owner", "message": "hi PM"}),
        )
        .unwrap();
    assert_eq!(msg["sender"], "owner");
    let err = f
        .service
        .call_tool(
            &owner,
            "post_chat",
            &json!({"project_id": "proj", "sender": "pm", "message": "forged"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let err = f
        .service
        .call_tool(
            &pm,
            "post_chat",
            &json!({"project_id": "proj", "sender": "owner", "message": "forged"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let err = f
        .service
        .call_tool(
            &worker,
            "post_chat",
            &json!({"project_id": "proj", "sender": "owner", "message": "forged"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let err = f
        .service
        .call_tool(
            &pm,
            "post_chat",
            &json!({"project_id": "proj", "sender": "worker-1", "message": "forged"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let pm_msg = f
        .service
        .call_tool(
            &pm,
            "post_chat",
            &json!({"project_id": "proj", "sender": "pm", "message": "hello"}),
        )
        .unwrap();
    assert_eq!(pm_msg["sender"], "pm");
    let admin_owner = f
        .service
        .call_tool(
            &f.admin,
            "post_chat",
            &json!({"project_id": "proj", "sender": "owner", "message": "via CLI"}),
        )
        .unwrap();
    assert_eq!(admin_owner["sender"], "owner");

    // owner role cannot access implementation/review tools.
    for name in [
        "create_ticket",
        "claim_ticket",
        "open_pr",
        "review_pr",
        "enqueue_merge",
    ] {
        let err = f
            .service
            .call_tool(&owner, name, &json!({"project_id": "proj"}))
            .unwrap_err();
        assert_eq!(err.code, "forbidden", "owner should be blocked on {name}");
    }
}

#[test]
fn read_artifact_serves_text_binary_and_blocks_escapes() {
    let _lock = ARTIFACTS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new();
    f.register_project("proj", json!({"ticket_ready_mode": "auto"}));
    let pm = f.token("proj", "pm-1", "pm-agent", "pm");
    let owner = f.token("proj", "owner-1", "owner", "owner");
    let worker = f.token("proj", "w-1", "agent-w", "worker");
    let ticket = f.ticket(&f.admin, "proj", "visual", json!({}));
    let ticket_id = ticket["ticket_id"].as_str().unwrap();

    let artifacts = f.tmp.join("artifacts");
    let validation_dir = artifacts.join("proj").join("VAL-0001");
    fs::create_dir_all(&validation_dir).unwrap();
    let png_bytes = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 1, 2, 255];
    let png_path = validation_dir.join("00-initial.png");
    fs::write(&png_path, &png_bytes).unwrap();
    let report_path = validation_dir.join("validation-report.json");
    fs::write(&report_path, "{\"status\":\"pass\"}\n").unwrap();

    let shot = f
        .service
        .call_tool(
            &f.admin,
            "register_artifact",
            &json!({
                "project_id": "proj", "ticket_id": ticket_id,
                "kind": "screenshot", "path": png_path.to_string_lossy(),
                "mime": "image/png", "metadata": {"phase": "visual"}
            }),
        )
        .unwrap();
    let report = f
        .service
        .call_tool(
            &f.admin,
            "register_artifact",
            &json!({
                "project_id": "proj", "ticket_id": ticket_id,
                "kind": "report", "path": report_path.to_string_lossy(),
                "mime": "application/json"
            }),
        )
        .unwrap();

    let _guard = EnvGuard::set(
        "ORCHESTRATOR_ARTIFACTS_ROOT",
        Some(&artifacts.to_string_lossy()),
    );
    let text = f
        .service
        .call_tool(
            &pm,
            "read_artifact",
            &json!({"project_id": "proj", "artifact_id": report["artifact_id"]}),
        )
        .unwrap();
    assert_eq!(text["encoding"], "utf8");
    assert_eq!(text["content"], "{\"status\":\"pass\"}\n");

    let binary = f
        .service
        .call_tool(
            &owner,
            "read_artifact",
            &json!({"project_id": "proj", "artifact_id": shot["artifact_id"]}),
        )
        .unwrap();
    assert_eq!(binary["encoding"], "base64");
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(binary["content"].as_str().unwrap())
        .unwrap();
    assert_eq!(decoded, png_bytes);
    assert_eq!(binary["mime"], "image/png");

    // Worker cannot read artifacts; wrong project does not cross scope.
    let err = f
        .service
        .call_tool(
            &worker,
            "read_artifact",
            &json!({"project_id": "proj", "artifact_id": shot["artifact_id"]}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    f.register_project("other", json!({}));
    let pm_other = f.token("other", "pm-2", "pm-2", "pm");
    let err = f
        .service
        .call_tool(
            &pm_other,
            "read_artifact",
            &json!({"project_id": "proj", "artifact_id": shot["artifact_id"]}),
        )
        .unwrap_err();
    assert_eq!(err.code, "cross_project");
    let err = f
        .service
        .call_tool(
            &pm,
            "read_artifact",
            &json!({"project_id": "proj", "artifact_id": "ART-9999"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "not_found");

    // File outside the configured root and symlink pointing outside are
    // rejected even when registered as an artifact.
    let outside = f.tmp.join("outside.txt");
    fs::write(&outside, "secret").unwrap();
    let escape_artifact = f
        .service
        .call_tool(
            &f.admin,
            "register_artifact",
            &json!({
                "project_id": "proj", "ticket_id": ticket_id,
                "kind": "log", "path": outside.to_string_lossy(), "mime": "text/plain"
            }),
        )
        .unwrap();
    let err = f
        .service
        .call_tool(
            &pm,
            "read_artifact",
            &json!({"project_id": "proj", "artifact_id": escape_artifact["artifact_id"]}),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");
    let link_path = validation_dir.join("link.txt");
    std::os::unix::fs::symlink(&outside, &link_path).unwrap();
    let link_artifact = f
        .service
        .call_tool(
            &f.admin,
            "register_artifact",
            &json!({
                "project_id": "proj", "ticket_id": ticket_id,
                "kind": "log", "path": link_path.to_string_lossy(), "mime": "text/plain"
            }),
        )
        .unwrap();
    let err = f
        .service
        .call_tool(
            &pm,
            "read_artifact",
            &json!({"project_id": "proj", "artifact_id": link_artifact["artifact_id"]}),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");

    // Without a configured root, fails closed.
    let _unset = EnvGuard::set("ORCHESTRATOR_ARTIFACTS_ROOT", None);
    let err = f
        .service
        .call_tool(
            &pm,
            "read_artifact",
            &json!({"project_id": "proj", "artifact_id": report["artifact_id"]}),
        )
        .unwrap_err();
    assert_eq!(err.code, "artifacts_not_configured");
}
