//! Integration coverage for model-proxy rate limiting, accounting and ambiguity handling.
//!
//! Every test drives the real `model-proxy` binary over loopback HTTP against a
//! self-contained mock upstream implemented on a raw TCP listener. This keeps
//! timing, queue cancellation, abrupt disconnects and SSE framing under the
//! test's control.

use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::Read,
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command as TokioCommand},
    sync::watch,
    task::JoinSet,
    time::sleep,
};

#[derive(Clone, Debug)]
struct Req {
    method: String,
    path: String,
    raw: String,
    json: Value,
    at: Instant,
}

struct MockServer {
    url: String,
    calls: Arc<Mutex<Vec<Req>>>,
    shutdown: Option<watch::Sender<bool>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl MockServer {
    async fn start<F, Fut>(handler: F) -> Self
    where
        F: Fn(Req, TcpStream) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let calls_task = calls.clone();
        let handler = Arc::new(handler);
        let (tx, mut rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut set = JoinSet::new();
            loop {
                tokio::select! {
                    _ = rx.changed() => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else { break; };
                        let handler = handler.clone();
                        let calls = calls_task.clone();
                        set.spawn(async move {
                            let Some((req, stream)) = read_request(stream).await else { return; };
                            calls.lock().unwrap().push(req.clone());
                            handler(req, stream).await;
                        });
                    }
                    Some(_) = set.join_next(), if !set.is_empty() => {}
                }
            }
            set.abort_all();
            while set.join_next().await.is_some() {}
        });
        Self {
            url: format!("http://{addr}"),
            calls,
            shutdown: Some(tx),
            task: Some(task),
        }
    }

    fn calls(&self) -> Vec<Req> {
        self.calls.lock().unwrap().clone()
    }

    async fn close(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn read_request(mut stream: TcpStream) -> Option<(Req, TcpStream)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 1 << 24 {
            return None;
        }
    };
    let head = std::str::from_utf8(&buf[..header_end]).ok()?;
    let mut lines = head.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let len = headers
        .get("content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    while buf.len() < header_end + len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body_end = buf.len().min(header_end + len);
    let body = &buf[header_end..body_end];
    let raw = String::from_utf8_lossy(body).to_string();
    let json = serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
    Some((
        Req {
            method,
            path,
            raw,
            json,
            at: Instant::now(),
        },
        stream,
    ))
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Status",
    }
}

async fn send_bytes(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nconnection: close\r\ncontent-length: {}\r\n",
        reason(status),
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

async fn send_json(stream: &mut TcpStream, status: u16, value: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(value).unwrap();
    send_bytes(
        stream,
        status,
        &[("content-type", "application/json")],
        &body,
    )
    .await
}

async fn send_sse_headers(stream: &mut TcpStream, status: u16) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n",
        reason(status)
    );
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await
}

async fn send_chunk(stream: &mut TcpStream, data: &str) -> std::io::Result<()> {
    stream.write_all(data.as_bytes()).await?;
    stream.flush().await
}

fn chat_ok(content: &str, usage: Value) -> Value {
    json!({
        "id": "chatcmpl-test",
        "object": "chat.completion",
        "created": 1700000000,
        "model": "upstream-model",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": content },
            "finish_reason": "stop"
        }],
        "usage": usage
    })
}

fn usage(prompt: u64, completion: u64) -> Value {
    json!({
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "total_tokens": prompt + completion
    })
}

#[derive(Default)]
struct ProxyOptions {
    config: Option<Value>,
    env: Vec<(String, String)>,
    admin: Option<String>,
    budget: Option<String>,
    budget_alias: Option<String>,
    max_queue: Option<String>,
    max_attempts: Option<String>,
}

struct Proxy {
    base: String,
    dir: PathBuf,
    child: Option<Child>,
    stderr: Option<tokio::task::JoinHandle<String>>,
}

