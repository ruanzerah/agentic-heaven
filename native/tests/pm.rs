use infra_services::decode;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const TOKEN: &str = "pm_secret_token_123";

struct TempDir {
    path: PathBuf,
}
impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
fn chown_child(path: &Path) {
    if unsafe { libc::geteuid() } == 0 {
        let _ = std::os::unix::fs::chown(path, Some(10001), Some(10001));
    }
}

struct MockResponse {
    status: u16,
    body: String,
}
impl MockResponse {
    fn json(status: u16, v: Value) -> Self {
        Self {
            status,
            body: v.to_string(),
        }
    }
    fn empty(status: u16) -> Self {
        Self {
            status,
            body: String::new(),
        }
    }
}

struct MockServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}
impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &str, &HashMap<String, String>, Value) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = shutdown.clone();
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        handle_conn(stream, &*handler);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            shutdown,
            handle: Some(handle),
        }
    }
}
impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_conn<F>(mut stream: TcpStream, handler: &F)
where
    F: Fn(&str, &str, &HashMap<String, String>, Value) -> MockResponse,
{
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                data.extend_from_slice(&buf[..n]);
                if data.len() > (1 << 20) {
                    return;
                }
            }
        }
    };
    let head = String::from_utf8_lossy(&data[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let body_start = header_end + 4;
    while data.len() < body_start + content_len {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => data.extend_from_slice(&buf[..n]),
        }
    }
    let end = (body_start + content_len).min(data.len());
    let body_val = serde_json::from_slice(&data[body_start.min(end)..end]).unwrap_or(Value::Null);
    let resp = handler(method, path, &headers, body_val);
    let reason = match resp.status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Status",
    };
    let out = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        resp.status,
        reason,
        resp.body.len(),
        resp.body
    );
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.flush();
}

fn tool_ok(payload: Value) -> Value {
    json!({"content":[{"type":"text","text":payload.to_string()}],"structuredContent":payload,"isError":false})
}
fn tool_error(code: &str, message: &str) -> Value {
    json!({"content":[{"type":"text","text":json!({"code":code,"message":message}).to_string()}],"isError":true})
}
fn rpc_ok(id: Value, result: Value) -> MockResponse {
    MockResponse::json(200, json!({"jsonrpc":"2.0","id":id,"result":result}))
}

