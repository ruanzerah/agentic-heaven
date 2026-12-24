use axum::{
    extract::State,
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use infra_services::{load, save};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::Output,
    time::Duration,
};

const TOKEN: &str = "wrk_test";
const DELIVERY_HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "worker-test-{prefix}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn base_env() -> Vec<(String, String)> {
    [
        ("PROJECT_ID", "default"),
        ("WORKER_ID", "worker-1"),
        ("AGENT_ID", "agent-1"),
        ("ORCHESTRATOR_TOKEN", TOKEN),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

fn run_worker(env: &[(String, String)]) -> Output {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_worker"));
    cmd.env_clear();
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.output().unwrap()
}

#[test]
fn rejects_incomplete_worker_config() {
    let out = run_worker(&[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid configuration"));
}

#[test]
fn rejects_invalid_worker_config() {
    let cases: Vec<(Vec<(&str, &str)>, &str)> = vec![
        (vec![("PROJECT_ID", "Uppercase")], "invalid configuration"),
        (vec![("AGENT_ID", "a/b")], "invalid configuration"),
        (vec![("WORKER_ID", "")], "invalid configuration"),
        (
            vec![("WORKER_EXECUTOR", "invalid")],
            "invalid configuration",
        ),
        (
            vec![("MODEL_PROXY_URL", "ftp://proxy:4000")],
            "invalid configuration",
        ),
        (
            vec![("MODEL_PROXY_URL", "http://u:p@proxy:4000")],
            "invalid configuration",
        ),
        (
            vec![("MODEL_PROXY_URL", "http://proxy:4000/v1?x=1")],
            "invalid configuration",
        ),
        (
            vec![("WORKER_LEASE_SECONDS", "10")],
            "WORKER_LEASE_SECONDS is invalid",
        ),
        (
            vec![("WORKER_RENEW_INTERVAL_MS", "10")],
            "WORKER_RENEW_INTERVAL_MS is invalid",
        ),
        (
            vec![("WORKER_MAX_TURNS", "0")],
            "WORKER_MAX_TURNS is invalid",
        ),
        (
            vec![("WORKER_MODEL_CONTEXT_WINDOW", "10")],
            "WORKER_MODEL_CONTEXT_WINDOW is invalid",
        ),
        (
            vec![("WORKER_MODEL_MAX_TOKENS", "1")],
            "WORKER_MODEL_MAX_TOKENS is invalid",
        ),
    ];
    for (overrides, expected) in cases {
        let mut env = base_env();
        env.extend(
            overrides
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string())),
        );
        let out = run_worker(&env);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{overrides:?}: {stderr}");
        assert!(
            stderr.contains(expected),
            "{overrides:?}: expected {expected:?} in {stderr}"
        );
    }
}

#[test]
fn state_round_trips_atomically_with_private_permissions() {
    let dir = TempDir::new("state");
    let file = dir.path().join("state.json");
    let default = json!({"version": 1, "job": null, "pending_claim": null});
    assert_eq!(load(&file, default.clone()).unwrap(), default);

    let saved = json!({
        "version": 1,
        "job": {"project_id": "default", "ticket_id": "T-1"},
        "pending_claim": null
    });
    save(&file, &saved).unwrap();
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(load(&file, default.clone()).unwrap(), saved);
    let mut entries: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(entries, vec!["state.json"]);

    fs::write(&file, "{broken").unwrap();
    assert!(load(&file, default.clone()).is_err());
}

#[derive(Default)]
struct MockLog {
    calls: Vec<Value>,
    chats: Vec<Value>,
    prs: Vec<Value>,
    next_chat: u64,
}

#[derive(Clone)]
struct Mock {
    project_id: String,
    repo_path: String,
    stack: Value,
    github_repo: String,
    open_pr_error: Option<(String, String)>,
    open_pr_response: Option<Value>,
    ticket_status: String,
    expired_lease: bool,
    log: std::sync::Arc<std::sync::Mutex<MockLog>>,
}

impl Mock {
    fn new(project_id: &str, repo_path: String, stack: Value) -> Self {
        Self {
            project_id: project_id.into(),
            repo_path,
            stack,
            github_repo: String::new(),
            open_pr_error: None,
            open_pr_response: None,
            ticket_status: "in_progress".into(),
            expired_lease: false,
            log: Default::default(),
        }
    }
    fn with_github_repo(mut self, repo: &str) -> Self {
        self.github_repo = repo.into();
        self
    }
    fn with_open_pr_error(mut self, code: &str, message: &str) -> Self {
        self.open_pr_error = Some((code.into(), message.into()));
        self
    }
    fn with_open_pr_response(mut self, response: Value) -> Self {
        self.open_pr_response = Some(response);
        self
    }
    fn with_expired_lease(mut self, ticket_status: &str) -> Self {
        self.ticket_status = ticket_status.into();
        self.expired_lease = true;
        self
    }
}

fn post_chat(ctx: &Mock, id: &Value, args: &Value) -> Value {
    let mut log = ctx.log.lock().unwrap();
    let sender = args["sender"].as_str().unwrap_or("");
    if args["expected_run_id"] != "run-1" {
        return tool_err(id, "lease_expired", "chat run inactive");
    }
    if sender != "agent-1" {
        return tool_err(id, "forbidden", "invalid run sender");
    }
    let message = args["message"].as_str().unwrap_or("");
    if let Some(existing) = log.chats.iter().find(|chat| {
        chat["request_id"] == args["request_id"]
            && chat["sender"] == sender
            && chat["message"] == message
    }) {
        return tool_ok(id, existing["response"].clone());
    }
    if log
        .chats
        .iter()
        .any(|chat| chat["request_id"] == args["request_id"])
    {
        return tool_err(id, "conflict", "request_id reused with different arguments");
    }
    log.next_chat += 1;
    let response = json!({
        "project_id": ctx.project_id,
        "message_id": log.next_chat,
        "sender": sender,
        "message": message,
        "created_at": "2026-01-01T00:00:00Z"
    });
    log.chats.push(json!({
        "request_id": args["request_id"],
        "sender": sender,
        "message": message,
        "response": response.clone()
    }));
    tool_ok(id, response)
}

fn tool_ok(id: &Value, payload: Value) -> Value {
    let text = serde_json::to_string(&payload).unwrap();
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{"type": "text", "text": text}],
            "structuredContent": payload,
            "isError": false
        }
    })
}

fn tool_err(id: &Value, code: &str, message: &str) -> Value {
    let text = serde_json::to_string(&json!({"code": code, "message": message})).unwrap();
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{"type": "text", "text": text}],
            "isError": true
        }
    })
}

fn lease(ctx: &Mock) -> Value {
    json!({
        "project_id": ctx.project_id,
        "ticket_id": "T-1",
        "agent_id": "agent-1",
        "worker_id": "worker-1",
        "durable_task_id": "default/T-1/attempt-1",
        "attempt": 1,
        "run_id": "run-1",
        "expires_at": (chrono::Utc::now() + chrono::Duration::seconds(300))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    })
}

