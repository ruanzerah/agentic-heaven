use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post as axum_post,
    Json, Router,
};
use serde_json::{json, Value};
use std::{path::PathBuf, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, Command},
    sync::{oneshot, Mutex},
    time::timeout,
};

const OWNER_TOKEN: &str = "owner_secret_123";
const WORKSPACE_TOKEN: &str = "workspace_secret_789";
const ACCESS_TOKEN: &str = "console_access_456";

#[derive(Clone, Debug)]
struct Call {
    name: String,
    args: Value,
}

#[derive(Clone, Debug)]
struct ToolError {
    code: String,
    message: String,
}

#[derive(Clone, Debug)]
struct MockState {
    project_id: String,
    expected_token: Option<String>,
    projects: Vec<Value>,
    tickets: Vec<Value>,
    approvals: Vec<Value>,
    chat: Vec<Value>,
    next_chat_id: u64,
    calls: Vec<Call>,
    decisions: Vec<Value>,
    promoted: Vec<Value>,
    tool_error: Option<ToolError>,
    rpc_auth_error: bool,
    structured_wrapper: bool,
}

struct MockOptions {
    token: Option<String>,
    project_id: String,
    projects: Option<Vec<Value>>,
    tickets: Option<Vec<Value>>,
    approvals: Option<Vec<Value>>,
    tool_error: Option<ToolError>,
    rpc_auth_error: bool,
    structured_wrapper: bool,
    port: Option<u16>,
}

impl Default for MockOptions {
    fn default() -> Self {
        Self {
            token: None,
            project_id: "default".into(),
            projects: None,
            tickets: None,
            approvals: None,
            tool_error: None,
            rpc_auth_error: false,
            structured_wrapper: false,
            port: None,
        }
    }
}

impl MockOptions {
    fn token(token: &str) -> Self {
        Self {
            token: Some(token.into()),
            ..Default::default()
        }
    }
}

fn default_projects(project_id: &str) -> Vec<Value> {
    vec![json!({
        "project_id": project_id,
        "repo_path": format!("/repos/{project_id}"),
        "ci_config": {"checks": ["test"]},
        "smoke_test_cmd": "npm test",
        "required_approvals": 1,
        "ticket_ready_mode": "manual",
        "human_approval_required": true,
        "github_repo": "ruanzerah/agentic-heaven",
        "model_policy": {},
        "validation_config": {},
        "auto_merge": false,
        "status": "active",
        "created_at": "2026-12-19T00:00:00Z",
        "updated_at": "2026-12-19T00:00:00Z",
    })]
}

fn default_tickets() -> Vec<Value> {
    vec![
        json!({
            "ticket_id": "T-0001",
            "title": "Ticket in backlog",
            "description": "desc",
            "status": "backlog",
            "priority": "medium",
            "depends_on": [],
            "attempts": 0,
        }),
        json!({
            "ticket_id": "T-0002",
            "title": "Ticket ready",
            "description": "desc",
            "status": "ready",
            "priority": "high",
            "depends_on": [],
            "attempts": 0,
        }),
    ]
}

fn default_approvals() -> Vec<Value> {
    vec![json!({
        "approval_id": "AP-1",
        "project_id": "default",
        "pr_id": 12,
        "head_sha": "abcdef1234567890",
        "kind": "pr_merge",
        "summary": "PR #12 ready",
        "status": "pending",
        "created_at": "2026-12-19T00:00:00Z",
    })]
}

