use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
    Router,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    future::Future,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    pin::Pin,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::Notify,
};

#[test]
fn invalid_proxy_seed_fails_closed() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_model-proxy"))
        .env_clear()
        .env("MODEL_PROXY_CONFIG_FILE", "/dev/null")
        .env("MODEL_PROXY_DATA_DIR", "/dev/null")
        .output()
        .unwrap();
    assert!(!out.status.success());
}

#[test]
fn malformed_project_map_fails_before_listening_without_echoing_input() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&dir).unwrap();
    let seed = dir.join("seed.json");
    std::fs::write(&seed, br#"{"providers":[],"aliases":{}}"#).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_model-proxy"))
        .env_clear()
        .env("MODEL_PROXY_CONFIG_FILE", seed)
        .env("MODEL_PROXY_DATA_DIR", &dir)
        .env("MODEL_PROXY_BIND", "invalid address")
        .env("MODEL_PROXY_PROJECTS", r#"{"alpha":"fixture-secret""#)
        .output()
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert_eq!(out.stderr, b"Error: invalid project map\n");
}

#[derive(Clone, Debug)]
struct Call {
    method: String,
    url: String,
    headers: HashMap<String, String>,
    json: Value,
}

struct Reply {
    status: u16,
    content_type: String,
    body: Vec<u8>,
    headers: Vec<(String, String)>,
}

impl Reply {
    fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            content_type: "application/json".into(),
            body: value.to_string().into_bytes(),
            headers: vec![],
        }
    }
    fn text(status: u16, content_type: &str, body: String) -> Self {
        Self {
            status,
            content_type: content_type.into(),
            body: body.into_bytes(),
            headers: vec![],
        }
    }
}

type Handler = Arc<dyn Fn(Call) -> Pin<Box<dyn Future<Output = Reply> + Send>> + Send + Sync>;

struct MockState {
    handler: Handler,
    calls: Arc<Mutex<Vec<Call>>>,
}

struct Mock {
    url: String,
    calls: Arc<Mutex<Vec<Call>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Mock {
    async fn close(&mut self) {
        self.task.abort();
    }
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

async fn handle_mock(
    State(state): State<Arc<MockState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let raw = String::from_utf8_lossy(&body).to_string();
    let json = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let headers = headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|s| (k.as_str().to_lowercase(), s.to_owned()))
        })
        .collect();
    let call = Call {
        method: method.as_str().to_owned(),
        url: uri.path().to_owned(),
        headers,
        json,
    };
    state.calls.lock().unwrap().push(call.clone());
    let reply = (state.handler)(call).await;
    let mut builder = Response::builder()
        .status(StatusCode::from_u16(reply.status).unwrap())
        .header("content-type", reply.content_type);
    for (k, v) in reply.headers {
        builder = builder.header(k, v);
    }
    builder.body(Body::from(reply.body)).unwrap()
}

async fn mock<F, Fut>(handler: F) -> Mock
where
    F: Fn(Call) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Reply> + Send + 'static,
{
    let calls = Arc::new(Mutex::new(vec![]));
    let state = Arc::new(MockState {
        handler: Arc::new(move |call| Box::pin(handler(call))),
        calls: calls.clone(),
    });
    let app = Router::new().fallback(handle_mock).with_state(state);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Mock {
        url: format!("http://{addr}"),
        calls,
        task,
    }
}

#[derive(Clone, Default)]
struct ProxyOptions {
    data_dir: Option<PathBuf>,
    config: Option<Value>,
    admin_token: Option<String>,
    budget_usd: Option<String>,
    budget_alias: Option<String>,
    max_queue: Option<String>,
    max_attempts: Option<String>,
    env: Vec<(String, String)>,
}

struct Proxy {
    base: String,
    data_dir: PathBuf,
    child: tokio::process::Child,
    owns_dir: bool,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        if self.owns_dir {
            let _ = std::fs::remove_dir_all(&self.data_dir);
        }
    }
}

impl Proxy {
    async fn close(&mut self) {
        let _ = self.child.kill().await;
        if self.owns_dir {
            let _ = std::fs::remove_dir_all(&self.data_dir);
            self.owns_dir = false;
        }
    }
}

async fn spawn_proxy(options: ProxyOptions) -> Proxy {
    let owns_dir = options.data_dir.is_none();
    let data_dir = options.data_dir.unwrap_or_else(|| {
        std::env::temp_dir().join(format!("model-proxy-test-{}", uuid::Uuid::new_v4()))
    });
    std::fs::create_dir_all(&data_dir).unwrap();
    let seed = data_dir.join("seed.json");
    if let Some(config) = &options.config {
        std::fs::write(&seed, config.to_string()).unwrap();
        std::fs::set_permissions(&seed, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_model-proxy"));
    command
        .env_clear()
        .env(
            "MODEL_PROXY_CONFIG_FILE",
            if options.config.is_some() {
                seed.as_os_str()
            } else {
                std::ffi::OsStr::new("")
            },
        )
        .env("MODEL_PROXY_DATA_DIR", &data_dir)
        .env("MODEL_PROXY_BIND", "127.0.0.1")
        .env("MODEL_PROXY_PORT", "0")
        .env(
            "MODEL_PROXY_ADMIN_TOKEN",
            options.admin_token.unwrap_or_default(),
        )
        .env(
            "MODEL_PROXY_BUDGET_USD",
            options.budget_usd.unwrap_or_default(),
        )
        .env(
            "MODEL_PROXY_BUDGET_ALIAS",
            options.budget_alias.unwrap_or_default(),
        )
        .env(
            "MODEL_PROXY_MAX_QUEUE",
            options.max_queue.unwrap_or_default(),
        )
        .env(
            "MODEL_PROXY_MAX_ATTEMPTS",
            options.max_attempts.unwrap_or_default(),
        )
        .env("MODEL_PROXY_RETRY_BASE_MS", "2")
        .env("MODEL_PROXY_ALLOW_INSECURE_HTTP", "1")
        .env("MODEL_PROXY_CATALOG_SYNC_SECS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    for (key, value) in options.env {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line)).await;
    let Ok(Ok(n)) = read else {
        let _ = child.kill().await;
        let _ = std::fs::remove_dir_all(&data_dir);
        panic!("proxy did not start listening within 10s");
    };
    if n == 0 {
        let status = child.wait().await;
        let _ = std::fs::remove_dir_all(&data_dir);
        panic!("proxy exited before listening: {status:?}");
    }
    Proxy {
        base: line.trim().to_owned(),
        data_dir,
        child,
        owns_dir,
    }
}

struct HttpReply {
    status: u16,
    text: String,
    json: Value,
}

async fn request(
    client: &reqwest::Client,
    base: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
    headers: &[(&str, &str)],
) -> HttpReply {
    let mut req = client.request(
        reqwest::Method::from_bytes(method.as_bytes()).unwrap(),
        format!("{base}{path}"),
    );
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    for (key, value) in headers {
        req = req.header(*key, *value);
    }
    if let Some(body) = body {
        req = req.json(body);
    }
    let response = req.send().await.unwrap();
    let status = response.status().as_u16();
    let text = response.text().await.unwrap();
    let json = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::Null)
    };
    HttpReply { status, text, json }
}

fn parse_sse(text: &str) -> Vec<Value> {
    text.split("\n\n")
        .map(str::trim)
        .filter(|chunk| !chunk.is_empty())
        .filter_map(|chunk| {
            let data = chunk
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("\n");
            if data.is_empty() {
                return None;
            }
            if data == "[DONE]" {
                return Some(json!({"done": true}));
            }
            Some(serde_json::from_str(&data).unwrap())
        })
        .collect()
}

fn chat_usage() -> Value {
    json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15})
}

fn chat_ok_usage(content: &str, usage: Value, extra: Value) -> Reply {
    let mut message = json!({"role": "assistant", "content": content});
    if let Some(extra) = extra.as_object() {
        for (k, v) in extra {
            message[k] = v.clone();
        }
    }
    let finish = if extra["tool_calls"].is_array() {
        "tool_calls"
    } else {
        "stop"
    };
    Reply::json(
        200,
        json!({
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "created": 1700000000,
            "model": "upstream-model",
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
            "usage": usage,
        }),
    )
}