fn claim(ctx: &Mock) -> Value {
    let lease = lease(ctx);
    json!({
        "ticket": {
            "project_id": ctx.project_id,
            "ticket_id": "T-1",
            "title": "Test ticket",
            "description": "Implement the test ticket.",
            "status": "in_progress",
            "attempts": 1
        },
        "run": {
            "run_id": "run-1",
            "attempt": 1,
            "durable_task_id": "default/T-1/attempt-1",
            "project_id": ctx.project_id,
            "ticket_id": "T-1",
            "agent_id": "agent-1",
            "worker_id": "worker-1",
            "status": "running"
        },
        "lease": lease,
        "model_decision": {"model_alias": "worker-fast", "effort": "low"},
        "effective_profile": {}
    })
}

async fn mcp_handler(State(ctx): State<Mock>, headers: HeaderMap, body: String) -> Response {
    let auth = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if auth != format!("Bearer {TOKEN}") {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    let payload: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));
    let Some(id) = payload.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };
    let response = match payload["method"].as_str() {
        Some("initialize") => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-orchestrator", "version": "0.1.0"}
            }
        }),
        Some("tools/call") => {
            let name = payload["params"]["name"].as_str().unwrap_or("");
            let args = payload["params"]["arguments"].clone();
            ctx.log
                .lock()
                .unwrap()
                .calls
                .push(json!({"name": name, "args": args}));
            match name {
                "claim_ticket" => tool_ok(&id, claim(&ctx)),
                "list_projects" => tool_ok(
                    &id,
                    json!([{
                        "project_id": ctx.project_id,
                        "repo_path": ctx.repo_path,
                        "github_repo": ctx.github_repo,
                        "effective_profile": {},
                        "stack": ctx.stack
                    }]),
                ),
                "renew_lease" => {
                    let lease = lease(&ctx);
                    if args["expected_attempt"] != lease["attempt"] {
                        tool_err(&id, "checkpoint_mismatch", "attempt mismatch")
                    } else if args["expected_run_id"] != lease["run_id"] {
                        tool_err(&id, "lease_expired", "lease run inactive")
                    } else if ctx.expired_lease {
                        tool_err(&id, "lease_expired", "lease expired; claim again")
                    } else {
                        tool_ok(&id, lease)
                    }
                }
                "post_chat" => post_chat(&ctx, &id, &args),
                "list_prs" => tool_ok(&id, json!(ctx.log.lock().unwrap().prs.clone())),
                "open_pr" => {
                    let head_ok = args
                        .get("expected_local_head")
                        .is_none_or(|head| head == DELIVERY_HEAD);
                    if args["expected_attempt"] != json!(1)
                        || args["expected_run_id"] != "run-1"
                        || !head_ok
                        || args.get("bolt_checkpoint").is_some()
                    {
                        tool_err(&id, "checkpoint_mismatch", "invalid open_pr fence")
                    } else if let Some((code, message)) = &ctx.open_pr_error {
                        tool_err(&id, code, message)
                    } else if let Some(response) = &ctx.open_pr_response {
                        tool_ok(&id, response.clone())
                    } else {
                        let pr = json!({
                            "project_id": ctx.project_id,
                            "ticket_id": args["ticket_id"],
                            "branch": args["branch"],
                            "author_agent_id": "agent-1",
                            "pr_id": "PR-1",
                            "head_sha": DELIVERY_HEAD,
                            "status": "open"
                        });
                        ctx.log.lock().unwrap().prs.push(pr.clone());
                        tool_ok(&id, pr)
                    }
                }
                "get_tickets" => tool_ok(
                    &id,
                    json!([{
                        "project_id": ctx.project_id,
                        "ticket_id": "T-1",
                        "title": "Test ticket",
                        "description": "Implement the test ticket.",
                        "status": ctx.ticket_status,
                        "attempts": 1,
                        "assignee": "agent-1"
                    }]),
                ),
                "release_lease" => {
                    let lease = lease(&ctx);
                    if args["expected_attempt"] != lease["attempt"] {
                        tool_err(&id, "checkpoint_mismatch", "attempt mismatch")
                    } else if args["expected_run_id"] != lease["run_id"] {
                        tool_err(&id, "lease_expired", "lease run inactive")
                    } else if ctx.expired_lease {
                        tool_err(&id, "lease_expired", "lease run inactive")
                    } else {
                        tool_ok(&id, json!({"released": true, "ticket_status": "ready"}))
                    }
                }
                _ => tool_err(&id, "not_found", &format!("unexpected tool: {name}")),
            }
        }
        _ => tool_err(&id, "rpc", "unexpected method"),
    };
    axum::Json(response).into_response()
}

fn find_node() -> String {
    if let Ok(node) = std::env::var("WORKER_NODE") {
        if !node.trim().is_empty() {
            return node;
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("node");
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    "/usr/local/bin/node".into()
}

struct Fixture {
    tmp: TempDir,
    capture: PathBuf,
    data_dir: PathBuf,
    workspace: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new("child-env");
        let root = tmp.path();
        let src = root.join("src");
        let data_dir = root.join("data");
        let workspace = root.join("workspace");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        let capture = root.join("capture.json");
        let capture_literal = serde_json::to_string(capture.to_str().unwrap()).unwrap();
        // Stand-in for the Pi Durable child: record the closed environment and
        // the supervisor's open message, then exit so WORKER_ONCE terminates.
        let script = format!(
            r#"const fs = require("node:fs");
let input = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {{
  input += chunk;
  const end = input.indexOf("\n");
  if (end === -1) return;
  const open = JSON.parse(input.slice(0, end));
  fs.writeFileSync({capture_literal}, JSON.stringify({{
    argv: process.argv,
    env: process.env,
    open
  }}));
  process.exit(0);
}});
"#
        );
        fs::write(src.join("agent-child.js"), script).unwrap();
        Self {
            tmp,
            capture,
            data_dir,
            workspace,
        }
    }
    fn root(&self) -> &Path {
        self.tmp.path()
    }
}

async fn capture_child(extra_env: &[(&str, &str)], stack: Value) -> (Value, String) {
    let fixture = Fixture::new();
    let mock = Mock::new(
        "default",
        fixture.root().to_string_lossy().into_owned(),
        stack,
    );
    let app = Router::new()
        .route("/mcp", post(mcp_handler))
        .with_state(mock);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let data_dir = fixture.data_dir.to_string_lossy().into_owned();
    let workspace = fixture.workspace.to_string_lossy().into_owned();
    let mut env = vec![
        ("PROJECT_ID".to_string(), "default".to_string()),
        ("WORKER_ID".to_string(), "worker-1".to_string()),
        ("AGENT_ID".to_string(), "agent-1".to_string()),
        ("ORCHESTRATOR_TOKEN".to_string(), TOKEN.to_string()),
        (
            "ORCHESTRATOR_MCP_URL".to_string(),
            format!("http://127.0.0.1:{}/mcp", addr.port()),
        ),
        ("WORKER_ONCE".to_string(), "1".to_string()),
        ("WORKER_DATA_DIR".to_string(), data_dir),
        ("WORKER_WORKSPACE_ROOT".to_string(), workspace),
        ("WORKER_NODE".to_string(), find_node()),
        (
            "MODEL_PROXY_URL".to_string(),
            "http://proxy:4000".to_string(),
        ),
        ("WORKER_TIMEOUT_SECONDS".to_string(), "10".to_string()),
    ];
    for (key, value) in extra_env {
        env.retain(|(k, _)| k != key);
        env.push((key.to_string(), value.to_string()));
    }

    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_worker"));
    cmd.env_clear();
    for (key, value) in &env {
        cmd.env(key, value);
    }
    cmd.current_dir(fixture.root());
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(20), cmd.output())
        .await
        .expect("worker test timed out")
        .unwrap();
    server.abort();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let raw = fs::read(&fixture.capture).unwrap_or_else(|e| {
        panic!(
            "child did not capture environment ({e}): status={:?} stderr={stderr}",
            out.status
        )
    });
    let captured: Value = serde_json::from_slice(&raw).unwrap();
    (captured, stderr)
}