impl Proxy {
    async fn start(opts: ProxyOptions) -> Self {
        let dir = std::env::temp_dir().join(format!("model-proxy-limits-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cmd = TokioCommand::new(env!("CARGO_BIN_EXE_model-proxy"));
        cmd.env_clear()
            .env("MODEL_PROXY_DATA_DIR", &dir)
            .env("MODEL_PROXY_BIND", "127.0.0.1")
            .env("MODEL_PROXY_PORT", "0")
            .env("MODEL_PROXY_ALLOW_INSECURE_HTTP", "1")
            .env("MODEL_PROXY_CATALOG_SYNC_SECS", "0")
            .env("MODEL_PROXY_RETRY_BASE_MS", "2")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(config) = opts.config {
            let seed = dir.join("seed.json");
            std::fs::write(&seed, serde_json::to_vec(&config).unwrap()).unwrap();
            cmd.env("MODEL_PROXY_CONFIG_FILE", &seed);
        }
        if let Some(v) = opts.admin {
            cmd.env("MODEL_PROXY_ADMIN_TOKEN", v);
        }
        if let Some(v) = opts.budget {
            cmd.env("MODEL_PROXY_BUDGET_USD", v);
        }
        if let Some(v) = opts.budget_alias {
            cmd.env("MODEL_PROXY_BUDGET_ALIAS", v);
        }
        if let Some(v) = opts.max_queue {
            cmd.env("MODEL_PROXY_MAX_QUEUE", v);
        }
        if let Some(v) = opts.max_attempts {
            cmd.env("MODEL_PROXY_MAX_ATTEMPTS", v);
        }
        for (k, v) in opts.env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let stderr_task = tokio::spawn(async move {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text).await;
            text
        });
        let mut lines = BufReader::new(stdout).lines();
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line()).await;
        let base = match line {
            Ok(Ok(Some(line))) if !line.trim().is_empty() => line.trim().to_owned(),
            _ => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let err = stderr_task.await.unwrap_or_default();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("proxy exited before listening: {err}");
            }
        };
        drop(lines);
        Self {
            base,
            dir,
            child: Some(child),
            stderr: Some(stderr_task),
        }
    }

    async fn close(mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        self.child.take();
        if let Some(task) = self.stderr.take() {
            let _ = task.await;
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
        }
        if let Some(task) = self.stderr.take() {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn startup_failure(config: Value, env: Vec<(String, String)>) -> (Option<i32>, String, String) {
    let dir = std::env::temp_dir().join(format!("model-proxy-limits-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let seed = dir.join("seed.json");
    std::fs::write(&seed, serde_json::to_vec(&config).unwrap()).unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_model-proxy"));
    cmd.env_clear()
        .env("MODEL_PROXY_DATA_DIR", &dir)
        .env("MODEL_PROXY_CONFIG_FILE", &seed)
        .env("MODEL_PROXY_BIND", "127.0.0.1")
        .env("MODEL_PROXY_PORT", "0")
        .env("MODEL_PROXY_ALLOW_INSECURE_HTTP", "1")
        .env("MODEL_PROXY_CATALOG_SYNC_SECS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_dir_all(&dir);
            panic!("proxy did not fail startup");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut out = String::new();
    let mut err = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut out);
    }
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut err);
    }
    let _ = std::fs::remove_dir_all(&dir);
    (status.code(), out, err)
}

struct HttpResult {
    status: u16,
    headers: reqwest::header::HeaderMap,
    text: String,
    json: Value,
}

async fn request(
    client: &Client,
    method: &str,
    url: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> HttpResult {
    let mut rb = match method {
        "GET" => client.get(url),
        "POST" => client.post(url),
        _ => panic!("unsupported method"),
    };
    if let Some(token) = token {
        rb = rb.bearer_auth(token);
    }
    if let Some(body) = body {
        rb = rb.json(body);
    }
    let response = rb.send().await.unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let text = response.text().await.unwrap_or_default();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    HttpResult {
        status,
        headers,
        text,
        json,
    }
}

async fn usage_of(client: &Client, proxy: &Proxy) -> Value {
    let result = request(
        client,
        "GET",
        &format!("{}/admin/usage", proxy.base),
        Some("adm"),
        None,
    )
    .await;
    assert_eq!(result.status, 200);
    result.json
}

#[tokio::test]
async fn rate_limiter_serializes_calls_respecting_interval() {
    let upstream = MockServer::start(|req, mut stream| async move {
        if req.path == "/v1/models" {
            let _ = send_json(&mut stream, 200, &json!({ "data": [] })).await;
            return;
        }
        let _ = send_json(&mut stream, 200, &chat_ok("ok", usage(10, 5))).await;
    })
    .await;
    let proxy = Proxy::start(ProxyOptions {
        config: Some(json!({
            "providers": [{
                "id": "p",
                "base_url": format!("{}/v1", upstream.url),
                "wire": "chat",
                "api_key_env": "KEY",
                "rate_limit_rpm": 600
            }],
            "aliases": { "a": ["p/m"] }
        })),
        env: vec![("KEY".into(), "k".into())],
        ..Default::default()
    })
    .await;
    let client = Client::new();
    let url = format!("{}/v1/chat/completions", proxy.base);
    let first_body = json!({
        "model": "a",
        "messages": [{ "role": "user", "content": "first-marker" }]
    });
    let second_body = json!({
        "model": "a",
        "messages": [{ "role": "user", "content": "second-marker" }]
    });
    let first = request(&client, "POST", &url, None, Some(&first_body));
    let second = async {
        loop {
            if upstream
                .calls()
                .iter()
                .any(|c| c.path == "/v1/chat/completions")
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
        request(&client, "POST", &url, None, Some(&second_body)).await
    };
    let (first_res, second_res) = tokio::join!(first, second);
    assert_eq!(first_res.status, 200);
    assert_eq!(second_res.status, 200);
    let chats: Vec<_> = upstream
        .calls()
        .into_iter()
        .filter(|c| c.path == "/v1/chat/completions")
        .collect();
    assert_eq!(chats.len(), 2);
    assert!(chats[0].raw.contains("first-marker"));
    assert!(chats[1].raw.contains("second-marker"));
    let gap = chats[1].at.duration_since(chats[0].at);
    assert!(
        gap >= Duration::from_millis(80),
        "interval too short: {gap:?}"
    );
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn rate_limiter_zero_does_not_serialize_calls() {
    let arrived = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let arrived_server = arrived.clone();
    let barrier_server = barrier.clone();
    let upstream = MockServer::start(move |req, mut stream| {
        let arrived = arrived_server.clone();
        let barrier = barrier_server.clone();
        async move {
            if req.path == "/v1/models" {
                let _ = send_json(&mut stream, 200, &json!({ "data": [] })).await;
                return;
            }
            arrived.fetch_add(1, Ordering::SeqCst);
            let _ = tokio::time::timeout(Duration::from_secs(2), barrier.wait()).await;
            let _ = send_json(&mut stream, 200, &chat_ok("ok", usage(10, 5))).await;
        }
    })
    .await;
    let proxy = Proxy::start(ProxyOptions {
        config: Some(json!({
            "providers": [{
                "id": "p",
                "base_url": format!("{}/v1", upstream.url),
                "wire": "chat",
                "api_key_env": "KEY",
                "rate_limit_rpm": 0
            }],
            "aliases": { "a": ["p/m"] }
        })),
        env: vec![("KEY".into(), "k".into())],
        ..Default::default()
    })
    .await;
    let client = Client::new();
    let url = format!("{}/v1/chat/completions", proxy.base);
    let body = json!({ "model": "a", "messages": [{ "role": "user", "content": "x" }] });
    let (first, second) = tokio::join!(
        request(&client, "POST", &url, None, Some(&body)),
        request(&client, "POST", &url, None, Some(&body))
    );
    assert_eq!(first.status, 200);
    assert_eq!(second.status, 200);
    assert_eq!(arrived.load(Ordering::SeqCst), 2);
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn partial_pricing_is_rejected_in_config_and_ignored_in_catalog() {
    let upstream = MockServer::start(|req, mut stream| async move {
        if req.path == "/v1/models" {
            let _ = send_json(
                &mut stream,
                200,
                &json!({
                    "data": [
                        { "id": "half-priced", "pricing": { "input_per_million": 1, "output_per_million": 0.5 } },
                        { "id": "input-only", "pricing": { "input_per_million": 1 } }
                    ]
                }),
            )
            .await;
            return;
        }
        let _ = send_json(&mut stream, 200, &chat_ok("ok", usage(10, 5))).await;
    })
    .await;
    let proxy = Proxy::start(ProxyOptions {
        config: Some(json!({
            "providers": [{
                "id": "p",
                "base_url": format!("{}/v1", upstream.url),
                "wire": "chat",
                "api_key_env": "KEY"
            }],
            "aliases": {
                "full-cat": ["p/half-priced"],
                "partial-cat": ["p/input-only"]
            }
        })),
        admin: Some("adm".into()),
        budget: Some("10".into()),
        env: vec![("KEY".into(), "k".into())],
        ..Default::default()
    })
    .await;
    let client = Client::new();
    let sync = request(
        &client,
        "POST",
        &format!("{}/admin/sync-catalog", proxy.base),
        Some("adm"),
        None,
    )
    .await;
    assert_eq!(sync.status, 200);
    let status = request(
        &client,
        "GET",
        &format!("{}/admin/status", proxy.base),
        Some("adm"),
        None,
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
        "POST",
        &format!("{}/v1/chat/completions", proxy.base),
        None,
        Some(&json!({
            "model": "partial-cat",
            "messages": [{ "role": "user", "content": "x" }]
        })),
    )
    .await;
    assert_eq!(blocked.status, 402);
    assert_eq!(blocked.json["error"]["type"], "pricing_missing");
    let ok = request(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", proxy.base),
        None,
        Some(&json!({
            "model": "full-cat",
            "messages": [{ "role": "user", "content": "x" }]
        })),
    )
    .await;
    assert_eq!(ok.status, 200);
    proxy.close().await;
    upstream.close().await;

    let base_provider = |extra: Value| {
        let mut p = json!({
            "id": "p",
            "base_url": "http://127.0.0.1:1/v1",
            "wire": "chat",
            "api_key_env": "KEY"
        });
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        p
    };
    let (code, out, err) = startup_failure(
        json!({
            "providers": [base_provider(json!({ "pricing": { "input_per_million": 1 } }))],
            "aliases": { "a": ["p/m"] }
        }),
        vec![("KEY".into(), "k".into())],
    );
    assert_eq!(code, Some(1), "stderr: {err}");
    assert!(out.is_empty());
    assert!(err.contains("incomplete pricing"), "stderr: {err}");
    for bad in [json!(0.5), json!(0), json!(-1), json!(1.5), json!("abc")] {
        let (code, out, err) = startup_failure(
            json!({
                "providers": [base_provider(json!({ "max_concurrent": bad }))],
                "aliases": { "a": ["p/m"] }
            }),
            vec![("KEY".into(), "k".into())],
        );
        assert_ne!(code, Some(0), "max_concurrent={bad} should fail startup");
        assert!(out.is_empty(), "stdout not empty: {out}");
        assert!(err.contains("invalid concurrency"), "stderr: {err}");
    }
    for bad in [json!(-1), json!(0.0009), json!(1000000001.0), json!("abc")] {
        let (code, out, err) = startup_failure(
            json!({
                "providers": [base_provider(json!({ "rate_limit_rpm": bad }))],
                "aliases": { "a": ["p/m"] }
            }),
            vec![("KEY".into(), "k".into())],
        );
        assert_ne!(code, Some(0), "rate_limit_rpm={bad} should fail startup");
        assert!(out.is_empty(), "stdout not empty: {out}");
        assert!(err.contains("invalid rpm"), "stderr: {err}");
    }
}

#[tokio::test]
async fn disconnect_mid_stream_accounts_conservative_usage_and_releases_reservation() {
    let upstream = MockServer::start(|req, mut stream| async move {
        if req.path == "/v1/models" {
            let _ = send_json(&mut stream, 200, &json!({ "data": [] })).await;
            return;
        }
        let _ = send_sse_headers(&mut stream, 200).await;
        let _ = send_chunk(
            &mut stream,
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n",
        )
        .await;
        sleep(Duration::from_secs(2)).await;
    })
    .await;
    let proxy = Proxy::start(ProxyOptions {
        config: Some(json!({
            "providers": [{
                "id": "p",
                "base_url": format!("{}/v1", upstream.url),
                "wire": "chat",
                "api_key_env": "KEY",
                "pricing": { "input_per_million": 1, "output_per_million": 10 }
            }],
            "aliases": { "worker-fast": ["p/m"] }
        })),
        admin: Some("adm".into()),
        budget: Some("100".into()),
        env: vec![("KEY".into(), "k".into())],
        ..Default::default()
    })
    .await;
    let client = Client::new();
    let response = client
        .post(format!("{}/v1/chat/completions", proxy.base))
        .json(&json!({
            "model": "worker-fast",
            "stream": true,
            "max_tokens": 64,
            "messages": [{ "role": "user", "content": "hello" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let mut body = response.bytes_stream();
    let first = tokio::time::timeout(Duration::from_secs(2), body.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("hi"));
    drop(body);
    let mut observed = None;
    for _ in 0..100 {
        let json = usage_of(&client, &proxy).await;
        if json["requests"].as_u64().unwrap_or(0) >= 1 {
            observed = Some(json);
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    let usage = observed.expect("usage was not recorded after disconnect");
    assert!(usage["cost_usd"].as_f64().unwrap_or(0.) > 0.);
    assert_eq!(usage["budget_reserved_usd"], 0.0);
    assert_eq!(usage["requests"], 1);
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn rate_limiter_queue_is_bounded_and_rejects_excess_with_429_queue_full() {
    let upstream = MockServer::start(|req, mut stream| async move {
        if req.path == "/v1/models" {
            let _ = send_json(&mut stream, 200, &json!({ "data": [] })).await;
            return;
        }
        sleep(Duration::from_millis(150)).await;
        let _ = send_json(&mut stream, 200, &chat_ok("ok", usage(10, 5))).await;
    })
    .await;
    let proxy = Proxy::start(ProxyOptions {
        config: Some(json!({
            "providers": [
                {
                    "id": "p",
                    "base_url": format!("{}/v1", upstream.url),
                    "wire": "chat",
                    "api_key_env": "KEY",
                    "rate_limit_rpm": 600,
                    "max_concurrent": 1
                },
                {
                    "id": "spare",
                    "base_url": format!("{}/v1", upstream.url),
                    "wire": "chat",
                    "api_key_env": "KEY"
                }
            ],
            "aliases": {
                "a": ["p/m"],
                "b": ["p/m", "spare/backup"]
            }
        })),
        admin: Some("adm".into()),
        max_queue: Some("1".into()),
        env: vec![("KEY".into(), "k".into())],
        ..Default::default()
    })
    .await;
    let client = Client::new();
    let url = format!("{}/v1/chat/completions", proxy.base);
    let make = |model: &str| {
        json!({
            "model": model,
            "messages": [{ "role": "user", "content": "x" }]
        })
    };
    let first_body = make("a");
    let second_body = make("a");
    let first_client = client.clone();
    let first_url = url.clone();
    let first = tokio::spawn(async move {
        request(&first_client, "POST", &first_url, None, Some(&first_body)).await
    });
    loop {
        if upstream
            .calls()
            .iter()
            .any(|c| c.path == "/v1/chat/completions")
        {
            break;
        }
        sleep(Duration::from_millis(5)).await;
    }
    let second_client = client.clone();
    let second_url = url.clone();
    let second = tokio::spawn(async move {
        request(
            &second_client,
            "POST",
            &second_url,
            None,
            Some(&second_body),
        )
        .await
    });
    sleep(Duration::from_millis(20)).await;
    let third = request(&client, "POST", &url, None, Some(&make("a"))).await;
    assert_eq!(third.status, 429);
    assert_eq!(third.json["error"]["type"], "queue_full");
    let fallback_body = make("b");
    let fallback = request(&client, "POST", &url, None, Some(&fallback_body)).await;
    let first_res = first.await.unwrap();
    let second_res = second.await.unwrap();
    assert_eq!(fallback.status, 200);
    assert_eq!(first_res.status, 200);
    assert_eq!(second_res.status, 200);
    let chats: Vec<_> = upstream
        .calls()
        .into_iter()
        .filter(|c| c.path == "/v1/chat/completions")
        .collect();
    assert_eq!(chats.iter().filter(|c| c.json["model"] == "m").count(), 2);
    assert_eq!(
        chats.iter().filter(|c| c.json["model"] == "backup").count(),
        1
    );
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn limiter_applies_max_concurrent_without_rpm_and_holds_slot_during_streaming() {
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let active_server = active.clone();
    let max_server = max_active.clone();
    let upstream = MockServer::start(move |req, mut stream| {
        let active = active_server.clone();
        let max_active = max_server.clone();
        async move {
            if req.path == "/v1/models" {
                let _ = send_json(&mut stream, 200, &json!({ "data": [] })).await;
                return;
            }
            let current = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(current, Ordering::SeqCst);
            struct Guard(Arc<AtomicUsize>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            let _guard = Guard(active);
            if req.path == "/v1/chat/completions" && req.json["stream"] == true {
                let _ = send_sse_headers(&mut stream, 200).await;
                let _ = send_chunk(
                    &mut stream,
                    "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\n",
                )
                .await;
                sleep(Duration::from_millis(120)).await;
                let _ = send_chunk(&mut stream, "data: [DONE]\n\n").await;
            } else {
                sleep(Duration::from_millis(40)).await;
                let _ = send_json(&mut stream, 200, &chat_ok("ok", usage(10, 5))).await;
            }
        }
    })
    .await;
    let proxy = Proxy::start(ProxyOptions {
        config: Some(json!({
            "providers": [{
                "id": "p",
                "base_url": format!("{}/v1", upstream.url),
                "wire": "chat",
                "api_key_env": "KEY",
                "rate_limit_rpm": 0,
                "max_concurrent": 1
            }],
            "aliases": { "a": ["p/m"] }
        })),
        env: vec![("KEY".into(), "k".into())],
        ..Default::default()
    })
    .await;
    let client = Client::new();
    let url = format!("{}/v1/chat/completions", proxy.base);
    let first_body = json!({
        "model": "a",
        "stream": true,
        "messages": [{ "role": "user", "content": "x" }]
    });
    let second_body = json!({
        "model": "a",
        "messages": [{ "role": "user", "content": "y" }]
    });
    let first = request(&client, "POST", &url, None, Some(&first_body));
    let second = async {
        loop {
            if upstream
                .calls()
                .iter()
                .any(|c| c.path == "/v1/chat/completions")
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
        request(&client, "POST", &url, None, Some(&second_body)).await
    };
    let (first_res, second_res) = tokio::join!(first, second);
    assert_eq!(first_res.status, 200);
    assert_eq!(second_res.status, 200);
    assert_eq!(max_active.load(Ordering::SeqCst), 1);
    proxy.close().await;
    upstream.close().await;
}

async fn partial_usage_case(stream: bool) {
    let stream_server = stream;
    let upstream = MockServer::start(move |req, mut stream| async move {
        if req.path == "/v1/models" {
            let _ = send_json(&mut stream, 200, &json!({ "data": [] })).await;
            return;
        }
        if !stream_server {
            let _ = send_json(
                &mut stream,
                200,
                &chat_ok("hi", json!({ "prompt_tokens": 10 })),
            )
            .await;
            return;
        }
        let _ = send_sse_headers(&mut stream, 200).await;
        let _ = send_chunk(
            &mut stream,
            "data: {\"choices\":[],\"usage\":{\"completion_tokens\":7}}\n\ndata: [DONE]\n\n",
        )
        .await;
    })
    .await;
    let pricing = if stream {
        json!({ "input_per_million": 1, "output_per_million": 0 })
    } else {
        json!({ "input_per_million": 0, "output_per_million": 1 })
    };
    let proxy = Proxy::start(ProxyOptions {
        config: Some(json!({
            "providers": [{
                "id": "p",
                "base_url": format!("{}/v1", upstream.url),
                "wire": "chat",
                "api_key_env": "KEY",
                "pricing": pricing
            }],
            "aliases": { "a": ["p/m"] }
        })),
        admin: Some("adm".into()),
        budget: Some("1".into()),
        env: vec![("KEY".into(), "k".into())],
        ..Default::default()
    })
    .await;
    let client = Client::new();
    let body = json!({
        "model": "a",
        "stream": stream,
        "max_tokens": 32,
        "messages": [{ "role": "user", "content": "hello" }]
    });
    let res = request(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", proxy.base),
        None,
        Some(&body),
    )
    .await;
    assert_eq!(res.status, 200);
    let json = usage_of(&client, &proxy).await;
    if stream {
        assert_eq!(json["output_tokens"], 7);
    } else {
        assert_eq!(json["input_tokens"], 10);
    }
    assert!(json["cost_usd"].as_f64().unwrap_or(0.) > 0.);
    assert_eq!(json["budget_reserved_usd"], 0.0);
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn partial_usage_preserves_estimate_for_missing_counter_non_stream() {
    partial_usage_case(false).await;
}

#[tokio::test]
async fn partial_usage_preserves_estimate_for_missing_counter_stream() {
    partial_usage_case(true).await;
}

#[tokio::test]
async fn disconnected_client_is_removed_from_queue_and_frees_space() {
    let chats = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Notify::new());
    let chats_server = chats.clone();
    let release_server = release.clone();
    let upstream = MockServer::start(move |req, mut stream| {
        let chats = chats_server.clone();
        let release = release_server.clone();
        async move {
            if req.path == "/v1/models" {
                let _ = send_json(&mut stream, 200, &json!({ "data": [] })).await;
                return;
            }
            let n = chats.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                release.notified().await;
            }
            let _ = send_json(&mut stream, 200, &chat_ok("ok", usage(10, 5))).await;
        }
    })
    .await;
    let proxy = Proxy::start(ProxyOptions {
        config: Some(json!({
            "providers": [{
                "id": "p",
                "base_url": format!("{}/v1", upstream.url),
                "wire": "chat",
                "api_key_env": "KEY",
                "rate_limit_rpm": 600,
                "max_concurrent": 1
            }],
            "aliases": { "a": ["p/m"] }
        })),
        max_queue: Some("1".into()),
        env: vec![("KEY".into(), "k".into())],
        ..Default::default()
    })
    .await;
    let client = Client::new();
    let url = format!("{}/v1/chat/completions", proxy.base);
    let first_body = json!({
        "model": "a",
        "messages": [{ "role": "user", "content": "first" }]
    });
    let first_client = client.clone();
    let first_url = url.clone();
    let first = tokio::spawn(async move {
        request(&first_client, "POST", &first_url, None, Some(&first_body)).await
    });
    loop {
        if chats.load(Ordering::SeqCst) >= 1 {
            break;
        }
        sleep(Duration::from_millis(5)).await;
    }

    async fn open_pair(
        client: &Client,
        url: &str,
        contents: [String; 2],
    ) -> (
        Vec<tokio::task::JoinHandle<()>>,
        tokio::sync::mpsc::UnboundedReceiver<u16>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handles = Vec::new();
        for content in contents {
            let client = client.clone();
            let url = url.to_owned();
            let tx = tx.clone();
            handles.push(tokio::spawn(async move {
                let body = json!({
                    "model": "a",
                    "messages": [{ "role": "user", "content": content }]
                });
                let res = request(&client, "POST", &url, None, Some(&body)).await;
                let _ = tx.send(res.status);
            }));
        }
        (handles, rx)
    }

    let (cancelled_handles, mut cancelled_rx) =
        open_pair(&client, &url, ["cancelled-0".into(), "cancelled-1".into()]).await;
    let mut statuses = vec![];
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && statuses.len() < 2 {
        if let Ok(Some(status)) =
            tokio::time::timeout(Duration::from_millis(50), cancelled_rx.recv()).await
        {
            statuses.push(status);
            if statuses.len() == 1 && status == 429 {
                break;
            }
        }
    }
    assert_eq!(
        statuses.iter().filter(|s| **s == 429).count(),
        1,
        "expected one queued request to be rejected: {statuses:?}"
    );
    assert_eq!(statuses.len(), 1, "the queued request must remain pending");
    for handle in cancelled_handles {
        handle.abort();
        let _ = handle.await;
    }

    let mut selected = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while selected.is_none() {
        assert!(
            Instant::now() < deadline,
            "the queue slot was not released after the disconnect"
        );
        let (handles, mut rx) =
            open_pair(&client, &url, ["third-0".into(), "third-1".into()]).await;
        let mut got = vec![];
        let wait = Instant::now() + Duration::from_millis(300);
        while Instant::now() < wait && got.len() < 2 {
            if let Ok(Some(status)) =
                tokio::time::timeout(Duration::from_millis(50), rx.recv()).await
            {
                got.push(status);
            }
        }
        if got.len() == 1 && got[0] == 429 {
            selected = Some((handles, rx));
            break;
        }
        for handle in handles {
            handle.abort();
            let _ = handle.await;
        }
        sleep(Duration::from_millis(20)).await;
    }
    let (third_handles, mut third_rx) = selected.unwrap();
    release.notify_one();
    let first_res = first.await.unwrap();
    assert_eq!(first_res.status, 200);
    for handle in third_handles {
        let _ = handle.await;
    }
    let third_status = third_rx.recv().await.unwrap();
    assert_eq!(third_status, 200);
    let calls = upstream.calls();
    assert!(!calls.iter().any(|c| c.raw.contains("cancelled-")));
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.path == "/v1/chat/completions")
            .count(),
        2
    );
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn streaming_chat_with_budget_requests_include_usage_and_estimates_cost() {
    let upstream = MockServer::start(|req, mut stream| async move {
        if req.path == "/v1/models" {
            let _ = send_json(&mut stream, 200, &json!({ "data": [] })).await;
            return;
        }
        let _ = send_sse_headers(&mut stream, 200).await;
        let _ = send_chunk(
            &mut stream,
            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n",
        )
        .await;
    })
    .await;
    let proxy = Proxy::start(ProxyOptions {
        config: Some(json!({
            "providers": [{
                "id": "p",
                "base_url": format!("{}/v1", upstream.url),
                "wire": "chat",
                "api_key_env": "KEY",
                "pricing": { "input_per_million": 1, "output_per_million": 10 }
            }],
            "aliases": { "a": ["p/m"] }
        })),
        admin: Some("adm".into()),
        budget: Some("100".into()),
        env: vec![("KEY".into(), "k".into())],
        ..Default::default()
    })
    .await;
    let client = Client::new();
    let res = request(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", proxy.base),
        None,
        Some(&json!({
            "model": "a",
            "stream": true,
            "max_tokens": 32,
            "messages": [{ "role": "user", "content": "hello world" }]
        })),
    )
    .await;
    assert_eq!(res.status, 200);
    assert!(res.text.contains("hi"));
    let calls = upstream.calls();
    let chat = calls
        .iter()
        .find(|c| c.path == "/v1/chat/completions")
        .expect("chat call");
    assert!(chat.json["stream_options"].is_object());
    assert_eq!(chat.json["stream_options"]["include_usage"], true);
    let usage = usage_of(&client, &proxy).await;
    assert_eq!(usage["requests"], 1);
    assert!(
        usage["cost_usd"].as_f64().unwrap_or(0.) > 0.,
        "zero cost despite active budget"
    );
    assert_eq!(usage["budget_reserved_usd"], 0.0);
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn upstream_stream_failure_before_client_headers_accounts_reservation() {
    let upstream = MockServer::start(|req, mut stream| async move {
        if req.path == "/v1/models" {
            let _ = send_json(&mut stream, 200, &json!({ "data": [] })).await;
            return;
        }
        let _ = send_sse_headers(&mut stream, 200).await;
        let _ = send_chunk(
            &mut stream,
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
        )
        .await;
        sleep(Duration::from_millis(20)).await;
        // Dropping the socket before response.completed proves the stream is incomplete.
    })
    .await;
    let proxy = Proxy::start(ProxyOptions {
        config: Some(json!({
            "providers": [{
                "id": "resp",
                "base_url": format!("{}/v1", upstream.url),
                "wire": "responses",
                "api_key_env": "KEY",
                "pricing": { "input_per_million": 1, "output_per_million": 10 }
            }],
            "aliases": { "a": ["resp/m"] }
        })),
        admin: Some("adm".into()),
        budget: Some("100".into()),
        env: vec![("KEY".into(), "k".into())],
        ..Default::default()
    })
    .await;
    let client = Client::new();
    let res = request(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", proxy.base),
        None,
        Some(&json!({
            "model": "a",
            "max_tokens": 32,
            "messages": [{ "role": "user", "content": "hello" }]
        })),
    )
    .await;
    assert_eq!(res.status, 502);
    let usage = usage_of(&client, &proxy).await;
    assert_eq!(usage["requests"], 1);
    assert!(
        usage["cost_usd"].as_f64().unwrap_or(0.) > 0.,
        "failure before headers was not charged"
    );
    assert_eq!(usage["budget_reserved_usd"], 0.0);
    proxy.close().await;
    upstream.close().await;
}

async fn ambiguous_stop_case(status: u16, wire: &'static str, stream: bool) {
    let upstream = MockServer::start(move |req, mut stream| async move {
        if req.path == "/v1/models" {
            let _ = send_json(&mut stream, 200, &json!({ "data": [] })).await;
            return;
        }
        if req.json["model"] == "backup" {
            let _ = send_json(&mut stream, 200, &chat_ok("ok", usage(10, 5))).await;
            return;
        }
        let _ = send_bytes(
            &mut stream,
            status,
            &[("content-type", "application/json"), ("retry-after", "1")],
            br#"{"error":{"message":"private upstream detail"}}"#,
        )
        .await;
    })
    .await;
    let providers: Vec<Value> = ["p", "q"]
        .into_iter()
        .map(|id| {
            json!({
                "id": id,
                "wire": wire,
                "base_url": format!("{}/v1", upstream.url),
                "api_key_env": "KEY",
                "pricing": { "input_per_million": 1, "output_per_million": 10 }
            })
        })
        .collect();
    let proxy = Proxy::start(ProxyOptions {
        config: Some(json!({
            "providers": providers,
            "aliases": { "a": ["p/primary", "q/backup"] }
        })),
        admin: Some("adm".into()),
        budget: Some("1".into()),
        max_attempts: Some("2".into()),
        env: vec![
            ("KEY".into(), "synthetic".into()),
            ("MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX".into(), "1".into()),
        ],
        ..Default::default()
    })
    .await;
    let client = Client::new();
    let chat = wire == "chat";
    let endpoint = if chat {
        "/v1/chat/completions"
    } else {
        "/v1/responses"
    };
    let prompt = if chat {
        json!({ "messages": [{ "role": "user", "content": "hello" }] })
    } else {
        json!({ "input": "hello" })
    };
    let mut body = json!({ "model": "a", "stream": stream });
    for (k, v) in prompt.as_object().unwrap() {
        body[k] = v.clone();
    }
    body[if chat {
        "max_tokens"
    } else {
        "max_output_tokens"
    }] = json!(32);
    let result = request(
        &client,
        "POST",
        &format!("{}{endpoint}", proxy.base),
        None,
        Some(&body),
    )
    .await;
    let accepted: Vec<_> = upstream
        .calls()
        .into_iter()
        .filter(|c| c.path == endpoint)
        .map(|c| {
            (
                c.method,
                c.path,
                c.json["model"].as_str().unwrap_or("").to_owned(),
                c.json["stream"] == true,
            )
        })
        .collect();
    assert_eq!(
        accepted,
        vec![(
            "POST".to_owned(),
            endpoint.to_owned(),
            "primary".to_owned(),
            stream
        )],
        "status={status} wire={wire} stream={stream}"
    );
    assert_eq!(result.status, status);
    assert_eq!(result.json["error"]["type"], "upstream_ambiguous");
    assert!(result.json["error"]["message"]
        .as_str()
        .unwrap_or("")
        .to_lowercase()
        .contains("reconcile"));
    assert!(!result.text.contains("private upstream detail"));
    assert!(result.headers.get("retry-after").is_none());
    let usage = usage_of(&client, &proxy).await;
    assert_eq!(usage["requests"], 1);
    assert_eq!(usage["by_provider"]["p"]["requests"], 1);
    assert_eq!(usage["by_alias"]["a"]["requests"], 1);
    let input = (prompt.to_string().encode_utf16().count() as u64)
        .div_ceil(4)
        .max(1);
    assert_eq!(usage["input_tokens"], input);
    assert_eq!(usage["output_tokens"], 32);
    let expected_cost = (input as f64 + 320.) / 1e6;
    let actual_cost = usage["cost_usd"].as_f64().unwrap();
    assert!(
        (actual_cost - expected_cost).abs() < 1e-12,
        "status={status} wire={wire} stream={stream} cost={actual_cost}"
    );
    assert_eq!(usage["budget_reserved_usd"], 0.0);
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn stop_on_ambiguous_5xx_opts_in_charges_estimate_once_without_replay() {
    for (status, wire, stream) in [
        (500, "chat", false),
        (502, "responses", false),
        (503, "chat", true),
        (504, "responses", true),
        (599, "chat", false),
    ] {
        ambiguous_stop_case(status, wire, stream).await;
    }
}

#[tokio::test]
async fn ambiguous_5xx_mode_preserves_retry_and_fallback() {
    for (mode, status) in [("0", 503_u16), ("1", 429_u16)] {
        let upstream = MockServer::start(move |req, mut stream| async move {
            if req.path == "/v1/models" {
                let _ = send_json(&mut stream, 200, &json!({ "data": [] })).await;
                return;
            }
            if req.json["model"] == "backup" {
                let _ = send_json(&mut stream, 200, &chat_ok("ok", usage(10, 5))).await;
                return;
            }
            let _ = send_bytes(&mut stream, status, &[], &[]).await;
        })
        .await;
        let proxy = Proxy::start(ProxyOptions {
            config: Some(json!({
                "providers": [{
                    "id": "p",
                    "base_url": format!("{}/v1", upstream.url),
                    "api_key_env": "KEY"
                }],
                "aliases": { "a": ["p/primary", "p/backup"] }
            })),
            max_attempts: Some("2".into()),
            env: vec![
                ("KEY".into(), "synthetic".into()),
                ("MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX".into(), mode.into()),
            ],
            ..Default::default()
        })
        .await;
        let client = Client::new();
        let result = request(
            &client,
            "POST",
            &format!("{}/v1/chat/completions", proxy.base),
            None,
            Some(&json!({
                "model": "a",
                "messages": [{ "role": "user", "content": "hello" }]
            })),
        )
        .await;
        let accepted: Vec<_> = upstream
            .calls()
            .into_iter()
            .filter(|c| c.path == "/v1/chat/completions")
            .map(|c| c.json["model"].as_str().unwrap_or("").to_owned())
            .collect();
        assert_eq!(
            accepted,
            vec!["primary", "primary", "backup"],
            "mode={mode} status={status}"
        );
        assert_eq!(result.status, 200);
        proxy.close().await;
        upstream.close().await;
    }
}

#[tokio::test]
async fn ambiguous_transport_failure_charges_estimate_without_retry_or_fallback() {
    let upstream = MockServer::start(|_req, stream| async move {
        // The request was received in full before the socket disappears, so this
        // is a post-connection transport failure rather than a connect error.
        drop(stream);
    })
    .await;
    let fallback = MockServer::start(|req, mut stream| async move {
        if req.path == "/v1/models" {
            let _ = send_json(&mut stream, 200, &json!({ "data": [] })).await;
            return;
        }
        let _ = send_json(&mut stream, 200, &chat_ok("fallback", usage(10, 5))).await;
    })
    .await;
    let proxy = Proxy::start(ProxyOptions {
        config: Some(json!({
            "providers": [
                {
                    "id": "p",
                    "base_url": format!("{}/v1", upstream.url),
                    "wire": "chat",
                    "api_key_env": "KEY",
                    "pricing": { "input_per_million": 1, "output_per_million": 10 }
                },
                {
                    "id": "q",
                    "base_url": format!("{}/v1", fallback.url),
                    "wire": "chat",
                    "api_key_env": "KEY",
                    "pricing": { "input_per_million": 1, "output_per_million": 10 }
                }
            ],
            "aliases": { "a": ["p/m", "q/m"] }
        })),
        admin: Some("adm".into()),
        budget: Some("100".into()),
        max_attempts: Some("3".into()),
        env: vec![("KEY".into(), "k".into())],
        ..Default::default()
    })
    .await;
    let client = Client::new();
    let res = request(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", proxy.base),
        None,
        Some(&json!({
            "model": "a",
            "max_tokens": 32,
            "messages": [{ "role": "user", "content": "hello" }]
        })),
    )
    .await;
    assert_eq!(res.status, 502);
    assert_eq!(
        upstream
            .calls()
            .iter()
            .filter(|c| c.path == "/v1/chat/completions")
            .count(),
        1
    );
    assert_eq!(
        fallback
            .calls()
            .iter()
            .filter(|c| c.path == "/v1/chat/completions")
            .count(),
        0
    );
    let usage = usage_of(&client, &proxy).await;
    assert_eq!(usage["requests"], 1);
    assert!(
        usage["cost_usd"].as_f64().unwrap_or(0.) > 0.,
        "ambiguous failure was not charged"
    );
    assert_eq!(usage["budget_reserved_usd"], 0.0);
    proxy.close().await;
    upstream.close().await;
    fallback.close().await;
}

#[tokio::test]
async fn pre_connection_failure_does_not_charge_and_allows_fallback() {
    let dead = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    let upstream = MockServer::start(|req, mut stream| async move {
        if req.path == "/v1/models" {
            let _ = send_json(&mut stream, 200, &json!({ "data": [] })).await;
            return;
        }
        let _ = send_json(&mut stream, 200, &chat_ok("ok", usage(10, 5))).await;
    })
    .await;
    let proxy = Proxy::start(ProxyOptions {
        config: Some(json!({
            "providers": [
                {
                    "id": "dead",
                    "base_url": format!("http://127.0.0.1:{dead_port}/v1"),
                    "wire": "chat",
                    "api_key_env": "KEY",
                    "pricing": { "input_per_million": 1, "output_per_million": 10 }
                },
                {
                    "id": "good",
                    "base_url": format!("{}/v1", upstream.url),
                    "wire": "chat",
                    "api_key_env": "KEY",
                    "pricing": { "input_per_million": 1, "output_per_million": 10 }
                }
            ],
            "aliases": { "a": ["dead/m", "good/m"] }
        })),
        admin: Some("adm".into()),
        budget: Some("100".into()),
        max_attempts: Some("1".into()),
        env: vec![("KEY".into(), "k".into())],
        ..Default::default()
    })
    .await;
    let client = Client::new();
    let res = request(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", proxy.base),
        None,
        Some(&json!({
            "model": "a",
            "messages": [{ "role": "user", "content": "hello" }]
        })),
    )
    .await;
    assert_eq!(res.status, 200);
    let usage = usage_of(&client, &proxy).await;
    assert_eq!(usage["requests"], 1);
    let actual = usage["cost_usd"].as_f64().unwrap();
    assert!((actual - 0.00006).abs() < 1e-8, "unexpected cost: {actual}");
    proxy.close().await;
    upstream.close().await;
}

#[tokio::test]
async fn sse_parser_accepts_crlf_terminators_in_translated_responses() {
    let upstream = MockServer::start(|req, mut stream| async move {
        if req.path == "/v1/models" {
            let _ = send_json(&mut stream, 200, &json!({ "data": [] })).await;
            return;
        }
        let events = [
            json!({ "type": "response.created", "response": { "id": "resp_1", "status": "in_progress", "output": [] } }),
            json!({ "type": "response.output_text.delta", "delta": "hello " }),
            json!({ "type": "response.output_text.delta", "delta": "world" }),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_1",
                    "status": "completed",
                    "output": [],
                    "usage": { "input_tokens": 12, "output_tokens": 7, "total_tokens": 19 }
                }
            }),
        ];
        let _ = send_sse_headers(&mut stream, 200).await;
        for event in events {
            let name = event["type"].as_str().unwrap();
            let frame = format!("event: {name}\r\ndata: {event}\r\n\r\n");
            let _ = send_chunk(&mut stream, &frame).await;
        }
        let _ = send_chunk(&mut stream, "data: [DONE]\r\n\r\n").await;
    })
    .await;
    let proxy = Proxy::start(ProxyOptions {
        config: Some(json!({
            "providers": [{
                "id": "resp",
                "base_url": format!("{}/v1", upstream.url),
                "wire": "responses",
                "api_key_env": "KEY"
            }],
            "aliases": { "a": ["resp/m"] }
        })),
        admin: Some("adm".into()),
        env: vec![("KEY".into(), "k".into())],
        ..Default::default()
    })
    .await;
    let client = Client::new();
    let body = json!({
        "model": "a",
        "messages": [{ "role": "user", "content": "hi" }]
    });
    let collected = request(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", proxy.base),
        None,
        Some(&body),
    )
    .await;
    assert_eq!(collected.status, 200);
    assert_eq!(
        collected.json["choices"][0]["message"]["content"],
        "hello world"
    );
    assert_eq!(collected.json["usage"]["prompt_tokens"], 12);
    assert_eq!(collected.json["usage"]["completion_tokens"], 7);
    let mut stream_body = body.clone();
    stream_body["stream"] = json!(true);
    let streamed = request(
        &client,
        "POST",
        &format!("{}/v1/chat/completions", proxy.base),
        None,
        Some(&stream_body),
    )
    .await;
    assert_eq!(streamed.status, 200);
    let mut text = String::new();
    for chunk in streamed.text.split("\n\n") {
        let data = chunk
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("\n");
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(&data) {
            text.push_str(
                value["choices"][0]["delta"]["content"]
                    .as_str()
                    .unwrap_or(""),
            );
        }
    }
    assert_eq!(text, "hello world");
    proxy.close().await;
    upstream.close().await;
}

#[test]
fn invalid_ambiguous_5xx_modes_fail_startup_without_echoing_the_value() {
    for mode in ["", "true", "fixture-secret"] {
        let (code, out, err) = startup_failure(
            json!({ "providers": [], "aliases": {} }),
            vec![("MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX".into(), mode.into())],
        );
        assert_eq!(code, Some(1), "mode={mode:?} stderr={err}");
        assert!(out.is_empty());
        assert_eq!(err, "Error: invalid MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX\n");
        if !mode.is_empty() {
            assert!(!err.contains(mode), "mode echoed: {err}");
        }
    }
}

#[test]
fn invalid_project_limits_fail_startup() {
    let token = "fixture-project";
    let admin = "fixture-admin";
    let fields: Vec<(&str, Vec<Value>)> = vec![
        ("budget_usd", vec![json!(-0.01)]),
        (
            "rate_limit_rpm",
            vec![json!(-1), json!(0), json!(0.0009), json!(1000000001.0)],
        ),
        (
            "max_concurrent",
            vec![json!(-1), json!(0), json!(1.5), json!(1000001.0)],
        ),
    ];
    for (field, bounds) in fields {
        let mut values = bounds;
        values.extend([Value::Null, json!(true), json!("fixture-secret")]);
        for value in values {
            let mut policy = serde_json::Map::new();
            policy.insert("token".into(), json!(token));
            policy.insert(field.into(), value.clone());
            let projects = json!({ "alpha": Value::Object(policy) }).to_string();
            let (code, out, err) = startup_failure(
                json!({ "providers": [], "aliases": {} }),
                vec![
                    ("MODEL_PROXY_ADMIN_TOKEN".into(), admin.into()),
                    ("MODEL_PROXY_PROJECTS".into(), projects),
                ],
            );
            assert_eq!(code, Some(1), "field={field} value={value} stderr={err}");
            assert!(out.is_empty());
            assert!(
                err.starts_with("Error: invalid project limit"),
                "field={field} value={value} stderr={err}"
            );
            assert!(!err.contains("fixture-secret"), "value echoed: {err}");
        }
    }
}
