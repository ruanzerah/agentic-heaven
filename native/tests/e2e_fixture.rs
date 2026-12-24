use infra_services::e2e_fixture::{
    health, parse_token, serve_model, serve_model_with_config, FixtureConfig, FixtureProfile,
};
use serde_json::{json, Value};
use std::{
    io::Write,
    process::{Command, Stdio},
};
use tokio::net::TcpListener;

const AUTH: &str = "Bearer provider-test";
const TOOLS: [&str; 12] = [
    "read",
    "write",
    "edit",
    "bash",
    "grep",
    "find",
    "ls",
    "codemode",
    "tool_search",
    "post_chat",
    "open_pr",
    "list_prs",
];

async fn start_model_with(config: FixtureConfig) -> (String, reqwest::Client) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        serve_model_with_config(listener, config).await.unwrap();
    });
    (
        format!("http://{address}"),
        reqwest::Client::builder().no_proxy().build().unwrap(),
    )
}

async fn start_model() -> (String, reqwest::Client) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        serve_model(listener).await.unwrap();
    });
    (
        format!("http://{address}"),
        reqwest::Client::builder().no_proxy().build().unwrap(),
    )
}

fn tools() -> Value {
    Value::Array(
        TOOLS
            .iter()
            .map(|name| json!({"type": "function", "function": {"name": name}}))
            .collect(),
    )
}

async fn completions(client: &reqwest::Client, base: &str, body: Value) -> reqwest::Response {
    client
        .post(format!("{base}/v1/chat/completions"))
        .header("authorization", AUTH)
        .json(&body)
        .send()
        .await
        .unwrap()
}

fn sse_chunks(body: &str) -> Vec<String> {
    body.split("\n\n")
        .filter(|chunk| !chunk.is_empty())
        .map(str::to_owned)
        .collect()
}

fn data_json(chunk: &str) -> Value {
    let data = chunk.strip_prefix("data: ").unwrap();
    serde_json::from_str(data).unwrap()
}

#[test]
fn token_parsing_matches_fixture_contract() {
    assert_eq!(
        parse_token("{\"token\":\"worker-token\"}\n").unwrap(),
        "worker-token"
    );
    assert!(parse_token("{}").is_err());
    assert!(parse_token("not json").is_err());
}

#[test]
fn token_subcommand_reads_stdin() {
    let binary = env!("CARGO_BIN_EXE_e2e-fixture");
    let mut child = Command::new(binary)
        .arg("token")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"token\":\"owner-token\"}\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "owner-token\n");

    let mut child = Command::new(binary)
        .arg("check")
        .arg("unknown-step")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"admin\n").unwrap();
    assert!(!child.wait().unwrap().success());
}

#[tokio::test]
async fn health_endpoint_and_subcommand() {
    let (base, client) = start_model().await;
    let response = client.get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.text().await.unwrap(), "ok");
    assert!(health(&format!("{base}/health")).await.is_ok());
    assert!(health("http://127.0.0.1:1/health").await.is_err());
}