async fn start_mock(mock: Mock) -> (u16, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/mcp", post(mcp_handler))
        .with_state(mock);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, server)
}

fn worker_env(root: &Path, port: u16) -> Vec<(String, String)> {
    vec![
        ("PROJECT_ID".to_string(), "default".to_string()),
        ("WORKER_ID".to_string(), "worker-1".to_string()),
        ("AGENT_ID".to_string(), "agent-1".to_string()),
        ("ORCHESTRATOR_TOKEN".to_string(), TOKEN.to_string()),
        (
            "ORCHESTRATOR_MCP_URL".to_string(),
            format!("http://127.0.0.1:{port}/mcp"),
        ),
        ("WORKER_ONCE".to_string(), "1".to_string()),
        (
            "WORKER_DATA_DIR".to_string(),
            root.join("data").to_string_lossy().into_owned(),
        ),
        (
            "WORKER_WORKSPACE_ROOT".to_string(),
            root.join("workspace").to_string_lossy().into_owned(),
        ),
        ("WORKER_NODE".to_string(), find_node()),
        (
            "MODEL_PROXY_URL".to_string(),
            "http://proxy:4000".to_string(),
        ),
        ("WORKER_TIMEOUT_SECONDS".to_string(), "10".to_string()),
    ]
}

async fn run_worker_in(root: &Path, env: &[(String, String)]) -> Output {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_worker"));
    cmd.env_clear();
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.current_dir(root);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(20), cmd.output())
        .await
        .expect("worker test timed out")
        .unwrap()
}

#[tokio::test]
async fn q_post_chat_persists_receipt_and_replays_without_duplicate() {
    let tmp = TempDir::new("q-chat");
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("data")).unwrap();
    fs::create_dir_all(root.join("workspace")).unwrap();
    let responses = root.join("responses.jsonl");
    let responses_literal = serde_json::to_string(responses.to_str().unwrap()).unwrap();
    let script = format!(
        r#"const fs = require("node:fs");
let buffer = "";
let fresh = false;
const reply = (value) => process.stdout.write(JSON.stringify(value) + "\n");
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {{
  buffer += chunk;
  let end;
  while ((end = buffer.indexOf("\n")) !== -1) {{
    const line = buffer.slice(0, end);
    buffer = buffer.slice(end + 1);
    const msg = JSON.parse(line);
    if (msg.type === "open") {{
      fresh = msg.fresh === true;
      fs.appendFileSync({responses_literal}, JSON.stringify({{open: msg}}) + "\n");
      reply({{type:"opened",checkoutDir:"/tmp/checkout",reused:false}});
    }} else if (msg.type === "run") {{
      reply({{type:"mcp_call",id:1,name:"post_chat",args:{{
        message:"hello",request_id:"q-chat:1111111111111111"
      }}}});
    }} else if (msg.type === "mcp_response") {{
      fs.appendFileSync({responses_literal}, JSON.stringify({{response: msg}}) + "\n");
      if (fresh) {{
        process.exit(0);
      }} else {{
        reply({{type:"result",result:{{status:"failed",settled:{{reason:"test"}},commitError:null}}}});
      }}
    }} else if (msg.type === "close" || msg.type === "abort") {{
      process.exit(0);
    }}
  }}
}});
"#
    );
    fs::write(root.join("src/agent-child.js"), script).unwrap();

    let mock = Mock::new("default", root.to_string_lossy().into_owned(), json!({}));
    let log = mock.log.clone();
    let (port, server) = start_mock(mock).await;
    let env = worker_env(root, port);

    let first = run_worker_in(root, &env).await;
    assert!(!first.status.success(), "first worker run crashed");
    let state_file = root.join("data/state.json");
    let state = load(
        &state_file,
        json!({"version":1,"job":null,"pending_claim":null}),
    )
    .unwrap();
    let receipts = state["job"]["chat_receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0]["request_id"], "q-chat:1111111111111111");
    assert_eq!(receipts[0]["sender"], "agent-1");
    assert_eq!(receipts[0]["message"], "hello");
    assert_eq!(receipts[0]["message_id"], 1);

    let second = run_worker_in(root, &env).await;
    assert!(
        second.status.success(),
        "second worker run failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    server.abort();
    let state = load(
        &state_file,
        json!({"version":1,"job":null,"pending_claim":null}),
    )
    .unwrap();
    assert!(state["job"].is_null());

    let log = log.lock().unwrap();
    let calls: Vec<&Value> = log
        .calls
        .iter()
        .filter(|call| call["name"] == "post_chat")
        .collect();
    assert_eq!(calls.len(), 1, "duplicate post_chat call: {:?}", log.calls);
    let args = &calls[0]["args"];
    assert_eq!(args["sender"], "agent-1");
    assert_eq!(args["message"], "hello");
    assert_eq!(args["expected_run_id"], "run-1");
    assert_eq!(args["request_id"], "q-chat:1111111111111111");
    let index = log
        .calls
        .iter()
        .position(|call| call["name"] == "post_chat")
        .unwrap();
    assert_eq!(log.calls[index - 1]["name"], "renew_lease");
    assert_eq!(log.chats.len(), 1);

    let lines = fs::read_to_string(&responses).unwrap();
    let entries: Vec<Value> = lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let replies: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry.get("response").is_some())
        .collect();
    assert_eq!(replies.len(), 2);
    for reply in replies {
        assert_eq!(reply["response"]["ok"], true);
        assert_eq!(reply["response"]["result"]["message_id"], 1);
        assert_eq!(reply["response"]["result"]["sender"], "agent-1");
    }
}

const Q_DELIVERY_SCRIPT: &str = r#"const fs = require("node:fs");
let buffer = "";
const reply = (value) => process.stdout.write(JSON.stringify(value) + "\n");
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let end;
  while ((end = buffer.indexOf("\n")) !== -1) {
    const line = buffer.slice(0, end);
    buffer = buffer.slice(end + 1);
    const msg = JSON.parse(line);
    if (msg.type === "open") {
      reply({type:"opened",checkoutDir:"/tmp/checkout",reused:false});
    } else if (msg.type === "run") {
      reply({type:"result",result:{status:"done",answer:"done",commitError:null,commitHead:"__HEAD__"}});
    } else if (msg.type === "close" || msg.type === "abort") {
      process.exit(0);
    }
  }
});
"#;

async fn run_q_delivery(github_repo: &str) -> (Vec<Value>, Output) {
    let tmp = TempDir::new("q-delivery");
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("data")).unwrap();
    fs::create_dir_all(root.join("workspace")).unwrap();
    fs::write(
        root.join("src/agent-child.js"),
        Q_DELIVERY_SCRIPT.replace("__HEAD__", DELIVERY_HEAD),
    )
    .unwrap();
    let mock = Mock::new("default", root.to_string_lossy().into_owned(), json!({}))
        .with_github_repo(github_repo);
    let log = mock.log.clone();
    let (port, server) = start_mock(mock).await;
    let out = run_worker_in(root, &worker_env(root, port)).await;
    server.abort();
    let calls = log.lock().unwrap().calls.clone();
    (calls, out)
}

