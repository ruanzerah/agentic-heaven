use infra_services::e2e_fixture::{health, parse_token, serve_model};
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
    use infra_services::e2e_fixture::run_check_with_urls;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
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

    async fn openbot(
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

    async fn start_openbot() -> String {
        let app = Router::new().route("/api/chat", any(openbot));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}/api/chat")
    }

    #[tokio::test]
    async fn chat_and_reply_steps_use_openbot_auth_and_marker() {
        let openbot = start_openbot().await;
        for step in ["chat", "reply"] {
            run_check_with_urls(step, "admin-token\n", "http://127.0.0.1:1/mcp", &openbot)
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
}