#[tokio::test]
async fn model_auth_routes_and_non_stream_responses() {
    let (base, client) = start_model().await;
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({"messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);

    let response = client.get(format!("{base}/unknown")).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 401);

    let response = client
        .get(format!("{base}/unknown"))
        .header("authorization", AUTH)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 404);

    for (model, expected) in [
        ("planner", r#"{"reply":"PM_OK","actions":[]}"#),
        (
            "reviewer",
            r#"{"decision":"approve","summary":"ok","comments":[]}"#,
        ),
    ] {
        let response = completions(
            &client,
            &base,
            json!({"model": model, "messages": [{"role": "user", "content": "x"}]}),
        )
        .await;
        assert_eq!(response.status().as_u16(), 200);
        let payload: Value = response.json().await.unwrap();
        assert_eq!(payload["choices"][0]["message"]["role"], "assistant");
        assert_eq!(payload["choices"][0]["message"]["content"], expected);
    }
}

#[tokio::test]
async fn streaming_check_tool_and_validation() {
    let (base, client) = start_model().await;
    let response = completions(
        &client,
        &base,
        json!({"model": "worker-fast", "stream": true,
               "messages": [{"role": "user", "content": "hello"}]}),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let body = response.text().await.unwrap();
    let chunks = sse_chunks(&body);
    assert_eq!(chunks.last().unwrap(), "data: [DONE]");
    let first = data_json(&chunks[0]);
    assert_eq!(first["id"], "fixture");
    assert_eq!(first["model"], "worker-fast");
    assert_eq!(first["object"], "chat.completion.chunk");
    assert_eq!(first["choices"][0]["delta"]["role"], "assistant");
    assert!(first["choices"][0]["finish_reason"].is_null());
    let second = data_json(&chunks[1]);
    let call = &second["choices"][0]["delta"]["tool_calls"][0];
    assert_eq!(call["id"], "call_1");
    assert_eq!(call["function"]["name"], "bash");
    let arguments: Value =
        serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
    assert!(arguments["command"]
        .as_str()
        .unwrap()
        .contains("echo CHECK_OK"));
    let final_chunk = data_json(&chunks[2]);
    assert_eq!(final_chunk["choices"][0]["finish_reason"], "tool_calls");

    let response = completions(
        &client,
        &base,
        json!({"model": "worker-fast", "stream": true,
        "messages": [
            {"role": "user", "content": "hello"},
            {"role": "tool", "content": "CHECK_OK"}
        ]}),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    let chunks = sse_chunks(&response.text().await.unwrap());
    let verified = data_json(&chunks[1]);
    assert_eq!(verified["choices"][0]["delta"]["content"], "Verified.");
    assert_eq!(data_json(&chunks[2])["choices"][0]["finish_reason"], "stop");

    let response = completions(
        &client,
        &base,
        json!({"model": "worker-fast", "stream": true,
        "messages": [
            {"role": "user", "content": "hello"},
            {"role": "tool", "content": "FAILED"}
        ]}),
    )
    .await;
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(response.text().await.unwrap(), "worker check failed");
}

#[tokio::test]
async fn model_uses_configured_project_and_core_check_command() {
    let config = FixtureConfig::new("beta", FixtureProfile::Core).unwrap();
    let (base, client) = start_model_with(config).await;
    let response = completions(
        &client,
        &base,
        json!({"model": "worker-fast", "stream": true,
               "messages": [{"role": "user", "content": "hello"}]}),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    let chunks = sse_chunks(&response.text().await.unwrap());
    let call = &data_json(&chunks[1])["choices"][0]["delta"]["tool_calls"][0];
    assert_eq!(call["function"]["name"], "bash");
    let arguments: Value =
        serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
    let command = arguments["command"].as_str().unwrap();
    assert!(command.contains("test -z \"${DISPLAY:-}\""));
    assert!(command.contains("test -z \"${WORKER_DB_HOST:-}\""));
    assert!(command.contains("! getent hosts worker-db"));
    assert!(command.contains("/workspace-src/repos/beta/.git"));
    assert!(command.contains("/workspace-shared/incoming/beta"));
    assert!(command.contains("CORE_OK"));
    assert!(!command.contains(":91"));
    assert!(!command.contains("mariadb"));
    assert!(!command.contains("scrot"));

    let response = completions(
        &client,
        &base,
        json!({"model": "worker-fast", "stream": true,
        "messages": [
            {"role": "user", "content": "hello"},
            {"role": "tool", "content": "CHECK_OK"}
        ]}),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    let chunks = sse_chunks(&response.text().await.unwrap());
    assert_eq!(
        data_json(&chunks[1])["choices"][0]["delta"]["content"],
        "Verified."
    );

    let sample = FixtureConfig::new("alpha", FixtureProfile::Sample).unwrap();
    let (base, client) = start_model_with(sample).await;
    let response = completions(
        &client,
        &base,
        json!({"model": "worker-fast", "stream": true,
               "messages": [{"role": "user", "content": "hello"}]}),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    let chunks = sse_chunks(&response.text().await.unwrap());
    let call = &data_json(&chunks[1])["choices"][0]["delta"]["tool_calls"][0];
    let arguments: Value =
        serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
    let command = arguments["command"].as_str().unwrap();
    assert!(command.contains("/workspace-src/repos/alpha/.git"));
    assert!(command.contains("/workspace-shared/incoming/alpha"));
    assert!(command.contains("DISPLAY"));
    assert!(command.contains(":91"));
    assert!(command.contains("WORKER_DB_HOST"));
}

#[tokio::test]
async fn streaming_bolt_rpc_sequence_and_profile_validation() {
    let (base, client) = start_model().await;
    let markers = [
        ("post_chat", "message_id"),
        ("write", "bolt.txt"),
        ("read", "BOLT_PENDING"),
        ("edit", "bolt.txt"),
        ("ls", "bolt.txt"),
        ("find", "bolt.txt"),
        ("grep", "BOLT_RPC_OK_A"),
        ("bash", "CHECK_OK"),
        ("codemode", "BOLT_RPC_OK_A"),
        ("open_pr", "pr_id"),
    ];

    let mut results: Vec<Value> = Vec::new();
    for (index, (expected_name, marker)) in markers.iter().enumerate() {
        let mut messages = vec![json!({"role": "user", "content": "Bolt RPC A"})];
        messages.extend(
            results
                .iter()
                .map(|content| json!({"role": "tool", "content": content.as_str().unwrap()})),
        );
        let response = completions(
            &client,
            &base,
            json!({"model": "worker-fast", "stream": true, "tools": tools(),
                   "messages": messages}),
        )
        .await;
        assert_eq!(response.status().as_u16(), 200);
        let body = response.text().await.unwrap();
        let chunks = sse_chunks(&body);
        assert_eq!(chunks.len(), 4);
        let call = &data_json(&chunks[1])["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(call["id"], format!("call_{}", index + 1));
        assert_eq!(call["function"]["name"], *expected_name);
        let raw_arguments = call["function"]["arguments"].as_str().unwrap();
        let arguments: Value = serde_json::from_str(raw_arguments).unwrap();
        assert!(arguments.is_object());
        match *expected_name {
            "write" => assert_eq!(
                raw_arguments,
                r#"{"path":"bolt.txt","content":"BOLT_PENDING\n"}"#
            ),
            "edit" => assert_eq!(
                raw_arguments,
                r#"{"path":"bolt.txt","edits":[{"oldText":"BOLT_PENDING","newText":"BOLT_RPC_OK_A"}]}"#
            ),
            "post_chat" => assert_eq!(raw_arguments, r#"{"message":"BOLT_CHAT_OK_A"}"#),
            "open_pr" => assert_eq!(raw_arguments, r#"{"title":"Immediate Bolt A"}"#),
            _ => {}
        }
        results.push(Value::String((*marker).to_string()));
    }

    let mut messages = vec![json!({"role": "user", "content": "Bolt RPC A"})];
    messages.extend(
        results
            .iter()
            .map(|content| json!({"role": "tool", "content": content.as_str().unwrap()})),
    );
    let response = completions(
        &client,
        &base,
        json!({"model": "worker-fast", "stream": true, "tools": tools(),
               "messages": messages}),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    let chunks = sse_chunks(&response.text().await.unwrap());
    assert_eq!(
        data_json(&chunks[1])["choices"][0]["delta"]["content"],
        "Verified."
    );
    assert_eq!(data_json(&chunks[2])["choices"][0]["finish_reason"], "stop");

    let response = completions(
        &client,
        &base,
        json!({"model": "worker-fast", "stream": true,
               "tools": [{"type": "function", "function": {"name": "bash"}}],
               "messages": [{"role": "user", "content": "Bolt RPC B"}]}),
    )
    .await;
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(
        response.text().await.unwrap(),
        "unexpected Bolt tool profile"
    );

    let response = completions(
        &client,
        &base,
        json!({"model": "worker-fast", "stream": true, "tools": tools(),
        "messages": [
            {"role": "user", "content": "Bolt RPC B"},
            {"role": "tool", "content": "wrong marker"}
        ]}),
    )
    .await;
    assert_eq!(response.status().as_u16(), 400);
    assert_eq!(
        response.text().await.unwrap(),
        "unexpected Bolt tool result"
    );
}

#[tokio::test]
async fn query_paths_are_rejected_like_the_node_fixture() {
    let (base, client) = start_model().await;
    for path in ["/health?x=1", "/v1/chat/completions?x=1"] {
        let response = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status().as_u16(), 401);
        let response = client
            .get(format!("{base}{path}"))
            .header("authorization", AUTH)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 404);
    }
}

#[tokio::test]
async fn model_accepts_bodies_larger_than_two_mib() {
    let (base, client) = start_model().await;
    let large_prompt = "x".repeat(2 * 1024 * 1024 + 1024);
    let response = completions(
        &client,
        &base,
        json!({"model": "planner", "messages": [{"role": "user", "content": large_prompt}]}),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    let payload: Value = response.json().await.unwrap();
    assert_eq!(
        payload["choices"][0]["message"]["content"],
        r#"{"reply":"PM_OK","actions":[]}"#
    );
}

mod check_subcommands {
    use super::*;
    use axum::{
        extract::State,
        http::{header::AUTHORIZATION, HeaderMap, StatusCode},
        routing::{any, post},
        Json, Router,
    };
    use infra_services::e2e_fixture::{run_check_with_urls, run_check_with_urls_for};
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    };

    #[derive(Clone)]
    struct McpState {
        ci_status: &'static str,
        ci_logs: &'static str,
        approved: Arc<AtomicBool>,
        tickets: Arc<Mutex<u32>>,
        owner_token: &'static str,
    }

    fn text_result(value: Value) -> Json<Value> {
        Json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "isError": false,
                "content": [{"type": "text", "text": value.to_string()}]
            }
        }))
    }

    fn tool_error(message: &str) -> Json<Value> {
        Json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "isError": true,
                "content": [{"type": "text", "text": message}]
            }
        }))
    }

    async fn mcp(
        State(state): State<McpState>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let name = body["params"]["name"].as_str().unwrap_or("");
        let args = &body["params"]["arguments"];
        let token = headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let head_sha = "a".repeat(40);
        match name {
            "list_prs" => text_result(json!([{
                "pr_id": "PR-1",
                "head_sha": head_sha,
                "author_agent_id": "worker"
            }])),
            "wait_for_ci" => text_result(json!({
                "ci_id": "CI-7",
                "head_sha": head_sha,
                "status": state.ci_status,
                "logs": state.ci_logs
            })),
            "list_validations" => text_result(json!([{
                "validation_id": "V-1",
                "head_sha": head_sha,
                "status": "pass",
                "phases": vec![json!({"status": "pass"}); 5]
            }])),
            "list_artifacts" => text_result(json!([
                {"artifact_id": "A-1"},
                {"artifact_id": "A-2"},
                {"artifact_id": "A-3"}
            ])),
            "read_artifact" => {
                if token == format!("Bearer {}", state.owner_token) {
                    text_result(json!({"encoding": "base64", "content": "iVBORw0KGgo="}))
                } else {
                    tool_error("read_artifact requires owner token")
                }
            }
            "request_approval" => text_result(json!({
                "approval_id": "AP-1",
                "head_sha": head_sha
            })),
            "decide_approval" => {
                if token != format!("Bearer {}", state.owner_token) {
                    return tool_error("decide_approval requires owner token");
                }
                if args["approval_ids"] != json!(["AP-1"]) || args["decision"] != json!("approve") {
                    return tool_error("unexpected approval decision arguments");
                }
                state.approved.store(true, Ordering::SeqCst);
                text_result(json!({"approval_id": "AP-1", "decision": "approve"}))
            }
            "enqueue_merge" => {
                if state.approved.load(Ordering::SeqCst) {
                    text_result(json!({"enqueued": true}))
                } else {
                    tool_error("approval required")
                }
            }
            "process_merge_queue" => text_result(json!({"actions": [{"status": "merged"}]})),
            "get_tickets" => {
                if args.get("status").is_some() || args.get("ticket").is_some() {
                    tool_error("unexpected ticket arguments")
                } else {
                    let count = *state.tickets.lock().unwrap();
                    if count == 0 {
                        text_result(json!([{"status": "done"}]))
                    } else {
                        let mut list = vec![json!({"status": "done"})];
                        for i in 0..count {
                            list.push(json!({"ticket_id": format!("T-{i}"), "status": "ready"}));
                        }
                        text_result(json!({"unexpected": false, "tickets": list}))
                    }
                }
            }
            "create_ticket" => {
                *state.tickets.lock().unwrap() += 1;
                let title = args["payload"]["title"].as_str().unwrap_or("");
                text_result(json!({"ticket_id": format!("T-{title}")}))
            }
            other => tool_error(&format!("unexpected tool {other}")),
        }
    }

    async fn start_mock_mcp(
        accept_without_approval: bool,
        ci_status: &'static str,
        ci_logs: &'static str,
    ) -> String {
        let state = McpState {
            ci_status,
            ci_logs,
            approved: Arc::new(AtomicBool::new(accept_without_approval)),
            tickets: Arc::new(Mutex::new(0)),
            owner_token: "owner-token",
        };
        let app = Router::new().route("/mcp", post(mcp)).with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}/mcp")
    }

    // Separate lightweight mock for the failed-CI path so the merge mock stays focused.
    #[derive(Clone)]
    struct CiState;
    async fn ci_mcp(Json(body): Json<Value>) -> Json<Value> {
        let name = body["params"]["name"].as_str().unwrap_or("");
        let head_sha = "a".repeat(40);
        match name {
            "list_prs" => text_result(json!([{
                "pr_id": "PR-1",
                "head_sha": head_sha,
                "author_agent_id": "worker"
            }])),
            "wait_for_ci" => text_result(json!({
                "ci_id": "CI-7",
                "head_sha": head_sha,
                "status": "fail",
                "logs": "mount: /workspace: permission denied"
            })),
            _ => tool_error("unexpected"),
        }
    }

    async fn start_ci_mock() -> String {
        let app = Router::new()
            .route("/mcp", post(ci_mcp))
            .with_state(CiState);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}/mcp")
    }

    #[tokio::test]
    async fn merge_step_uses_owner_token_and_prints_marker() {
        let mcp = start_mock_mcp(false, "pass", "").await;
        run_check_with_urls(
            "merge",
            "admin-token\nowner-token\n",
            &mcp,
            "http://127.0.0.1:1/api/chat",
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn validate_reports_ci_failure_classification() {
        let mcp = start_ci_mock().await;
        let err = run_check_with_urls(
            "validate",
            "admin-token\n",
            &mcp,
            "http://127.0.0.1:1/api/chat",
        )
        .await
        .unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("CI CI-7 status=fail head=aaaa"),
            "{message}"
        );
        assert!(message.contains("mount denied"), "{message}");
    }

    async fn console(
        headers: HeaderMap,
        method: axum::http::Method,
        body: axum::body::Bytes,
    ) -> (StatusCode, Json<Value>) {
        let authorized =
            headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) == Some("Bearer ui-test");
        if !authorized {
            return (StatusCode::UNAUTHORIZED, Json(Value::Null));
        }
        if method == axum::http::Method::POST {
            let request: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["message"], "Status?");
            (StatusCode::OK, Json(json!({"ok": true})))
        } else {
            (
                StatusCode::OK,
                Json(json!([{"sender": "pm", "message": "PM_OK"}])),
            )
        }
    }

    async fn start_console() -> String {
        let app = Router::new().route("/api/chat", any(console));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}/api/chat")
    }

    #[tokio::test]
    async fn chat_and_reply_steps_use_console_auth_and_marker() {
        let console = start_console().await;
        for step in ["chat", "reply"] {
            run_check_with_urls(step, "admin-token\n", "http://127.0.0.1:1/mcp", &console)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn merge_step_rejects_missing_approval_gate() {
        let mcp = start_mock_mcp(true, "pass", "").await;
        let err = run_check_with_urls(
            "merge",
            "admin-token\nowner-token\n",
            &mcp,
            "http://127.0.0.1:1/api/chat",
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("enqueue_merge accepted without approval"),
            "{err:#}"
        );
    }

    type ScriptedHandler = Arc<dyn Fn(&str, &Value) -> Json<Value> + Send + Sync>;

    #[derive(Clone)]
    struct ScriptedState {
        handler: ScriptedHandler,
    }

    async fn scripted_mcp(
        State(state): State<ScriptedState>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let name = body["params"]["name"].as_str().unwrap_or("");
        let args = &body["params"]["arguments"];
        (state.handler)(name, args)
    }

    async fn start_scripted_mcp<F>(handler: F) -> String
    where
        F: Fn(&str, &Value) -> Json<Value> + Send + Sync + 'static,
    {
        let state = ScriptedState {
            handler: Arc::new(handler),
        };
        let app = Router::new()
            .route("/mcp", post(scripted_mcp))
            .with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}/mcp")
    }

    #[tokio::test]
    async fn start_step_registers_project_with_phases_and_first_ticket() {
        let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let mcp = start_scripted_mcp(move |name, args| {
            recorded
                .lock()
                .unwrap()
                .push((name.to_string(), args.clone()));
            match name {
                "register_project" => text_result(json!({"project_id": "default"})),
                "create_ticket" => text_result(json!({"ticket_id": "T-1"})),
                other => tool_error(&format!("unexpected tool {other}")),
            }
        })
        .await;
        run_check_with_urls(
            "start",
            "admin-token\n",
            &mcp,
            "http://127.0.0.1:1/api/chat",
        )
        .await
        .unwrap();

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "register_project");
        assert_eq!(calls[1].0, "create_ticket");
        let register = &calls[0].1;
        assert_eq!(register["project_id"], "default");
        assert_eq!(register["repo_path"], "/data/workspace/repos/default");
        assert_eq!(register["ticket_ready_mode"], "auto");
        assert_eq!(register["human_approval_required"], true);
        assert_eq!(register["required_approvals"], 1);
        assert_eq!(register["smoke_test_cmd"], "");
        assert_eq!(
            register["ci_config"],
            json!({"cmd": "grep -qx :91 T-*-attempt-*.txt"})
        );
        let validation = &register["validation_config"];
        assert_eq!(validation["required"], true);
        let phases = validation["phases"].as_array().unwrap();
        let names: Vec<&str> = phases.iter().map(|p| p["name"].as_str().unwrap()).collect();
        let kinds: Vec<&str> = phases.iter().map(|p| p["kind"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["build", "lua", "server", "visual", "smoke"]);
        assert_eq!(kinds, vec!["build", "lua", "server", "visual", "smoke"]);
        assert!(phases[0]["cmd"].as_str().unwrap().contains("c++"));
        assert!(phases[1]["cmd"].as_str().unwrap().contains("lua5.1"));
        assert!(phases[2]["cmd"].as_str().unwrap().contains("socket"));
        assert!(phases[3]["cmd"]
            .as_str()
            .unwrap()
            .contains("VALIDATOR_SCREENSHOT_HELPER"));
        assert!(phases[4]["cmd"].as_str().unwrap().contains("./check"));

        let ticket = &calls[1].1;
        assert_eq!(ticket["project_id"], "default");
        assert_eq!(ticket["payload"]["type"], "feature");
        assert_eq!(ticket["payload"]["title"], "First");
        assert_eq!(ticket["payload"]["description"], "Isolation test");
        assert_eq!(
            ticket["payload"]["acceptance_criteria"],
            json!(["Prove access to the display and the private database"])
        );
        assert_eq!(ticket["payload"]["depends_on"], json!([]));
        assert_eq!(ticket["payload"]["status"], "ready");
    }

    #[tokio::test]
    async fn start_step_registers_core_project_without_sample_preset() {
        let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let mcp = start_scripted_mcp(move |name, args| {
            recorded
                .lock()
                .unwrap()
                .push((name.to_string(), args.clone()));
            match name {
                "register_project" => text_result(json!({"project_id": "beta"})),
                "create_ticket" => text_result(json!({"ticket_id": "T-1"})),
                other => tool_error(&format!("unexpected tool {other}")),
            }
        })
        .await;
        let config = FixtureConfig::new("beta", FixtureProfile::Core).unwrap();
        run_check_with_urls_for(
            "start",
            "admin-token\n",
            &mcp,
            "http://127.0.0.1:1/api/chat",
            config,
        )
        .await
        .unwrap();

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let register = &calls[0].1;
        assert_eq!(register["project_id"], "beta");
        assert_eq!(register["repo_path"], "/data/workspace/repos/beta");
        assert_eq!(register["ticket_ready_mode"], "auto");
        assert_eq!(register["human_approval_required"], true);
        assert_eq!(register["required_approvals"], 1);
        assert_eq!(register["smoke_test_cmd"], "");
        assert_eq!(register["ci_config"], json!({}));
        assert_eq!(
            register["validation_config"],
            json!({"required": false, "phases": []})
        );
        let ticket = &calls[1].1;
        assert_eq!(ticket["project_id"], "beta");
        assert_eq!(
            ticket["payload"]["acceptance_criteria"],
            json!(["Prove core Linux execution without a display or a private database"])
        );
    }

    #[tokio::test]
    async fn core_validate_and_merge_skip_validation_but_keep_approval() {
        let approved = Arc::new(AtomicBool::new(false));
        let flag = approved.clone();
        let validation_requests = Arc::new(AtomicUsize::new(0));
        let requests = validation_requests.clone();
        let head_sha = "a".repeat(40);
        let mcp = start_scripted_mcp(move |name, args| match name {
            "list_prs" => text_result(json!([{
                "pr_id": "PR-1",
                "head_sha": head_sha,
                "author_agent_id": "worker"
            }])),
            "wait_for_ci" => text_result(json!({
                "ci_id": "CI-7",
                "head_sha": head_sha,
                "status": "pass",
                "logs": "ci_config has no command; nothing to run"
            })),
            "list_validations" => text_result(json!([])),
            "list_artifacts" => text_result(json!([])),
            "request_validation" => {
                requests.fetch_add(1, Ordering::SeqCst);
                tool_error("core profile must not request validation")
            }
            "request_approval" => text_result(json!({
                "approval_id": "AP-1",
                "head_sha": head_sha
            })),
            "enqueue_merge" => {
                if flag.load(Ordering::SeqCst) {
                    text_result(json!({"enqueued": true}))
                } else {
                    tool_error("approval required")
                }
            }
            "decide_approval" => {
                if args["approval_ids"] != json!(["AP-1"]) || args["decision"] != json!("approve") {
                    return tool_error("unexpected approval decision arguments");
                }
                flag.store(true, Ordering::SeqCst);
                text_result(json!({"approval_id": "AP-1", "decision": "approve"}))
            }
            "process_merge_queue" => text_result(json!({"actions": [{"status": "merged"}]})),
            "get_tickets" => text_result(json!([{"status": "done"}])),
            "create_ticket" => text_result(json!({"ticket_id": "T-NEXT"})),
            other => tool_error(&format!("unexpected tool {other}")),
        })
        .await;
        let config = FixtureConfig::new("beta", FixtureProfile::Core).unwrap();
        for step in ["validate", "merge"] {
            run_check_with_urls_for(
                step,
                "admin-token\nowner-token\n",
                &mcp,
                "http://127.0.0.1:1/api/chat",
                config.clone(),
            )
            .await
            .unwrap();
        }
        assert_eq!(validation_requests.load(Ordering::SeqCst), 0);
        assert!(approved.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn start_step_propagates_register_failure() {
        let mcp = start_scripted_mcp(|name, _| match name {
            "register_project" => tool_error("register rejected"),
            other => tool_error(&format!("unexpected tool {other}")),
        })
        .await;
        let err = run_check_with_urls(
            "start",
            "admin-token\n",
            &mcp,
            "http://127.0.0.1:1/api/chat",
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("register rejected"), "{err:#}");
    }

    fn queue_prs() -> Value {
        json!([
            {
                "pr_id": "PR-1",
                "head_sha": "a".repeat(40),
                "branch": "feat/one",
                "ticket_id": "T-1",
                "author_agent_id": "worker"
            },
            {
                "pr_id": "PR-2",
                "head_sha": "b".repeat(40),
                "branch": "feat/two",
                "ticket_id": "T-2",
                "author_agent_id": "worker"
            }
        ])
    }

    async fn run_queue_for(
        prs: Value,
        config: FixtureConfig,
        diff_line: &'static str,
    ) -> anyhow::Result<()> {
        let mcp = start_scripted_mcp(move |name, args| match name {
            "list_prs" => {
                if args["status"] == "open" {
                    text_result(prs.clone())
                } else {
                    tool_error("unexpected list_prs status")
                }
            }
            "get_pr_diff" => {
                let pr_id = args["pr_id"].as_str().unwrap_or("");
                if matches!(pr_id, "PR-1" | "PR-2") && args.get("project_id").is_some() {
                    text_result(json!({"diff": format!("diff --git a/x b/x\n{diff_line}\n")}))
                } else {
                    tool_error("unexpected get_pr_diff arguments")
                }
            }
            other => tool_error(&format!("unexpected tool {other}")),
        })
        .await;
        run_check_with_urls_for(
            "queue",
            "admin-token\n",
            &mcp,
            "http://127.0.0.1:1/api/chat",
            config,
        )
        .await
    }

    async fn run_queue(prs: Value) -> anyhow::Result<()> {
        run_queue_for(prs, FixtureConfig::default(), "+:91").await
    }

    #[tokio::test]
    async fn queue_step_accepts_two_open_prs_with_unique_values_and_marker() {
        run_queue(queue_prs()).await.unwrap();
    }

    #[tokio::test]
    async fn queue_step_accepts_core_marker_and_rejects_sample_marker() {
        let config = FixtureConfig::new("beta", FixtureProfile::Core).unwrap();
        run_queue_for(queue_prs(), config.clone(), "+CORE_OK")
            .await
            .unwrap();
        let err = run_queue_for(queue_prs(), config, "+:91")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("+:91"), "{err:#}");
    }

    #[tokio::test]
    async fn queue_step_rejects_duplicate_heads_invalid_shas_and_wrong_counts() {
        let cases: Vec<(Value, &str)> = vec![
            (
                {
                    let mut prs = queue_prs();
                    prs[1]["head_sha"] = prs[0]["head_sha"].clone();
                    prs
                },
                "duplicate head_sha",
            ),
            (
                {
                    let mut prs = queue_prs();
                    prs[1]["branch"] = prs[0]["branch"].clone();
                    prs
                },
                "duplicate branch",
            ),
            (
                {
                    let mut prs = queue_prs();
                    prs[1]["ticket_id"] = prs[0]["ticket_id"].clone();
                    prs
                },
                "duplicate ticket_id",
            ),
            (
                {
                    let mut prs = queue_prs();
                    prs[0]["head_sha"] = json!("A".repeat(40));
                    prs
                },
                "invalid head_sha",
            ),
            (
                {
                    let mut prs = queue_prs();
                    prs[0]["author_agent_id"] = json!("pm");
                    prs
                },
                "unexpected queue authors",
            ),
            (
                Value::Array(vec![queue_prs()[0].clone()]),
                "expected two open PRs",
            ),
        ];
        for (prs, expected) in cases {
            let err = run_queue(prs).await.unwrap_err();
            assert!(
                format!("{err:#}").contains(expected),
                "expected {expected:?}, got {err:#}"
            );
        }
    }

    fn bolt_tickets() -> Value {
        json!([
            {"ticket_id": "T-A", "title": "Bolt RPC A", "attempts": 1},
            {"ticket_id": "T-B", "title": "Bolt RPC B", "attempts": 1}
        ])
    }

    fn bolt_prs() -> Value {
        json!([
            {
                "pr_id": "PR-A",
                "title": "Immediate Bolt A",
                "ticket_id": "T-A",
                "head_sha": "a".repeat(40),
                "branch": "feat/a",
                "author_agent_id": "worker"
            },
            {
                "pr_id": "PR-B",
                "title": "Immediate Bolt B",
                "ticket_id": "T-B",
                "head_sha": "b".repeat(40),
                "branch": "feat/b",
                "author_agent_id": "worker"
            }
        ])
    }

    fn bolt_diffs() -> Value {
        json!({
            "PR-A": {"diff": "diff --git a/bolt.txt b/bolt.txt\n+BOLT_RPC_OK_A\n"},
            "PR-B": {"diff": "diff --git a/bolt.txt b/bolt.txt\n+BOLT_RPC_OK_B\n"}
        })
    }

    fn bolt_messages() -> Value {
        json!([
            {"sender": "worker", "message": "BOLT_CHAT_OK_A"},
            {"sender": "pm", "message": "unrelated"},
            {"sender": "worker", "message": "BOLT_CHAT_OK_B"}
        ])
    }

    async fn run_bolt_check(
        tickets: Value,
        prs: Value,
        diffs: Value,
        messages: Value,
    ) -> anyhow::Result<()> {
        let mcp = start_scripted_mcp(move |name, args| match name {
            "get_tickets" => text_result(tickets.clone()),
            "list_prs" => {
                if args["status"] == "open" {
                    text_result(prs.clone())
                } else {
                    tool_error("unexpected list_prs status")
                }
            }
            "read_chat" => text_result(messages.clone()),
            "get_pr_diff" => {
                let pr_id = args["pr_id"].as_str().unwrap_or("");
                match diffs.get(pr_id) {
                    Some(diff) => text_result(diff.clone()),
                    None => tool_error("missing diff"),
                }
            }
            other => tool_error(&format!("unexpected tool {other}")),
        })
        .await;
        run_check_with_urls(
            "bolt-check",
            "admin-token\n",
            &mcp,
            "http://127.0.0.1:1/api/chat",
        )
        .await
    }

    #[tokio::test]
    async fn bolt_check_step_accepts_matching_tickets_prs_diffs_and_markers() {
        run_bolt_check(bolt_tickets(), bolt_prs(), bolt_diffs(), bolt_messages())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn bolt_check_step_rejects_mismatched_bolt_state() {
        let cases: Vec<(Value, Value, Value, Value, &str)> = vec![
            (
                json!([{"ticket_id": "T-B", "title": "Bolt RPC B", "attempts": 1}]),
                bolt_prs(),
                bolt_diffs(),
                bolt_messages(),
                "missing ticket Bolt RPC A",
            ),
            (
                {
                    let mut tickets = bolt_tickets();
                    tickets[0]["attempts"] = json!(2);
                    tickets
                },
                bolt_prs(),
                bolt_diffs(),
                bolt_messages(),
                "unexpected attempts",
            ),
            (
                bolt_tickets(),
                {
                    let mut prs = bolt_prs();
                    prs[0]["title"] = json!("Wrong title");
                    prs
                },
                bolt_diffs(),
                bolt_messages(),
                "unexpected PR title",
            ),
            (
                bolt_tickets(),
                bolt_prs(),
                {
                    let mut diffs = bolt_diffs();
                    diffs["PR-A"] = json!({"diff": "+BOLT_RPC_OK_A\n+BOLT_RPC_OK_A\n"});
                    diffs
                },
                bolt_messages(),
                "unexpected Bolt diff",
            ),
            (
                bolt_tickets(),
                bolt_prs(),
                bolt_diffs(),
                {
                    let mut messages = bolt_messages();
                    messages[0]["sender"] = json!("pm");
                    messages
                },
                "unexpected Bolt chat marker",
            ),
            (
                bolt_tickets(),
                {
                    let mut prs = bolt_prs();
                    prs[1]["head_sha"] = prs[0]["head_sha"].clone();
                    prs
                },
                bolt_diffs(),
                bolt_messages(),
                "duplicate Bolt head_sha",
            ),
            (
                bolt_tickets(),
                {
                    let mut prs = bolt_prs();
                    prs[1]["branch"] = prs[0]["branch"].clone();
                    prs
                },
                bolt_diffs(),
                bolt_messages(),
                "duplicate Bolt branch",
            ),
        ];
        for (tickets, prs, diffs, messages, expected) in cases {
            let err = run_bolt_check(tickets, prs, diffs, messages)
                .await
                .unwrap_err();
            assert!(
                format!("{err:#}").contains(expected),
                "expected {expected:?}, got {err:#}"
            );
        }
    }
}