#[derive(Default)]
struct PmMcpOptions {
    chat: Vec<Value>,
    effective_profile: Option<Value>,
    action_errors: HashMap<String, (String, String)>,
    rpc_auth_error: bool,
}
fn default_tickets() -> Vec<Value> {
    vec![json!({
        "ticket_id":"T-0001","type":"feature","title":"Response 42",
        "description":"Must respond 42","acceptance_criteria":["responds 42"],
        "depends_on":[],"target_files":["server/src/app.cpp"],
        "difficulty":"normal","priority":"medium","status":"backlog",
        "assignee":null,"attempts":0
    })]
}
struct PmMcpState {
    project_id: String,
    effective_profile: Option<Value>,
    expected_token: String,
    chat: Vec<Value>,
    calls: Vec<(String, Value)>,
    post_args: Vec<Value>,
    mutation_args: Vec<Value>,
    select_model_args: Vec<Value>,
    next_chat_id: u64,
    unauthorized: bool,
    tickets: Vec<Value>,
    action_errors: HashMap<String, (String, String)>,
    rpc_auth_error: bool,
}
struct PmMcp {
    url: String,
    state: Arc<Mutex<PmMcpState>>,
    _server: MockServer,
}
fn start_pm_mcp(options: PmMcpOptions) -> PmMcp {
    let next_chat_id = options
        .chat
        .iter()
        .filter_map(|m| m["message_id"].as_u64())
        .max()
        .unwrap_or(0)
        + 1;
    let state = Arc::new(Mutex::new(PmMcpState {
        project_id: "default".into(),
        effective_profile: options.effective_profile,
        expected_token: TOKEN.into(),
        chat: options.chat,
        calls: vec![],
        post_args: vec![],
        mutation_args: vec![],
        select_model_args: vec![],
        next_chat_id,
        unauthorized: false,
        tickets: default_tickets(),
        action_errors: options.action_errors,
        rpc_auth_error: options.rpc_auth_error,
    }));
    let st = state.clone();
    let server = MockServer::start(move |method, _path, headers, body| {
        if method != "POST" {
            return MockResponse::empty(405);
        }
        let mut s = st.lock().unwrap();
        let auth = headers.get("authorization").cloned().unwrap_or_default();
        if auth != format!("Bearer {}", s.expected_token) {
            s.unauthorized = true;
            if s.rpc_auth_error {
                return MockResponse::json(
                    200,
                    json!({"jsonrpc":"2.0","id":null,"error":{
                        "code":-32001,"message":"invalid token",
                        "data":{"code":"unauthorized","message":"invalid token"}}}),
                );
            }
            return MockResponse::json(
                401,
                json!({"error":{"code":-32001,"message":"unauthorized"}}),
            );
        }
        let rpc_method = body["method"].as_str().unwrap_or("");
        if rpc_method == "notifications/initialized" {
            return MockResponse::empty(202);
        }
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        if rpc_method == "initialize" {
            return rpc_ok(
                id,
                json!({"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"mock"}}),
            );
        }
        if rpc_method != "tools/call" {
            return MockResponse::json(
                200,
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"method not found"}}),
            );
        }
        let name = body["params"]["name"].as_str().unwrap_or("").to_string();
        let args = body["params"]["arguments"].clone();
        s.calls.push((name.clone(), args.clone()));
        let result = match name.as_str() {
            "list_projects" => tool_ok(json!([{
                "project_id": s.project_id,
                "effective_profile": s.effective_profile
            }])),
            "read_chat" => {
                let since = args["since_id"].as_u64().unwrap_or(0);
                let list: Vec<Value> = s
                    .chat
                    .iter()
                    .filter(|m| m["message_id"].as_u64().unwrap_or(0) > since)
                    .cloned()
                    .collect();
                tool_ok(Value::Array(list))
            }
            "post_chat" => {
                s.post_args.push(args.clone());
                let existing = s
                    .chat
                    .iter()
                    .find(|m| {
                        args["request_id"].is_string()
                            && m["request_id"] == args["request_id"]
                            && m["sender"] == args["sender"]
                    })
                    .cloned();
                if let Some(reply) = existing {
                    tool_ok(reply)
                } else {
                    let message = json!({
                        "project_id": s.project_id,
                        "message_id": s.next_chat_id,
                        "sender": args["sender"],
                        "message": args["message"],
                        "created_at": "2026-12-19T00:00:00Z",
                        "request_id": args["request_id"]
                    });
                    s.next_chat_id += 1;
                    s.chat.push(message.clone());
                    tool_ok(message)
                }
            }
            "select_model" => {
                s.select_model_args.push(args.clone());
                let retry = args["failures"].as_u64().unwrap_or(0) > 0
                    || args["attempts"].as_u64().unwrap_or(0) > 1;
                let stage = if args["stage"].is_null() {
                    json!("plan")
                } else {
                    args["stage"].clone()
                };
                tool_ok(json!({
                    "project_id": s.project_id,
                    "role": args["role"],
                    "stage": stage,
                    "model_alias": "planner",
                    "effort": "high",
                    "rule_applied": if retry { "planner_retry" } else { "planner_baseline" },
                    "reason": "baseline"
                }))
            }
            "get_tickets" => tool_ok(Value::Array(s.tickets.clone())),
            "list_prs" | "list_approvals" | "list_validations" | "list_review_tasks"
            | "list_merge_queue" => tool_ok(json!([])),
            "list_files" => tool_ok(json!({
                "path": args["path"].as_str().unwrap_or(""),
                "entries": ["server/src/app.cpp", "README.md"]
            })),
            "read_file" => tool_ok(json!({
                "path": args["path"],
                "content": "int answer = 42;\n"
            })),
            "search_code" => tool_ok(json!({
                "matches": [{"path":"server/src/app.cpp","line":1,"text":"answer"}]
            })),
            "create_ticket" | "update_ticket" | "update_ticket_status" => {
                if let Some((code, msg)) = s.action_errors.get(&name).cloned() {
                    tool_error(&code, &msg)
                } else {
                    s.mutation_args.push(args.clone());
                    if name == "create_ticket" {
                        let mut ticket = serde_json::Map::new();
                        ticket.insert("project_id".into(), json!(s.project_id));
                        ticket.insert(
                            "ticket_id".into(),
                            json!(format!("T-{:04}", s.tickets.len() + 1)),
                        );
                        if let Some(payload) = args["payload"].as_object() {
                            for (k, v) in payload {
                                ticket.insert(k.clone(), v.clone());
                            }
                        }
                        let ticket = Value::Object(ticket);
                        s.tickets.push(ticket.clone());
                        tool_ok(ticket)
                    } else if name == "update_ticket" {
                        let idx = s
                            .tickets
                            .iter()
                            .position(|t| t["ticket_id"] == args["ticket_id"]);
                        let ticket = if let Some(i) = idx {
                            let t = &mut s.tickets[i];
                            if let (Some(changes), Some(obj)) =
                                (args["changes"].as_object(), t.as_object_mut())
                            {
                                for (k, v) in changes {
                                    obj.insert(k.clone(), v.clone());
                                }
                            }
                            t.clone()
                        } else {
                            let mut obj = serde_json::Map::new();
                            obj.insert("ticket_id".into(), args["ticket_id"].clone());
                            if let Some(changes) = args["changes"].as_object() {
                                for (k, v) in changes {
                                    obj.insert(k.clone(), v.clone());
                                }
                            }
                            Value::Object(obj)
                        };
                        tool_ok(ticket)
                    } else {
                        let idx = s
                            .tickets
                            .iter()
                            .position(|t| t["ticket_id"] == args["ticket_id"]);
                        let ticket = if let Some(i) = idx {
                            let t = &mut s.tickets[i];
                            if let Some(obj) = t.as_object_mut() {
                                obj.insert("status".into(), args["status"].clone());
                            }
                            t.clone()
                        } else {
                            json!({"ticket_id": args["ticket_id"], "status": args["status"]})
                        };
                        tool_ok(ticket)
                    }
                }
            }
            _ => tool_error("unknown_tool", &format!("unknown tool: {name}")),
        };
        rpc_ok(id, result)
    });
    PmMcp {
        url: format!("http://{}/mcp", server.addr),
        state,
        _server: server,
    }
}
#[allow(dead_code)]
enum ProxyReply {
    Content(String),
    Status(u16, String),
}
struct ProxyState {
    requests: Vec<Value>,
    auth_headers: Vec<String>,
}
struct MockProxy {
    base_url: String,
    state: Arc<Mutex<ProxyState>>,
    _server: MockServer,
}
fn start_proxy(responses: Vec<ProxyReply>, default_content: &str) -> MockProxy {
    let state = Arc::new(Mutex::new(ProxyState {
        requests: vec![],
        auth_headers: vec![],
    }));
    let st = state.clone();
    let responses = Arc::new(Mutex::new(responses));
    let default_content = default_content.to_string();
    let server = MockServer::start(move |method, path, headers, body| {
        let mut s = st.lock().unwrap();
        s.auth_headers
            .push(headers.get("authorization").cloned().unwrap_or_default());
        if method != "POST" || path != "/v1/chat/completions" {
            return MockResponse::json(404, json!({"error":{"message":"not found"}}));
        }
        s.requests.push(body);
        let next = {
            let mut q = responses.lock().unwrap();
            if q.is_empty() {
                ProxyReply::Content(default_content.clone())
            } else {
                q.remove(0)
            }
        };
        match next {
            ProxyReply::Content(c) => MockResponse::json(
                200,
                json!({"id":"chatcmpl-test","choices":[{"message":{"role":"assistant","content":c}}]}),
            ),
            ProxyReply::Status(code, msg) => {
                MockResponse::json(code, json!({"error":{"message":msg}}))
            }
        }
    });
    MockProxy {
        base_url: format!("http://{}/v1", server.addr),
        state,
        _server: server,
    }
}