#[tokio::test]
async fn q_delivery_renews_lease_and_sends_local_checkpoint_fence() {
    let (calls, out) = run_q_delivery("").await;
    assert!(
        out.status.success(),
        "worker failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let renew_index = calls
        .iter()
        .position(|call| call["name"] == "renew_lease")
        .expect("renew_lease");
    let open_index = calls
        .iter()
        .position(|call| call["name"] == "open_pr")
        .expect("open_pr");
    let release_index = calls
        .iter()
        .position(|call| call["name"] == "release_lease")
        .expect("release_lease");
    assert!(renew_index < open_index, "calls: {calls:?}");
    assert!(open_index < release_index, "calls: {calls:?}");
    let renew = &calls[renew_index]["args"];
    assert_eq!(renew["expected_attempt"], 1);
    assert_eq!(renew["expected_run_id"], "run-1");
    let open = &calls[open_index]["args"];
    assert_eq!(open["expected_local_head"], DELIVERY_HEAD);
    assert_eq!(open["expected_attempt"], 1);
    assert_eq!(open["expected_run_id"], "run-1");
    assert!(
        open.get("bolt_checkpoint").is_none(),
        "unexpected bolt flag: {open}"
    );
    let release = &calls[release_index]["args"];
    assert_eq!(release["expected_attempt"], 1);
    assert_eq!(release["expected_run_id"], "run-1");
    assert_eq!(release["final_status"], "completed");
}

#[tokio::test]
async fn q_delivery_omits_local_head_for_github_linked_project() {
    let (calls, out) = run_q_delivery("example/project").await;
    assert!(
        out.status.success(),
        "worker failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let renew_index = calls
        .iter()
        .position(|call| call["name"] == "renew_lease")
        .expect("renew_lease");
    let open_index = calls
        .iter()
        .position(|call| call["name"] == "open_pr")
        .expect("open_pr");
    let release_index = calls
        .iter()
        .position(|call| call["name"] == "release_lease")
        .expect("release_lease");
    assert!(renew_index < open_index, "calls: {calls:?}");
    assert!(open_index < release_index, "calls: {calls:?}");
    let open = &calls[open_index]["args"];
    assert!(open.get("expected_local_head").is_none(), "args: {open}");
    assert_eq!(open["expected_attempt"], 1);
    assert_eq!(open["expected_run_id"], "run-1");
    assert!(open.get("bolt_checkpoint").is_none(), "args: {open}");
}

const Q_CHILD_OPEN_PR_SCRIPT: &str = r#"let buffer = "";
const reply = (value) => process.stdout.write(JSON.stringify(value) + "\n");
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let end;
  while ((end = buffer.indexOf("\n")) !== -1) {
    const line = buffer.slice(0, end);
    buffer = buffer.slice(end + 1);
    const msg = JSON.parse(line);
    if (msg.type === "open") {
      reply({type:"opened",checkoutDir:"/tmp/checkout",reused:false});
    } else if (msg.type === "run") {
      reply({type:"mcp_call",id:1,name:"post_chat",args:{
        message:"progress",request_id:"q-chat:1111111111111111"
      }});
    } else if (msg.type === "mcp_response") {
      if (msg.id === 1) {
        if (!msg.ok) process.exit(4);
        reply({type:"mcp_call",id:2,name:"open_pr",args:{
          title:"Explicit title",description:"Explicit description"
        }});
      } else if (msg.id === 2) {
        if (!msg.ok) process.exit(5);
        reply({type:"result",result:{status:"done",answer:"done",commitError:null,commitHead:"__HEAD__"}});
      }
    } else if (msg.type === "close" || msg.type === "abort") {
      process.exit(0);
    }
  }
});
"#;

async fn run_q_child_open_pr(configure: impl FnOnce(Mock) -> Mock) -> (Vec<Value>, Value, Output) {
    let tmp = TempDir::new("q-child-open-pr");
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("data")).unwrap();
    fs::create_dir_all(root.join("workspace")).unwrap();
    fs::write(
        root.join("src/agent-child.js"),
        Q_CHILD_OPEN_PR_SCRIPT.replace("__HEAD__", DELIVERY_HEAD),
    )
    .unwrap();
    let mock = configure(Mock::new(
        "default",
        root.to_string_lossy().into_owned(),
        json!({}),
    ));
    let log = mock.log.clone();
    let (port, server) = start_mock(mock).await;
    let out = run_worker_in(root, &worker_env(root, port)).await;
    server.abort();
    let state = load(
        &root.join("data/state.json"),
        json!({"version":1,"job":null,"pending_claim":null}),
    )
    .unwrap();
    let calls = log.lock().unwrap().calls.clone();
    (calls, state, out)
}

#[tokio::test]
async fn q_child_open_pr_renews_and_sends_current_lease_fences() {
    let (calls, state, out) = run_q_child_open_pr(|mock| mock).await;
    assert!(
        out.status.success(),
        "worker failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(state["job"].is_null(), "state: {state}");
    let post_index = calls
        .iter()
        .position(|call| call["name"] == "post_chat")
        .expect("post_chat");
    assert_eq!(calls[post_index - 1]["name"], "renew_lease");
    let open_calls: Vec<usize> = calls
        .iter()
        .enumerate()
        .filter(|(_, call)| call["name"] == "open_pr")
        .map(|(index, _)| index)
        .collect();
    assert_eq!(open_calls.len(), 1, "calls: {calls:?}");
    let open_index = open_calls[0];
    assert!(post_index < open_index, "calls: {calls:?}");
    assert_eq!(calls[open_index - 1]["name"], "renew_lease");
    let renew = &calls[open_index - 1]["args"];
    assert_eq!(renew["expected_attempt"], 1);
    assert_eq!(renew["expected_run_id"], "run-1");
    let open = &calls[open_index]["args"];
    assert_eq!(open["expected_attempt"], 1);
    assert_eq!(open["expected_run_id"], "run-1");
    assert_eq!(open["title"], "Explicit title");
    assert_eq!(open["description"], "Explicit description");
    assert!(open.get("expected_local_head").is_none(), "args: {open}");
    assert!(open.get("bolt_checkpoint").is_none(), "args: {open}");
    let release_index = calls
        .iter()
        .position(|call| call["name"] == "release_lease")
        .expect("release_lease");
    assert!(open_index < release_index, "calls: {calls:?}");
    assert_eq!(calls[release_index]["args"]["final_status"], "completed");
}

#[tokio::test]
async fn q_child_open_pr_rejects_mismatched_identity_or_head_without_mutation() {
    let good = json!({
        "project_id": "default",
        "ticket_id": "T-1",
        "branch": "feat/T-1-attempt-1",
        "author_agent_id": "agent-1",
        "pr_id": "PR-1",
        "head_sha": DELIVERY_HEAD,
        "status": "open"
    });
    for (key, value) in [
        ("project_id", json!("other")),
        ("ticket_id", json!("T-2")),
        ("branch", json!("feat/other")),
        ("author_agent_id", json!("other-agent")),
        ("status", json!("closed")),
        ("pr_id", json!("")),
        ("head_sha", json!("abc")),
        ("head_sha", json!("0".repeat(40))),
        ("head_sha", json!("A".repeat(40))),
    ] {
        let mut bad = good.clone();
        bad[key] = value.clone();
        let (calls, state, out) = run_q_child_open_pr(|mock| mock.with_open_pr_response(bad)).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "{key}={value}: worker unexpectedly succeeded"
        );
        assert!(
            stderr.contains("reconciliation required"),
            "{key}={value}: {stderr}"
        );
        assert!(
            !state["job"].is_null(),
            "{key}={value}: state was cleared: {state}"
        );
        assert!(
            state["job"]["pr_id"].is_null(),
            "{key}={value}: pr_id persisted: {:?}",
            state["job"]
        );
        assert!(
            state["job"].get("q_opened_head").is_none(),
            "{key}={value}: q_opened_head persisted: {:?}",
            state["job"]
        );
        let open_calls: Vec<&Value> = calls
            .iter()
            .filter(|call| call["name"] == "open_pr")
            .collect();
        assert_eq!(open_calls.len(), 1, "{key}={value}: {calls:?}");
        assert_eq!(open_calls[0]["args"]["expected_attempt"], 1);
        assert_eq!(open_calls[0]["args"]["expected_run_id"], "run-1");
        assert!(
            calls.iter().all(|call| call["name"] != "release_lease"),
            "{key}={value}: release_lease called: {calls:?}"
        );
    }
}