struct MockMcp {
    url: String,
    state: Arc<Mutex<MockState>>,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl MockMcp {
    async fn close(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }

    async fn calls(&self, name: &str) -> Vec<Value> {
        let state = self.state.lock().await;
        state
            .calls
            .iter()
            .filter(|call| call.name == name)
            .map(|call| call.args.clone())
            .collect()
    }

    async fn last_call(&self, name: &str) -> Value {
        self.calls(name)
            .await
            .last()
            .cloned()
            .unwrap_or_else(|| panic!("no MCP call recorded for {name}"))
    }

    async fn set_tool_error(&self, code: &str, message: &str) {
        self.state.lock().await.tool_error = Some(ToolError {
            code: code.into(),
            message: message.into(),
        });
    }

    async fn set_expected_token(&self, token: Option<&str>) {
        self.state.lock().await.expected_token = token.map(str::to_owned);
    }
}

fn strip_quotes(v: &Value) -> Value {
    v.clone()
}

fn project_of<'a>(item: &'a Value, default_project: &'a str) -> &'a str {
    item["project_id"].as_str().unwrap_or(default_project)
}

fn scoped(items: &[Value], args: &Value, default_project: &str) -> Vec<Value> {
    match args.get("project_id").and_then(Value::as_str) {
        None => items.to_vec(),
        Some(project) => items
            .iter()
            .filter(|item| project_of(item, default_project) == project)
            .cloned()
            .collect(),
    }
}

fn arg_or(args: &Value, key: &str, default: Value) -> Value {
    match args.get(key) {
        Some(v) if !v.is_null() => v.clone(),
        _ => default,
    }
}

type ToolOutcome = Result<Value, (String, String)>;

fn tool_fail(code: &str, message: impl Into<String>) -> ToolOutcome {
    Err((code.into(), message.into()))
}

fn handle_tool_call(state: &mut MockState, name: &str, args: &Value) -> ToolOutcome {
    let default_project = state.project_id.clone();
    match name {
        "list_projects" => {
            let mut projects = state.projects.clone();
            if let Some(status) = args["status"].as_str() {
                projects.retain(|p| p["status"] == status);
            }
            Ok(Value::Array(projects))
        }
        "get_project" => {
            let Some(project) = state
                .projects
                .iter()
                .find(|p| p["project_id"] == args["project_id"])
            else {
                return tool_fail(
                    "not_found",
                    format!("project not found: {}", args["project_id"]),
                );
            };
            Ok(project.clone())
        }
        "register_project" => {
            if state
                .projects
                .iter()
                .any(|p| p["project_id"] == args["project_id"])
            {
                return tool_fail("conflict", "project_id already registered");
            }
            let now = "2026-12-19T00:00:00Z";
            let project = json!({
                "project_id": args["project_id"],
                "repo_path": args["repo_path"],
                "ci_config": arg_or(args, "ci_config", json!({})),
                "smoke_test_cmd": arg_or(args, "smoke_test_cmd", json!("")),
                "required_approvals": arg_or(args, "required_approvals", json!(1)),
                "ticket_ready_mode": arg_or(args, "ticket_ready_mode", json!("manual")),
                "human_approval_required": arg_or(args, "human_approval_required", json!(true)),
                "github_repo": arg_or(args, "github_repo", json!("")),
                "model_policy": arg_or(args, "model_policy", json!({})),
                "validation_config": arg_or(args, "validation_config", json!({})),
                "auto_merge": arg_or(args, "auto_merge", json!(false)),
                "status": "active",
                "created_at": now,
                "updated_at": now,
            });
            state.projects.push(project.clone());
            Ok(project)
        }
        "update_project" => {
            let Some(index) = state
                .projects
                .iter()
                .position(|p| p["project_id"] == args["project_id"])
            else {
                return tool_fail(
                    "not_found",
                    format!("project not found: {}", args["project_id"]),
                );
            };
            if state.projects[index]["status"] != "active" {
                return tool_fail(
                    "invalid_state",
                    "archived project is read-only; restore or register a new project_id",
                );
            }
            for key in [
                "ci_config",
                "smoke_test_cmd",
                "required_approvals",
                "ticket_ready_mode",
                "human_approval_required",
                "github_repo",
                "model_policy",
                "validation_config",
                "auto_merge",
            ] {
                if let Some(value) = args.get(key) {
                    state.projects[index][key] = strip_quotes(value);
                }
            }
            state.projects[index]["updated_at"] = json!("2026-12-20T00:00:00Z");
            Ok(state.projects[index].clone())
        }
        "archive_project" => {
            let Some(index) = state
                .projects
                .iter()
                .position(|p| p["project_id"] == args["project_id"])
            else {
                return tool_fail(
                    "not_found",
                    format!("project not found: {}", args["project_id"]),
                );
            };
            if args["confirm_project_id"] != args["project_id"] {
                return tool_fail(
                    "validation_error",
                    "confirm_project_id must exactly match project_id",
                );
            }
            if state.projects[index]["status"] == "archived" {
                return Ok(state.projects[index].clone());
            }
            if state.projects[index]["status"] != "active" {
                return tool_fail(
                    "invalid_state",
                    format!("project {} is not active", args["project_id"]),
                );
            }
            state.projects[index]["status"] = json!("archived");
            state.projects[index]["updated_at"] = json!("2026-12-20T00:00:00Z");
            Ok(state.projects[index].clone())
        }
        "get_tickets" => {
            let mut tickets = scoped(&state.tickets, args, &default_project);
            if let Some(status) = args["filter"]["status"].as_str() {
                tickets.retain(|t| t["status"] == status);
            }
            if let Some(id) = args["filter"]["id"].as_str() {
                tickets.retain(|t| t["ticket_id"] == id);
            }
            Ok(Value::Array(tickets))
        }
        "list_prs" => {
            let prs = vec![
                json!({
                    "project_id": state.project_id,
                    "pr_id": 12, "pr_number": 12, "title": "PR 12",
                    "status": "open", "head_sha": "abc",
                }),
                json!({
                    "project_id": state.project_id,
                    "pr_id": 11, "pr_number": 11, "title": "PR 11",
                    "status": "merged", "head_sha": "def",
                }),
            ];
            Ok(Value::Array(scoped(&prs, args, &default_project)))
        }
        "list_approvals" => {
            let mut approvals = scoped(&state.approvals, args, &default_project);
            if let Some(status) = args["status"].as_str() {
                approvals.retain(|a| a["status"] == status);
            }
            Ok(Value::Array(approvals))
        }
        "read_chat" => {
            let since = args["since_id"].as_u64().unwrap_or(0);
            let project = args["project_id"].as_str().unwrap_or("");
            let messages = state
                .chat
                .iter()
                .filter(|m| {
                    project_of(m, &default_project) == project
                        && m["message_id"].as_u64().unwrap_or(0) > since
                })
                .cloned()
                .collect();
            Ok(Value::Array(messages))
        }
        "post_chat" => {
            let message = json!({
                "project_id": args["project_id"].as_str().unwrap_or(&state.project_id),
                "message_id": state.next_chat_id,
                "sender": args["sender"],
                "message": args["message"],
                "created_at": "2026-12-19T00:00:00Z",
            });
            state.next_chat_id += 1;
            state.chat.push(message.clone());
            Ok(message)
        }
        "decide_approval" => {
            let ids = args["approval_ids"].as_array().cloned().unwrap_or_default();
            let decision = args["decision"].as_str().unwrap_or("");
            let mut applied = Vec::new();
            for approval in state.approvals.iter_mut() {
                if !ids.iter().any(|id| id == &approval["approval_id"]) {
                    continue;
                }
                if let Some(project) = args.get("project_id").and_then(Value::as_str) {
                    if project_of(approval, &default_project) != project {
                        return tool_fail("cross_project", "approval belongs to another project");
                    }
                }
                if approval["status"] != "pending" {
                    return tool_fail("invalid_state", "approval is not pending");
                }
                let stale = approval["stale"].as_bool().unwrap_or(false);
                let has_sha = approval["head_sha"]
                    .as_str()
                    .is_some_and(|sha| !sha.is_empty());
                if has_sha && decision == "approve" && stale {
                    return tool_fail("conflict", "stale approval");
                }
                approval["status"] = json!(if decision == "approve" {
                    "approved"
                } else {
                    "rejected"
                });
                approval["note"] = args["note"].clone();
                applied.push(approval.clone());
            }
            for _ in &applied {
                state.decisions.push(args.clone());
            }
            Ok(json!({"decided": applied}))
        }
        "update_ticket_status" => {
            let Some(index) = state
                .tickets
                .iter()
                .position(|t| t["ticket_id"] == args["ticket_id"])
            else {
                return tool_fail("not_found", "ticket not found");
            };
            if let Some(project) = args.get("project_id").and_then(Value::as_str) {
                if project_of(&state.tickets[index], &default_project) != project {
                    return tool_fail("cross_project", "ticket belongs to another project");
                }
            }
            state.tickets[index]["status"] = args["status"].clone();
            state.promoted.push(args.clone());
            Ok(state.tickets[index].clone())
        }
        "list_validations" | "list_review_tasks" | "list_merge_queue" | "list_decisions" => {
            Ok(json!([]))
        }
        "list_artifacts" => {
            let artifacts = vec![
                json!({
                    "project_id": state.project_id,
                    "artifact_id": "ART-1",
                    "kind": "screenshot",
                    "mime": "image/png",
                    "path": "visual/00-initial.png",
                    "size_bytes": 4,
                    "ticket_id": "T-0001",
                    "pr_id": null,
                    "created_at": "2026-12-19T00:00:00Z",
                }),
                json!({
                    "project_id": state.project_id,
                    "artifact_id": "ART-2",
                    "kind": "log",
                    "mime": "text/plain",
                    "path": "logs/test.log",
                    "size_bytes": 9,
                    "ticket_id": "T-0001",
                    "pr_id": null,
                    "created_at": "2026-12-19T00:00:00Z",
                }),
            ];
            Ok(Value::Array(scoped(&artifacts, args, &default_project)))
        }
        "read_artifact" => {
            if let Some(project) = args.get("project_id").and_then(Value::as_str) {
                if project != state.project_id {
                    return tool_fail("not_found", "artifact not found");
                }
            }
            match args["artifact_id"].as_str() {
                Some("ART-1") => Ok(json!({
                    "project_id": state.project_id,
                    "artifact_id": "ART-1",
                    "kind": "screenshot",
                    "mime": "image/png",
                    "encoding": "base64",
                    "content": "iVBORw==",
                })),
                Some("ART-2") => Ok(json!({
                    "project_id": state.project_id,
                    "artifact_id": "ART-2",
                    "kind": "log",
                    "mime": "text/plain",
                    "encoding": "utf8",
                    "content": "line 01\n",
                })),
                _ => tool_fail("not_found", "artifact not found"),
            }
        }
        "get_pr_diff" => {
            if let Some(project) = args.get("project_id").and_then(Value::as_str) {
                if project != state.project_id {
                    return tool_fail("not_found", "PR not found");
                }
            }
            Ok(json!({
                "pr_id": args["pr_id"],
                "diff": "diff --git a/x b/x\n+ok\n",
            }))
        }
        _ => tool_fail("unknown_tool", format!("unknown tool: {name}")),
    }
}

fn json_rpc_result(id: Value, result: Value) -> Response {
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

fn send_tool_ok(id: Value, payload: Value, structured_wrapper: bool) -> Response {
    let structured = if structured_wrapper {
        json!({"result": payload})
    } else {
        payload.clone()
    };
    let text = payload.to_string();
    json_rpc_result(
        id,
        json!({
            "content": [{"type": "text", "text": text}],
            "structuredContent": structured,
            "isError": false,
        }),
    )
}

fn send_tool_error(id: Value, code: &str, message: &str) -> Response {
    let body = json!({"code": code, "message": message});
    json_rpc_result(
        id,
        json!({
            "content": [{"type": "text", "text": body.to_string()}],
            "isError": true,
        }),
    )
}

async fn mock_handler(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    raw: Bytes,
) -> Response {
    let mut st = state.lock().await;
    let expected = st.expected_token.clone();
    if let Some(expected) = expected {
        let expected_header = format!("Bearer {expected}");
        let authorized = headers.get("authorization").and_then(|v| v.to_str().ok())
            == Some(expected_header.as_str());
        if !authorized {
            if st.rpc_auth_error {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {
                        "code": -32001,
                        "message": "invalid token",
                        "data": {"code": "unauthorized", "message": "invalid token"},
                    },
                }))
                .into_response();
            }
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": {"code": -32001, "message": "unauthorized"}})),
            )
                .into_response();
        }
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&raw) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let method = payload["method"].as_str().unwrap_or("");
    if method == "notifications/initialized" {
        return StatusCode::ACCEPTED.into_response();
    }
    if method == "initialize" {
        return json_rpc_result(
            payload["id"].clone(),
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "serverInfo": {"name": "mock"},
            }),
        );
    }
    if method != "tools/call" {
        return Json(json!({
            "jsonrpc": "2.0",
            "id": payload["id"],
            "error": {"code": -32601, "message": "method not found"},
        }))
        .into_response();
    }
    let name = payload["params"]["name"].as_str().unwrap_or("").to_owned();
    let args = if payload["params"]["arguments"].is_object() {
        payload["params"]["arguments"].clone()
    } else {
        json!({})
    };
    st.calls.push(Call {
        name: name.clone(),
        args: args.clone(),
    });
    let id = payload["id"].clone();
    if let Some(error) = st.tool_error.clone() {
        return send_tool_error(id, &error.code, &error.message);
    }
    match handle_tool_call(&mut st, &name, &args) {
        Ok(payload) => send_tool_ok(id, payload, st.structured_wrapper),
        Err((code, message)) => send_tool_error(id, &code, &message),
    }
}

async fn start_mock(options: MockOptions) -> MockMcp {
    let project_id = options.project_id.clone();
    let state = MockState {
        project_id: project_id.clone(),
        expected_token: options.token,
        projects: options
            .projects
            .unwrap_or_else(|| default_projects(&project_id)),
        tickets: options.tickets.unwrap_or_else(default_tickets),
        approvals: options.approvals.unwrap_or_else(default_approvals),
        chat: Vec::new(),
        next_chat_id: 1,
        calls: Vec::new(),
        decisions: Vec::new(),
        promoted: Vec::new(),
        tool_error: options.tool_error,
        rpc_auth_error: options.rpc_auth_error,
        structured_wrapper: options.structured_wrapper,
    };
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", options.port.unwrap_or(0)))
        .await
        .expect("bind mock MCP");
    let addr = listener.local_addr().unwrap();
    let shared = Arc::new(Mutex::new(state));
    let app = Router::new()
        .route("/mcp", axum_post(mock_handler))
        .with_state(shared.clone());
    let (tx, rx) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    MockMcp {
        url: format!("http://{addr}/mcp"),
        state: shared,
        shutdown: Some(tx),
        task: Some(task),
    }
}

fn console_index() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../console/public/index.html")
        .canonicalize()
        .expect("console public/index.html must exist")
}

struct ConsoleOptions {
    mcp_url: String,
    owner_token: Option<String>,
    workspace_token: Option<String>,
    access_token: Option<String>,
    project_id_env: Option<String>,
    bind: Option<String>,
    index_override: Option<PathBuf>,
}

impl ConsoleOptions {
    fn legacy(mcp_url: &str, token: &str) -> Self {
        Self {
            mcp_url: mcp_url.into(),
            owner_token: Some(token.into()),
            workspace_token: None,
            access_token: None,
            project_id_env: Some("default".into()),
            bind: Some("127.0.0.1".into()),
            index_override: Some(console_index()),
        }
    }

    fn workspace(mcp_url: &str, token: &str) -> Self {
        Self {
            mcp_url: mcp_url.into(),
            owner_token: None,
            workspace_token: Some(token.into()),
            access_token: None,
            project_id_env: None,
            bind: Some("127.0.0.1".into()),
            index_override: Some(console_index()),
        }
    }

    fn without_index_override(mut self) -> Self {
        self.index_override = None;
        self
    }