fn set_env(env: &mut Vec<(String, String)>, key: &str, value: impl Into<String>) {
    let key = key.to_string();
    let value = value.into();
    if let Some(e) = env.iter_mut().find(|(k, _)| k == &key) {
        e.1 = value;
    } else {
        env.push((key, value));
    }
}

#[allow(dead_code)]
struct RunResult {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
}
fn run_binary(bin: &str, envs: &[(String, String)]) -> RunResult {
    let mut cmd = Command::new(bin);
    cmd.env_clear().env(
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    );
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let out_t = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        b
    });
    let err_t = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err.read_to_end(&mut b);
        b
    });
    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait().unwrap() {
            Some(s) => break Some(s),
            None if start.elapsed() >= Duration::from_secs(30) => {
                timed_out = true;
                let _ = child.kill();
                break child.wait().ok();
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    };
    let stdout = String::from_utf8_lossy(&out_t.join().unwrap()).to_string();
    let stderr = String::from_utf8_lossy(&err_t.join().unwrap()).to_string();
    RunResult {
        code: status.and_then(|s| s.code()),
        stdout,
        stderr,
        timed_out,
    }
}
fn run_pm(env: &[(String, String)]) -> RunResult {
    run_binary(env!("CARGO_BIN_EXE_pm"), env)
}

struct Fixture {
    work: TempDir,
    state_dir: TempDir,
    mcp: PmMcp,
    proxy: MockProxy,
}
impl Fixture {
    fn work_path(&self) -> &Path {
        &self.work.path
    }
    fn state_path(&self) -> &Path {
        &self.state_dir.path
    }
}
fn setup(options: PmMcpOptions, proxy_replies: Vec<ProxyReply>, default_content: &str) -> Fixture {
    let work = TempDir::new("pm-test");
    chown_child(&work.path);
    let state_dir = TempDir::new("pm-state");
    let mcp = start_pm_mcp(options);
    let proxy = start_proxy(proxy_replies, default_content);
    Fixture {
        work,
        state_dir,
        mcp,
        proxy,
    }
}
fn base_env(ctx: &Fixture) -> Vec<(String, String)> {
    let mut env = Vec::new();
    set_env(&mut env, "ORCHESTRATOR_MCP_URL", ctx.mcp.url.clone());
    set_env(&mut env, "PM_TOKEN", TOKEN);
    set_env(&mut env, "PM_PROJECT_ID", "default");
    set_env(&mut env, "PM_AGENT_ID", "pm-agent");
    set_env(&mut env, "MODEL_PROXY_URL", ctx.proxy.base_url.clone());
    set_env(
        &mut env,
        "PM_WORK_DIR",
        ctx.work_path().display().to_string(),
    );
    set_env(
        &mut env,
        "PM_STATE_DIR",
        ctx.state_path().display().to_string(),
    );
    set_env(&mut env, "PM_ONCE", "1");
    set_env(&mut env, "PM_POLL_MS", "50");
    set_env(&mut env, "PM_LOG_LEVEL", "info");
    env
}

fn write_child_fixture(work: &Path, content: &str) -> PathBuf {
    let request = work.join("child-request.json");
    let envfile = work.join("child-env.txt");
    let uid = work.join("child-uid.txt");
    let gid = work.join("child-gid.txt");
    let response = work.join("child-response.json");
    fs::write(&response, json!({"ok":true,"content":content}).to_string()).unwrap();
    let fixture = work.join("fixture-child.sh");
    let script = format!(
        "#!/bin/sh\ncat > \"{}\"\nenv > \"{}\"\nid -u > \"{}\"\nid -g > \"{}\"\ncat \"{}\"\n",
        request.display(),
        envfile.display(),
        uid.display(),
        gid.display(),
        response.display()
    );
    fs::write(&fixture, script).unwrap();
    fs::set_permissions(&fixture, fs::Permissions::from_mode(0o755)).unwrap();
    fixture
}
fn parse_env_file(path: &Path) -> BTreeMap<String, String> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn owner_message(id: u64, sender: &str, message: &str) -> Value {
    json!({"project_id":"default","message_id":id,"sender":sender,"message":message,"created_at":"2026-12-19T00:00:00Z"})
}
fn reply_content(reply: &str, actions: Vec<Value>) -> String {
    json!({"reply":reply,"actions":actions}).to_string()
}
fn read_file_action(path: &str) -> Value {
    json!({"tool":"read_file","arguments":{"path":path}})
}
fn create_ticket_action(title: &str) -> Value {
    json!({"tool":"create_ticket","arguments":{"payload":{"type":"feature","title":title,"description":"x","acceptance_criteria":["x"],"depends_on":[]}}})
}
fn read_state(ctx: &Fixture) -> Value {
    let raw = fs::read_to_string(ctx.state_path().join("pm-state.json")).unwrap();
    serde_json::from_str(&raw).unwrap()
}
fn write_state(ctx: &Fixture, state: &Value) {
    fs::write(ctx.state_path().join("pm-state.json"), state.to_string()).unwrap();
}

