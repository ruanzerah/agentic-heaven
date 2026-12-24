use orchestrator::mcp::McpServer;
use orchestrator::schemas::TOOL_NAMES;
use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::util::random_hex;
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

struct Harness {
    service: Arc<OrchestratorService>,
    tmp: PathBuf,
    db_path: String,
    admin_token: String,
    admin: AuthContext,
    a_ctx: AuthContext,
    a_token: String,
    a2_ctx: AuthContext,
    b_ctx: AuthContext,
    b_token: String,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

fn register_and_token(
    service: &OrchestratorService,
    admin: &AuthContext,
    tmp: &Path,
    project_id: &str,
    worker_id: &str,
    agent_id: &str,
) -> (AuthContext, String) {
    service
        .call_tool(
            admin,
            "register_project",
            &json!({
                "project_id": project_id,
                "repo_path": tmp.join(project_id).to_string_lossy(),
                "ci_config": {"cmd": "true"},
                "smoke_test_cmd": "true",
                "required_approvals": 1,
                "human_approval_required": false
            }),
        )
        .expect("register_project");
    let token = service
        .issue_worker_token(project_id, worker_id, agent_id, "worker", "")
        .expect("issue_worker_token");
    let ctx = service.authenticate(Some(&token)).expect("authenticate");
    (ctx, token)
}

impl Harness {
    fn new() -> Self {
        let tmp = std::env::temp_dir().join(format!(
            "orch-rs-test-{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("orchestrator.db").to_string_lossy().to_string();
        let service = Arc::new(OrchestratorService::new(&db_path).unwrap());
        let admin_token = service.issue_admin_token().unwrap();
        let admin = service.authenticate(Some(&admin_token)).unwrap();
        let (a_ctx, a_token) =
            register_and_token(&service, &admin, &tmp, "project-a", "w-a", "agent-a");
        let a2_token = service
            .issue_worker_token("project-a", "r-a2", "agent-a2", "reviewer", "")
            .unwrap();
        let a2_ctx = service.authenticate(Some(&a2_token)).unwrap();
        let (b_ctx, b_token) =
            register_and_token(&service, &admin, &tmp, "project-b", "w-b", "agent-b");
        Self {
            service,
            tmp,
            db_path,
            admin_token,
            admin,
            a_ctx,
            a_token,
            a2_ctx,
            b_ctx,
            b_token,
        }
    }
}

fn create_ticket(h: &Harness, ctx: &AuthContext, project_id: &str, title: &str) -> Value {
    h.service
        .call_tool(
            ctx,
            "create_ticket",
            &json!({
                "project_id": project_id,
                "payload": {
                    "type": "feature",
                    "title": title,
                    "description": "description",
                    "acceptance_criteria": ["works"],
                    "depends_on": [],
                    "status": "backlog"
                }
            }),
        )
        .expect("create_ticket")
}

fn set_status(
    h: &Harness,
    ctx: &AuthContext,
    project_id: &str,
    ticket_id: &str,
    status: &str,
) -> Result<Value, orchestrator::errors::OrchestratorError> {
    h.service.call_tool(
        ctx,
        "update_ticket_status",
        &json!({"project_id": project_id, "ticket_id": ticket_id, "status": status}),
    )
}

fn mcp_call(
    server: &McpServer,
    token: Option<&str>,
    id: i64,
    method: &str,
    params: Value,
) -> Value {
    server
        .handle(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
            token,
        )
        .expect("response")
}

fn http_request(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect http");
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let request = if method == "GET" {
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{auth}\r\n")
    } else {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{auth}\r\n{body}",
            body.len()
        )
    };
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

#[test]
fn domain_tables_are_project_scoped() {
    let h = Harness::new();
    let conn = rusqlite::Connection::open(&h.db_path).unwrap();
    let tables = [
        "projects",
        "profiles",
        "workers",
        "tickets",
        "chat_messages",
        "prs",
        "reviews",
        "ci_runs",
        "private_notes",
        "smoke_runs",
        "audit_log",
        "leases",
        "queue_clock",
        "queue_entries",
        "bolt_generations",
        "agent_runs",
        "approval_requests",
        "validations",
        "artifacts",
        "decisions",
        "claim_requests",
        "review_tasks",
        "merge_queue",
        "mutation_requests",
        "external_effects",
    ];
    let mut discovered = {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect::<Vec<_>>()
    };
    discovered.sort();
    let mut expected_tables = tables.to_vec();
    expected_tables.extend(["admins", "workspace_operators", "workspace_audit_log"]);
    expected_tables.sort();
    assert_eq!(
        discovered, expected_tables,
        "every SQLite table must be either project-scoped or explicitly global"
    );
    for table in tables {
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap();
        let cols: Vec<(String, i64)> = stmt
            .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(3)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let found = cols
            .iter()
            .find(|(name, _)| name == "project_id")
            .unwrap_or_else(|| panic!("{table} missing project_id"));
        assert_eq!(found.1, 1, "{table}.project_id must be NOT NULL");
    }
}

#[test]
fn mcp_tool_surface_excludes_private_note_read() {
    let h = Harness::new();
    let server = McpServer::new(Arc::clone(&h.service));
    let response = mcp_call(&server, Some(&h.admin_token), 1, "tools/list", json!({}));
    let tools = response["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    let expected: Vec<&str> = TOOL_NAMES.to_vec();
    assert_eq!(names, expected);
    assert!(!names.contains(&"read_private_notes"));
    assert_eq!(names.len(), TOOL_NAMES.len());
    for tool in tools {
        assert_eq!(tool["inputSchema"]["additionalProperties"], json!(false));
    }
}

#[test]
fn cross_project_and_cross_dependency_rejected() {
    let h = Harness::new();
    let ticket = create_ticket(&h, &h.a_ctx, "project-a", "Implement feature");
    assert_eq!(ticket["ticket_id"], "T-0001");
    let err = h
        .service
        .call_tool(&h.b_ctx, "get_tickets", &json!({"project_id": "project-a"}))
        .unwrap_err();
    assert_eq!(err.code, "cross_project");
    let err = h
        .service
        .call_tool(
            &h.b_ctx,
            "create_ticket",
            &json!({
                "project_id": "project-b",
                "payload": {
                    "type": "feature",
                    "title": "dep cross",
                    "description": "x",
                    "acceptance_criteria": ["x"],
                    "depends_on": ["T-0001"],
                    "status": "backlog"
                }
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");
    let tickets_b = h
        .service
        .call_tool(&h.b_ctx, "get_tickets", &json!({"project_id": "project-b"}))
        .unwrap();
    assert!(!tickets_b.to_string().contains("T-0001"));
}

#[test]
fn strict_validation_and_human_gate() {
    let h = Harness::new();
    let err = h
        .service
        .call_tool(
            &h.a_ctx,
            "post_chat",
            &json!({
                "project_id": "project-a",
                "sender": "agent-a",
                "message": "hi",
                "extra": true
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");
    let ticket = create_ticket(&h, &h.a_ctx, "project-a", "gate");
    let ticket_id = ticket["ticket_id"].as_str().unwrap();
    let err = set_status(&h, &h.a_ctx, "project-a", ticket_id, "ready").unwrap_err();
    assert_eq!(err.code, "invalid_state");
    set_status(&h, &h.admin, "project-a", ticket_id, "ready").unwrap();
    let ready = h
        .service
        .call_tool(
            &h.admin,
            "get_tickets",
            &json!({"project_id": "project-a", "filter": {"status": "ready"}}),
        )
        .unwrap();
    assert_eq!(ready.as_array().unwrap().len(), 1);
    assert_eq!(ready[0]["ticket_id"], ticket_id);
    // A worker from another project cannot pass the gate using its own token.
    let err = set_status(&h, &h.b_ctx, "project-a", ticket_id, "in_progress").unwrap_err();
    assert_eq!(err.code, "cross_project");
}

#[test]
fn private_notes_write_only() {
    let h = Harness::new();
    h.service
        .call_tool(
            &h.a_ctx,
            "log_private_note",
            &json!({
                "project_id": "project-a",
                "agent_id": "agent-a",
                "turn_phase": "build",
                "note": "done and tested"
            }),
        )
        .unwrap();
    let err = h
        .service
        .call_tool(
            &h.a_ctx,
            "read_private_notes",
            &json!({"project_id": "project-a"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "unknown_tool");
    let err = h
        .service
        .call_tool(
            &h.b_ctx,
            "log_private_note",
            &json!({
                "project_id": "project-a",
                "agent_id": "agent-a",
                "turn_phase": "build",
                "note": "xx"
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "cross_project");
    let notes = h
        .service
        .read_private_notes(&h.admin, Some("project-a"))
        .unwrap();
    assert_eq!(notes.as_array().unwrap().len(), 1);
    assert_eq!(notes[0]["note"], "done and tested");
    // Even an admin cannot read private notes via tools/call (outside MCP).
    let err = h
        .service
        .call_tool(
            &h.admin,
            "read_private_notes",
            &json!({"project_id": "project-a"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "unknown_tool");
}

#[test]
fn full_cycle_with_stale_review_dismissal() {
    let h = Harness::new();
    let ticket = create_ticket(&h, &h.a_ctx, "project-a", "Implement feature");
    let ticket_id = ticket["ticket_id"].as_str().unwrap().to_string();
    set_status(&h, &h.admin, "project-a", &ticket_id, "ready").unwrap();
    let claim = h
        .service
        .call_tool(
            &h.a_ctx,
            "claim_ticket",
            &json!({
                "project_id": "project-a",
                "ticket_id": ticket_id
            }),
        )
        .unwrap();
    let pr = h
        .service
        .call_tool(
            &h.a_ctx,
            "open_pr",
            &json!({
                "project_id": "project-a",
                "ticket_id": ticket_id,
                "branch": "feat/T-0001",
                "title": "Feature",
                "description": "desc",
                "expected_attempt": claim["lease"]["attempt"],
                "expected_run_id": claim["run"]["run_id"]
            }),
        )
        .unwrap();
    assert_eq!(pr["status"], "open");
    let pr_id = pr["pr_id"].as_str().unwrap().to_string();

    let push1 = h
        .service
        .push_observed(&h.admin, "project-a", &pr_id, "sha1", "diff1", false)
        .unwrap();
    assert_eq!(push1["invalidated_reviews"], 0);
    let ci1 = push1["ci_id"].as_str().unwrap().to_string();
    h.service
        .complete_ci(&h.admin, "project-a", &ci1, "pass", "ok")
        .unwrap();
    h.service
        .call_tool(
            &h.a2_ctx,
            "review_pr",
            &json!({
                "project_id": "project-a",
                "pr_id": pr_id,
                "reviewer_id": "agent-a2",
                "decision": "approve",
                "comments": [{"file": "a.py", "line": 1, "issue": "lgtm"}]
            }),
        )
        .unwrap();
    // Auto-review blocked even when the same agent holds a reviewer token.
    let self_reviewer_token = h
        .service
        .issue_worker_token("project-a", "r-self", "agent-a", "reviewer", "")
        .unwrap();
    let self_reviewer = h.service.authenticate(Some(&self_reviewer_token)).unwrap();
    let err = h
        .service
        .call_tool(
            &self_reviewer,
            "review_pr",
            &json!({
                "project_id": "project-a",
                "pr_id": pr_id,
                "reviewer_id": "agent-a",
                "decision": "approve",
                "comments": []
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_state");
    // A new push invalidates the old approval and reopens CI.
    let push2 = h
        .service
        .push_observed(&h.admin, "project-a", &pr_id, "sha2", "diff2", false)
        .unwrap();
    assert_eq!(push2["invalidated_reviews"], 1);
    let ci_status = h
        .service
        .call_tool(
            &h.a2_ctx,
            "wait_for_ci",
            &json!({"project_id": "project-a", "pr_id": pr_id}),
        )
        .unwrap();
    assert_eq!(ci_status["status"], "pending");
    let err = h
        .service
        .merge_pr(&h.admin, "project-a", &pr_id)
        .unwrap_err();
    assert_eq!(err.code, "ci_pending");
    let ci2 = push2["ci_id"].as_str().unwrap().to_string();
    h.service
        .complete_ci(&h.admin, "project-a", &ci2, "pass", "ok2")
        .unwrap();
    let err = h
        .service
        .merge_pr(&h.admin, "project-a", &pr_id)
        .unwrap_err();
    assert_eq!(err.code, "approval_required");
    h.service
        .call_tool(
            &h.a2_ctx,
            "review_pr",
            &json!({
                "project_id": "project-a",
                "pr_id": pr_id,
                "reviewer_id": "agent-a2",
                "decision": "approve",
                "comments": []
            }),
        )
        .unwrap();
    let merged = h.service.merge_pr(&h.admin, "project-a", &pr_id).unwrap();
    assert_eq!(merged["status"], "merged");
    let after = h
        .service
        .call_tool(
            &h.a_ctx,
            "get_tickets",
            &json!({"project_id": "project-a", "filter": {"id": ticket_id}}),
        )
        .unwrap();
    assert_eq!(after[0]["status"], "done");
    let reviews = h
        .service
        .list_reviews(&h.admin, "project-a", &pr_id)
        .unwrap();
    assert_eq!(reviews[0]["valid"], false);
    assert_eq!(reviews[1]["valid"], true);
}

#[test]
fn conflict_requires_rebase_and_rereview() {
    let h = Harness::new();
    let ticket = create_ticket(&h, &h.a_ctx, "project-a", "conflict");
    let ticket_id = ticket["ticket_id"].as_str().unwrap().to_string();
    set_status(&h, &h.admin, "project-a", &ticket_id, "ready").unwrap();
    let claim = h
        .service
        .call_tool(
            &h.a_ctx,
            "claim_ticket",
            &json!({
                "project_id": "project-a",
                "ticket_id": ticket_id
            }),
        )
        .unwrap();
    let pr = h
        .service
        .call_tool(
            &h.a_ctx,
            "open_pr",
            &json!({
                "project_id": "project-a",
                "ticket_id": ticket_id,
                "branch": "feat/T-0001",
                "title": "Feature",
                "description": "desc",
                "expected_attempt": claim["lease"]["attempt"],
                "expected_run_id": claim["run"]["run_id"]
            }),
        )
        .unwrap();
    let pr_id = pr["pr_id"].as_str().unwrap().to_string();
    let push = h
        .service
        .push_observed(&h.admin, "project-a", &pr_id, "sha1", "diff1", true)
        .unwrap();
    let ci_id = push["ci_id"].as_str().unwrap().to_string();
    h.service
        .complete_ci(&h.admin, "project-a", &ci_id, "pass", "ok")
        .unwrap();
    h.service
        .call_tool(
            &h.a2_ctx,
            "review_pr",
            &json!({
                "project_id": "project-a",
                "pr_id": pr_id,
                "reviewer_id": "agent-a2",
                "decision": "approve",
                "comments": []
            }),
        )
        .unwrap();
    let err = h
        .service
        .merge_pr(&h.admin, "project-a", &pr_id)
        .unwrap_err();
    assert_eq!(err.code, "merge_conflict");
}

#[test]
fn dependency_gate_and_next_ready() {
    let h = Harness::new();
    let t1 = create_ticket(&h, &h.a_ctx, "project-a", "base");
    let t1_id = t1["ticket_id"].as_str().unwrap().to_string();
    let t2 = h
        .service
        .call_tool(
            &h.a_ctx,
            "create_ticket",
            &json!({
                "project_id": "project-a",
                "payload": {
                    "type": "feature",
                    "title": "dependent",
                    "description": "x",
                    "acceptance_criteria": ["x"],
                    "depends_on": [t1_id],
                    "status": "backlog"
                }
            }),
        )
        .unwrap();
    let t2_id = t2["ticket_id"].as_str().unwrap().to_string();
    set_status(&h, &h.admin, "project-a", &t1_id, "ready").unwrap();
    set_status(&h, &h.admin, "project-a", &t2_id, "ready").unwrap();
    let ready = h.service.next_ready(&h.admin, "project-a").unwrap();
    assert_eq!(ready.as_array().unwrap().len(), 1);
    assert_eq!(ready[0]["ticket_id"], t1_id);
    let err = set_status(&h, &h.a_ctx, "project-a", &t2_id, "in_progress").unwrap_err();
    assert_eq!(err.code, "dependency_pending");
    set_status(&h, &h.a_ctx, "project-a", &t1_id, "in_progress").unwrap();
    h.service
        .call_tool(
            &h.a_ctx,
            "update_ticket_status",
            &json!({"project_id": "project-a", "ticket_id": t1_id, "status": "in_review"}),
        )
        .unwrap();
    let err = set_status(&h, &h.admin, "project-a", &t1_id, "done").unwrap_err();
    // done only via merge gate: admin cannot change directly either (current rule: only via merge)
    assert_eq!(err.code, "invalid_state");
    // standup records a message in chat
    let standup = h.service.standup(&h.admin, "project-a").unwrap();
    assert!(standup["summary"].as_str().unwrap().contains("STANDUP"));
    let chat = h
        .service
        .call_tool(&h.a_ctx, "read_chat", &json!({"project_id": "project-a"}))
        .unwrap();
    assert!(chat
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["message"].as_str().unwrap().contains("STANDUP")));
}

#[test]
fn pm_agent_tools_are_read_only_and_project_scoped() {
    let h = Harness::new();
    let repo_a = h.tmp.join("project-a");
    let repo_b = h.tmp.join("project-b");
    fs::create_dir_all(repo_a.join("src")).unwrap();
    fs::create_dir_all(repo_b.join("src")).unwrap();
    fs::write(
        repo_a.join("src/lib.rs"),
        "fn hello() { println!(\"hi\"); }\n",
    )
    .unwrap();
    fs::write(repo_b.join("secret-b.txt"), "secret-b-content\n").unwrap();
    let pm_token = h
        .service
        .issue_worker_token("project-a", "pm-a", "pm-agent", "pm", "")
        .unwrap();
    let pm_ctx = h.service.authenticate(Some(&pm_token)).unwrap();
    let files = h
        .service
        .call_tool(&pm_ctx, "list_files", &json!({"project_id": "project-a"}))
        .unwrap();
    assert!(files["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f == "src/lib.rs"));
    let content = h
        .service
        .call_tool(
            &pm_ctx,
            "read_file",
            &json!({"project_id": "project-a", "path": "src/lib.rs"}),
        )
        .unwrap();
    assert!(content["content"].as_str().unwrap().contains("hello"));
    let found = h
        .service
        .call_tool(
            &pm_ctx,
            "search_code",
            &json!({"project_id": "project-a", "query": "println"}),
        )
        .unwrap();
    assert_eq!(found["matches"].as_array().unwrap().len(), 1);
    // Cross-project access and path traversal blocked.
    let err = h
        .service
        .call_tool(&pm_ctx, "list_files", &json!({"project_id": "project-b"}))
        .unwrap_err();
    assert_eq!(err.code, "cross_project");
    let err = h
        .service
        .call_tool(
            &pm_ctx,
            "read_file",
            &json!({"project_id": "project-a", "path": "../project-b/secret-b.txt"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");
    // A regular worker cannot access PM tools.
    let err = h
        .service
        .call_tool(&h.a_ctx, "list_files", &json!({"project_id": "project-a"}))
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    // PM tools/list exposes TOOL_NAMES+3; a regular worker sees TOOL_NAMES.
    let server = McpServer::new(Arc::clone(&h.service));
    let pm_list = mcp_call(&server, Some(&pm_token), 1, "tools/list", json!({}));
    assert_eq!(
        pm_list["result"]["tools"].as_array().unwrap().len(),
        TOOL_NAMES.len() + 3
    );
    let worker_list = mcp_call(&server, Some(&h.a_token), 2, "tools/list", json!({}));
    assert_eq!(
        worker_list["result"]["tools"].as_array().unwrap().len(),
        TOOL_NAMES.len()
    );
}

#[test]
fn smoke_failure_creates_hotfix_ticket_and_emergency_chat() {
    let h = Harness::new();
    let result = h
        .service
        .run_smoke_test(&h.admin, "project-a", "fail", "smoke timeout")
        .unwrap();
    assert!(result["created_ticket"].is_string());
    let tickets = h
        .service
        .call_tool(&h.a_ctx, "get_tickets", &json!({"project_id": "project-a"}))
        .unwrap();
    assert_eq!(tickets[0]["type"], "bugfix");
    assert!(tickets[0]["description"]
        .as_str()
        .unwrap()
        .contains("smoke timeout"));
    let chat = h
        .service
        .call_tool(&h.a_ctx, "read_chat", &json!({"project_id": "project-a"}))
        .unwrap();
    assert!(chat
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["message"].as_str().unwrap().contains("EMERGENCY MEETING")));
    // A worker cannot run smoke tests (admin operation).
    let err = h
        .service
        .run_smoke_test(&h.a_ctx, "project-a", "pass", "")
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
}

#[test]
fn mcp_http_independent_scope() {
    let h = Harness::new();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let service = Arc::clone(&h.service);
    thread::spawn(move || {
        let _ = orchestrator::mcp::serve_http(service, "127.0.0.1", port);
    });
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let (status, health) = http_request(port, "GET", "/health", None, "");
    assert_eq!(status, 200);
    assert!(health.contains("ok"));

    let init_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": "2025-03-26"}
    })
    .to_string();
    let (status, body) = http_request(port, "POST", "/mcp", Some(&h.admin_token), &init_body);
    assert_eq!(status, 200);
    let init: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        init["result"]["serverInfo"]["name"],
        "agentic-heaven-orchestrator"
    );

    // Missing/invalid token -> JSON-RPC error -32001.
    let (status, body) = http_request(port, "POST", "/mcp", Some("invalid"), &init_body);
    assert_eq!(status, 200);
    let denied: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(denied["error"]["code"], -32001);

    // A project-a worker only sees project-a; admin sees both.
    let call_body = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {"name": "list_projects", "arguments": {}}
    })
    .to_string();
    let (status, body) = http_request(port, "POST", "/mcp", Some(&h.a_token), &call_body);
    assert_eq!(status, 200);
    let worker_call: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(worker_call["result"]["isError"], false);
    let projects: Value = serde_json::from_str(
        worker_call["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let visible: Vec<&str> = projects
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["project_id"].as_str().unwrap())
        .collect();
    assert_eq!(visible, vec!["project-a"]);

    let (_, body) = http_request(port, "POST", "/mcp", Some(&h.admin_token), &call_body);
    let admin_call: Value = serde_json::from_str(&body).unwrap();
    let projects: Value =
        serde_json::from_str(admin_call["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let visible: Vec<&str> = projects
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["project_id"].as_str().unwrap())
        .collect();
    assert_eq!(visible, vec!["project-a", "project-b"]);

    let alpha = (&h.a_token, "project-a", "Amber sentinel");
    let beta = (&h.b_token, "project-b", "Blue sentinel");
    let a = create_ticket(&h, &h.a_ctx, alpha.1, alpha.2);
    let b = create_ticket(&h, &h.b_ctx, beta.1, beta.2);
    let ticket_id = a["ticket_id"].as_str().unwrap();
    assert!(!ticket_id.is_empty());
    assert_eq!(b["ticket_id"], ticket_id);

    let get_tickets = |token: &str, arguments: Value, forbidden_title: &str| {
        let request = json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "get_tickets", "arguments": arguments}
        });
        let (status, body) = http_request(port, "POST", "/mcp", Some(token), &request.to_string());
        assert_eq!(status, 200);
        assert!(!body.contains(forbidden_title));
        let response: Value = serde_json::from_str(&body).unwrap();
        let result = &response["result"];
        let data: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        (result["isError"].as_bool().unwrap(), data)
    };

    // Switch back to A after B to catch scope retained across requests.
    for ((token, project, title), (_, other, other_title)) in
        [(alpha, beta), (beta, alpha), (alpha, beta)]
    {
        let filtered = |id: &str| json!({"project_id": id, "filter": {"id": ticket_id}});
        let (failed, tickets) = get_tickets(token, filtered(project), other_title);
        assert!(!failed);
        assert_eq!(tickets.as_array().unwrap().len(), 1);
        assert_eq!(tickets[0]["project_id"], project);
        assert_eq!(tickets[0]["ticket_id"], ticket_id);
        assert_eq!(tickets[0]["title"], title);

        for arguments in [json!({"project_id": other}), filtered(other)] {
            let (failed, error) = get_tickets(token, arguments, other_title);
            assert!(failed);
            assert_eq!(error["code"], "cross_project");
        }
    }
}