#[tokio::test]
async fn q_child_open_pr_maps_checkpoint_and_stale_lease_errors_to_reconciliation() {
    for (code, message) in [
        ("checkpoint_mismatch", "local checkpoint diverged"),
        ("lease_expired", "lease run inactive"),
    ] {
        let (calls, state, out) =
            run_q_child_open_pr(|mock| mock.with_open_pr_error(code, message)).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "{code}: worker unexpectedly succeeded"
        );
        assert!(
            stderr.contains("reconciliation required"),
            "{code}: {stderr}"
        );
        assert!(!state["job"].is_null(), "{code}: state was cleared");
        assert!(state["job"]["pr_id"].is_null(), "{code}: pr_id persisted");
        assert!(
            state["job"].get("q_opened_head").is_none(),
            "{code}: q_opened_head persisted"
        );
        assert!(
            calls.iter().all(|call| call["name"] != "release_lease"),
            "{code}: release_lease called: {calls:?}"
        );
    }
}

#[tokio::test]
async fn child_env_forwards_only_safe_declared_stack_endpoints() {
    let reserved_paths = [
        "NODE_PATH",
        "NPM_CONFIG_CACHE",
        "NPM_CONFIG_PREFIX",
        "NPM_CONFIG_USERCONFIG",
        "NPM_CONFIG_GLOBALCONFIG",
        "PI_CODING_AGENT_DIR",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
    ];
    let mut endpoints = vec![
        json!({"service": "db", "host_env": "PROJECT_DB_HOST", "port_env": "PROJECT_DB_PORT"}),
        json!({"service": "db", "host_env": "PROJECT_DB_PASSWORD", "port_env": "GITHUB_APP_ID"}),
        json!({"service": "db", "host_env": "PATH", "port_env": "HOME"}),
        json!({"service": "db", "host_env": "NODE_OPTIONS", "port_env": "bad-name"}),
        json!({"service": "db", "host_env": "lower_case", "port_env": "PROJECT_DB_EMPTY"}),
        json!({"service": "db", "host_env": "PROJECT_DB_BLANK"}),
    ];
    for key in reserved_paths {
        endpoints.push(json!({"service": "db", "host_env": key}));
    }
    let stack = json!({"mode": "compose", "services": [{"name": "db"}], "endpoints": endpoints});

    let mut extra = vec![
        ("MODEL_PROXY_TOKEN", "proxy-secret"),
        ("DISPLAY", ":42"),
        ("WORKER_DB_HOST", "worker-db.internal"),
        ("WORKER_DB_PORT", "3306"),
        ("WORKER_DB_NAME", "worker_db"),
        ("WORKER_DB_USER", "worker_user"),
        ("WORKER_DB_PASSWORD", "worker-db-secret"),
        ("WORKER_LOG_LEVEL", "debug"),
        ("PROJECT_DB_HOST", "db.internal"),
        ("PROJECT_DB_PORT", "5432"),
        ("PROJECT_DB_EMPTY", ""),
        ("PROJECT_DB_BLANK", "   "),
        ("PROJECT_DB_PASSWORD", "db-secret"),
        ("GITHUB_APP_ID", "12345"),
        ("PROJECT_UNDECLARED", "undeclared-value"),
        ("SUPERVISOR_PRIVATE", "sentinel"),
        ("HOME", "/tmp/evil-home"),
        ("NODE_OPTIONS", "--require /tmp/evil.js"),
    ];
    for key in reserved_paths {
        extra.push((key, "/fixture/operator"));
    }
    let (captured, stderr) = capture_child(&extra, stack.clone()).await;
    let env = &captured["env"];
    assert!(env.is_object(), "missing env: {stderr}");

    // Declared safe stack endpoints present in the worker environment.
    assert_eq!(env["PROJECT_DB_HOST"], "db.internal");
    assert_eq!(env["PROJECT_DB_PORT"], "5432");

    // Legacy allowlisted runtime values are preserved.
    assert_eq!(env["MODEL_PROXY_TOKEN"], "proxy-secret");
    assert_eq!(env["DISPLAY"], ":42");
    assert_eq!(env["WORKER_DB_HOST"], "worker-db.internal");
    assert_eq!(env["WORKER_DB_PORT"], "3306");
    assert_eq!(env["WORKER_DB_NAME"], "worker_db");
    assert_eq!(env["WORKER_DB_USER"], "worker_user");
    assert_eq!(env["WORKER_DB_PASSWORD"], "worker-db-secret");
    assert_eq!(env["WORKER_LOG_LEVEL"], "debug");

    // The closed environment fixed by the supervisor.
    let expected_home = format!(
        "{}/agent/home",
        captured["open"]["config"]["dataDir"].as_str().unwrap()
    );
    assert_eq!(env["HOME"], expected_home);
    assert_eq!(
        env["PATH"],
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
    );
    assert_eq!(env["LANG"], "C.UTF-8");
    assert_eq!(env["LC_ALL"], "C.UTF-8");
    assert_eq!(env["TMPDIR"], "/tmp");
    assert_eq!(env["GIT_TERMINAL_PROMPT"], "0");
    assert_eq!(env["GIT_CONFIG_NOSYSTEM"], "1");
    assert_eq!(env["NODE_ENV"], "production");
    assert_eq!(env["TERM"], "dumb");

    // Secrets, reserved names, invalid names and undeclared values are never forwarded.
    for key in [
        "PROJECT_DB_PASSWORD",
        "GITHUB_APP_ID",
        "PROJECT_UNDECLARED",
        "SUPERVISOR_PRIVATE",
        "ORCHESTRATOR_TOKEN",
        "NODE_OPTIONS",
        "PROJECT_DB_EMPTY",
        "PROJECT_DB_BLANK",
        "bad-name",
        "lower_case",
    ] {
        assert!(env.get(key).is_none(), "{key} leaked into child env");
    }
    for key in reserved_paths {
        assert!(env.get(key).is_none(), "{key} leaked into child env");
    }

    // The child receives the project stack descriptor used by the prompt.
    let open = &captured["open"];
    assert_eq!(open["type"], "open");
    assert_eq!(open["fresh"], true);
    assert_eq!(open["project"]["project_id"], "default");
    assert_eq!(open["project"]["stack"], stack);
    assert_eq!(open["job"]["ticket_id"], "T-1");

    // Default config values surfaced to the child.
    let config = &open["config"];
    assert_eq!(config["projectId"], "default");
    assert_eq!(config["workerId"], "worker-1");
    assert_eq!(config["agentId"], "agent-1");
    assert_eq!(config["baseBranch"], "main");
    assert_eq!(config["maxTurns"], 80);
    assert_eq!(config["modelContextWindow"], 128_000);
    assert_eq!(config["modelMaxTokens"], 16_384);
    assert_eq!(config["modelProxyUrl"], "http://proxy:4000/v1");
    assert_eq!(config["sharedRoot"], config["workspaceRoot"]);
}