#[test]
fn config_requires_pm_token_and_validates_ids() {
    let ctx = setup(
        PmMcpOptions::default(),
        vec![],
        &reply_content("planned", vec![]),
    );
    let mut env = base_env(&ctx);
    env.retain(|(k, _)| k != "PM_TOKEN");
    set_env(&mut env, "ORCHESTRATOR_TOKEN", "orch_secret_token_999");
    let run = run_pm(&env);
    assert_ne!(run.code, Some(0));
    assert!(run.stderr.contains("pm failed"), "{}", run.stderr);
    assert!(!run.stderr.contains("orch_secret_token_999"));
    assert!(!ctx.mcp.state.lock().unwrap().unauthorized);
    assert_eq!(ctx.proxy.state.lock().unwrap().requests.len(), 0);

    let mut env2 = base_env(&ctx);
    set_env(&mut env2, "PM_PROJECT_ID", "../etc");
    let run2 = run_pm(&env2);
    assert_ne!(run2.code, Some(0));
    assert!(run2.stderr.contains("pm failed"), "{}", run2.stderr);
    assert_eq!(ctx.proxy.state.lock().unwrap().requests.len(), 0);

    let chat = vec![owner_message(1, "owner", "hello")];
    let ctx3 = setup(
        PmMcpOptions {
            chat,
            ..Default::default()
        },
        vec![],
        &reply_content("planned", vec![]),
    );
    let mut env3 = base_env(&ctx3);
    set_env(&mut env3, "PM_AGENT_ID", "bad agent");
    let run3 = run_pm(&env3);
    assert_ne!(run3.code, Some(0));
    assert!(run3.stderr.contains("pm failed"), "{}", run3.stderr);
    assert_eq!(ctx3.proxy.state.lock().unwrap().requests.len(), 0);
    assert_eq!(ctx3.mcp.state.lock().unwrap().post_args.len(), 0);

    assert_eq!(
        infra_services::id("bad agent".to_string())
            .unwrap_err()
            .to_string(),
        "invalid id"
    );
    assert!(infra_services::id("pm-agent".to_string()).is_ok());
    assert!(infra_services::id("../etc".to_string()).is_err());
}

#[test]
fn auth_error_classification() {
    assert!(
        decode(json!({"error":{"code":-32001,"message":"invalid token"}}))
            .unwrap_err()
            .auth()
    );
    assert!(
        !decode(json!({"error":{"code":-32603,"message":"internal"}}))
            .unwrap_err()
            .auth()
    );
    for code in ["forbidden", "cross_project", "unauthorized"] {
        let v = json!({"result":{"isError":true,"content":[{"text":json!({"code":code,"message":"x"}).to_string()}]}});
        assert!(decode(v).unwrap_err().auth(), "{code} should be auth");
    }
    for code in ["profile_forbidden", "invalid_state"] {
        let v = json!({"result":{"isError":true,"content":[{"text":json!({"code":code,"message":"x"}).to_string()}]}});
        assert!(!decode(v).unwrap_err().auth(), "{code} should not be auth");
    }
}

#[test]
fn proxy_url_is_normalized_and_credentials_are_rejected() {
    let ctx = setup(
        PmMcpOptions {
            chat: vec![owner_message(1, "owner", "hello")],
            ..Default::default()
        },
        vec![],
        &reply_content("planned", vec![]),
    );
    let mut env = base_env(&ctx);
    let base = ctx.proxy.base_url.trim_end_matches("/v1").to_string();
    set_env(&mut env, "MODEL_PROXY_URL", base);
    let run = run_pm(&env);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(ctx.proxy.state.lock().unwrap().requests.len(), 1);
    assert_eq!(ctx.mcp.state.lock().unwrap().post_args.len(), 1);
    drop(ctx);

    let ctx2 = setup(
        PmMcpOptions {
            chat: vec![owner_message(1, "owner", "hello")],
            ..Default::default()
        },
        vec![],
        &reply_content("planned", vec![]),
    );
    let mut env2 = base_env(&ctx2);
    let cred = ctx2
        .proxy
        .base_url
        .replacen("http://", "http://user:pass@", 1);
    set_env(&mut env2, "MODEL_PROXY_URL", cred);
    set_env(&mut env2, "PM_MAX_ATTEMPTS", "1");
    let run2 = run_pm(&env2);
    assert_eq!(run2.code, Some(0), "{}", run2.stderr);
    assert_eq!(ctx2.proxy.state.lock().unwrap().requests.len(), 0);
    let mcp2 = ctx2.mcp.state.lock().unwrap();
    assert_eq!(mcp2.post_args.len(), 1);
    assert_eq!(mcp2.post_args[0]["request_id"], "pm:1:failure");
    assert!(!run2.stderr.contains("user:pass"));
}