fn chat_ok(content: &str) -> Reply {
    chat_ok_usage(content, chat_usage(), json!({}))
}

fn responses_sse(tools_only: bool) -> Reply {
    let events = vec![
        json!({"type": "response.created", "response": {"id": "resp_1", "status": "in_progress", "output": []}}),
        json!({"type": "response.output_text.delta", "delta": "hello "}),
        json!({"type": "response.output_text.delta", "delta": "world"}),
        json!({"type": "response.output_item.added", "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "run", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": "{\"x\":1}"}),
        json!({"type": "response.output_item.done", "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "run", "arguments": "{\"x\":1}"}}),
        json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed", "output": [], "usage": {"input_tokens": 12, "output_tokens": 7, "total_tokens": 19}}}),
    ];
    let mut body = String::new();
    for event in events {
        if tools_only && event["type"] == "response.output_text.delta" {
            continue;
        }
        let name = event["type"].as_str().unwrap();
        body.push_str(&format!("event: {name}\ndata: {event}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Reply::text(200, "text/event-stream", body)
}

#[tokio::test]
async fn explicit_mode_0_keeps_anonymous_discovery_alongside_project_authentication() {
    let mut proxy = spawn_proxy(ProxyOptions {
        config: Some(json!({"providers": [], "aliases": {}})),
        env: vec![
            ("MODEL_PROXY_REQUIRE_PROJECT_TOKEN".into(), "0".into()),
            (
                "MODEL_PROXY_PROJECT_TOKENS".into(),
                r#"{"alpha":"alpha-key"}"#.into(),
            ),
        ],
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let models = "/v1/models";
    assert_eq!(
        request(&client, &proxy.base, "GET", models, None, None, &[])
            .await
            .status,
        200
    );
    assert_eq!(
        request(
            &client,
            &proxy.base,
            "GET",
            models,
            Some("alpha-key"),
            None,
            &[]
        )
        .await
        .status,
        200
    );
    assert_eq!(
        request(
            &client,
            &proxy.base,
            "GET",
            models,
            Some("local"),
            None,
            &[]
        )
        .await
        .status,
        401
    );
    proxy.close().await;
}

#[tokio::test]
async fn required_project_authentication_gates_models_and_inference_before_provider_use() {
    let mut upstream = mock(|_| async { chat_ok("ok") }).await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("operator".into()),
        env: vec![
            ("MODEL_PROXY_REQUIRE_PROJECT_TOKEN".into(), "1".into()),
            (
                "MODEL_PROXY_PROJECT_TOKENS".into(),
                r#"{"alpha":"alpha-key"}"#.into(),
            ),
        ],
        config: Some(json!({
            "providers": [{"id": "p", "base_url": format!("{}/v1", upstream.url), "api_key": "fixture"}],
            "aliases": {"worker": ["p/m"]},
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let chat = json!({"model": "worker", "max_tokens": 1});
    let req = |path: &'static str,
               method: &'static str,
               token: Option<&'static str>,
               body: Option<Value>| {
        let client = client.clone();
        let base = proxy.base.clone();
        async move { request(&client, &base, method, path, token, body.as_ref(), &[]).await }
    };
    assert_eq!(req("/health", "GET", None, None).await.status, 200);
    assert_eq!(
        req("/admin/status", "GET", Some("alpha-key"), None)
            .await
            .status,
        401
    );
    assert_eq!(
        req("/admin/sync-catalog", "POST", Some("alpha-key"), None)
            .await
            .status,
        401
    );
    for token in [None, Some("local"), Some("operator"), Some("unknown")] {
        assert_eq!(req("/v1/models", "GET", token, None).await.status, 401);
        assert_eq!(req("/v1/models", "HEAD", token, None).await.status, 401);
        for path in ["/v1/chat/completions", "/v1/responses"] {
            assert_eq!(
                req(path, "POST", token, Some(chat.clone())).await.status,
                401
            );
        }
    }
    assert_eq!(
        upstream
            .calls()
            .iter()
            .filter(|c| c.method == "POST")
            .count(),
        0
    );
    assert_eq!(
        req("/v1/models", "GET", Some("alpha-key"), None)
            .await
            .status,
        200
    );
    assert_eq!(
        req(
            "/v1/chat/completions",
            "POST",
            Some("alpha-key"),
            Some(chat.clone())
        )
        .await
        .status,
        200
    );
    let status = req("/admin/status", "GET", Some("operator"), None).await;
    assert_eq!(status.json["usage"]["requests"], 0);
    assert_eq!(status.json["projects"]["alpha"]["usage"]["requests"], 1);
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn project_tokens_isolate_reservations_queue_usage_and_persisted_budgets() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let first_call = Arc::new(AtomicBool::new(true));
    let (s, r, f) = (started.clone(), release.clone(), first_call.clone());
    let mut upstream = mock(move |call| {
        let (s, r, f) = (s.clone(), r.clone(), f.clone());
        async move {
            if call.method == "GET" {
                return Reply::json(200, json!({"data": []}));
            }
            if f.swap(false, Ordering::SeqCst) {
                s.notify_one();
                r.notified().await;
            }
            chat_ok("ok")
        }
    })
    .await;
    let data_dir = std::env::temp_dir().join(format!("proxy-projects-{}", uuid::Uuid::new_v4()));
    let options = ProxyOptions {
        data_dir: Some(data_dir.clone()),
        admin_token: Some("operator".into()),
        max_queue: Some("0".into()),
        env: vec![
            (
                "MODEL_PROXY_PROJECT_TOKENS".into(),
                r#"{"alpha":"alpha-key"}"#.into(),
            ),
            (
                "MODEL_PROXY_PROJECTS".into(),
                json!({
                    "alpha": {"budget_usd": 15, "max_concurrent": 1, "rate_limit_rpm": 1},
                    "beta": {"token": "beta-key", "budget_usd": 50},
                })
                .to_string(),
            ),
        ],
        config: Some(json!({
            "providers": [{
                "id": "p",
                "base_url": format!("{}/v1", upstream.url),
                "api_key": "provider-key",
                "headers": {"x-api-key": "private-header"},
                "max_concurrent": 1,
                "pricing": {"input_per_million": 1e6, "output_per_million": 1e6},
            }],
            "aliases": {"worker": ["p/m"], "budget": ["p/m"]},
        })),
        ..Default::default()
    };
    let mut proxy = spawn_proxy(options.clone()).await;
    let client = reqwest::Client::new();
    let post = |base: &str, token: Option<&'static str>, model: &'static str| {
        let client = client.clone();
        let base = base.to_owned();
        async move {
            let body = json!({"model": model, "max_tokens": 1});
            request(
                &client,
                &base,
                "POST",
                "/v1/chat/completions",
                token,
                Some(&body),
                &[],
            )
            .await
        }
    };
    let status = |base: &str| {
        let client = client.clone();
        let base = base.to_owned();
        async move {
            request(
                &client,
                &base,
                "GET",
                "/admin/status",
                Some("operator"),
                None,
                &[],
            )
            .await
        }
    };
    for token in ["wrong", "operator", "local"] {
        assert_eq!(
            request(
                &client,
                &proxy.base,
                "GET",
                "/v1/models",
                Some(token),
                None,
                &[]
            )
            .await
            .status,
            401
        );
    }
    assert_eq!(
        request(
            &client,
            &proxy.base,
            "GET",
            "/admin/status",
            Some("alpha-key"),
            None,
            &[]
        )
        .await
        .status,
        401
    );
    let first = tokio::spawn(post(&proxy.base, Some("alpha-key"), "worker"));
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("first request never reached provider");
    let pending = status(&proxy.base).await;
    for secret in ["alpha-key", "beta-key", "provider-key", "operator"] {
        assert!(!pending.text.contains(secret), "leaked {secret}");
    }
    assert!(
        pending.json["projects"]["alpha"]["budget"]["reserved_usd"]
            .as_f64()
            .unwrap()
            > 0.0
    );
    assert_eq!(
        pending.json["projects"]["beta"]["budget"]["reserved_usd"].as_f64(),
        Some(0.0)
    );
    let update = |path: String, body: Value| {
        let client = client.clone();
        let base = proxy.base.clone();
        async move {
            request(
                &client,
                &base,
                "PUT",
                &path,
                Some("operator"),
                Some(&body),
                &[],
            )
            .await
        }
    };
    assert_eq!(
        update("/admin/aliases/extra".into(), json!({"targets": ["p/m"]}))
            .await
            .status,
        200
    );
    assert_eq!(
        post(&proxy.base, Some("alpha-key"), "worker").await.status,
        429
    );
    let renamed = update("/admin/providers/p".into(), json!({"name": "Renamed"})).await;
    assert_eq!(renamed.status, 200);
    assert_eq!(
        post(&proxy.base, Some("alpha-key"), "worker").await.status,
        429
    );
    assert_eq!(
        update("/admin/providers/p".into(), json!({"max_concurrent": 2}))
            .await
            .status,
        409
    );
    assert_eq!(
        post(&proxy.base, Some("beta-key"), "worker").await.status,
        200
    );
    release.notify_one();
    assert_eq!(first.await.unwrap().status, 200);
    assert_eq!(
        post(&proxy.base, Some("alpha-key"), "budget").await.status,
        429
    );
    assert_eq!(post(&proxy.base, None, "worker").await.status, 200);
    for call in upstream.calls() {
        assert_eq!(
            call.headers.get("authorization").map(String::as_str),
            Some("Bearer provider-key")
        );
        assert_eq!(
            call.headers.get("x-api-key").map(String::as_str),
            Some("private-header")
        );
    }
    let providers = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/providers",
        Some("operator"),
        None,
        &[],
    )
    .await;
    let combined = format!("{}{}{}", renamed.text, providers.text, pending.text);
    assert!(!combined.contains("private-header"));
    proxy.close().await;
    proxy = spawn_proxy(options.clone()).await;
    assert_eq!(
        post(&proxy.base, Some("alpha-key"), "worker").await.status,
        402
    );
    assert_eq!(
        post(&proxy.base, Some("beta-key"), "worker").await.status,
        200
    );
    let info = status(&proxy.base).await;
    assert_eq!(info.json["usage"]["requests"], 1);
    assert_eq!(info.json["projects"]["alpha"]["usage"]["requests"], 1);
    assert_eq!(info.json["projects"]["beta"]["usage"]["requests"], 2);
    let scoped = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/status",
        Some("operator"),
        None,
        &[("x-model-project", "alpha")],
    )
    .await;
    assert!(!scoped.text.contains("private-header"));
    assert_eq!(scoped.json["budget"]["exhausted"], true);
    assert!(scoped.json.get("projects").is_none());
    let usage = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/usage",
        Some("operator"),
        None,
        &[],
    )
    .await;
    assert_eq!(usage.json["projects"]["beta"]["requests"], 2);
    assert!(!usage.text.contains("alpha-key"));
    assert!(!usage.text.contains("beta-key"));
    let unknown = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/status",
        Some("operator"),
        None,
        &[("x-model-project", "unknown")],
    )
    .await;
    assert_eq!(unknown.status, 404);
    release.notify_one();
    proxy.close().await;
    upstream.close().await;
    std::fs::remove_dir_all(&data_dir).unwrap();
}

#[tokio::test]
async fn provider_alias_validation_and_secrets_are_never_exposed() {
    let mut upstream = mock(|_| async { Reply::json(200, json!({"data": []})) }).await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("admin-secret".into()),
        env: vec![("TEST_CHAT_KEY".into(), "super-secret-key".into())],
        config: Some(json!({
            "providers": [{
                "id": "chat",
                "base_url": format!("{}/v1", upstream.url),
                "wire": "chat",
                "api_key_env": "TEST_CHAT_KEY",
            }],
            "aliases": {
                "worker-fast": [{"provider": "chat", "model": "m1", "effort": "low"}],
            },
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let health = request(&client, &proxy.base, "GET", "/health", None, None, &[]).await;
    assert_eq!(health.status, 200);
    assert_eq!(health.json["status"], "ok");
    assert_eq!(
        request(
            &client,
            &proxy.base,
            "GET",
            "/admin/status",
            None,
            None,
            &[]
        )
        .await
        .status,
        401
    );
    assert_eq!(
        request(
            &client,
            &proxy.base,
            "GET",
            "/admin/status",
            Some("wrong"),
            None,
            &[]
        )
        .await
        .status,
        401
    );
    let status = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/status",
        Some("admin-secret"),
        None,
        &[],
    )
    .await;
    assert_eq!(status.status, 200);
    assert_eq!(status.json["providers"][0]["key_configured"], true);
    assert_eq!(status.json["aliases"]["worker-fast"]["available"], true);
    assert!(!status.text.contains("super-secret-key"));
    assert!(status.json["providers"][0].get("api_key").is_none());
    let created = request(
        &client,
        &proxy.base,
        "POST",
        "/admin/providers",
        Some("admin-secret"),
        Some(&json!({
            "id": "extra",
            "base_url": format!("{}/v1", upstream.url),
            "api_key": "sk-extra-secret",
            "wire": "chat",
            "rate_limit_rpm": 20,
        })),
        &[],
    )
    .await;
    assert_eq!(created.status, 201);
    assert_eq!(created.json["provider"]["key_configured"], true);
    assert!(!created.text.contains("sk-extra-secret"));
    let listed = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/providers",
        Some("admin-secret"),
        None,
        &[],
    )
    .await;
    assert_eq!(listed.json["providers"].as_array().unwrap().len(), 2);
    assert!(!listed.text.contains("sk-extra-secret"));
    let invalid = request(
        &client,
        &proxy.base,
        "POST",
        "/admin/providers",
        Some("admin-secret"),
        Some(&json!({"id": "bad", "base_url": "ftp://nope/v1"})),
        &[],
    )
    .await;
    assert_eq!(invalid.status, 400);
    let alias = request(
        &client,
        &proxy.base,
        "POST",
        "/admin/aliases",
        Some("admin-secret"),
        Some(&json!({"name": "extra-alias", "targets": ["extra/gpt-x"]})),
        &[],
    )
    .await;
    assert_eq!(alias.status, 201);
    assert_eq!(alias.json["alias"]["targets"][0]["provider"], "extra");
    assert_eq!(
        request(
            &client,
            &proxy.base,
            "DELETE",
            "/admin/providers/extra",
            Some("admin-secret"),
            None,
            &[]
        )
        .await
        .status,
        409
    );
    assert_eq!(
        request(
            &client,
            &proxy.base,
            "DELETE",
            "/admin/aliases/extra-alias",
            Some("admin-secret"),
            None,
            &[]
        )
        .await
        .status,
        200
    );
    assert_eq!(
        request(
            &client,
            &proxy.base,
            "DELETE",
            "/admin/providers/extra",
            Some("admin-secret"),
            None,
            &[]
        )
        .await
        .status,
        200
    );
    let providers_file = proxy.data_dir.join("providers.json");
    let mode = std::fs::metadata(&providers_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    let contents = std::fs::read_to_string(&providers_file).unwrap();
    assert!(!contents.contains("super-secret-key"));
    proxy.close().await;
    upstream.close().await;
    let mut no_admin = spawn_proxy(ProxyOptions {
        config: Some(json!({"providers": [], "aliases": {}})),
        ..Default::default()
    })
    .await;
    let disabled = request(
        &client,
        &no_admin.base,
        "GET",
        "/admin/status",
        Some("any"),
        None,
        &[],
    )
    .await;
    assert_eq!(disabled.status, 503);
    no_admin.close().await;
}

#[tokio::test]
async fn provider_and_alias_state_persists_across_restarts() {
    let mut upstream = mock(|_| async { Reply::json(200, json!({"data": []})) }).await;
    let data_dir =
        std::env::temp_dir().join(format!("model-proxy-persist-{}", uuid::Uuid::new_v4()));
    let config = json!({
        "providers": [{"id": "p1", "base_url": format!("{}/v1", upstream.url), "api_key_env": "P1_KEY", "wire": "chat"}],
        "aliases": {"a1": [{"provider": "p1", "model": "model-1", "effort": "medium"}]},
    });
    let options = ProxyOptions {
        data_dir: Some(data_dir.clone()),
        config: Some(config.clone()),
        admin_token: Some("adm".into()),
        env: vec![("P1_KEY".into(), "k".into())],
        ..Default::default()
    };
    let mut first = spawn_proxy(options.clone()).await;
    let client = reqwest::Client::new();
    let alias = request(
        &client,
        &first.base,
        "POST",
        "/admin/aliases",
        Some("adm"),
        Some(&json!({"name": "a2", "targets": ["p1/model-2"]})),
        &[],
    )
    .await;
    assert_eq!(alias.status, 201);
    first.close().await;
    let mut second = spawn_proxy(ProxyOptions {
        config: None,
        ..options
    })
    .await;
    let status = request(
        &client,
        &second.base,
        "GET",
        "/admin/status",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert_eq!(status.json["providers"].as_array().unwrap().len(), 1);
    assert!(status.json["aliases"]["a1"].is_object());
    assert!(status.json["aliases"]["a2"].is_object());
    second.close().await;
    std::fs::remove_dir_all(&data_dir).unwrap();
    upstream.close().await;
}

#[tokio::test]
async fn catalog_sync_normalizes_metadata_and_preserves_last_good_catalog_on_failure() {
    let fail = Arc::new(AtomicBool::new(false));
    let f = fail.clone();
    let mut upstream = mock(move |call| {
        let f = f.clone();
        async move {
            if call.url != "/v1/models" {
                return Reply::text(404, "text/plain", String::new());
            }
            if f.load(Ordering::SeqCst) {
                return Reply::json(503, json!({"error": "unavailable"}));
            }
            Reply::json(
                200,
                json!({
                    "data": [
                        {
                            "id": "m-cheap",
                            "name": "Cheap Model",
                            "context_window": 128000,
                            "max_output_tokens": 8192,
                            "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}],
                            "pricing": {"input_per_million": 0.1, "output_per_million": 0.2},
                        },
                        {"id": "m-big", "context_length": 200000},
                    ],
                }),
            )
        }
    })
    .await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("adm".into()),
        env: vec![("CAT_KEY".into(), "cat-secret".into())],
        config: Some(json!({
            "providers": [{"id": "cat", "base_url": format!("{}/v1", upstream.url), "wire": "chat", "api_key_env": "CAT_KEY"}],
            "aliases": {"worker-fast": ["cat/m-cheap"]},
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let sync = request(
        &client,
        &proxy.base,
        "POST",
        "/admin/sync-catalog",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert_eq!(sync.status, 200);
    assert_eq!(sync.json["providers"]["cat"]["ok"], true);
    assert_eq!(sync.json["providers"]["cat"]["model_count"], 2);
    let models = request(&client, &proxy.base, "GET", "/v1/models", None, None, &[]).await;
    assert_eq!(models.status, 200);
    let data = models.json["data"].as_array().unwrap();
    let find = |id: &str| data.iter().find(|m| m["id"] == id).unwrap();
    let alias = find("worker-fast");
    assert_eq!(alias["type"], "alias");
    assert_eq!(alias["created"], 0);
    assert_eq!(alias["owned_by"], "alias");
    let cheap = find("cat/m-cheap");
    assert_eq!(cheap["created"], 0);
    assert_eq!(cheap["owned_by"], "cat");
    assert_eq!(cheap["model"], "m-cheap");
    assert_eq!(cheap["context_window"], 128000);
    assert_eq!(cheap["reasoning_efforts"], json!(["low", "high"]));
    assert_eq!(
        cheap["pricing"],
        json!({"input_per_million": 0.1, "output_per_million": 0.2})
    );
    let big = find("cat/m-big");
    assert_eq!(big["context_window"], 200000);

    fail.store(true, Ordering::SeqCst);
    let updated = request(
        &client,
        &proxy.base,
        "PUT",
        "/admin/providers/cat",
        Some("adm"),
        Some(&json!({"rate_limit_rpm": 60})),
        &[],
    )
    .await;
    assert_eq!(updated.status, 200);
    let failed_sync = request(
        &client,
        &proxy.base,
        "POST",
        "/admin/sync-catalog",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert_eq!(failed_sync.status, 200);
    assert_eq!(failed_sync.json["providers"]["cat"]["ok"], false);
    let catalog = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/catalog",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert_eq!(catalog.json["providers"]["cat"]["ok"], false);
    assert!(catalog.json["providers"]["cat"]["error"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
    assert!(catalog.json["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["id"] == "m-cheap"));

    let copy_dir = std::env::temp_dir().join(format!("proxy-rollback-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&copy_dir).unwrap();
    for file in ["catalog.json", "providers.json", "aliases.json"] {
        std::fs::copy(proxy.data_dir.join(file), copy_dir.join(file)).unwrap();
    }
    let mut previous = spawn_proxy(ProxyOptions {
        data_dir: Some(copy_dir.clone()),
        admin_token: Some("adm".into()),
        env: vec![("CAT_KEY".into(), "cat-secret".into())],
        ..Default::default()
    })
    .await;
    let sync = request(
        &client,
        &previous.base,
        "POST",
        "/admin/sync-catalog",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert_eq!(sync.json["providers"]["cat"]["ok"], false);
    let restored = request(
        &client,
        &previous.base,
        "GET",
        "/admin/catalog",
        Some("adm"),
        None,
        &[],
    )
    .await;
    let restored_cheap = restored.json["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "m-cheap")
        .unwrap();
    assert_eq!(restored_cheap["pricing"], cheap["pricing"]);
    previous.close().await;
    std::fs::remove_dir_all(&copy_dir).unwrap();
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn chat_via_alias_routes_applies_effort_retries_falls_back_and_records_usage() {
    let mut cheap = mock(|call| async move {
        if call.method == "GET" {
            return Reply::json(200, json!({"data": []}));
        }
        chat_ok("from cheap")
    })
    .await;
    let mut bad = mock(|call| async move {
        if call.method == "GET" {
            return Reply::json(200, json!({"data": []}));
        }
        Reply::json(403, json!({"error": {"message": "forbidden"}}))
    })
    .await;
    let retry_hits = Arc::new(AtomicUsize::new(0));
    let hits = retry_hits.clone();
    let mut retry = mock(move |call| {
        let hits = hits.clone();
        async move {
            if call.url == "/v1/models" {
                return Reply::json(200, json!({"data": []}));
            }
            let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                return Reply::json(503, json!({"error": "temporary"}));
            }
            chat_ok("after retry")
        }
    })
    .await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("adm".into()),
        env: vec![
            ("CHEAP_KEY".into(), "cheap-key".into()),
            ("BAD_KEY".into(), "bad-key".into()),
            ("RETRY_KEY".into(), "retry-key".into()),
        ],
        config: Some(json!({
            "providers": [
                {"id": " cheap ", "base_url": format!("{}/v1", cheap.url), "wire": "chat", "api_key_env": "CHEAP_KEY"},
                {"id": "bad", "base_url": format!("{}/v1", bad.url), "wire": "chat", "api_key_env": "BAD_KEY"},
                {"id": "retry", "base_url": format!("{}/v1", retry.url), "wire": "chat", "api_key_env": "RETRY_KEY"},
            ],
            "aliases": {
                " worker-fast ": [{"provider": "cheap", "model": " cheap-model ", "effort": " low "}],
                "worker-standard": ["bad/denied", {"provider": "cheap", "model": "improved-model", "effort": "medium"}],
                "retry-alias": ["retry/flaky"],
                "budget": ["cheap/cheap-model"],
            },
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let first = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&json!({
            "model": "worker-fast",
            "messages": [{"role": "system", "content": "sys"}, {"role": "user", "content": "hi"}],
        })),
        &[],
    )
    .await;
    assert_eq!(first.status, 200);
    assert_eq!(first.json["choices"][0]["message"]["content"], "from cheap");
    assert!(!first.text.contains("cheap-key"));
    let cheap_call = cheap
        .calls()
        .into_iter()
        .find(|c| c.url == "/v1/chat/completions")
        .unwrap();
    assert_eq!(
        cheap_call.headers.get("authorization").map(String::as_str),
        Some("Bearer cheap-key")
    );
    assert_eq!(cheap_call.json["model"], "cheap-model");
    assert_eq!(cheap_call.json["reasoning_effort"], "low");
    assert_eq!(cheap_call.json["messages"][0]["content"], "sys");

    let fallback = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&json!({"model": "worker-standard", "messages": [{"role": "user", "content": "fallback?"}]})),
        &[],
    )
    .await;
    assert_eq!(fallback.status, 200);
    assert_eq!(
        fallback.json["choices"][0]["message"]["content"],
        "from cheap"
    );
    let bad_chat_calls = bad
        .calls()
        .into_iter()
        .filter(|c| c.url == "/v1/chat/completions")
        .collect::<Vec<_>>();
    assert_eq!(bad_chat_calls.len(), 1);
    assert_eq!(bad_chat_calls[0].json["model"], "denied");
    let improved = cheap
        .calls()
        .into_iter()
        .rev()
        .find(|c| c.url == "/v1/chat/completions")
        .unwrap();
    assert_eq!(improved.json["model"], "improved-model");
    assert_eq!(improved.json["reasoning_effort"], "medium");

    let retried = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&json!({"model": "retry-alias", "messages": [{"role": "user", "content": "retry"}]})),
        &[],
    )
    .await;
    assert_eq!(retried.status, 200);
    assert_eq!(
        retried.json["choices"][0]["message"]["content"],
        "after retry"
    );
    assert_eq!(retry_hits.load(Ordering::SeqCst), 2);
    let retry_last = retry
        .calls()
        .into_iter()
        .rev()
        .find(|c| c.url == "/v1/chat/completions")
        .unwrap();
    assert_eq!(retry_last.json["model"], "flaky");

    let missing = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&json!({"model": "does-not-exist", "messages": [{"role": "user", "content": "x"}]})),
        &[],
    )
    .await;
    assert_eq!(missing.status, 404);

    let usage = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/usage",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert_eq!(usage.json["requests"], 3);
    assert_eq!(usage.json["input_tokens"], 30);
    assert_eq!(usage.json["output_tokens"], 15);
    assert_eq!(usage.json["by_alias"]["worker-fast"]["requests"], 1);
    assert_eq!(usage.json["by_alias"]["worker-standard"]["requests"], 1);
    assert_eq!(usage.json["by_alias"]["retry-alias"]["requests"], 1);
    assert_eq!(usage.json["by_provider"]["cheap"]["requests"], 2);
    assert_eq!(usage.json["by_provider"]["retry"]["requests"], 1);
    assert!(usage.json["by_provider"].get("bad").is_none());
    let direct = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(
            &json!({"model": "cheap/cheap-model", "messages": [{"role": "user", "content": "x"}]}),
        ),
        &[],
    )
    .await;
    assert_eq!(direct.status, 200);
    let totals = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/usage",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert_eq!(totals.json["by_alias"]["direct"]["requests"], 1);
    proxy.close().await;
    cheap.close().await;
    bad.close().await;
    retry.close().await;
}

#[tokio::test]
async fn initial_sync_without_scheduling_records_missing_key_and_incomplete_responses_preserve_text(
) {
    let mut upstream = mock(|call| async move {
        if call.url == "/v1/models" {
            return Reply::json(200, json!({"data": [{"id": "m"}]}));
        }
        Reply::text(
            200,
            "text/event-stream",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\ndata: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}}\n\n".into(),
        )
    })
    .await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("adm".into()),
        env: vec![("KEY".into(), "k".into())],
        config: Some(json!({
            "providers": [
                {"id": "p", "base_url": format!("{}/v1", upstream.url), "wire": "responses", "api_key_env": "KEY"},
                {"id": "missing", "base_url": format!("{}/v1", upstream.url), "api_key_env": "MISSING_KEY"},
            ],
            "aliases": {"a": ["p/m"]},
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let response = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&json!({"model": "a", "messages": [{"role": "user", "content": "x"}]})),
        &[],
    )
    .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json["choices"][0]["message"]["content"], "partial");
    assert_eq!(response.json["usage"]["completion_tokens"], 2);
    assert_eq!(response.json["choices"][0]["finish_reason"], "length");
    let mut catalog = Value::Null;
    for _ in 0..100 {
        catalog = request(
            &client,
            &proxy.base,
            "GET",
            "/admin/catalog",
            Some("adm"),
            None,
            &[],
        )
        .await
        .json;
        if catalog["providers"]["p"].is_object() && catalog["providers"]["missing"].is_object() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(catalog["providers"]["p"]["ok"], true);
    assert_eq!(catalog["providers"]["missing"]["ok"], false);
    assert!(catalog["providers"]["missing"]["error"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn responses_only_provider_chat_becomes_responses_with_streaming_and_tools() {
    let tools_only = Arc::new(AtomicBool::new(false));
    let t = tools_only.clone();
    let mut upstream = mock(move |call| {
        let t = t.clone();
        async move {
            if call.url == "/v1/models" {
                return Reply::json(200, json!({"data": []}));
            }
            responses_sse(t.load(Ordering::SeqCst))
        }
    })
    .await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("adm".into()),
        env: vec![("RESP_KEY".into(), "resp-key".into())],
        config: Some(json!({
            "providers": [{"id": "resp", "base_url": format!("{}/v1", upstream.url), "wire": "responses", "api_key_env": "RESP_KEY"}],
            "aliases": {"worker-deep": [{"provider": "resp", "model": "resp-model", "effort": "high"}]},
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let body = json!({
        "model": "worker-deep",
        "messages": [
            {"role": "system", "content": "Be terse"},
            {"role": "user", "content": "use tool"},
            {"role": "tool", "tool_call_id": "previous", "content": {"ok": true}},
        ],
        "tools": [{"type": "function", "function": {"name": "run", "description": "run", "parameters": {"type": "object"}}}],
        "tool_choice": {"type": "function", "function": {"name": "run"}},
    });
    let collected = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&body),
        &[],
    )
    .await;
    assert_eq!(collected.status, 200);
    assert_eq!(
        collected.json["choices"][0]["message"]["content"],
        "hello world"
    );
    assert!(collected.json["created"].as_i64().is_some_and(|n| n > 0));
    assert_eq!(
        collected.json["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "run"
    );
    assert_eq!(
        collected.json["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
        "{\"x\":1}"
    );
    assert_eq!(collected.json["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(collected.json["usage"]["prompt_tokens"], 12);
    assert_eq!(collected.json["usage"]["completion_tokens"], 7);
    let posted = upstream
        .calls()
        .into_iter()
        .find(|c| c.method == "POST")
        .unwrap();
    assert_eq!(posted.url, "/v1/responses");
    assert_eq!(
        posted.headers.get("authorization").map(String::as_str),
        Some("Bearer resp-key")
    );
    assert_eq!(posted.json["model"], "resp-model");
    assert_eq!(posted.json["instructions"], "Be terse");
    assert_eq!(posted.json["reasoning"]["effort"], "high");
    assert_eq!(posted.json["stream"], true);
    assert_eq!(posted.json["tools"][0]["type"], "function");
    assert_eq!(posted.json["tools"][0]["name"], "run");
    assert_eq!(posted.json["tool_choice"]["name"], "run");
    assert_eq!(
        posted.json["input"].as_array().unwrap().last().unwrap()["output"],
        "{\"ok\":true}"
    );

    let mut streamed_body = body.clone();
    streamed_body["stream"] = json!(true);
    let streamed = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&streamed_body),
        &[],
    )
    .await;
    assert_eq!(streamed.status, 200);
    let all_events = parse_sse(&streamed.text);
    let events = all_events
        .iter()
        .filter(|e| e.get("done").is_none())
        .cloned()
        .collect::<Vec<_>>();
    assert!(events
        .iter()
        .all(|e| e["created"].as_i64().is_some_and(|n| n > 0)));
    let text = events
        .iter()
        .map(|e| {
            e["choices"][0]["delta"]["content"]
                .as_str()
                .unwrap_or("")
                .to_owned()
        })
        .collect::<String>();
    assert_eq!(text, "hello world");
    let tool_chunks = events
        .iter()
        .filter(|e| e["choices"][0]["delta"]["tool_calls"].is_array())
        .collect::<Vec<_>>();
    assert!(tool_chunks
        .iter()
        .any(|e| { e["choices"][0]["delta"]["tool_calls"][0]["function"]["name"] == "run" }));
    assert!(tool_chunks.iter().any(|e| {
        e["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"] == "{\"x\":1}"
    }));
    let final_event = events.last().unwrap();
    assert_eq!(final_event["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(final_event["usage"]["completion_tokens"], 7);
    assert!(streamed.text.contains("data: [DONE]"));

    let usage = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/usage",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert_eq!(usage.json["requests"], 2);
    assert_eq!(usage.json["input_tokens"], 24);
    assert_eq!(usage.json["output_tokens"], 14);
    tools_only.store(true, Ordering::SeqCst);
    let result = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&body),
        &[],
    )
    .await;
    assert_eq!(result.json["choices"][0]["message"]["content"], Value::Null);
    assert_eq!(
        result.json["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "run"
    );
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn without_budget_and_usage_does_not_invent_cost_and_empty_direct_model_stays_local() {
    let mut upstream = mock(|call| async move {
        if call.url == "/v1/models" {
            return Reply::json(200, json!({"data": []}));
        }
        Reply::json(
            200,
            json!({"choices": [{"message": {"content": "ok", "role": "assistant"}}]}),
        )
    })
    .await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("adm".into()),
        env: vec![("KEY".into(), "k".into())],
        config: Some(json!({
            "providers": [{"id": "p", "base_url": format!("{}/v1", upstream.url), "api_key_env": "KEY", "pricing": {"input_per_million": 1, "output_per_million": 1}}],
            "aliases": {"a": ["p/m"]},
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    for (model, status) in [("p/", 404), ("p/m", 200)] {
        let response = request(
            &client,
            &proxy.base,
            "POST",
            "/v1/chat/completions",
            None,
            Some(&json!({"model": model, "messages": [{"role": "user", "content": "x"}]})),
            &[],
        )
        .await;
        assert_eq!(response.status, status, "model {model}");
    }
    assert_eq!(
        upstream
            .calls()
            .iter()
            .filter(|c| c.url == "/v1/chat/completions")
            .count(),
        1
    );
    let usage = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/usage",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert_eq!(usage.json["cost_usd"].as_f64().unwrap(), 0.0);
    assert_eq!(
        usage.json["input_tokens"].as_u64().unwrap()
            + usage.json["output_tokens"].as_u64().unwrap(),
        0
    );
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn last_target_preserves_http_errors_and_keyless_provider_indicates_unavailability() {
    let mut upstream = mock(|call| async move {
        if call.url == "/v1/models" {
            return Reply::json(200, json!({"data": []}));
        }
        let status = call.json["model"].as_str().unwrap().parse::<u16>().unwrap();
        Reply::json(status, json!({"error": {"message": "upstream refused"}}))
    })
    .await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("adm".into()),
        env: vec![("KEY".into(), "k".into())],
        config: Some(json!({
            "providers": [
                {"id": "p", "base_url": format!("{}/v1", upstream.url), "api_key_env": "KEY"},
                {"id": "missing", "base_url": format!("{}/v1", upstream.url), "api_key_env": "MISSING_KEY"},
            ],
            "aliases": {"a": ["p/401"], "b": ["p/403", "p/429"], "c": ["missing/m"]},
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    for (model, status) in [("a", 401), ("b", 429), ("c", 503)] {
        let response = request(
            &client,
            &proxy.base,
            "POST",
            "/v1/chat/completions",
            None,
            Some(&json!({"model": model, "messages": [{"role": "user", "content": "x"}]})),
            &[],
        )
        .await;
        assert_eq!(response.status, status, "model {model}");
        if status != 503 {
            assert_eq!(response.json["error"]["message"], "upstream refused");
        }
    }
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn chat_only_provider_converts_v1_responses_non_stream_and_stream() {
    let mut upstream = mock(|call| async move {
        if call.url == "/v1/models" {
            return Reply::json(200, json!({"data": []}));
        }
        chat_ok_usage(
            "answer",
            json!({"prompt_tokens": 9, "completion_tokens": 4, "total_tokens": 13}),
            json!({"tool_calls": [{"id": "call_x", "type": "function", "function": {"name": "do", "arguments": "{\"a\":2}"}}]}),
        )
    })
    .await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("adm".into()),
        env: vec![("CHAT_KEY".into(), "chat-key".into())],
        config: Some(json!({
            "providers": [{"id": "chatonly", "base_url": format!("{}/v1", upstream.url), "wire": "chat", "api_key_env": "CHAT_KEY"}],
            "aliases": {"planner": [{"provider": "chatonly", "model": "chat-model"}]},
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let request_body = json!({
        "model": "planner",
        "instructions": "sys",
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]},
            {"type": "function_call_output", "call_id": "previous", "output": {"ok": true}},
        ],
        "tools": [{"type": "function", "name": "do", "description": "", "parameters": {"type": "object"}}],
        "reasoning": {"effort": "medium"},
    });
    let response = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/responses",
        None,
        Some(&request_body),
        &[],
    )
    .await;
    assert_eq!(response.status, 200);
    let posted = upstream
        .calls()
        .into_iter()
        .find(|c| c.method == "POST")
        .unwrap();
    assert_eq!(posted.url, "/v1/chat/completions");
    assert_eq!(posted.json["model"], "chat-model");
    assert_eq!(posted.json["reasoning_effort"], "medium");
    assert_eq!(posted.json["messages"][0]["role"], "system");
    assert_eq!(posted.json["messages"][0]["content"], "sys");
    assert_eq!(posted.json["messages"][1]["content"], "hello");
    assert_eq!(
        posted.json["messages"].as_array().unwrap().last().unwrap()["content"],
        "{\"ok\":true}"
    );
    assert_eq!(posted.json["tools"][0]["function"]["name"], "do");
    assert_eq!(response.json["object"], "response");
    assert!(response.json["created_at"].as_i64().is_some_and(|n| n > 0));
    assert_eq!(response.json["status"], "completed");
    let output = response.json["output"].as_array().unwrap();
    let message = output.iter().find(|i| i["type"] == "message").unwrap();
    assert_eq!(message["content"][0]["text"], "answer");
    let tool_call = output
        .iter()
        .find(|i| i["type"] == "function_call")
        .unwrap();
    assert_eq!(tool_call["name"], "do");
    assert_eq!(tool_call["arguments"], "{\"a\":2}");
    assert_eq!(tool_call["call_id"], "call_x");
    assert_eq!(response.json["usage"]["input_tokens"], 9);
    assert_eq!(response.json["usage"]["output_tokens"], 4);

    let mut stream_body = request_body.clone();
    stream_body["stream"] = json!(true);
    let streamed = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/responses",
        None,
        Some(&stream_body),
        &[],
    )
    .await;
    assert_eq!(streamed.status, 200);
    assert!(streamed.text.contains("event: response.created"));
    assert!(streamed.text.contains("response.output_text.delta"));
    let events = parse_sse(&streamed.text);
    let args = events
        .iter()
        .filter(|e| {
            e["type"]
                .as_str()
                .is_some_and(|t| t.starts_with("response.function_call_arguments."))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        args.iter()
            .map(|e| e["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec![
            "response.function_call_arguments.delta",
            "response.function_call_arguments.done"
        ]
    );
    assert_eq!(args[0]["delta"], "{\"a\":2}");
    assert_eq!(args[1]["arguments"], args[0]["delta"]);
    assert_eq!(args[0]["item_id"], args[1]["item_id"]);
    assert!(streamed.text.contains("event: response.completed"));
    let completed = events
        .iter()
        .rev()
        .find(|e| e["type"] == "response.completed")
        .unwrap();
    assert_eq!(completed["response"]["status"], "completed");
    assert!(completed["response"]["created_at"]
        .as_i64()
        .is_some_and(|n| n > 0));
    assert_eq!(
        events[0]["response"]["created_at"],
        completed["response"]["created_at"]
    );
    assert_eq!(completed["response"]["usage"]["input_tokens"], 9);
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn exhausted_budget_blocks_expensive_aliases_and_allows_downgrade_alias() {
    let mut upstream = mock(|call| async move {
        if call.url == "/v1/models" {
            return Reply::json(
                200,
                json!({"data": [{"id": "expensive", "pricing": {"input_per_million": 1e6, "output_per_million": 1e6}}]}),
            );
        }
        chat_ok_usage(
            "ok",
            json!({"prompt_tokens": 10, "completion_tokens": 1000, "total_tokens": 1010}),
            json!({}),
        )
    })
    .await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("adm".into()),
        budget_usd: Some("100".into()),
        budget_alias: Some("budget".into()),
        env: vec![("KEY".into(), "k".into())],
        config: Some(json!({
            "providers": [{"id": "p", "base_url": format!("{}/v1", upstream.url), "wire": "chat", "api_key_env": "KEY"}],
            "aliases": {"worker-fast": ["p/expensive"], "budget": ["p/expensive"]},
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    assert_eq!(
        request(
            &client,
            &proxy.base,
            "POST",
            "/admin/sync-catalog",
            Some("adm"),
            None,
            &[]
        )
        .await
        .status,
        200
    );
    let body = json!({
        "model": "worker-fast",
        "max_tokens": 10,
        "messages": [{"role": "user", "content": "x"}],
    });
    let first = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&body),
        &[],
    )
    .await;
    assert_eq!(first.status, 200);
    let mut blocked_body = body.clone();
    blocked_body["messages"][0]["content"] = json!("y");
    let blocked = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&blocked_body),
        &[],
    )
    .await;
    assert_eq!(blocked.status, 402);
    assert_eq!(blocked.json["error"]["type"], "budget_exhausted");
    let mut downgraded_body = body.clone();
    downgraded_body["model"] = json!("budget");
    downgraded_body["messages"][0]["content"] = json!("z");
    let downgraded = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&downgraded_body),
        &[],
    )
    .await;
    assert_eq!(downgraded.status, 200);
    assert_eq!(
        upstream
            .calls()
            .iter()
            .filter(|c| c.url == "/v1/chat/completions")
            .count(),
        2
    );
    let status = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/status",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert_eq!(status.json["budget"]["exhausted"], true);
    assert_eq!(status.json["budget"]["alias"], "budget");
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn invalid_2xx_response_from_first_target_falls_back_without_retrying_same_provider() {
    let mut badjson = mock(|call| async move {
        if call.url == "/v1/models" {
            return Reply::json(200, json!({"data": []}));
        }
        Reply::text(200, "application/json", "not-json".into())
    })
    .await;
    let mut good = mock(|call| async move {
        if call.url == "/v1/models" {
            return Reply::json(200, json!({"data": []}));
        }
        chat_ok("from fallback")
    })
    .await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("adm".into()),
        env: vec![
            ("BAD_KEY".into(), "bad-key".into()),
            ("GOOD_KEY".into(), "good-key".into()),
        ],
        budget_usd: Some("1".into()),
        config: Some(json!({
            "providers": [
                {"id": "badjson", "base_url": format!("{}/v1", badjson.url), "wire": "chat", "api_key_env": "BAD_KEY", "pricing": {"input_per_million": 1, "output_per_million": 1}},
                {"id": "good", "base_url": format!("{}/v1", good.url), "wire": "chat", "api_key_env": "GOOD_KEY", "pricing": {"input_per_million": 1, "output_per_million": 1}},
            ],
            "aliases": {"worker-standard": ["badjson/broken", "good/ok"]},
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let response = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&json!({"model": "worker-standard", "messages": [{"role": "user", "content": "x"}]})),
        &[],
    )
    .await;
    assert_eq!(response.status, 200);
    assert_eq!(
        response.json["choices"][0]["message"]["content"],
        "from fallback"
    );
    assert_eq!(
        badjson
            .calls()
            .iter()
            .filter(|c| c.url == "/v1/chat/completions")
            .count(),
        1
    );
    let usage = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/usage",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert!(usage.json["by_provider"]["badjson"]["cost_usd"]
        .as_f64()
        .is_some_and(|n| n > 0.0));
    assert_eq!(usage.json["budget_reserved_usd"].as_f64(), Some(0.0));
    proxy.close().await;
    badjson.close().await;
    good.close().await;
}

#[tokio::test]
async fn active_budget_requires_pricing_and_blocks_unpriced_model() {
    let mut upstream = mock(|call| async move {
        if call.url == "/v1/models" {
            return Reply::json(200, json!({"data": []}));
        }
        chat_ok("ok")
    })
    .await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("adm".into()),
        budget_usd: Some("100".into()),
        env: vec![("SHARED_KEY".into(), "shared-key".into())],
        config: Some(json!({
            "providers": [
                {"id": "plain", "base_url": format!("{}/v1", upstream.url), "wire": "chat", "api_key_env": "SHARED_KEY"},
                {"id": "provider-priced", "base_url": format!("{}/v1", upstream.url), "wire": "chat", "api_key_env": "SHARED_KEY", "pricing": {"input_per_million": 1, "output_per_million": 2}},
            ],
            "aliases": {
                "unpriced": ["plain/m"],
                "target-priced": [{"provider": "plain", "model": "m", "pricing": {"input_per_million": 1, "output_per_million": 1}}],
                "provider-priced": ["provider-priced/m"],
            },
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let status = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/status",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert_eq!(status.status, 200);
    assert_eq!(status.json["aliases"]["unpriced"]["available"], false);
    assert_eq!(
        status.json["aliases"]["unpriced"]["targets"][0]["pricing_configured"],
        false
    );
    assert_eq!(status.json["aliases"]["target-priced"]["available"], true);
    assert_eq!(
        status.json["aliases"]["target-priced"]["targets"][0]["pricing_configured"],
        true
    );
    assert_eq!(status.json["aliases"]["provider-priced"]["available"], true);
    let models = request(&client, &proxy.base, "GET", "/v1/models", None, None, &[]).await;
    let data = models.json["data"].as_array().unwrap();
    let find = |id: &str| data.iter().find(|m| m["id"] == id).unwrap();
    assert_eq!(find("unpriced")["targets"][0]["available"], false);
    assert_eq!(find("target-priced")["targets"][0]["available"], true);
    let blocked = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&json!({"model": "unpriced", "messages": [{"role": "user", "content": "x"}]})),
        &[],
    )
    .await;
    assert_eq!(blocked.status, 402);
    assert_eq!(blocked.json["error"]["type"], "pricing_missing");
    for model in ["target-priced", "provider-priced"] {
        let response = request(
            &client,
            &proxy.base,
            "POST",
            "/v1/chat/completions",
            None,
            Some(&json!({"model": model, "messages": [{"role": "user", "content": "x"}]})),
            &[],
        )
        .await;
        assert_eq!(response.status, 200, "model {model}");
    }
    let usage = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/usage",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert!(usage.json["cost_usd"].as_f64().is_some_and(|n| n > 0.0));
    assert!(usage.json["by_alias"]["target-priced"]["cost_usd"]
        .as_f64()
        .is_some_and(|n| n > 0.0));
    assert!(usage.json["by_alias"]["provider-priced"]["cost_usd"]
        .as_f64()
        .is_some_and(|n| n > 0.0));
    assert_eq!(usage.json["unpriced_requests"], 0);
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn concurrent_queued_call_revalidates_budget_and_does_not_send_after_exhaustion() {
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    let rx = gate_rx.clone();
    let mut upstream = mock(move |call| {
        let mut rx = rx.clone();
        async move {
            if call.url == "/v1/models" {
                return Reply::json(200, json!({"data": []}));
            }
            let _ = rx.wait_for(|open| *open).await;
            chat_ok_usage(
                "ok",
                json!({"prompt_tokens": 0, "completion_tokens": 1000000, "total_tokens": 1000000}),
                json!({}),
            )
        }
    })
    .await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("adm".into()),
        budget_usd: Some("0.5".into()),
        budget_alias: Some("budget".into()),
        env: vec![("KEY".into(), "k".into())],
        config: Some(json!({
            "providers": [{
                "id": "p",
                "base_url": format!("{}/v1", upstream.url),
                "wire": "chat",
                "api_key_env": "KEY",
                "rate_limit_rpm": 600,
                "max_concurrent": 1,
                "pricing": {"input_per_million": 0, "output_per_million": 1},
            }],
            "aliases": {"worker-fast": ["p/m"], "budget": ["p/m"]},
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let body = json!({
        "model": "worker-fast",
        "max_tokens": 1,
        "messages": [{"role": "user", "content": "x"}],
    });
    let first = {
        let client = client.clone();
        let base = proxy.base.clone();
        let body = body.clone();
        tokio::spawn(async move {
            request(
                &client,
                &base,
                "POST",
                "/v1/chat/completions",
                None,
                Some(&body),
                &[],
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(10)).await;
    let second = {
        let client = client.clone();
        let base = proxy.base.clone();
        let body = body.clone();
        tokio::spawn(async move {
            request(
                &client,
                &base,
                "POST",
                "/v1/chat/completions",
                None,
                Some(&body),
                &[],
            )
            .await
        })
    };
    let mut reserved = 0.0;
    for _ in 0..40 {
        if reserved >= 0.000002 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        reserved = request(
            &client,
            &proxy.base,
            "GET",
            "/admin/status",
            Some("adm"),
            None,
            &[],
        )
        .await
        .json["budget"]["reserved_usd"]
            .as_f64()
            .unwrap();
    }
    gate_tx.send(true).unwrap();
    let (first_res, second_res) = (first.await.unwrap(), second.await.unwrap());
    assert_eq!(reserved, 0.000002);
    assert_eq!(first_res.status, 200);
    assert_eq!(second_res.status, 402);
    assert_eq!(second_res.json["error"]["type"], "budget_exhausted");
    assert_eq!(
        upstream
            .calls()
            .iter()
            .filter(|c| c.url == "/v1/chat/completions")
            .count(),
        1
    );
    let status = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/status",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert_eq!(status.json["budget"]["exhausted"], true);
    assert!(status.json["budget"]["spent_usd"]
        .as_f64()
        .is_some_and(|n| n > 0.5));
    assert_eq!(status.json["budget"]["reserved_usd"].as_f64(), Some(0.0));
    let mut downgraded_body = body.clone();
    downgraded_body["model"] = json!("budget");
    let downgraded = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&downgraded_body),
        &[],
    )
    .await;
    assert_eq!(downgraded.status, 200);
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn partial_pricing_is_rejected_in_config_and_ignored_in_catalog() {
    let mut upstream = mock(|call| async move {
        if call.url == "/v1/models" {
            return Reply::json(
                200,
                json!({"data": [
                    {"id": "half-priced", "pricing": {"input_per_million": 1, "output_per_million": 0.5}},
                    {"id": "input-only", "pricing": {"input_per_million": 1}},
                ]}),
            );
        }
        chat_ok("ok")
    })
    .await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("adm".into()),
        budget_usd: Some("10".into()),
        env: vec![("KEY".into(), "k".into())],
        config: Some(json!({
            "providers": [{"id": "p", "base_url": format!("{}/v1", upstream.url), "wire": "chat", "api_key_env": "KEY"}],
            "aliases": {"full-cat": ["p/half-priced"], "partial-cat": ["p/input-only"]},
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    assert_eq!(
        request(
            &client,
            &proxy.base,
            "POST",
            "/admin/sync-catalog",
            Some("adm"),
            None,
            &[]
        )
        .await
        .status,
        200
    );
    let status = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/status",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert_eq!(status.json["aliases"]["full-cat"]["available"], true);
    assert_eq!(status.json["aliases"]["partial-cat"]["available"], false);
    assert_eq!(
        status.json["aliases"]["partial-cat"]["targets"][0]["pricing_configured"],
        false
    );
    let blocked = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&json!({"model": "partial-cat", "messages": [{"role": "user", "content": "x"}]})),
        &[],
    )
    .await;
    assert_eq!(blocked.status, 402);
    assert_eq!(blocked.json["error"]["type"], "pricing_missing");
    let ok = request(
        &client,
        &proxy.base,
        "POST",
        "/v1/chat/completions",
        None,
        Some(&json!({"model": "full-cat", "messages": [{"role": "user", "content": "x"}]})),
        &[],
    )
    .await;
    assert_eq!(ok.status, 200);
    proxy.close().await;
    upstream.close().await;

    let seed_dir = |tag: &str| {
        let dir = std::env::temp_dir().join(format!("model-proxy-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    };
    let dir = seed_dir("partial");
    let (status, error) = spawn_proxy_error(
        &dir,
        json!({
            "providers": [{
                "id": "p",
                "base_url": "http://127.0.0.1:1/v1",
                "wire": "chat",
                "api_key_env": "KEY",
                "pricing": {"input_per_million": 1},
            }],
            "aliases": {"a": ["p/m"]},
        }),
        true,
    )
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status, Some(1));
    assert_eq!(error, "Error: incomplete pricing\n");
    for bad in [json!(0.5), json!(0), json!(-1), json!(1.5), json!("abc")] {
        let dir = seed_dir("concurrency");
        let (status, error) = spawn_proxy_error(
            &dir,
            json!({
                "providers": [{
                    "id": "p",
                    "base_url": "http://127.0.0.1:1/v1",
                    "wire": "chat",
                    "api_key_env": "KEY",
                    "max_concurrent": bad,
                }],
                "aliases": {"a": ["p/m"]},
            }),
            true,
        )
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(status, Some(1), "max_concurrent={bad}");
        assert_eq!(
            error, "Error: invalid concurrency\n",
            "max_concurrent={bad}"
        );
    }
}

async fn spawn_proxy_error(
    dir: &PathBuf,
    config: Value,
    allow_insecure: bool,
) -> (Option<i32>, String) {
    let seed = dir.join("seed.json");
    std::fs::write(&seed, config.to_string()).unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_model-proxy"));
    command
        .env_clear()
        .env("MODEL_PROXY_CONFIG_FILE", &seed)
        .env("MODEL_PROXY_DATA_DIR", dir)
        .env("MODEL_PROXY_BIND", "127.0.0.1")
        .env("MODEL_PROXY_PORT", "0")
        .env("MODEL_PROXY_CATALOG_SYNC_SECS", "0")
        .env(
            "MODEL_PROXY_ALLOW_INSECURE_HTTP",
            if allow_insecure { "1" } else { "0" },
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = command.spawn().unwrap();
    let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .expect("config rejection should exit promptly")
        .unwrap();
    (out.status.code(), String::from_utf8(out.stderr).unwrap())
}

#[tokio::test]
async fn direct_url_and_alias_validation_matches_server_rules() {
    let seed_dir = |tag: &str| {
        let dir =
            std::env::temp_dir().join(format!("model-proxy-url-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    };
    for (tag, base_url, allow_insecure, expected) in [
        (
            "insecure",
            "http://insecure.example/v1",
            false,
            "Error: HTTPS required\n",
        ),
        ("ftp", "ftp://example.com/v1", true, "Error: invalid URL\n"),
        (
            "credentials",
            "https://user:pass@example.com/v1",
            true,
            "Error: invalid URL\n",
        ),
    ] {
        let dir = seed_dir(tag);
        let (status, error) = spawn_proxy_error(
            &dir,
            json!({
                "providers": [{"id": "p", "base_url": base_url, "api_key": "fixture"}],
                "aliases": {"a": ["p/m"]},
            }),
            allow_insecure,
        )
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(status, Some(1), "{tag}");
        assert_eq!(error, expected, "{tag}");
    }
    let dir = seed_dir("empty-alias");
    let (status, error) =
        spawn_proxy_error(&dir, json!({"providers": [], "aliases": {"a": []}}), true).await;
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status, Some(1));
    assert_eq!(error, "Error: invalid targets\n");
    let dir = seed_dir("partial-target");
    let (status, error) = spawn_proxy_error(
        &dir,
        json!({
            "providers": [{"id": "p", "base_url": "http://127.0.0.1:1/v1", "api_key": "fixture"}],
            "aliases": {"a": [{"provider": "p", "model": "m", "pricing": {"input_per_million": 1}}]},
        }),
        true,
    )
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status, Some(1));
    assert_eq!(error, "Error: incomplete pricing\n");

    // Valid URL with a trailing slash is normalized when persisted.
    let mut upstream = mock(|_| async { Reply::json(200, json!({"data": []})) }).await;
    let mut proxy = spawn_proxy(ProxyOptions {
        admin_token: Some("adm".into()),
        config: Some(json!({
            "providers": [{"id": "p", "base_url": format!("{}/v1/", upstream.url), "api_key": "fixture"}],
            "aliases": {"a": ["p/m"]},
        })),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let providers = request(
        &client,
        &proxy.base,
        "GET",
        "/admin/providers",
        Some("adm"),
        None,
        &[],
    )
    .await;
    assert_eq!(
        providers.json["providers"][0]["base_url"],
        format!("{}/v1", upstream.url)
    );
    proxy.close().await;
    upstream.close().await;
}