#[tokio::test]
async fn custom_config_reaches_child_and_normalizes_proxy_url() {
    let fixture_home_placeholder = TempDir::new("custom-config");
    let shared = fixture_home_placeholder.path().join("shared");
    fs::create_dir_all(&shared).unwrap();
    let shared_str = shared.to_string_lossy().into_owned();
    let capture = capture_child(
        &[
            ("WORKER_SHARED_ROOT", shared_str.as_str()),
            ("BASE_BRANCH", "develop"),
            ("WORKER_MAX_TURNS", "7"),
            ("WORKER_MODEL_CONTEXT_WINDOW", "64000"),
            ("WORKER_MODEL_MAX_TOKENS", "2048"),
            ("MODEL_PROXY_URL", "http://proxy:4000/api"),
            ("WORKER_LEASE_SECONDS", "60"),
            ("WORKER_RENEW_INTERVAL_MS", "1000"),
        ],
        json!({"mode": "generic", "services": [], "endpoints": []}),
    )
    .await;
    let config = &capture.0["open"]["config"];
    assert_eq!(config["sharedRoot"], shared_str.as_str());
    assert_eq!(config["baseBranch"], "develop");
    assert_eq!(config["maxTurns"], 7);
    assert_eq!(config["modelContextWindow"], 64_000);
    assert_eq!(config["modelMaxTokens"], 2_048);
    assert_eq!(config["modelProxyUrl"], "http://proxy:4000/api/v1");
}