    fn with_index_override(mut self, path: PathBuf) -> Self {
        self.index_override = Some(path);
        self
    }

    fn access_token(mut self, token: &str) -> Self {
        self.access_token = Some(token.into());
        self
    }

    fn project_id_env(mut self, project_id: &str) -> Self {
        self.project_id_env = Some(project_id.into());
        self
    }

    fn without_bind(mut self) -> Self {
        self.bind = None;
        self
    }
}

struct Console {
    base_url: String,
    child: Child,
}

impl Console {
    async fn close(mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

async fn start_console(options: ConsoleOptions) -> Console {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_console"));
    cmd.env_clear()
        .env("ORCHESTRATOR_MCP_URL", &options.mcp_url)
        .env("CONSOLE_LOG_LEVEL", "error")
        .env("CONSOLE_PORT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(index) = &options.index_override {
        cmd.env("CONSOLE_INDEX", index);
    }
    if let Some(bind) = &options.bind {
        cmd.env("CONSOLE_BIND", bind);
    }
    if let Some(access) = &options.access_token {
        cmd.env("CONSOLE_ACCESS_TOKEN", access);
    }
    if let Some(workspace) = &options.workspace_token {
        cmd.env("CONSOLE_WORKSPACE_TOKEN", workspace);
    }
    if let Some(owner) = &options.owner_token {
        cmd.env("OWNER_TOKEN", owner);
    }
    if let Some(project) = &options.project_id_env {
        cmd.env("CONSOLE_PROJECT_ID", project);
    }
    let mut child = cmd.spawn().expect("spawn console binary");
    let stdout = child.stdout.take().expect("console stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let read = timeout(Duration::from_secs(10), reader.read_line(&mut line)).await;
    let base_url = match read {
        Ok(Ok(n)) if n > 0 => line.trim().to_owned(),
        _ => {
            let _ = child.kill().await;
            let mut stderr = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                let _ = pipe.read_to_string(&mut stderr).await;
            }
            panic!("console exited before listening: {stderr}");
        }
    };
    let client = reqwest::Client::new();
    let health_url = format!("{base_url}/health");
    let ready = timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(response) = client.get(&health_url).send().await {
                if response.status().is_success() {
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or(false);
    if !ready {
        let _ = child.kill().await;
        panic!("console did not become healthy at {base_url}");
    }
    Console { base_url, child }
}

struct HttpResp {
    status: u16,
    data: Value,
    headers: reqwest::header::HeaderMap,
    bytes: Vec<u8>,
}

impl HttpResp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    }
}

async fn api(
    base_url: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> HttpResp {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
    let mut request = client.request(method, format!("{base_url}{path}"));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("HTTP request");
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = response.bytes().await.expect("response bytes").to_vec();
    let data = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    HttpResp {
        status,
        data,
        headers,
        bytes,
    }
}

async fn get(base_url: &str, path: &str) -> HttpResp {
    api(base_url, "GET", path, None, None).await
}

async fn post(base_url: &str, path: &str, body: Value) -> HttpResp {
    api(base_url, "POST", path, None, Some(body)).await
}

async fn patch(base_url: &str, path: &str, body: Value) -> HttpResp {
    api(base_url, "PATCH", path, None, Some(body)).await
}

async fn fetch_text(base_url: &str, path: &str) -> (u16, reqwest::header::HeaderMap, String) {
    let response = reqwest::get(format!("{base_url}{path}"))
        .await
        .expect("GET");
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let text = response.text().await.expect("text");
    (status, headers, text)
}

async fn run_console_expect_failure(envs: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_console"));
    cmd.env_clear().stdin(Stdio::null()).kill_on_drop(true);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    timeout(Duration::from_secs(10), cmd.output())
        .await
        .expect("console config validation timed out")
        .expect("run console")
}

#[tokio::test]
async fn config_requires_owner_token_and_validates_parameters() {
    let cases: Vec<(Vec<(&str, &str)>, &str)> = vec![
        (
            vec![("ORCHESTRATOR_MCP_URL", "http://mcp")],
            "OWNER_TOKEN is required",
        ),
        (
            vec![
                ("ORCHESTRATOR_MCP_URL", "http://mcp"),
                ("OWNER_TOKEN", "tok"),
                ("CONSOLE_BIND", "0.0.0.0"),
            ],
            "CONSOLE_ACCESS_TOKEN",
        ),
        (
            vec![
                ("ORCHESTRATOR_MCP_URL", "http://mcp"),
                ("OWNER_TOKEN", "tok"),
                ("CONSOLE_PROJECT_ID", "../x"),
            ],
            "invalid",
        ),
        (
            vec![
                ("ORCHESTRATOR_MCP_URL", "not-a-url"),
                ("OWNER_TOKEN", "tok"),
            ],
            "URL",
        ),
        (
            vec![
                ("ORCHESTRATOR_MCP_URL", "http://mcp"),
                ("OWNER_TOKEN", "tok"),
                ("CONSOLE_ACCESS_TOKEN", "bad token"),
            ],
            "invalid token",
        ),
    ];
    for (envs, expected) in cases {
        let out = run_console_expect_failure(&envs).await;
        assert!(!out.status.success(), "expected failure for {envs:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        if expected == "URL" {
            assert!(!stderr.trim().is_empty(), "expected URL error for {envs:?}");
        } else {
            assert!(
                stderr.contains(expected),
                "expected {expected:?} in stderr for {envs:?}, got: {stderr}"
            );
        }
        assert!(out.stdout.is_empty(), "invalid config must not print URL");
    }

    let mcp = start_mock(MockOptions::token(OWNER_TOKEN)).await;
    let console = start_console(ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN).without_bind()).await;
    assert!(
        console.base_url.starts_with("http://127.0.0.1:"),
        "default bind must be loopback, got {}",
        console.base_url
    );
    let health = get(&console.base_url, "/health").await;
    assert_eq!(health.status, 200);
    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn config_supports_workspace_mode_and_rejects_malformed_workspace_token() {
    for (envs, expected) in [
        (
            vec![
                ("ORCHESTRATOR_MCP_URL", "http://mcp"),
                ("CONSOLE_WORKSPACE_TOKEN", "bad token"),
            ],
            "CONSOLE_WORKSPACE_TOKEN",
        ),
        (
            vec![
                ("ORCHESTRATOR_MCP_URL", "http://mcp"),
                ("CONSOLE_WORKSPACE_TOKEN", "   "),
            ],
            "OWNER_TOKEN is required",
        ),
    ] {
        let out = run_console_expect_failure(&envs).await;
        assert!(!out.status.success(), "expected failure for {envs:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected),
            "expected {expected:?} in stderr for {envs:?}, got: {stderr}"
        );
    }

    let mcp = start_mock(MockOptions::token(WORKSPACE_TOKEN)).await;
    // Workspace token is trimmed and CONSOLE_PROJECT_ID is ignored.
    let console = start_console(
        ConsoleOptions::workspace(&mcp.url, "  workspace_secret_789  ")
            .project_id_env("../ignored"),
    )
    .await;
    let status = get(&console.base_url, "/api/status?project_id=default").await;
    assert_eq!(status.status, 200);
    assert_eq!(status.data["workspace_mode"], true);
    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn http_requires_console_access_token_and_ui_never_stores_credentials() {
    let mcp = start_mock(MockOptions::token(OWNER_TOKEN)).await;
    let console =
        start_console(ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN).access_token(ACCESS_TOKEN))
            .await;
    let base = &console.base_url;

    let health = get(base, "/health").await;
    assert_eq!(health.status, 200);
    assert_eq!(health.data["ok"], true);

    let no_auth = get(base, "/api/status").await;
    assert_eq!(no_auth.status, 401);
    assert_eq!(no_auth.data["error"]["code"], "unauthorized");

    let wrong = api(base, "GET", "/api/status", Some("errado"), None).await;
    assert_eq!(wrong.status, 401);

    let ok = api(base, "GET", "/api/status", Some(ACCESS_TOKEN), None).await;
    assert_eq!(ok.status, 200);
    assert_eq!(ok.data["project_id"], "default");
    assert_eq!(ok.data["workspace_mode"], false);
    assert_eq!(
        ok.data["project"],
        json!({"project_id": "default", "status": "active"})
    );
    assert_eq!(ok.data["counts"]["tickets"], 2);
    assert_eq!(ok.data["counts"]["open_prs"], 1);
    assert_eq!(ok.data["counts"]["pending_approvals"], 1);

    let via_header = api(
        base,
        "GET",
        "/api/artifacts/ART-1/content",
        Some(ACCESS_TOKEN),
        None,
    )
    .await;
    assert_eq!(via_header.status, 200);
    assert_eq!(
        via_header.header("content-type").as_deref(),
        Some("image/png")
    );
    assert_eq!(
        via_header.header("x-content-type-options").as_deref(),
        Some("nosniff")
    );
    assert_eq!(via_header.bytes, vec![0x89, 0x50, 0x4e, 0x47]);

    let via_alt_header = {
        let response = reqwest::Client::new()
            .get(format!("{base}/api/status"))
            .header("x-console-token", ACCESS_TOKEN)
            .send()
            .await
            .unwrap();
        response.status().as_u16()
    };
    assert_eq!(via_alt_header, 200);

    let via_query = get(
        base,
        &format!("/api/artifacts/ART-1/content?token={ACCESS_TOKEN}"),
    )
    .await;
    assert_eq!(via_query.status, 401);

    let (html_status, _, body) = fetch_text(base, "/").await;
    assert_eq!(html_status, 200);
    assert!(body.contains("Agentic Heaven Console"));
    assert!(body.contains("CONSOLE_ACCESS_TOKEN"));
    assert_no_token_storage(&body);
    for needle in [
        "data-view=\"projects\"",
        "id=\"active-project\"",
        "Active project:",
        "role=\"status\"",
        "aria-live=\"polite\"",
        "role=\"alert\"",
        "<dialog",
    ] {
        assert!(body.contains(needle), "UI missing {needle:?}");
    }
    assert!(!body.contains(ACCESS_TOKEN));
    assert!(!body.contains(OWNER_TOKEN));

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn operator_chat_posts_as_owner_and_reads_incremental_messages() {
    let mcp = start_mock(MockOptions::token(OWNER_TOKEN)).await;
    let console = start_console(ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN)).await;
    let base = &console.base_url;

    let empty = get(base, "/api/chat?since_id=0").await;
    assert_eq!(empty.status, 200);
    assert_eq!(empty.data, json!([]));

    let sent = post(
        base,
        "/api/chat",
        json!({"message": "Create a test ticket", "request_id": "console:req:1"}),
    )
    .await;
    assert_eq!(sent.status, 200);
    assert_eq!(sent.data["sender"], "owner");
    assert_eq!(sent.data["message"], "Create a test ticket");
    let post_calls = mcp.calls("post_chat").await;
    let post_call = &post_calls[0];
    assert_eq!(post_call["sender"], "owner");
    assert_eq!(post_call["project_id"], "default");
    assert_eq!(post_call["request_id"], "console:req:1");

    let list = get(base, "/api/chat?since_id=0").await;
    assert_eq!(list.status, 200);
    assert_eq!(list.data.as_array().unwrap().len(), 1);
    assert_eq!(list.data[0]["sender"], "owner");

    let since = get(base, "/api/chat?since_id=1").await;
    assert_eq!(since.data, json!([]));

    let bad = post(base, "/api/chat", json!({"message": ""})).await;
    assert_eq!(bad.status, 400);
    assert_eq!(bad.data["error"]["code"], "validation_error");

    let bad_since = get(base, "/api/chat?since_id=-1").await;
    assert_eq!(bad_since.status, 400);

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn decide_approval_validates_arguments_and_trims_fields() {
    let mcp = start_mock(MockOptions {
        token: Some(OWNER_TOKEN.into()),
        approvals: Some(vec![
            json!({
                "approval_id": "AP-1", "project_id": "default", "pr_id": 12,
                "head_sha": "abcdef1234567890", "kind": "pr_merge",
                "summary": "PR #12", "status": "pending",
                "created_at": "2026-12-19T00:00:00Z",
            }),
            json!({
                "approval_id": "AP-2", "project_id": "default", "pr_id": 13,
                "head_sha": "1234567890abcdef", "kind": "pr_merge",
                "summary": "PR #13", "status": "pending",
                "created_at": "2026-12-19T00:00:00Z",
            }),
        ]),
        ..Default::default()
    })
    .await;
    let console = start_console(ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN)).await;
    let base = &console.base_url;

    let invalid_bodies = [
        json!({"approval_ids": [], "decision": "approve"}),
        json!({"approval_ids": [1], "decision": "approve"}),
        json!({"approval_ids": ["AP-1"], "decision": "cancel"}),
        json!({"approval_ids": ["AP-1"], "decision": "approve", "note": 42}),
    ];
    for body in invalid_bodies {
        let response = post(base, "/api/approvals/decide", body.clone()).await;
        assert_eq!(response.status, 400, "{body}");
        assert_eq!(response.data["error"]["code"], "validation_error", "{body}");
    }

    let valid = post(
        base,
        "/api/approvals/decide",
        json!({
            "approval_ids": ["AP-1", " AP-2 "],
            "decision": "approve",
            "note": " ok ",
        }),
    )
    .await;
    assert_eq!(valid.status, 200);
    assert_eq!(valid.data["decided"].as_array().unwrap().len(), 2);
    let args = mcp.last_call("decide_approval").await;
    assert_eq!(args["approval_ids"], json!(["AP-1", "AP-2"]));
    assert_eq!(args["decision"], "approve");
    assert_eq!(args["note"], "ok");

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn approvals_list_and_batch_decide_propagate_invalid_state() {
    let mcp = start_mock(MockOptions {
        token: Some(OWNER_TOKEN.into()),
        approvals: Some(vec![
            json!({
                "approval_id": "AP-1", "project_id": "default", "pr_id": 12,
                "head_sha": "abcdef1234567890", "kind": "pr_merge",
                "summary": "PR #12", "status": "pending",
                "created_at": "2026-12-19T00:00:00Z",
            }),
            json!({
                "approval_id": "AP-2", "project_id": "default", "pr_id": 13,
                "head_sha": "1234567890abcdef", "kind": "pr_merge",
                "summary": "PR #13", "status": "pending",
                "created_at": "2026-12-19T00:00:00Z",
            }),
        ]),
        ..Default::default()
    })
    .await;
    let console = start_console(ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN)).await;
    let base = &console.base_url;

    let pending = get(base, "/api/approvals?status=pending").await;
    assert_eq!(pending.status, 200);
    assert_eq!(pending.data.as_array().unwrap().len(), 2);

    let decided = post(
        base,
        "/api/approvals/decide",
        json!({"approval_ids": ["AP-1"], "decision": "approve", "note": "ok from phone"}),
    )
    .await;
    assert_eq!(decided.status, 200);
    assert_eq!(decided.data["decided"].as_array().unwrap().len(), 1);
    {
        let state = mcp.state.lock().await;
        assert_eq!(state.approvals[0]["status"], "approved");
        assert_eq!(state.approvals[0]["note"], "ok from phone");
    }

    let rejected = post(
        base,
        "/api/approvals/decide",
        json!({"approval_ids": ["AP-2"], "decision": "reject", "note": "missing test"}),
    )
    .await;
    assert_eq!(rejected.status, 200);
    assert_eq!(mcp.state.lock().await.approvals[1]["status"], "rejected");

    let again = post(
        base,
        "/api/approvals/decide",
        json!({"approval_ids": ["AP-1"], "decision": "approve"}),
    )
    .await;
    assert_eq!(again.status, 409);
    assert_eq!(again.data["error"]["code"], "invalid_state");

    let invalid = post(
        base,
        "/api/approvals/decide",
        json!({"approval_ids": ["AP-1"], "decision": "talvez"}),
    )
    .await;
    assert_eq!(invalid.status, 400);

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn manual_gate_promotes_backlog_and_rejects_unknown_ticket() {
    let mcp = start_mock(MockOptions::token(OWNER_TOKEN)).await;
    let console = start_console(ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN)).await;
    let base = &console.base_url;

    let tickets = get(base, "/api/tickets?status=backlog").await;
    assert_eq!(tickets.status, 200);
    assert_eq!(tickets.data.as_array().unwrap().len(), 1);
    assert_eq!(tickets.data[0]["ticket_id"], "T-0001");

    let promoted = post(
        base,
        "/api/tickets/T-0001/ready",
        json!({"reason": "ready for worker"}),
    )
    .await;
    assert_eq!(promoted.status, 200);
    assert_eq!(promoted.data["status"], "ready");
    let promote_calls = mcp.calls("update_ticket_status").await;
    let call = &promote_calls[0];
    assert_eq!(call["status"], "ready");
    assert_eq!(call["ticket_id"], "T-0001");
    assert_eq!(call["project_id"], "default");

    let missing = post(base, "/api/tickets/T-9999/ready", json!({})).await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.data["error"]["code"], "not_found");

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn artifacts_serve_screenshots_and_logs_with_expected_mime() {
    let mcp = start_mock(MockOptions::token(OWNER_TOKEN)).await;
    let console = start_console(ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN)).await;
    let base = &console.base_url;

    let list = get(base, "/api/artifacts?kind=screenshot").await;
    assert_eq!(list.status, 200);
    assert_eq!(list.data.as_array().unwrap().len(), 2);
    assert_eq!(
        mcp.calls("list_artifacts").await[0],
        json!({"project_id": "default", "kind": "screenshot"})
    );

    let detail = get(base, "/api/artifacts/ART-2").await;
    assert_eq!(detail.status, 200);
    assert_eq!(detail.data["content"], "line 01\n");

    let image = get(base, "/api/artifacts/ART-1/content").await;
    assert_eq!(image.status, 200);
    assert_eq!(image.header("content-type").as_deref(), Some("image/png"));
    assert_eq!(
        image.header("x-artifact-encoding").as_deref(),
        Some("base64")
    );
    assert_eq!(image.bytes, vec![0x89, 0x50, 0x4e, 0x47]);

    let log = get(base, "/api/artifacts/ART-2/content").await;
    assert_eq!(log.status, 200);
    assert_eq!(log.text(), "line 01\n");
    assert_eq!(
        log.header("content-type").as_deref(),
        Some("text/plain; charset=utf-8")
    );

    let missing = get(base, "/api/artifacts/ART-9").await;
    assert_eq!(missing.status, 404);

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn unavailable_control_plane_becomes_502_without_crashing() {
    let mcp = start_mock(MockOptions::token(OWNER_TOKEN)).await;
    let console = start_console(ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN)).await;
    let base = &console.base_url;

    mcp.close().await;
    let status = get(base, "/api/status").await;
    assert_eq!(status.status, 502);
    assert_eq!(status.data["error"]["code"], "control_plane_unavailable");

    let chat = get(base, "/api/chat").await;
    assert_eq!(chat.status, 502);

    let health = get(base, "/health").await;
    assert_eq!(health.status, 200);

    let unknown = get(base, "/api/does-not-exist").await;
    assert_eq!(unknown.status, 404);

    console.close().await;
}

#[tokio::test]
async fn console_starts_without_control_plane_and_connects_when_available() {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let mcp_url = format!("http://127.0.0.1:{port}/mcp");
    let console = start_console(ConsoleOptions::legacy(&mcp_url, OWNER_TOKEN)).await;
    let base = &console.base_url;

    let health = get(base, "/health").await;
    assert_eq!(health.status, 200);
    let (ui_status, _, ui) = fetch_text(base, "/").await;
    assert_eq!(ui_status, 200);
    assert!(ui.to_lowercase().contains("<html"));

    let down = get(base, "/api/status").await;
    assert_eq!(down.status, 502);
    assert_eq!(down.data["error"]["code"], "control_plane_unavailable");

    let mcp = start_mock(MockOptions {
        token: Some(OWNER_TOKEN.into()),
        port: Some(port),
        ..Default::default()
    })
    .await;
    let status = get(base, "/api/status").await;
    assert_eq!(status.status, 200);
    assert_eq!(status.data["counts"]["tickets"], 2);

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn default_embedded_index_matches_source_asset() {
    let mcp = start_mock(MockOptions::token(OWNER_TOKEN)).await;
    let console =
        start_console(ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN).without_index_override()).await;
    let expected = std::fs::read_to_string(console_index()).expect("read source console index");

    let (status, _, body) = fetch_text(&console.base_url, "/").await;
    assert_eq!(status, 200);
    assert_eq!(body, expected);

    let (status, _, index_body) = fetch_text(&console.base_url, "/index.html").await;
    assert_eq!(status, 200);
    assert_eq!(index_body, expected);

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn console_index_env_overrides_embedded_default() {
    let mcp = start_mock(MockOptions::token(OWNER_TOKEN)).await;
    let path = std::env::temp_dir().join(format!(
        "console-index-override-{}-{}.html",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let override_html = "<!doctype html><title>development override</title>";
    std::fs::write(&path, override_html).unwrap();
    let console = start_console(
        ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN).with_index_override(path.clone()),
    )
    .await;

    let (status, _, body) = fetch_text(&console.base_url, "/").await;
    assert_eq!(status, 200);
    assert_eq!(body, override_html);

    console.close().await;
    mcp.close().await;
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn invalid_owner_token_becomes_401_without_leaking_credentials() {
    let mcp = start_mock(MockOptions::default()).await;
    let console = start_console(ConsoleOptions::legacy(&mcp.url, "token_errado_123")).await;

    mcp.set_expected_token(Some("token_certo_xyz")).await;
    let status = get(&console.base_url, "/api/status").await;
    assert_eq!(status.status, 401);
    assert_eq!(status.data["error"]["code"], "unauthorized");
    assert!(!status.data.to_string().contains("token_certo_xyz"));

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn invalid_owner_token_via_json_rpc_minus_32001_becomes_401() {
    let mcp = start_mock(MockOptions {
        rpc_auth_error: true,
        ..Default::default()
    })
    .await;
    let console = start_console(ConsoleOptions::legacy(&mcp.url, "token_errado_rpc")).await;

    mcp.set_expected_token(Some("token_certo_xyz")).await;
    let status = get(&console.base_url, "/api/status").await;
    assert_eq!(status.status, 401);
    assert_eq!(status.data["error"]["code"], "unauthorized");
    assert!(!status.data.to_string().contains("token_certo_xyz"));

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn mcp_prefers_content_text_for_lists_wrapped_in_structured_content() {
    let mcp = start_mock(MockOptions {
        token: Some(OWNER_TOKEN.into()),
        structured_wrapper: true,
        ..Default::default()
    })
    .await;
    let console = start_console(ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN)).await;

    let tickets = get(&console.base_url, "/api/tickets").await;
    assert_eq!(tickets.status, 200);
    assert!(tickets.data.is_array());
    assert_eq!(tickets.data[0]["ticket_id"], "T-0001");

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn tool_forbidden_and_profile_forbidden_map_to_403_not_auth_failure() {
    for (code, expected_message) in [
        ("forbidden", "manual gate"),
        ("profile_forbidden", "profile denies tool"),
    ] {
        let mcp = start_mock(MockOptions {
            token: Some(OWNER_TOKEN.into()),
            tool_error: Some(ToolError {
                code: code.into(),
                message: expected_message.into(),
            }),
            ..Default::default()
        })
        .await;
        let console = start_console(ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN)).await;

        let response = get(&console.base_url, "/api/tickets?status=ready").await;
        assert_eq!(response.status, 403, "{code}");
        assert_eq!(response.data["error"]["code"], code);
        assert_eq!(response.data["error"]["message"], expected_message);

        console.close().await;
        mcp.close().await;
    }
}

#[tokio::test]
async fn tool_errors_echoing_the_workspace_token_are_redacted() {
    let mcp = start_mock(MockOptions::token(WORKSPACE_TOKEN)).await;
    let console = start_console(ConsoleOptions::workspace(&mcp.url, WORKSPACE_TOKEN)).await;

    mcp.set_tool_error(
        "internal_error",
        &format!("control plane echoed {WORKSPACE_TOKEN}"),
    )
    .await;
    let response = get(&console.base_url, "/api/status?project_id=default").await;
    assert!(response.status >= 400);
    let text = response.data.to_string();
    assert!(!text.contains(WORKSPACE_TOKEN));
    assert!(
        text.contains("[redacted]"),
        "redacted error missing: {text}"
    );

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn workspace_mode_requires_explicit_project_id_on_domain_routes() {
    let mcp = start_mock(MockOptions::token(WORKSPACE_TOKEN)).await;
    let console = start_console(ConsoleOptions::workspace(&mcp.url, WORKSPACE_TOKEN)).await;
    let base = &console.base_url;

    for path in [
        "/api/status",
        "/api/status?project_id=",
        "/api/tickets",
        "/api/chat",
        "/api/approvals",
        "/api/prs",
        "/api/prs/12/diff",
        "/api/artifacts",
        "/api/artifacts/ART-1",
        "/api/artifacts/ART-1/content",
        "/api/project",
        "/api/chat?since_id=0",
    ] {
        let response = get(base, path).await;
        assert_eq!(response.status, 400, "{path}");
        assert_eq!(response.data["error"]["code"], "validation_error", "{path}");
    }
    let post_chat = post(base, "/api/chat", json!({"message": "hello"})).await;
    assert_eq!(post_chat.status, 400);
    assert_eq!(post_chat.data["error"]["code"], "validation_error");

    let post_decide = post(
        base,
        "/api/approvals/decide",
        json!({"approval_ids": ["AP-1"], "decision": "approve"}),
    )
    .await;
    assert_eq!(post_decide.status, 400);
    assert_eq!(post_decide.data["error"]["code"], "validation_error");

    let post_ready = post(base, "/api/tickets/T-0001/ready", json!({"reason": "x"})).await;
    assert_eq!(post_ready.status, 400);
    assert_eq!(post_ready.data["error"]["code"], "validation_error");

    for invalid_id in ["bad_id", "default.app", "Bad", "-leading"] {
        let response = get(base, &format!("/api/status?project_id={invalid_id}")).await;
        assert_eq!(response.status, 400, "{invalid_id}");
        assert_eq!(
            response.data["error"]["code"], "validation_error",
            "{invalid_id}"
        );
    }
    let missing = get(base, "/api/status?project_id=unknown").await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.data["error"]["code"], "not_found");

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn workspace_status_injects_explicit_project_id_across_routes() {
    let mcp = start_mock(MockOptions::token(WORKSPACE_TOKEN)).await;
    let console = start_console(ConsoleOptions::workspace(&mcp.url, WORKSPACE_TOKEN)).await;
    let base = &console.base_url;

    let status = get(base, "/api/status?project_id=default").await;
    assert_eq!(status.status, 200);
    assert_eq!(status.data["project_id"], "default");
    assert_eq!(status.data["workspace_mode"], true);
    assert_eq!(
        status.data["project"],
        json!({"project_id": "default", "status": "active"})
    );
    assert_eq!(status.data["counts"]["tickets"], 2);
    for tool in [
        "get_tickets",
        "list_prs",
        "list_approvals",
        "list_validations",
        "list_review_tasks",
        "list_merge_queue",
        "get_project",
    ] {
        let args = mcp.last_call(tool).await;
        assert_eq!(
            args["project_id"], "default",
            "{tool} must receive project_id"
        );
    }

    let project = get(base, "/api/project?project_id=default").await;
    assert_eq!(project.status, 200);
    assert_eq!(project.data["project_id"], "default");

    let tickets = get(base, "/api/tickets?project_id=default&status=backlog").await;
    assert_eq!(tickets.status, 200);
    assert_eq!(tickets.data.as_array().unwrap().len(), 1);
    assert_eq!(mcp.last_call("get_tickets").await["project_id"], "default");

    let chat_get = get(base, "/api/chat?project_id=default&since_id=0").await;
    assert_eq!(chat_get.status, 200);
    assert_eq!(mcp.last_call("read_chat").await["project_id"], "default");

    let chat_post = post(
        base,
        "/api/chat?project_id=default",
        json!({"message": "workspace hello"}),
    )
    .await;
    assert_eq!(chat_post.status, 200);
    assert_eq!(
        chat_post.header("x-console-project").as_deref(),
        Some("default")
    );
    assert_eq!(mcp.last_call("post_chat").await["project_id"], "default");

    let decided = post(
        base,
        "/api/approvals/decide",
        json!({"project_id": "default", "approval_ids": ["AP-1"], "decision": "approve"}),
    )
    .await;
    assert_eq!(decided.status, 200);
    assert_eq!(
        decided.header("x-console-project").as_deref(),
        Some("default")
    );
    assert_eq!(
        mcp.last_call("decide_approval").await["project_id"],
        "default"
    );

    let promoted = post(
        base,
        "/api/tickets/T-0001/ready",
        json!({"project_id": "default", "reason": "ready"}),
    )
    .await;
    assert_eq!(promoted.status, 200);
    assert_eq!(
        promoted.header("x-console-project").as_deref(),
        Some("default")
    );
    assert_eq!(
        mcp.last_call("update_ticket_status").await["project_id"],
        "default"
    );

    let approvals = get(base, "/api/approvals?project_id=default&status=pending").await;
    assert_eq!(approvals.status, 200);
    assert_eq!(
        mcp.last_call("list_approvals").await["project_id"],
        "default"
    );

    let prs = get(base, "/api/prs?project_id=default").await;
    assert_eq!(prs.status, 200);
    assert_eq!(mcp.last_call("list_prs").await["project_id"], "default");

    let diff = get(base, "/api/prs/12/diff?project_id=default").await;
    assert_eq!(diff.status, 200);
    assert_eq!(mcp.last_call("get_pr_diff").await["project_id"], "default");

    let artifacts = get(base, "/api/artifacts?project_id=default&kind=log").await;
    assert_eq!(artifacts.status, 200);
    assert_eq!(
        mcp.last_call("list_artifacts").await["project_id"],
        "default"
    );

    let artifact = get(base, "/api/artifacts/ART-2?project_id=default").await;
    assert_eq!(artifact.status, 200);
    assert_eq!(
        mcp.last_call("read_artifact").await["project_id"],
        "default"
    );

    let content = get(base, "/api/artifacts/ART-1/content?project_id=default").await;
    assert_eq!(content.status, 200);
    assert_eq!(content.header("content-type").as_deref(), Some("image/png"));
    assert_eq!(
        content.header("x-content-type-options").as_deref(),
        Some("nosniff")
    );
    assert_eq!(
        mcp.last_call("read_artifact").await["project_id"],
        "default"
    );

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn legacy_mutation_routes_advertise_fixed_project_header() {
    let mcp = start_mock(MockOptions::token(OWNER_TOKEN)).await;
    let console = start_console(ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN)).await;
    let base = &console.base_url;

    let sent = post(base, "/api/chat", json!({"message": "legacy hello"})).await;
    assert_eq!(sent.status, 200);
    assert_eq!(sent.header("x-console-project").as_deref(), Some("default"));
    assert_eq!(mcp.last_call("post_chat").await["project_id"], "default");

    let status = get(base, "/api/status").await;
    assert_eq!(status.status, 200);
    assert_eq!(status.data["workspace_mode"], false);
    assert_eq!(
        status.data["project"],
        json!({"project_id": "default", "status": "active"})
    );

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn workspace_project_lifecycle_and_validation() {
    let mcp = start_mock(MockOptions {
        token: Some(WORKSPACE_TOKEN.into()),
        projects: Some(vec![
            json!({
                "project_id": "default", "repo_path": "/repos/default",
                "ci_config": {"checks": ["test"]}, "smoke_test_cmd": "npm test",
                "required_approvals": 1, "ticket_ready_mode": "manual",
                "human_approval_required": true,
                "github_repo": "ruanzerah/agentic-heaven",
                "model_policy": {}, "validation_config": {}, "auto_merge": false,
                "status": "active",
            }),
            json!({
                "project_id": "legacy-app", "repo_path": "/repos/legacy-app",
                "ci_config": {}, "smoke_test_cmd": "", "required_approvals": 1,
                "ticket_ready_mode": "manual", "human_approval_required": true,
                "github_repo": "", "model_policy": {}, "validation_config": {},
                "auto_merge": false, "status": "archived",
            }),
        ]),
        ..Default::default()
    })
    .await;
    let console = start_console(ConsoleOptions::workspace(&mcp.url, WORKSPACE_TOKEN)).await;
    let base = &console.base_url;

    let all = get(base, "/api/projects").await;
    assert_eq!(all.status, 200);
    assert_eq!(all.data.as_array().unwrap().len(), 2);
    let active = get(base, "/api/projects?status=active").await;
    assert_eq!(active.data[0]["project_id"], "default");
    assert_eq!(active.data.as_array().unwrap().len(), 1);
    let archived = get(base, "/api/projects?status=archived").await;
    assert_eq!(archived.data[0]["project_id"], "legacy-app");
    assert_eq!(archived.data.as_array().unwrap().len(), 1);
    let blank_filter = get(base, "/api/projects?status=%20").await;
    assert_eq!(blank_filter.status, 200);
    assert_eq!(blank_filter.data.as_array().unwrap().len(), 2);
    let bad_filter = get(base, "/api/projects?status=deleted").await;
    assert_eq!(bad_filter.status, 400);
    assert_eq!(bad_filter.data["error"]["code"], "validation_error");

    let missing_project = get(base, "/api/project?project_id=missing").await;
    assert_eq!(missing_project.status, 404);
    assert_eq!(missing_project.data["error"]["code"], "not_found");

    for body in [
        json!({"project_id": "Bad_ID", "repo_path": "/repos/x"}),
        json!({"project_id": "good-id", "repo_path": ""}),
        json!({"project_id": "good-id", "repo_path": "/repos/x", "ci_config": []}),
        json!({"project_id": "good-id", "repo_path": "/repos/x", "ci_config": null}),
        json!({"project_id": "good-id", "repo_path": "/repos/x", "smoke_test_cmd": null}),
        json!({"project_id": "good-id", "repo_path": "/repos/x", "required_approvals": 0}),
        json!({"project_id": "good-id", "repo_path": "/repos/x", "required_approvals": 6}),
        json!({"project_id": "good-id", "repo_path": "/repos/x", "required_approvals": 1.5}),
        json!({"project_id": "good-id", "repo_path": "/repos/x", "ticket_ready_mode": "later"}),
        json!({"project_id": "good-id", "repo_path": "/repos/x", "human_approval_required": "yes"}),
        json!({"project_id": "good-id", "repo_path": "/repos/x", "unknown_field": true}),
    ] {
        let response = post(base, "/api/projects", body.clone()).await;
        assert_eq!(response.status, 400, "{body}");
        assert_eq!(response.data["error"]["code"], "validation_error");
    }

    let created = post(
        base,
        "/api/projects",
        json!({
            "project_id": "new-project",
            "repo_path": "/repos/new-project",
            "smoke_test_cmd": "npm run smoke",
            "required_approvals": 2,
            "ci_config": {"checks": ["test", "lint"]},
            "ticket_ready_mode": "auto",
            "human_approval_required": false,
            "github_repo": "owner/new-project",
            "auto_merge": true,
        }),
    )
    .await;
    assert_eq!(created.status, 200);
    assert_eq!(
        created.header("x-console-project").as_deref(),
        Some("new-project")
    );
    assert_eq!(created.data["project_id"], "new-project");
    assert_eq!(created.data["status"], "active");
    assert_eq!(created.data["required_approvals"], 2);
    let register_args = mcp.last_call("register_project").await;
    assert_eq!(register_args["project_id"], "new-project");
    assert_eq!(register_args["ticket_ready_mode"], "auto");
    assert_eq!(register_args["auto_merge"], true);

    let minimal = post(
        base,
        "/api/projects",
        json!({"project_id": "minimal-project", "repo_path": "/repos/minimal"}),
    )
    .await;
    assert_eq!(minimal.status, 200);
    assert_eq!(
        mcp.last_call("register_project").await,
        json!({
            "project_id": "minimal-project",
            "repo_path": "/repos/minimal",
            "ci_config": {},
            "smoke_test_cmd": "",
            "required_approvals": 1,
        })
    );

    let duplicate = post(
        base,
        "/api/projects",
        json!({"project_id": "default", "repo_path": "/repos/dupe"}),
    )
    .await;
    assert_eq!(duplicate.status, 409);
    assert_eq!(duplicate.data["error"]["code"], "conflict");

    let patched = patch(
        base,
        "/api/projects/default",
        json!({
            "smoke_test_cmd": "npm run smoke",
            "required_approvals": 3,
            "ci_config": {"checks": ["build"]},
            "auto_merge": true,
            "refresh_stack": true,
        }),
    )
    .await;
    assert_eq!(patched.status, 200);
    assert_eq!(
        patched.header("x-console-project").as_deref(),
        Some("default")
    );
    assert_eq!(patched.data["smoke_test_cmd"], "npm run smoke");
    assert_eq!(patched.data["required_approvals"], 3);
    let update_args = mcp.last_call("update_project").await;
    assert_eq!(update_args["project_id"], "default");
    assert_eq!(update_args["required_approvals"], 3);
    assert_eq!(update_args["auto_merge"], true);
    assert_eq!(update_args["refresh_stack"], true);

    for body in [
        json!({}),
        json!({"bogus": 1}),
        json!({"required_approvals": 9}),
        json!({"ci_config": "nope"}),
        json!({"refresh_stack": "yes"}),
    ] {
        let response = patch(base, "/api/projects/default", body.clone()).await;
        assert_eq!(response.status, 400, "{body}");
        assert_eq!(response.data["error"]["code"], "validation_error");
    }
    let invalid_id_patch = patch(base, "/api/projects/Bad_ID", json!({"auto_merge": true})).await;
    assert_eq!(invalid_id_patch.status, 400);
    assert_eq!(invalid_id_patch.data["error"]["code"], "validation_error");

    let update_archived = patch(
        base,
        "/api/projects/legacy-app",
        json!({"auto_merge": true}),
    )
    .await;
    assert_eq!(update_archived.status, 409);
    assert_eq!(update_archived.data["error"]["code"], "invalid_state");

    let mismatch = post(
        base,
        "/api/projects/default/archive",
        json!({"confirm_project_id": "other"}),
    )
    .await;
    assert_eq!(mismatch.status, 400);
    assert_eq!(mismatch.data["error"]["code"], "validation_error");

    let missing_confirm = post(base, "/api/projects/default/archive", json!({})).await;
    assert_eq!(missing_confirm.status, 400);
    assert_eq!(missing_confirm.data["error"]["code"], "validation_error");

    let archived_response = post(
        base,
        "/api/projects/default/archive",
        json!({"confirm_project_id": "default"}),
    )
    .await;
    assert_eq!(archived_response.status, 200);
    assert_eq!(
        archived_response.header("x-console-project").as_deref(),
        Some("default")
    );
    assert_eq!(archived_response.data["status"], "archived");
    let archive_args = mcp.last_call("archive_project").await;
    assert_eq!(archive_args["project_id"], "default");
    assert_eq!(archive_args["confirm_project_id"], "default");

    let idempotent = post(
        base,
        "/api/projects/default/archive",
        json!({"confirm_project_id": "default"}),
    )
    .await;
    assert_eq!(idempotent.status, 200);
    assert_eq!(idempotent.data["status"], "archived");

    let unknown_archive = post(
        base,
        "/api/projects/unknown/archive",
        json!({"confirm_project_id": "unknown"}),
    )
    .await;
    assert_eq!(unknown_archive.status, 404);
    assert_eq!(unknown_archive.data["error"]["code"], "not_found");

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn legacy_mode_forbids_project_lifecycle_while_allowing_list_and_get() {
    let mcp = start_mock(MockOptions::token(OWNER_TOKEN)).await;
    let console = start_console(ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN)).await;
    let base = &console.base_url;

    let list = get(base, "/api/projects").await;
    assert_eq!(list.status, 200);
    assert_eq!(list.data[0]["project_id"], "default");

    let project = get(base, "/api/project").await;
    assert_eq!(project.status, 200);
    assert_eq!(project.data["project_id"], "default");

    for (method, path, body) in [
        (
            "POST",
            "/api/projects",
            json!({"project_id": "new-project", "repo_path": "/repos/new"}),
        ),
        (
            "PATCH",
            "/api/projects/default",
            json!({"auto_merge": true}),
        ),
        (
            "POST",
            "/api/projects/default/archive",
            json!({"confirm_project_id": "default"}),
        ),
    ] {
        let response = api(base, method, path, None, Some(body)).await;
        assert_eq!(response.status, 403, "{path}");
        assert_eq!(response.data["error"]["code"], "forbidden_tool");
    }

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn archived_projects_are_readable_but_mutations_are_rejected() {
    let mcp = start_mock(MockOptions {
        token: Some(WORKSPACE_TOKEN.into()),
        projects: Some(vec![json!({
            "project_id": "default",
            "repo_path": "/repos/default",
            "ci_config": {},
            "smoke_test_cmd": "",
            "required_approvals": 1,
            "status": "archived",
        })]),
        ..Default::default()
    })
    .await;
    let console = start_console(ConsoleOptions::workspace(&mcp.url, WORKSPACE_TOKEN)).await;
    let base = &console.base_url;

    let status = get(base, "/api/status?project_id=default").await;
    assert_eq!(status.status, 200);
    assert_eq!(status.data["workspace_mode"], true);
    assert_eq!(
        status.data["project"],
        json!({"project_id": "default", "status": "archived"})
    );

    let tickets = get(base, "/api/tickets?project_id=default").await;
    assert_eq!(tickets.status, 200);
    assert!(tickets.data.is_array());

    let update = patch(
        base,
        "/api/projects/default",
        json!({"smoke_test_cmd": "npm test"}),
    )
    .await;
    assert_eq!(update.status, 409);
    assert_eq!(update.data["error"]["code"], "invalid_state");

    let archive = post(
        base,
        "/api/projects/default/archive",
        json!({"confirm_project_id": "default"}),
    )
    .await;
    assert_eq!(archive.status, 200);
    assert_eq!(archive.data["status"], "archived");

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn project_switch_scopes_data_without_cross_project_leakage() {
    let mcp = start_mock(MockOptions {
        token: Some(WORKSPACE_TOKEN.into()),
        projects: Some(vec![
            json!({
                "project_id": "default", "repo_path": "/repos/default",
                "ci_config": {}, "smoke_test_cmd": "", "required_approvals": 1,
                "status": "active",
            }),
            json!({
                "project_id": "other", "repo_path": "/repos/other",
                "ci_config": {}, "smoke_test_cmd": "", "required_approvals": 1,
                "status": "active",
            }),
        ]),
        tickets: Some(vec![
            json!({
                "project_id": "default", "ticket_id": "EX-1",
                "title": "Sample ticket", "description": "default",
                "status": "backlog", "priority": "medium", "depends_on": [], "attempts": 0,
            }),
            json!({
                "project_id": "other", "ticket_id": "OT-1",
                "title": "Other ticket", "description": "other",
                "status": "backlog", "priority": "medium", "depends_on": [], "attempts": 0,
            }),
        ]),
        approvals: Some(vec![
            json!({
                "approval_id": "AP-EX", "project_id": "default", "pr_id": 1,
                "head_sha": "aaaa", "kind": "pr_merge", "summary": "default",
                "status": "pending", "created_at": "2026-12-19T00:00:00Z",
            }),
            json!({
                "approval_id": "AP-OT", "project_id": "other", "pr_id": 2,
                "head_sha": "bbbb", "kind": "pr_merge", "summary": "other",
                "status": "pending", "created_at": "2026-12-19T00:00:00Z",
            }),
        ]),
        ..Default::default()
    })
    .await;
    let console = start_console(ConsoleOptions::workspace(&mcp.url, WORKSPACE_TOKEN)).await;
    let base = &console.base_url;

    let ex_tickets = get(base, "/api/tickets?project_id=default").await;
    assert_eq!(ex_tickets.data[0]["ticket_id"], "EX-1");
    assert_eq!(ex_tickets.data.as_array().unwrap().len(), 1);
    let ot_tickets = get(base, "/api/tickets?project_id=other").await;
    assert_eq!(ot_tickets.data[0]["ticket_id"], "OT-1");
    assert_eq!(ot_tickets.data.as_array().unwrap().len(), 1);

    let ex_approvals = get(base, "/api/approvals?project_id=default&status=pending").await;
    assert_eq!(ex_approvals.data[0]["approval_id"], "AP-EX");
    let ot_approvals = get(base, "/api/approvals?project_id=other&status=pending").await;
    assert_eq!(ot_approvals.data[0]["approval_id"], "AP-OT");

    let cross_decide = post(
        base,
        "/api/approvals/decide",
        json!({"project_id": "other", "approval_ids": ["AP-EX"], "decision": "approve"}),
    )
    .await;
    assert_eq!(cross_decide.status, 403);
    assert_eq!(cross_decide.data["error"]["code"], "cross_project");

    let ex_chat = post(
        base,
        "/api/chat",
        json!({"project_id": "default", "message": "only default"}),
    )
    .await;
    assert_eq!(ex_chat.status, 200);
    let other_chat = get(base, "/api/chat?project_id=other&since_id=0").await;
    assert_eq!(other_chat.data, json!([]));
    let ex_chat_list = get(base, "/api/chat?project_id=default&since_id=0").await;
    assert_eq!(ex_chat_list.data.as_array().unwrap().len(), 1);
    assert_eq!(ex_chat_list.data[0]["message"], "only default");

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn workspace_project_switch_selects_distinct_tickets_with_same_id() {
    let atlas = json!({
        "project_id": "atlas", "ticket_id": "T-0001", "status": "backlog",
        "priority": "medium", "depends_on": [], "attempts": 0,
        "title": "Draw map", "description": "Add contour lines",
    });
    let ledger = json!({
        "project_id": "ledger", "ticket_id": "T-0001", "status": "backlog",
        "priority": "medium", "depends_on": [], "attempts": 0,
        "title": "Export sales", "description": "Generate CSV",
    });
    let mcp = start_mock(MockOptions {
        token: Some(WORKSPACE_TOKEN.into()),
        projects: Some(vec![
            json!({"project_id": "atlas", "repo_path": "/repos/atlas", "status": "active"}),
            json!({"project_id": "ledger", "repo_path": "/repos/ledger", "status": "active"}),
        ]),
        tickets: Some(vec![atlas.clone(), ledger.clone()]),
        ..Default::default()
    })
    .await;
    let console = start_console(ConsoleOptions::workspace(&mcp.url, WORKSPACE_TOKEN)).await;
    let base = &console.base_url;

    for ticket in [&atlas, &ledger, &atlas] {
        let project = ticket["project_id"].as_str().unwrap();
        let response = get(
            base,
            &format!("/api/tickets?project_id={project}&id=T-0001"),
        )
        .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.data, json!([ticket]));
        let args = mcp.last_call("get_tickets").await;
        assert_eq!(args["project_id"], project);
        assert_eq!(args["filter"]["id"], "T-0001");
    }

    console.close().await;
    mcp.close().await;
}

#[tokio::test]
async fn workspace_token_authenticates_mcp_and_is_never_leaked() {
    let mcp = start_mock(MockOptions::token(WORKSPACE_TOKEN)).await;
    let console = start_console(ConsoleOptions::workspace(&mcp.url, WORKSPACE_TOKEN)).await;
    let base = &console.base_url;

    let status = get(base, "/api/status?project_id=default").await;
    assert_eq!(status.status, 200);
    assert!(!status.data.to_string().contains(WORKSPACE_TOKEN));
    let (ui_status, _, body) = fetch_text(base, "/").await;
    assert_eq!(ui_status, 200);
    assert!(!body.contains(WORKSPACE_TOKEN));
    assert_no_token_storage(&body);
    for needle in [
        "console.selectedProjectId",
        "role=\"alert\"",
        "role=\"status\"",
        "<dialog",
    ] {
        assert!(body.contains(needle), "UI missing {needle:?}");
    }
    console.close().await;
    mcp.close().await;

    let bad_mcp = start_mock(MockOptions::token("some_other_token")).await;
    let bad_console = start_console(ConsoleOptions::workspace(&bad_mcp.url, WORKSPACE_TOKEN)).await;
    let failed = get(&bad_console.base_url, "/api/status?project_id=default").await;
    assert_eq!(failed.status, 401);
    assert_eq!(failed.data["error"]["code"], "unauthorized");
    assert!(!failed.data.to_string().contains(WORKSPACE_TOKEN));
    bad_console.close().await;
    bad_mcp.close().await;
}

#[tokio::test]
async fn malformed_percent_encoding_returns_validation_error_not_500() {
    let mcp = start_mock(MockOptions::token(OWNER_TOKEN)).await;
    let console = start_console(ConsoleOptions::legacy(&mcp.url, OWNER_TOKEN)).await;
    let base = &console.base_url;
    let bad = "%E0%A4%A";

    for (method, path, body) in [
        (
            "POST",
            format!("/api/tickets/{bad}/ready"),
            Some(json!({"reason": "go"})),
        ),
        ("GET", format!("/api/prs/{bad}/diff"), None),
        ("GET", format!("/api/artifacts/{bad}"), None),
        ("GET", format!("/api/artifacts/{bad}/content"), None),
    ] {
        let response = api(base, method, &path, None, body).await;
        assert_eq!(response.status, 400, "{method} {path}");
        if response.data.is_object() {
            assert_eq!(
                response.data["error"]["code"], "validation_error",
                "{method} {path}"
            );
        }
    }
    console.close().await;
    mcp.close().await;

    let ws_mcp = start_mock(MockOptions::token(WORKSPACE_TOKEN)).await;
    let ws_console = start_console(ConsoleOptions::workspace(&ws_mcp.url, WORKSPACE_TOKEN)).await;
    let ws_base = &ws_console.base_url;
    for (method, path, body) in [
        (
            "PATCH",
            format!("/api/projects/{bad}"),
            Some(json!({"smoke_test_cmd": "true"})),
        ),
        (
            "POST",
            format!("/api/projects/{bad}/archive"),
            Some(json!({"confirm_project_id": "default"})),
        ),
    ] {
        let response = api(ws_base, method, &path, None, body).await;
        assert_eq!(response.status, 400, "{method} {path}");
        if response.data.is_object() {
            assert_eq!(
                response.data["error"]["code"], "validation_error",
                "{method} {path}"
            );
        }
    }
    ws_console.close().await;
    ws_mcp.close().await;
}

#[tokio::test]
async fn ui_defines_chat_polling_and_declares_browser_valid_input_patterns() {
    let mcp = start_mock(MockOptions::token(WORKSPACE_TOKEN)).await;
    let console = start_console(ConsoleOptions::workspace(&mcp.url, WORKSPACE_TOKEN)).await;
    let (status, _, body) = fetch_text(&console.base_url, "/").await;
    assert_eq!(status, 200);

    let script_start = body.find("<script>").expect("script tag");
    let script_start = script_start + "<script>".len();
    let script_end = body[script_start..]
        .find("</script>")
        .map(|i| script_start + i)
        .expect("closing script tag");
    let script = &body[script_start..script_end];
    let timer_def = script
        .find("function startChatTimer")
        .expect("startChatTimer must be defined");
    let timer_after = script[timer_def + "function startChatTimer".len()..].trim_start();
    assert!(
        timer_after.starts_with('('),
        "startChatTimer must be a function definition"
    );
    let boot_def = script.find("function boot").expect("boot must be defined");
    let boot_timer = script[boot_def..]
        .find("startChatTimer()")
        .expect("boot must call startChatTimer()");
    assert!(boot_timer > 0);

    let patterns = extract_patterns(&body);
    assert!(!patterns.is_empty(), "expected project id pattern");
    for pattern in patterns {
        let matcher = PatternMatcher::parse(&pattern)
            .unwrap_or_else(|| panic!("unsupported or invalid pattern: {pattern}"));
        assert!(
            matcher.matches("good-id"),
            "pattern {pattern} rejected good-id"
        );
        assert!(
            !matcher.matches("Bad_ID"),
            "pattern {pattern} accepted Bad_ID"
        );
    }

    console.close().await;
    mcp.close().await;
}

fn assert_no_token_storage(html: &str) {
    assert!(html.contains("localStorage.removeItem(\"console_token\")"));
    assert!(!html.contains("sessionStorage.getItem"));
    assert!(!html.contains("sessionStorage.setItem"));
    for needle in [
        "localStorage.getItem(",
        "localStorage.setItem(",
        "sessionStorage.getItem(",
        "sessionStorage.setItem(",
    ] {
        let mut offset = 0;
        while let Some(relative) = html[offset..].find(needle) {
            let start = offset + relative;
            let args_start = start + needle.len();
            let args_end = html[args_start..]
                .find(')')
                .map(|i| args_start + i)
                .expect("unterminated storage call");
            let args = &html[args_start..args_end];
            assert!(
                args.contains("SELECTED_PROJECT_KEY") || args.contains("console.selectedProjectId"),
                "unexpected browser storage access: {needle}{args})"
            );
            if needle.contains("setItem") {
                assert!(
                    !args.to_lowercase().contains("token"),
                    "credential storage access: {needle}{args})"
                );
                assert!(!args.contains("OWNER_TOKEN"));
                assert!(!args.contains("WORKSPACE_TOKEN"));
            }
            offset = args_start;
        }
    }
}

fn extract_patterns(html: &str) -> Vec<String> {
    let mut patterns = Vec::new();
    let mut offset = 0;
    while let Some(relative) = html[offset..].find("pattern=\"") {
        let start = offset + relative + "pattern=\"".len();
        let end = html[start..]
            .find('"')
            .map(|i| start + i)
            .expect("unterminated pattern attribute");
        patterns.push(html[start..end].to_owned());
        offset = end;
    }
    patterns
}

enum Piece {
    Literal(char),
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

impl Piece {
    fn matches(&self, c: char) -> bool {
        match self {
            Piece::Literal(lit) => *lit == c,
            Piece::Class { negated, ranges } => {
                let hit = ranges.iter().any(|(lo, hi)| (*lo..=*hi).contains(&c));
                if *negated {
                    !hit
                } else {
                    hit
                }
            }
        }
    }
}

struct Atom {
    piece: Piece,
    min: usize,
    max: Option<usize>,
}

struct PatternMatcher {
    atoms: Vec<Atom>,
}

impl PatternMatcher {
    fn parse(pattern: &str) -> Option<Self> {
        let chars: Vec<char> = pattern.chars().collect();
        let mut atoms = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            let piece = match chars[i] {
                '\\' => {
                    i += 1;
                    let c = *chars.get(i)?;
                    Piece::Literal(c)
                }
                '[' => {
                    i += 1;
                    let negated = if chars.get(i) == Some(&'^') {
                        i += 1;
                        true
                    } else {
                        false
                    };
                    let mut ranges = Vec::new();
                    let mut closed = false;
                    while i < chars.len() {
                        if chars[i] == ']' {
                            i += 1;
                            closed = true;
                            break;
                        }
                        let (lo, next) = if chars[i] == '\\' {
                            (*chars.get(i + 1)?, i + 2)
                        } else {
                            (chars[i], i + 1)
                        };
                        i = next;
                        if i + 1 < chars.len() && chars[i] == '-' && chars[i + 1] != ']' {
                            let (hi, after) = if chars[i + 1] == '\\' {
                                (*chars.get(i + 2)?, i + 3)
                            } else {
                                (chars[i + 1], i + 2)
                            };
                            i = after;
                            ranges.push((lo, hi));
                        } else {
                            ranges.push((lo, lo));
                        }
                    }
                    if !closed {
                        return None;
                    }
                    Piece::Class { negated, ranges }
                }
                '(' | ')' | '^' | '$' | '.' | '*' | '+' | '?' | '{' | '}' | '|' => return None,
                c => {
                    i += 1;
                    Piece::Literal(c)
                }
            };
            let (min, max) = match chars.get(i) {
                Some('*') => {
                    i += 1;
                    (0, None)
                }
                Some('+') => {
                    i += 1;
                    (1, None)
                }
                Some('?') => {
                    i += 1;
                    (0, Some(1))
                }
                Some('{') => {
                    i += 1;
                    let start = i;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                    if start == i {
                        return None;
                    }
                    let min: usize = chars[start..i].iter().collect::<String>().parse().ok()?;
                    let max = if chars.get(i) == Some(&',') {
                        i += 1;
                        let start = i;
                        while i < chars.len() && chars[i].is_ascii_digit() {
                            i += 1;
                        }
                        if start == i {
                            None
                        } else {
                            Some(chars[start..i].iter().collect::<String>().parse().ok()?)
                        }
                    } else {
                        Some(min)
                    };
                    if chars.get(i) != Some(&'}') {
                        return None;
                    }
                    i += 1;
                    (min, max)
                }
                _ => (1, Some(1)),
            };
            if max.is_some_and(|max| min > max) {
                return None;
            }
            atoms.push(Atom { piece, min, max });
        }
        Some(Self { atoms })
    }

    fn matches(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        self.match_from(&chars, 0, 0)
    }

    fn match_from(&self, text: &[char], atom_index: usize, pos: usize) -> bool {
        if atom_index == self.atoms.len() {
            return pos == text.len();
        }
        let atom = &self.atoms[atom_index];
        let max_count = atom
            .max
            .unwrap_or_else(|| text.len().saturating_sub(pos))
            .min(text.len().saturating_sub(pos));
        let mut ends = Vec::new();
        let mut cursor = pos;
        for count in 0..=max_count {
            if count >= atom.min {
                ends.push(cursor);
            }
            if count == max_count {
                break;
            }
            if cursor < text.len() && atom.piece.matches(text[cursor]) {
                cursor += 1;
            } else {
                break;
            }
        }
        ends.into_iter()
            .any(|end| self.match_from(text, atom_index + 1, end))
    }
}
