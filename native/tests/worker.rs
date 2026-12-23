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
    path::{Path, PathBuf},
    process::Output,
    time::Duration,
};

const TOKEN: &str = "wrk_test";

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
        (vec![("WORKER_EXECUTOR", "invalid")], "invalid configuration"),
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

#[derive(Clone)]
struct Mock {
    project_id: String,
    repo_path: String,
    stack: Value,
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
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "unauthorized"})))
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
            match name {
                "claim_ticket" => tool_ok(&id, claim(&ctx)),
                "list_projects" => tool_ok(
                    &id,
                    json!([{
                        "project_id": ctx.project_id,
                        "repo_path": ctx.repo_path,
                        "effective_profile": {},
                        "stack": ctx.stack
                    }]),
                ),
                "renew_lease" => tool_ok(&id, lease(&ctx)),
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
    let mock = Mock {
        project_id: "default".into(),
        repo_path: fixture.root().to_string_lossy().into_owned(),
        stack,
    };
    let app = Router::new().route("/mcp", post(mcp_handler)).with_state(mock);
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
        ("MODEL_PROXY_URL".to_string(), "http://proxy:4000".to_string()),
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