#[tokio::test]
async fn recovery_release_expired_lease_confirms_ticket_state_with_fences() {
    let tmp = TempDir::new("expired-release");
    let root = tmp.path();
    fs::create_dir_all(root.join("data")).unwrap();
    fs::create_dir_all(root.join("workspace")).unwrap();
    let mock = Mock::new("default", root.to_string_lossy().into_owned(), json!({}))
        .with_expired_lease("in_review");
    let log = mock.log.clone();
    let mut expired_lease = lease(&mock);
    expired_lease["expires_at"] = json!((chrono::Utc::now() - chrono::Duration::seconds(5))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    let state_file = root.join("data/state.json");
    save(
        &state_file,
        &json!({
            "version": 1,
            "pending_claim": null,
            "job": {
                "executor": "q",
                "project_id": "default",
                "worker_id": "worker-1",
                "agent_id": "agent-1",
                "ticket_id": "T-1",
                "durable_task_id": "default/T-1/attempt-1",
                "attempt": 1,
                "run_id": "run-1",
                "lease": expired_lease,
                "lease_expires_at": expired_lease["expires_at"]
            }
        }),
    )
    .unwrap();
    let (port, server) = start_mock(mock).await;
    let out = run_worker_in(root, &worker_env(root, port)).await;
    server.abort();
    assert!(
        out.status.success(),
        "worker failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = log.lock().unwrap().calls.clone();
    let renew = calls
        .iter()
        .find(|call| call["name"] == "renew_lease")
        .expect("renew_lease");
    assert_eq!(renew["args"]["expected_attempt"], 1);
    assert_eq!(renew["args"]["expected_run_id"], "run-1");
    let release = calls
        .iter()
        .find(|call| call["name"] == "release_lease")
        .expect("release_lease");
    assert_eq!(release["args"]["expected_attempt"], 1);
    assert_eq!(release["args"]["expected_run_id"], "run-1");
    assert_eq!(release["args"]["final_status"], "completed");
    let tickets_calls = calls
        .iter()
        .filter(|call| call["name"] == "get_tickets")
        .count();
    assert_eq!(
        tickets_calls, 2,
        "release fallback must confirm ticket state after lease_expired: {calls:?}"
    );
    assert!(load(
        &state_file,
        json!({"version":1,"job":null,"pending_claim":null}),
    )
    .unwrap()["job"]
        .is_null());
}

#[derive(Clone)]
struct SwitchProject {
    project_id: String,
    token: String,
    ticket_status: String,
    lease_active: bool,
    run_id: String,
    attempt: u64,
    pr: Option<Value>,
    chats: Vec<Value>,
    open_pr_calls: u32,
    post_chat_calls: u32,
}

struct SwitchState {
    calls: Vec<Value>,
    projects: std::collections::HashMap<String, SwitchProject>,
    release_blocked: bool,
}

#[derive(Clone)]
struct SwitchMock {
    root: String,
    state: std::sync::Arc<std::sync::Mutex<SwitchState>>,
    release_seen: std::sync::Arc<tokio::sync::Notify>,
    release_allowed: std::sync::Arc<tokio::sync::Notify>,
}

impl SwitchMock {
    fn new(root: &Path) -> Self {
        let mut projects = std::collections::HashMap::new();
        for (project_id, token) in [("alpha", "wrk_alpha"), ("beta", "wrk_beta")] {
            projects.insert(
                project_id.to_string(),
                SwitchProject {
                    project_id: project_id.to_string(),
                    token: token.to_string(),
                    ticket_status: "ready".to_string(),
                    lease_active: false,
                    run_id: format!("RUN-{project_id}-0001"),
                    attempt: 1,
                    pr: None,
                    chats: Vec::new(),
                    open_pr_calls: 0,
                    post_chat_calls: 0,
                },
            );
        }
        Self {
            root: root.to_string_lossy().into_owned(),
            state: std::sync::Arc::new(std::sync::Mutex::new(SwitchState {
                calls: Vec::new(),
                projects,
                release_blocked: true,
            })),
            release_seen: std::sync::Arc::new(tokio::sync::Notify::new()),
            release_allowed: std::sync::Arc::new(tokio::sync::Notify::new()),
        }
    }

    fn branch(project_id: &str) -> String {
        let _ = project_id;
        "feat/T-1-attempt-1".to_string()
    }

    fn ticket(p: &SwitchProject) -> Value {
        json!({
            "project_id": p.project_id,
            "ticket_id": "T-1",
            "title": format!("{} ticket", p.project_id),
            "description": format!("desc {}", p.project_id),
            "status": p.ticket_status,
            "attempts": p.attempt
        })
    }

    fn lease(p: &SwitchProject) -> Value {
        json!({
            "project_id": p.project_id,
            "ticket_id": "T-1",
            "agent_id": "agent-1",
            "worker_id": "worker-1",
            "durable_task_id": format!("{}/T-1/attempt-1", p.project_id),
            "attempt": p.attempt,
            "run_id": p.run_id,
            "expires_at": (chrono::Utc::now() + chrono::Duration::seconds(300))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        })
    }

    fn run(p: &SwitchProject) -> Value {
        json!({
            "run_id": p.run_id,
            "attempt": p.attempt,
            "durable_task_id": format!("{}/T-1/attempt-1", p.project_id),
            "project_id": p.project_id,
            "ticket_id": "T-1",
            "agent_id": "agent-1",
            "worker_id": "worker-1",
            "status": "running"
        })
    }

    fn project_snapshot(&self, project_id: &str) -> Value {
        let state = self.state.lock().unwrap();
        let p = state.projects.get(project_id).unwrap();
        json!({
            "ticket_status": p.ticket_status,
            "lease_active": p.lease_active,
            "run_id": p.run_id,
            "pr": p.pr,
            "chats": p.chats,
            "open_pr_calls": p.open_pr_calls,
            "post_chat_calls": p.post_chat_calls,
        })
    }
}

async fn switch_mcp_handler(
    State(mock): State<SwitchMock>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let auth = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let token = auth.strip_prefix("Bearer ").unwrap_or("");
    let payload: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));
    let Some(id) = payload.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };
    let method = payload["method"].as_str().unwrap_or("");
    if method == "initialize" {
        return axum::Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "switch-mock", "version": "0.1.0"}
            }
        }))
        .into_response();
    }
    if method != "tools/call" {
        return axum::Json(tool_err(&id, "rpc", "unexpected method")).into_response();
    }
    let name = payload["params"]["name"].as_str().unwrap_or("");
    let args = payload["params"]["arguments"].clone();

    let project_id = {
        let state = mock.state.lock().unwrap();
        state
            .projects
            .iter()
            .find(|(_, p)| p.token == token)
            .map(|(id, _)| id.clone())
    };
    let Some(project_id) = project_id else {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    };

    {
        let mut state = mock.state.lock().unwrap();
        state.calls.push(json!({
            "name": name,
            "args": args,
            "token_project": project_id,
        }));
    }

    if name == "list_projects" {
        let projects: Vec<Value> = ["alpha", "beta"]
            .iter()
            .map(|pid| {
                json!({
                    "project_id": pid,
                    "repo_path": mock.root,
                    "github_repo": "",
                    "effective_profile": {},
                    "stack": {"mode": "generic", "services": [], "endpoints": []}
                })
            })
            .collect();
        return axum::Json(tool_ok(&id, json!(projects))).into_response();
    }

    if args["project_id"] != json!(project_id) {
        return axum::Json(tool_err(&id, "cross_project", "project mismatch")).into_response();
    }

    let response = match name {
        "claim_ticket" => {
            let mut state = mock.state.lock().unwrap();
            let p = state.projects.get_mut(&project_id).unwrap();
            if p.ticket_status != "ready" {
                tool_err(&id, "no_ready_ticket", "no ready ticket")
            } else {
                p.ticket_status = "in_progress".to_string();
                p.lease_active = true;
                let p = p.clone();
                tool_ok(
                    &id,
                    json!({
                        "ticket": SwitchMock::ticket(&p),
                        "run": SwitchMock::run(&p),
                        "lease": SwitchMock::lease(&p),
                        "model_decision": {"model_alias": "worker-fast", "effort": "low"},
                        "effective_profile": {}
                    }),
                )
            }
        }
        "renew_lease" => {
            let state = mock.state.lock().unwrap();
            let p = state.projects.get(&project_id).unwrap();
            if !p.lease_active
                || args["expected_run_id"] != json!(p.run_id)
                || args["expected_attempt"] != json!(p.attempt)
            {
                tool_err(&id, "lease_expired", "lease expired")
            } else {
                tool_ok(&id, SwitchMock::lease(p))
            }
        }
        "post_chat" => {
            let mut state = mock.state.lock().unwrap();
            let p = state.projects.get_mut(&project_id).unwrap();
            p.post_chat_calls += 1;
            if args["expected_run_id"] != json!(p.run_id) || args["sender"] != "agent-1" {
                tool_err(&id, "lease_expired", "chat run inactive")
            } else if let Some(existing) = p
                .chats
                .iter()
                .find(|chat| chat["request_id"] == args["request_id"])
            {
                if existing["message"] != args["message"] {
                    tool_err(&id, "conflict", "request_id reused")
                } else {
                    tool_ok(&id, existing["response"].clone())
                }
            } else {
                let response = json!({
                    "project_id": p.project_id,
                    "message_id": p.chats.len() + 1,
                    "sender": "agent-1",
                    "message": args["message"],
                    "created_at": "2026-01-01T00:00:00Z"
                });
                p.chats.push(json!({
                    "request_id": args["request_id"],
                    "sender": "agent-1",
                    "message": args["message"],
                    "response": response.clone()
                }));
                tool_ok(&id, response)
            }
        }
        "list_prs" => {
            let state = mock.state.lock().unwrap();
            let p = state.projects.get(&project_id).unwrap();
            let prs =
                p.pr.as_ref()
                    .filter(|pr| pr["status"] == "open")
                    .map(|pr| vec![pr.clone()])
                    .unwrap_or_default();
            tool_ok(&id, json!(prs))
        }
        "open_pr" => {
            let mut state = mock.state.lock().unwrap();
            let p = state.projects.get_mut(&project_id).unwrap();
            p.open_pr_calls += 1;
            if p.pr.is_some() {
                tool_err(&id, "conflict", "PR already exists")
            } else if args["expected_attempt"] != json!(p.attempt)
                || args["expected_run_id"] != json!(p.run_id)
                || args.get("expected_local_head").and_then(Value::as_str) != Some(DELIVERY_HEAD)
                || args.get("bolt_checkpoint").is_some()
                || args["branch"] != json!(SwitchMock::branch(&project_id))
            {
                tool_err(&id, "checkpoint_mismatch", "bad open_pr fence")
            } else {
                let pr = json!({
                    "project_id": p.project_id,
                    "ticket_id": "T-1",
                    "branch": SwitchMock::branch(&project_id),
                    "author_agent_id": "agent-1",
                    "pr_id": format!("PR-{}", p.project_id),
                    "head_sha": DELIVERY_HEAD,
                    "status": "open"
                });
                p.pr = Some(pr.clone());
                tool_ok(&id, pr)
            }
        }
        "get_tickets" => {
            let state = mock.state.lock().unwrap();
            let p = state.projects.get(&project_id).unwrap();
            tool_ok(&id, json!([SwitchMock::ticket(p)]))
        }
        "release_lease" => {
            let should_block = {
                let mut state = mock.state.lock().unwrap();
                let should_block = project_id == "alpha" && state.release_blocked;
                if should_block {
                    state.release_blocked = false;
                }
                should_block
            };
            if should_block {
                mock.release_seen.notify_one();
                mock.release_allowed.notified().await;
                // The worker is killed before this response can commit.
                return axum::Json(tool_err(&id, "transport", "simulated kill")).into_response();
            }
            let mut state = mock.state.lock().unwrap();
            let p = state.projects.get_mut(&project_id).unwrap();
            if !p.lease_active
                || args["expected_attempt"] != json!(p.attempt)
                || args["expected_run_id"] != json!(p.run_id)
            {
                tool_err(&id, "not_found", "lease not found")
            } else {
                p.lease_active = false;
                p.ticket_status = "in_review".to_string();
                tool_ok(
                    &id,
                    json!({
                        "released": true,
                        "project_id": p.project_id,
                        "ticket_id": "T-1",
                        "run_id": p.run_id,
                        "attempt": p.attempt,
                        "final_status": args["final_status"],
                        "ticket_status": "in_review"
                    }),
                )
            }
        }
        _ => tool_err(&id, "not_found", &format!("unexpected tool: {name}")),
    };
    axum::Json(response).into_response()
}