#[test]
fn pm_uses_approved_profile_prompt_and_falls_back_without_profile() {
    let ctx = setup(
        PmMcpOptions {
            chat: vec![owner_message(1, "owner", "Create a ticket")],
            effective_profile: Some(
                json!({"profile_id":"custom","prompts":{"pm":"Approved PM role prompt."}}),
            ),
            ..Default::default()
        },
        vec![],
        &reply_content("planned", vec![]),
    );
    let run = run_pm(&base_env(&ctx));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let system = {
        let proxy = ctx.proxy.state.lock().unwrap();
        proxy.requests[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "system")
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(system.starts_with("Approved PM role prompt."), "{system}");
    assert!(system.to_lowercase().contains("untrusted data"));
    assert!(!system.contains("Sample Project"));
    drop(ctx);

    let ctx2 = setup(
        PmMcpOptions {
            chat: vec![owner_message(1, "owner", "Create a ticket")],
            ..Default::default()
        },
        vec![],
        &reply_content("planned", vec![]),
    );
    let run2 = run_pm(&base_env(&ctx2));
    assert_eq!(run2.code, Some(0), "{}", run2.stderr);
    let system2 = {
        let proxy = ctx2.proxy.state.lock().unwrap();
        proxy.requests[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "system")
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(system2.contains("PM/Brainstormer for a software project"));
}

#[test]
fn owner_message_triggers_turn_with_context_read_file_and_final_reply() {
    let ctx = setup(
        PmMcpOptions {
            chat: vec![owner_message(1, "owner", "Create a ticket to respond 42")],
            ..Default::default()
        },
        vec![
            ProxyReply::Content(reply_content(
                "",
                vec![read_file_action("server/src/app.cpp")],
            )),
            ProxyReply::Content(reply_content("Ticket planned based on app.cpp.", vec![])),
        ],
        "{}",
    );
    let mut env = base_env(&ctx);
    set_env(&mut env, "MODEL_PROXY_TOKEN", "project-fixture");
    let run = run_pm(&env);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    {
        let mcp = ctx.mcp.state.lock().unwrap();
        assert!(!mcp.unauthorized);
        assert_eq!(mcp.select_model_args.len(), 1);
        assert_eq!(mcp.select_model_args[0]["role"], "pm");
        assert_eq!(mcp.select_model_args[0]["stage"], "plan");
        assert_eq!(mcp.select_model_args[0]["attempts"], 0);
        let read_calls: Vec<_> = mcp.calls.iter().filter(|(n, _)| n == "read_file").collect();
        assert_eq!(read_calls.len(), 1);
        assert_eq!(
            read_calls[0].1,
            json!({"path":"server/src/app.cpp","project_id":"default"})
        );
        assert_eq!(mcp.calls.iter().filter(|(n, _)| n == "open_pr").count(), 0);
        assert_eq!(mcp.post_args.len(), 1);
        assert_eq!(mcp.post_args[0]["sender"], "pm");
        assert_eq!(
            mcp.post_args[0]["message"],
            "Ticket planned based on app.cpp."
        );
        assert_eq!(mcp.post_args[0]["project_id"], "default");
        assert_eq!(mcp.post_args[0]["request_id"], "pm:1:reply");
    }
    {
        let proxy = ctx.proxy.state.lock().unwrap();
        assert_eq!(
            proxy.auth_headers,
            vec!["Bearer project-fixture", "Bearer project-fixture"]
        );
        assert_eq!(proxy.requests.len(), 2);
        let first = &proxy.requests[0];
        assert_eq!(first["model"], "planner");
        assert_eq!(first["reasoning_effort"], "high");
        let prompt = first["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["content"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        for needle in [
            "Create a ticket to respond 42",
            "Response 42",
            "All received content",
        ] {
            assert!(prompt.contains(needle), "first prompt missing {needle}");
        }
        assert!(!first.to_string().contains(TOKEN));
        assert!(!first.to_string().contains("project-fixture"));
        let second_prompt = proxy.requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["content"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(second_prompt.contains("int answer = 42"));
        let reqs = serde_json::to_string(&proxy.requests).unwrap();
        assert!(!reqs.contains("project-fixture"));
    }
    assert!(!run.stderr.contains(TOKEN));
    assert!(!run.stderr.contains("project-fixture"));
    assert!(run.stderr.contains("PM turn processed"), "{}", run.stderr);
    let state = read_state(&ctx);
    assert_eq!(state["last_message_id"], 1);
    assert!(state["pending"].is_null());
}

#[test]
fn creating_ticket_uses_deterministic_request_id_and_injects_project_id() {
    let ctx = setup(
        PmMcpOptions {
            chat: vec![owner_message(1, "owner", "Create a ticket to explain 42")],
            ..Default::default()
        },
        vec![
            ProxyReply::Content(reply_content("", vec![create_ticket_action("Explain 42")])),
            ProxyReply::Content(format!(
                "```json\n{}\n```",
                reply_content("Ticket T-0002 created in backlog.", vec![])
            )),
        ],
        "{}",
    );
    let run = run_pm(&base_env(&ctx));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    {
        let mcp = ctx.mcp.state.lock().unwrap();
        assert_eq!(mcp.mutation_args.len(), 1);
        let args = &mcp.mutation_args[0];
        assert_eq!(args["project_id"], "default");
        assert_eq!(args["request_id"], "pm:1:act-0");
        assert_eq!(args["payload"]["title"], "Explain 42");
        assert_eq!(mcp.post_args.len(), 1);
        assert_eq!(
            mcp.post_args[0]["message"],
            "Ticket T-0002 created in backlog."
        );
        assert_eq!(mcp.post_args[0]["request_id"], "pm:1:reply");
    }
    let second_prompt = {
        let proxy = ctx.proxy.state.lock().unwrap();
        proxy.requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["content"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(second_prompt.contains("T-0002"));
}

fn run_action_error_case(
    code: &str,
    message: &str,
    expected_reply: &str,
    expected_second_needle: &str,
) {
    let mut action_errors = HashMap::new();
    action_errors.insert(
        "create_ticket".to_string(),
        (code.to_string(), message.to_string()),
    );
    let ctx = setup(
        PmMcpOptions {
            chat: vec![owner_message(1, "owner", "Create a ticket to respond 42")],
            action_errors,
            ..Default::default()
        },
        vec![
            ProxyReply::Content(reply_content("", vec![create_ticket_action("x")])),
            ProxyReply::Content(reply_content(expected_reply, vec![])),
        ],
        "{}",
    );
    let run = run_pm(&base_env(&ctx));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let mcp = ctx.mcp.state.lock().unwrap();
    assert_eq!(mcp.post_args.len(), 1);
    assert_eq!(mcp.post_args[0]["message"], expected_reply);
    drop(mcp);
    let second_prompt = {
        let proxy = ctx.proxy.state.lock().unwrap();
        proxy.requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["content"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(
        second_prompt.contains(expected_second_needle),
        "{second_prompt}"
    );
}

#[test]
fn invalid_state_in_action_is_returned_to_model_without_failing_turn() {
    run_action_error_case(
        "invalid_state",
        "manual gate requires operator",
        "I could not create it: manual mode requires owner approval.",
        "invalid_state",
    );
    // The message from the tool error is also returned to the model.
    let mut action_errors = HashMap::new();
    action_errors.insert(
        "create_ticket".to_string(),
        (
            "invalid_state".to_string(),
            "manual gate requires operator".to_string(),
        ),
    );
    let ctx = setup(
        PmMcpOptions {
            chat: vec![owner_message(1, "owner", "Create a ticket to respond 42")],
            action_errors,
            ..Default::default()
        },
        vec![
            ProxyReply::Content(reply_content("", vec![create_ticket_action("x")])),
            ProxyReply::Content(reply_content("manual mode requires owner approval", vec![])),
        ],
        "{}",
    );
    let run = run_pm(&base_env(&ctx));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let prompt = {
        let proxy = ctx.proxy.state.lock().unwrap();
        proxy.requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["content"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(prompt.contains("manual gate requires operator"));
}

#[test]
fn validation_error_in_action_is_returned_to_model_without_failing_turn() {
    run_action_error_case(
        "validation_error",
        "invalid payload",
        "I could not create the ticket: invalid payload.",
        "validation_error",
    );
}

#[test]
fn scope_forbidden_in_action_is_fatal() {
    let mut action_errors = HashMap::new();
    action_errors.insert(
        "create_ticket".to_string(),
        (
            "forbidden".to_string(),
            "tool not allowed for pm role".to_string(),
        ),
    );
    let ctx = setup(
        PmMcpOptions {
            chat: vec![owner_message(1, "owner", "Create a ticket to respond 42")],
            action_errors,
            ..Default::default()
        },
        vec![ProxyReply::Content(reply_content(
            "",
            vec![create_ticket_action("x")],
        ))],
        "{}",
    );
    let run = run_pm(&base_env(&ctx));
    assert_ne!(run.code, Some(0));
    assert_eq!(ctx.mcp.state.lock().unwrap().post_args.len(), 0);
    assert!(run.stderr.contains("pm failed"), "{}", run.stderr);
    assert!(!run.stderr.contains(TOKEN));
}

#[test]
fn invalid_json_exhausts_attempts_escalates_planner_retry_and_posts_failure() {
    let ctx = setup(
        PmMcpOptions {
            chat: vec![owner_message(1, "owner", "Create a ticket to respond 42")],
            ..Default::default()
        },
        vec![
            ProxyReply::Content("not json".into()),
            ProxyReply::Content("also not json".into()),
        ],
        "{}",
    );
    let mut env = base_env(&ctx);
    set_env(&mut env, "PM_MAX_ATTEMPTS", "2");
    let run = run_pm(&env);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(ctx.proxy.state.lock().unwrap().requests.len(), 2);
    let mcp = ctx.mcp.state.lock().unwrap();
    assert_eq!(mcp.select_model_args.len(), 2);
    assert_eq!(mcp.select_model_args[1]["attempts"], 1);
    assert_eq!(mcp.select_model_args[1]["failures"], 1);
    assert_eq!(mcp.post_args.len(), 1);
    assert_eq!(mcp.post_args[0]["request_id"], "pm:1:failure");
    assert!(mcp.post_args[0]["message"]
        .as_str()
        .unwrap()
        .contains("I could not process"));
    assert!(!run.stderr.contains(TOKEN));
    drop(mcp);
    let state = read_state(&ctx);
    assert_eq!(state["last_message_id"], 1);
    assert!(state["pending"].is_null());
}

#[test]
fn resumes_pending_turn_from_disk_without_reprocessing_old_message() {
    let ctx = setup(
        PmMcpOptions {
            chat: vec![owner_message(7, "owner", "continue")],
            ..Default::default()
        },
        vec![],
        &reply_content("Turn resumed.", vec![]),
    );
    let pending = json!({
        "kind":"owner_chat","message_id":7,
        "owner_message":{"message_id":7,"sender":"owner","message":"continue","created_at":"2026-12-19T00:00:00Z"},
        "messages":[
            {"role":"system","content":"You are the PM."},
            {"role":"user","content":"PENDING CONTEXT"}
        ],
        "round":1,"action_seq":2,"attempts":0,
        "model_decision":{"role":"pm","stage":"plan","model_alias":"planner","effort":"high"}
    });
    write_state(
        &ctx,
        &json!({"version":1,"last_message_id":6,"pending":pending}),
    );
    let run = run_pm(&base_env(&ctx));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    {
        let mcp = ctx.mcp.state.lock().unwrap();
        assert_eq!(
            mcp.calls.iter().filter(|(n, _)| n == "read_chat").count(),
            0
        );
        assert_eq!(mcp.select_model_args.len(), 0);
        assert_eq!(mcp.post_args.len(), 1);
        assert_eq!(mcp.post_args[0]["request_id"], "pm:7:reply");
        assert_eq!(mcp.post_args[0]["message"], "Turn resumed.");
    }
    assert_eq!(ctx.proxy.state.lock().unwrap().requests.len(), 1);
    let state = read_state(&ctx);
    assert_eq!(state["last_message_id"], 7);
    assert!(state["pending"].is_null());
}

#[test]
fn resumes_persisted_actions_without_recalling_model_and_keeps_arguments_and_request_id() {
    let ctx = setup(
        PmMcpOptions {
            chat: vec![owner_message(7, "owner", "continue")],
            ..Default::default()
        },
        vec![],
        &reply_content("Actions resumed.", vec![]),
    );
    let pending = json!({
        "kind":"owner_chat","message_id":7,
        "owner_message":{"message_id":7,"sender":"owner","message":"continue","created_at":"2026-12-19T00:00:00Z"},
        "messages":[
            {"role":"system","content":"You are the PM."},
            {"role":"user","content":"PENDING CONTEXT"}
        ],
        "round":0,"action_seq":0,"attempts":0,
        "model_decision":{"role":"pm","stage":"plan","model_alias":"planner","effort":"high"},
        "staged_reply":null,
        "staged_actions":[
            {"tool":"update_ticket","arguments":{"ticket_id":"T-0001","changes":{"title":"Original title"}}},
            {"tool":"create_ticket","arguments":{"payload":{
                "type":"feature","title":"Original ticket","description":"d",
                "acceptance_criteria":["ok"],"depends_on":[]
            }}}
        ]
    });
    write_state(
        &ctx,
        &json!({"version":1,"last_message_id":6,"pending":pending}),
    );
    let run = run_pm(&base_env(&ctx));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    {
        let mcp = ctx.mcp.state.lock().unwrap();
        assert_eq!(mcp.mutation_args.len(), 2);
        assert_eq!(mcp.mutation_args[0]["request_id"], "pm:7:act-0");
        assert_eq!(mcp.mutation_args[0]["changes"]["title"], "Original title");
        assert_eq!(mcp.mutation_args[1]["request_id"], "pm:7:act-1");
        assert_eq!(mcp.mutation_args[1]["payload"]["title"], "Original ticket");
        assert_eq!(mcp.post_args.len(), 1);
        assert_eq!(mcp.post_args[0]["request_id"], "pm:7:reply");
        assert_eq!(mcp.post_args[0]["message"], "Actions resumed.");
    }
    let proxy = ctx.proxy.state.lock().unwrap();
    assert_eq!(
        proxy.requests.len(),
        1,
        "model should not be called before actions"
    );
    let prompt = proxy.requests[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["content"].as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(prompt.contains("T-0001"));
}

#[test]
fn resumes_persisted_reply_without_recalling_model() {
    let ctx = setup(
        PmMcpOptions {
            chat: vec![owner_message(7, "owner", "continue")],
            ..Default::default()
        },
        vec![],
        "{}",
    );
    let pending = json!({
        "kind":"owner_chat","message_id":7,
        "owner_message":{"message_id":7,"sender":"owner","message":"continue","created_at":"2026-12-19T00:00:00Z"},
        "messages":[
            {"role":"system","content":"You are the PM."},
            {"role":"user","content":"PENDING CONTEXT"}
        ],
        "round":1,"action_seq":1,"attempts":0,
        "model_decision":{"role":"pm","stage":"plan","model_alias":"planner","effort":"high"},
        "staged_actions":[],
        "staged_reply":"Reply persisted before crash."
    });
    write_state(
        &ctx,
        &json!({"version":1,"last_message_id":6,"pending":pending}),
    );
    let run = run_pm(&base_env(&ctx));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(ctx.proxy.state.lock().unwrap().requests.len(), 0);
    let mcp = ctx.mcp.state.lock().unwrap();
    assert_eq!(mcp.post_args.len(), 1);
    assert_eq!(mcp.post_args[0]["request_id"], "pm:7:reply");
    assert_eq!(mcp.post_args[0]["message"], "Reply persisted before crash.");
}

#[test]
fn advances_cursor_when_there_is_no_owner_message() {
    let ctx = setup(
        PmMcpOptions {
            chat: vec![owner_message(2, "worker-1", "status")],
            ..Default::default()
        },
        vec![],
        "{}",
    );
    let run = run_pm(&base_env(&ctx));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let mcp = ctx.mcp.state.lock().unwrap();
    assert_eq!(
        mcp.calls.iter().filter(|(n, _)| n == "read_chat").count(),
        1
    );
    assert_eq!(mcp.post_args.len(), 0);
    drop(mcp);
    assert_eq!(ctx.proxy.state.lock().unwrap().requests.len(), 0);
    let state = read_state(&ctx);
    assert_eq!(state["last_message_id"], 2);
}

#[test]
fn child_runs_with_sanitized_environment_and_without_supervisor_secrets() {
    let ctx = setup(
        PmMcpOptions {
            chat: vec![owner_message(1, "owner", "Create a ticket to respond 42")],
            ..Default::default()
        },
        vec![],
        &reply_content("ok", vec![]),
    );
    let fixture = write_child_fixture(ctx.work_path(), &reply_content("ok", vec![]));
    let mut env = base_env(&ctx);
    set_env(&mut env, "PM_CHILD_ENTRY", fixture.display().to_string());
    let other_secrets = [
        ("ORCHESTRATOR_TOKEN", "orch_secret_token_999"),
        ("MODEL_PROXY_ADMIN_TOKEN", "admin_secret_888"),
        ("GITHUB_APP_PRIVATE_KEY", "gh_secret_777"),
        ("OPENAI_API_KEY", "provider_secret_666"),
        ("OWNER_TOKEN", "owner_secret_555"),
    ];
    for (k, v) in other_secrets {
        set_env(&mut env, k, v);
    }
    let run = run_pm(&env);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let work = ctx.work_path();
    let report_env = parse_env_file(&work.join("child-env.txt"));
    let keys: Vec<String> = report_env
        .keys()
        .filter(|k| !matches!(k.as_str(), "PWD" | "SHLVL" | "_"))
        .cloned()
        .collect();
    assert_eq!(
        keys,
        vec![
            "HOME",
            "LANG",
            "LC_ALL",
            "MODEL_PROXY_URL",
            "NODE_ENV",
            "PATH",
            "TMPDIR"
        ]
    );
    let root = unsafe { libc::geteuid() } == 0;
    let uid: u32 = fs::read_to_string(work.join("child-uid.txt"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let gid: u32 = fs::read_to_string(work.join("child-gid.txt"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        uid,
        if root {
            10001
        } else {
            unsafe { libc::getuid() }
        }
    );
    assert_eq!(
        gid,
        if root {
            10001
        } else {
            unsafe { libc::getgid() }
        }
    );
    assert_eq!(report_env["MODEL_PROXY_URL"], ctx.proxy.base_url);
    assert_eq!(report_env["HOME"], work.display().to_string());
    let request_text = fs::read_to_string(work.join("child-request.json")).unwrap();
    let env_text = serde_json::to_string(&report_env).unwrap();
    for secret in [
        TOKEN,
        "orch_secret_token_999",
        "admin_secret_888",
        "gh_secret_777",
        "provider_secret_666",
        "owner_secret_555",
    ] {
        assert!(!env_text.contains(secret), "secret in child env");
        assert!(!request_text.contains(secret), "secret in child request");
        assert!(!run.stderr.contains(secret), "secret in log");
    }
    assert_eq!(ctx.mcp.state.lock().unwrap().post_args.len(), 1);
}

#[test]
fn invalid_token_401_fails_fast_with_exit_nonzero() {
    let ctx = setup(PmMcpOptions::default(), vec![], "{}");
    let mut env = base_env(&ctx);
    set_env(&mut env, "PM_TOKEN", "token_errado");
    let run = run_pm(&env);
    assert_ne!(run.code, Some(0));
    assert!(ctx.mcp.state.lock().unwrap().unauthorized);
    assert!(run.stderr.contains("pm failed"), "{}", run.stderr);
    assert!(!run.stderr.contains("token_errado"));
}

#[test]
fn invalid_token_via_jsonrpc_minus_32001_fails_fast() {
    let ctx = setup(
        PmMcpOptions {
            rpc_auth_error: true,
            ..Default::default()
        },
        vec![],
        "{}",
    );
    let mut env = base_env(&ctx);
    set_env(&mut env, "PM_TOKEN", "token_errado_rpc");
    let run = run_pm(&env);
    assert_ne!(run.code, Some(0));
    assert!(ctx.mcp.state.lock().unwrap().unauthorized);
    assert!(run.stderr.contains("pm failed"), "{}", run.stderr);
    assert!(!run.stderr.contains("token_errado_rpc"));
}

#[test]
fn mcp_client_prefers_content_text_for_lists_wrapped_in_structured_content() {
    let wrapped = json!({
        "result": {
            "content":[{"type":"text","text":json!([{"message_id":1,"sender":"owner"}]).to_string()}],
            "structuredContent":{"result":[{"message_id":1,"sender":"owner"}]},
            "isError":false
        }
    });
    let messages = decode(wrapped).unwrap();
    assert!(messages.is_array());
    assert_eq!(messages[0]["sender"], "owner");
}

#[test]
fn invalid_pm_model_responses_fail_closed_after_attempts() {
    let cases: Vec<(String, Option<(&str, &str)>)> = vec![
        (json!({"reply":"","actions":[]}).to_string(), None),
        (
            json!({"reply":"x","actions":[],"extra":"y"}).to_string(),
            None,
        ),
        (
            json!({"reply":"x","actions":[{"tool":"open_pr","arguments":{}}]}).to_string(),
            None,
        ),
        (
            json!({"reply":"x","actions":[{"tool":"read_file","arguments":{},"x":1}]}).to_string(),
            None,
        ),
        (
            json!({"reply":"x","actions":[{"tool":"read_file"},{"tool":"read_file"}]}).to_string(),
            Some(("PM_MAX_ACTIONS_PER_ROUND", "1")),
        ),
        (json!({"reply":"\u{0000}"}).to_string(), None),
    ];
    for (content, extra) in cases {
        let ctx = setup(
            PmMcpOptions {
                chat: vec![owner_message(1, "owner", "hello")],
                ..Default::default()
            },
            vec![ProxyReply::Content(content)],
            "{}",
        );
        let mut env = base_env(&ctx);
        set_env(&mut env, "PM_MAX_ATTEMPTS", "1");
        if let Some((k, v)) = extra {
            set_env(&mut env, k, v);
        }
        let run = run_pm(&env);
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        let mcp = ctx.mcp.state.lock().unwrap();
        assert_eq!(mcp.mutation_args.len(), 0);
        assert_eq!(mcp.post_args.len(), 1);
        assert_eq!(mcp.post_args[0]["request_id"], "pm:1:failure");
        assert!(!run.stderr.contains(TOKEN));
    }
}