fn switch_worker_env(
    root: &Path,
    port: u16,
    project_id: &str,
    token: &str,
) -> Vec<(String, String)> {
    let project_root = root.join(project_id);
    fs::create_dir_all(project_root.join("data")).unwrap();
    fs::create_dir_all(project_root.join("workspace")).unwrap();
    vec![
        ("PROJECT_ID".to_string(), project_id.to_string()),
        ("WORKER_ID".to_string(), "worker-1".to_string()),
        ("AGENT_ID".to_string(), "agent-1".to_string()),
        ("ORCHESTRATOR_TOKEN".to_string(), token.to_string()),
        (
            "ORCHESTRATOR_MCP_URL".to_string(),
            format!("http://127.0.0.1:{port}/mcp"),
        ),
        ("WORKER_ONCE".to_string(), "1".to_string()),
        (
            "WORKER_DATA_DIR".to_string(),
            project_root.join("data").to_string_lossy().into_owned(),
        ),
        (
            "WORKER_WORKSPACE_ROOT".to_string(),
            project_root
                .join("workspace")
                .to_string_lossy()
                .into_owned(),
        ),
        ("WORKER_NODE".to_string(), find_node()),
        (
            "MODEL_PROXY_URL".to_string(),
            "http://proxy:4000".to_string(),
        ),
        ("WORKER_TIMEOUT_SECONDS".to_string(), "10".to_string()),
    ]
}

fn switch_script() -> String {
    format!(
        r#"let buffer = "";
let projectId = "";
const reply = (value) => process.stdout.write(JSON.stringify(value) + "\n");
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {{
  buffer += chunk;
  let end;
  while ((end = buffer.indexOf("\n")) !== -1) {{
    const line = buffer.slice(0, end);
    buffer = buffer.slice(end + 1);
    const msg = JSON.parse(line);
    if (msg.type === "open") {{
      projectId = msg.job.project_id;
      reply({{type:"opened",checkoutDir:"/tmp/checkout",reused:false}});
    }} else if (msg.type === "run") {{
      reply({{type:"mcp_call",id:1,name:"post_chat",args:{{
        message:"hello-" + projectId,
        request_id:"q-chat:switch-test"
      }}}});
    }} else if (msg.type === "mcp_response") {{
      if (msg.id === 1) {{
        reply({{type:"result",result:{{
          status:"done",
          answer:"done-" + projectId,
          commitError:null,
          commitHead:"{DELIVERY_HEAD}"
        }}}});
      }}
    }} else if (msg.type === "close" || msg.type === "abort") {{
      process.exit(0);
    }}
  }}
}});
"#
    )
}

#[tokio::test]
async fn physical_worker_kill_resume_and_project_switch_are_isolated() {
    let tmp = TempDir::new("switch");
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/agent-child.js"), switch_script()).unwrap();

    let mock = SwitchMock::new(root);
    let app = Router::new()
        .route("/mcp", post(switch_mcp_handler))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Start alpha and wait until it has posted chat, opened a PR and is about
    // to release the lease; then kill the worker process before release.
    let alpha_env = switch_worker_env(root, port, "alpha", "wrk_alpha");
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_worker"));
    cmd.env_clear();
    for (key, value) in &alpha_env {
        cmd.env(key, value);
    }
    cmd.current_dir(root);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut first = cmd.spawn().unwrap();
    tokio::time::timeout(Duration::from_secs(20), mock.release_seen.notified())
        .await
        .expect("worker never reached release");
    let pid = first.id().unwrap() as i32;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    let status = tokio::time::timeout(Duration::from_secs(5), first.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    mock.release_allowed.notify_one();

    let alpha_before = mock.project_snapshot("alpha");
    assert_eq!(alpha_before["chats"].as_array().unwrap().len(), 1);
    assert_eq!(alpha_before["open_pr_calls"], 1);
    assert_eq!(alpha_before["ticket_status"], "in_progress");
    assert_eq!(alpha_before["lease_active"], true);
    assert!(alpha_before["pr"].is_object());
    let alpha_state_file = root.join("alpha/data/state.json");
    let state = load(
        &alpha_state_file,
        json!({"version":1,"job":null,"pending_claim":null}),
    )
    .unwrap();
    assert_eq!(state["job"]["project_id"], "alpha");
    assert_eq!(state["job"]["delivery"]["status"], "done");
    assert_eq!(state["job"]["chat_receipts"].as_array().unwrap().len(), 1);

    // Resume alpha: it must reuse the existing PR and chat receipt without
    // issuing duplicate open_pr or post_chat calls, then release the lease.
    let resumed = run_worker_in(root, &alpha_env).await;
    assert!(
        resumed.status.success(),
        "alpha resume failed: {}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let alpha = mock.project_snapshot("alpha");
    assert_eq!(alpha["open_pr_calls"], 1);
    assert_eq!(alpha["post_chat_calls"], 1);
    assert_eq!(alpha["chats"].as_array().unwrap().len(), 1);
    assert_eq!(alpha["ticket_status"], "in_review");
    assert_eq!(alpha["lease_active"], false);
    assert!(load(
        &alpha_state_file,
        json!({"version":1,"job":null,"pending_claim":null})
    )
    .unwrap()["job"]
        .is_null());

    // Switch the single physical worker to beta with the same worker/agent
    // identity and equal ticket ID; beta must get fresh project-scoped state.
    let beta_env = switch_worker_env(root, port, "beta", "wrk_beta");
    let beta_out = run_worker_in(root, &beta_env).await;
    assert!(
        beta_out.status.success(),
        "beta worker failed: {}",
        String::from_utf8_lossy(&beta_out.stderr)
    );
    let beta = mock.project_snapshot("beta");
    assert_eq!(beta["open_pr_calls"], 1);
    assert_eq!(beta["post_chat_calls"], 1);
    assert_eq!(beta["chats"].as_array().unwrap().len(), 1);
    assert_eq!(beta["chats"][0]["message"], "hello-beta");
    assert_eq!(beta["pr"]["pr_id"], "PR-beta");
    assert_eq!(beta["run_id"], "RUN-beta-0001");
    assert_ne!(beta["run_id"], alpha["run_id"]);
    assert_eq!(beta["ticket_status"], "in_review");
    assert_eq!(beta["lease_active"], false);

    // Alpha remains untouched and no call used a foreign token/project.
    let alpha_after = mock.project_snapshot("alpha");
    assert_eq!(alpha_after["open_pr_calls"], 1);
    assert_eq!(alpha_after["post_chat_calls"], 1);
    assert_eq!(alpha_after["chats"][0]["message"], "hello-alpha");
    assert_eq!(alpha_after["pr"]["pr_id"], "PR-alpha");
    let state = mock.state.lock().unwrap();
    for call in &state.calls {
        let expected = call["token_project"].as_str().unwrap();
        if call["name"] == "list_projects" {
            continue;
        }
        assert_eq!(
            call["args"]["project_id"], expected,
            "cross-project call: {call}"
        );
    }
    server.abort();
}
