use infra_services::{decode, review};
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

const TOKEN: &str = "rev_secret_token_123";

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

struct ReviewerMcpState {
    project_id: String,
    expected_token: String,
    claims: Vec<Value>,
    review_error: Option<(String, String)>,
    release_error: Option<(String, String)>,
    calls: Vec<(String, Value)>,
    review_args: Vec<Value>,
    release_args: Vec<Value>,
    auth_headers: Vec<String>,
    unauthorized: bool,
}
struct ReviewerMcp {
    url: String,
    state: Arc<Mutex<ReviewerMcpState>>,
    _server: MockServer,
}
fn start_reviewer_mcp(
    claims: Vec<Value>,
    review_error: Option<(&str, &str)>,
    release_error: Option<(&str, &str)>,
) -> ReviewerMcp {
    let state = Arc::new(Mutex::new(ReviewerMcpState {
        project_id: "default".into(),
        expected_token: TOKEN.into(),
        claims,
        review_error: review_error.map(|(a, b)| (a.into(), b.into())),
        release_error: release_error.map(|(a, b)| (a.into(), b.into())),
        calls: vec![],
        review_args: vec![],
        release_args: vec![],
        auth_headers: vec![],
        unauthorized: false,
    }));
    let st = state.clone();
    let server = MockServer::start(move |method, _path, headers, body| {
        if method != "POST" {
            return MockResponse::empty(405);
        }
        let mut s = st.lock().unwrap();
        let auth = headers.get("authorization").cloned().unwrap_or_default();
        s.auth_headers.push(auth.clone());
        if auth != format!("Bearer {}", s.expected_token) {
            s.unauthorized = true;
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
            "claim_review" => {
                if s.claims.is_empty() {
                    tool_ok(json!({"project_id":s.project_id,"claimed":false,"task":null}))
                } else {
                    tool_ok(s.claims.remove(0))
                }
            }
            "review_pr" => {
                s.review_args.push(args.clone());
                if let Some((code, msg)) = s.review_error.clone() {
                    tool_error(&code, &msg)
                } else {
                    tool_ok(
                        json!({"review_id":1,"pr_id":args["pr_id"],"reviewer_id":args["reviewer_id"],"decision":args["decision"],"comments":args["comments"]}),
                    )
                }
            }
            "release_review" => {
                s.release_args.push(args.clone());
                if let Some((code, msg)) = s.release_error.clone() {
                    tool_error(&code, &msg)
                } else {
                    tool_ok(
                        json!({"review_task_id":args["review_task_id"],"status":args["status"]}),
                    )
                }
            }
            _ => tool_error("unknown_tool", &format!("unknown tool: {name}")),
        };
        rpc_ok(id, result)
    });
    ReviewerMcp {
        url: format!("http://{}/mcp", server.addr),
        state,
        _server: server,
    }
}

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

struct Fixture {
    work: TempDir,
    mcp: ReviewerMcp,
    proxy: MockProxy,
}
impl Fixture {
    fn work_path(&self) -> &Path {
        &self.work.path
    }
}
fn setup(
    claims: Vec<Value>,
    review_error: Option<(&str, &str)>,
    proxy_replies: Vec<ProxyReply>,
    default_content: &str,
) -> Fixture {
    let work = TempDir::new("reviewer-test");
    chown_child(&work.path);
    let mcp = start_reviewer_mcp(claims, review_error, None);
    let proxy = start_proxy(proxy_replies, default_content);
    Fixture { work, mcp, proxy }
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
fn base_env(ctx: &Fixture) -> Vec<(String, String)> {
    let mut env = Vec::new();
    set_env(&mut env, "ORCHESTRATOR_MCP_URL", ctx.mcp.url.clone());
    set_env(&mut env, "REVIEWER_TOKEN", TOKEN);
    set_env(&mut env, "REVIEWER_PROJECT_ID", "default");
    set_env(&mut env, "REVIEWER_AGENT_ID", "reviewer-1");
    set_env(&mut env, "MODEL_PROXY_URL", ctx.proxy.base_url.clone());
    set_env(
        &mut env,
        "REVIEWER_WORK_DIR",
        ctx.work_path().display().to_string(),
    );
    set_env(&mut env, "REVIEWER_ONCE", "1");
    set_env(&mut env, "REVIEWER_POLL_MS", "50");
    set_env(&mut env, "REVIEWER_LOG_LEVEL", "info");
    env
}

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
fn run_reviewer(env: &[(String, String)]) -> RunResult {
    run_binary(env!("CARGO_BIN_EXE_reviewer"), env)
}

fn make_claim(profile: Option<Value>, attempt: u64) -> Value {
    let head = "abcdef1234567890abcdef1234567890abcdef12";
    let diff = "diff --git a/server/src/app.cpp b/server/src/app.cpp\n--- a/server/src/app.cpp\n+++ b/server/src/app.cpp\n@@ -1,2 +1,3 @@\n+int answer = 42;\n";
    json!({
        "project_id":"default","claimed":true,"resumed":false,
        "task":{"project_id":"default","review_task_id":"RT-0001","pr_id":"PR-0001",
            "ticket_id":"T-1","head_sha":head,"status":"claimed","attempt":attempt,
            "claimed_by":"reviewer-1","run_id":"RUN-0001"},
        "pr":{"project_id":"default","pr_id":"PR-0001","ticket_id":"T-1",
            "title":"Implements response","description":"Test PR","branch":"feat/t1",
            "author_agent_id":"worker-1","status":"open","ci_status":"pass",
            "head_sha":head,"diff":diff},
        "ticket":{"ticket_id":"T-1","type":"feature","title":"Response 42",
            "description":"Must respond 42","acceptance_criteria":["responds 42"],
            "difficulty":"normal","priority":"medium","status":"in_review",
            "target_files":["server/src/app.cpp"]},
        "head_sha":head,"pr_head_sha":head,"diff":diff,
        "ci":{"ci_id":"CI-0001","pr_id":"PR-0001","head_sha":head,"status":"pass",
            "logs_text":"build ok\nlua ok\n","started_at":"2026-12-19T00:00:00Z",
            "finished_at":"2026-12-19T00:01:00Z"},
        "validations":[{"validation_id":"VAL-0001","pr_id":"PR-0001","head_sha":head,
            "status":"pass","summary":"validation ok","phases":[{"name":"build","kind":"build","status":"pass"}]}],
        "artifacts":[{"artifact_id":1,"ticket_id":"T-1","validation_id":"VAL-0001",
            "kind":"log","path":"/artifacts/build.log"}],
        "model_decision":{"decision_id":1,"role":"reviewer","stage":"review",
            "model_alias":"reviewer","effort":"high","reason":"baseline"},
        "effective_profile": profile
    })
}
fn approval_content() -> String {
    json!({"decision":"approve","summary":"diff correct and tested","comments":[]}).to_string()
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

#[test]
fn config_requires_reviewer_token_without_orchestrator_fallback() {
    let dir = TempDir::new("reviewer-cfg");
    let mut env = Vec::new();
    set_env(&mut env, "ORCHESTRATOR_MCP_URL", "http://127.0.0.1:9/mcp");
    set_env(&mut env, "ORCHESTRATOR_TOKEN", "orch_secret_token_999");
    set_env(&mut env, "REVIEWER_ONCE", "1");
    set_env(
        &mut env,
        "REVIEWER_WORK_DIR",
        dir.path.display().to_string(),
    );
    let run = run_reviewer(&env);
    assert_ne!(run.code, Some(0));
    assert!(
        run.stderr.contains("REVIEWER_TOKEN is required"),
        "{}",
        run.stderr
    );
    assert!(!run.stderr.contains("orch_secret_token_999"));
    assert!(!run.stderr.contains("reviewer failed: unauthorized"));
}

#[test]
fn config_rejects_invalid_agent_and_project_ids() {
    let mut env = Vec::new();
    set_env(&mut env, "ORCHESTRATOR_MCP_URL", "http://127.0.0.1:9/mcp");
    set_env(&mut env, "REVIEWER_TOKEN", "tok");
    set_env(&mut env, "REVIEWER_AGENT_ID", "bad agent");
    set_env(&mut env, "REVIEWER_ONCE", "1");
    let run = run_reviewer(&env);
    assert_ne!(run.code, Some(0));
    assert!(run.stderr.contains("invalid id"), "{}", run.stderr);

    set_env(&mut env, "REVIEWER_AGENT_ID", "reviewer-1");
    set_env(&mut env, "REVIEWER_PROJECT_ID", "../etc");
    let run = run_reviewer(&env);
    assert_ne!(run.code, Some(0));
    assert!(run.stderr.contains("invalid id"), "{}", run.stderr);
}

#[test]
fn strict_model_decision_parsing() {
    let ok = review(
        json!({"decision":"request_changes","summary":"missing test","comments":[{"file":"a.cpp","line":3,"issue":"no validation"}]}),
        100,
        4000,
    )
    .unwrap();
    assert_eq!(ok["decision"], "request_changes");
    assert_eq!(ok["comments"][0]["line"], 3);
    assert_eq!(ok["comments"][0]["file"], "a.cpp");
    for bad in [
        json!({"decision":"request_changes","comments":[]}),
        json!({"decision":"approve","comments":[],"extra":"x"}),
        json!({"decision":"approve","comments":[{"file":"a.cpp","line":1,"issue":"x","severity":"high"}]}),
        json!({"decision":"approve","comments":[{"file":"","line":1,"issue":"x"}]}),
        json!({"decision":"approve","comments":[{"file":"a.cpp","line":0,"issue":"x"}]}),
        json!({"decision":"merge","comments":[]}),
    ] {
        assert!(review(bad, 100, 4000).is_err());
    }
    assert!(review(json!({"decision":"approve","comments":[]}), 100, 4000).is_ok());
    assert!(review(
        json!({"decision":"approve","comments":[
            {"file":"a.cpp","line":1,"issue":"x"},
            {"file":"b.cpp","line":2,"issue":"y"}
        ]}),
        1,
        4000
    )
    .is_err());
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
fn proxy_url_credentials_rejected_and_url_normalized() {
    let ctx = setup(vec![make_claim(None, 1)], None, vec![], &approval_content());
    let mut env = base_env(&ctx);
    let cred = ctx
        .proxy
        .base_url
        .replacen("http://", "http://user:pass@", 1);
    set_env(&mut env, "MODEL_PROXY_URL", cred);
    let run = run_reviewer(&env);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(run.timed_out == false);
    let mcp = ctx.mcp.state.lock().unwrap();
    assert_eq!(mcp.review_args.len(), 0);
    assert_eq!(mcp.release_args.len(), 1);
    assert_eq!(mcp.release_args[0]["status"], "pending");
    assert!(mcp.release_args[0]["reason"]
        .as_str()
        .unwrap()
        .contains("invalid URL"));
    assert_eq!(ctx.proxy.state.lock().unwrap().requests.len(), 0);
    assert!(!run.stderr.contains("pass"));

    let ctx2 = setup(vec![make_claim(None, 1)], None, vec![], &approval_content());
    let mut env2 = base_env(&ctx2);
    let base = ctx2.proxy.base_url.trim_end_matches("/v1").to_string();
    set_env(&mut env2, "MODEL_PROXY_URL", base);
    let run2 = run_reviewer(&env2);
    assert_eq!(run2.code, Some(0), "{}", run2.stderr);
    assert_eq!(ctx2.proxy.state.lock().unwrap().requests.len(), 1);
    assert_eq!(ctx2.mcp.state.lock().unwrap().review_args.len(), 1);
}

#[test]
fn reviewer_uses_approved_profile_prompt_and_falls_back_without_profile() {
    let ctx = setup(
        vec![make_claim(
            Some(
                json!({"profile_id":"custom","prompts":{"reviewer":"Approved reviewer role prompt."}}),
            ),
            1,
        )],
        None,
        vec![],
        &approval_content(),
    );
    let run = run_reviewer(&base_env(&ctx));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let proxy = ctx.proxy.state.lock().unwrap();
    let system = proxy.requests[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "system")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        system.starts_with("Approved reviewer role prompt."),
        "{system}"
    );
    assert!(system.to_lowercase().contains("untrusted data"));
    assert!(!system.contains("Sample Project"));
    drop(proxy);
    drop(ctx);

    let ctx2 = setup(vec![make_claim(None, 1)], None, vec![], &approval_content());
    let run2 = run_reviewer(&base_env(&ctx2));
    assert_eq!(run2.code, Some(0), "{}", run2.stderr);
    let proxy2 = ctx2.proxy.state.lock().unwrap();
    let system2 = proxy2.requests[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "system")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(system2.contains("independent, skeptical reviewer for a software project"));
}

#[test]
fn complete_approve_review_with_context_model_decision_and_no_token_leak() {
    let ctx = setup(vec![make_claim(None, 1)], None, vec![], &approval_content());
    let mut env = base_env(&ctx);
    set_env(&mut env, "MODEL_PROXY_TOKEN", "project-fixture");
    let run = run_reviewer(&env);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(!run.timed_out);
    {
        let mcp = ctx.mcp.state.lock().unwrap();
        assert!(!mcp.unauthorized);
        assert!(!mcp.auth_headers.is_empty());
        assert!(mcp
            .auth_headers
            .iter()
            .all(|h| h == &format!("Bearer {TOKEN}")));
        assert_eq!(mcp.review_args.len(), 1);
        assert_eq!(
            mcp.review_args[0],
            json!({
                "project_id":"default","pr_id":"PR-0001","reviewer_id":"reviewer-1",
                "decision":"approve","comments":[],"review_task_id":"RT-0001"
            })
        );
        assert_eq!(mcp.release_args.len(), 0);
    }
    {
        let proxy = ctx.proxy.state.lock().unwrap();
        assert_eq!(proxy.auth_headers, vec!["Bearer project-fixture"]);
        assert_eq!(proxy.requests.len(), 1);
        let body = &proxy.requests[0];
        assert_eq!(body["model"], "reviewer");
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["stream"], false);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        let prompt = messages
            .iter()
            .map(|m| m["content"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        for needle in [
            "server/src/app.cpp",
            "responds 42",
            "validation ok",
            "/artifacts/build.log",
            "build ok",
        ] {
            assert!(prompt.contains(needle), "prompt missing {needle}");
        }
        assert!(!body.to_string().contains(TOKEN));
        assert!(!proxy.auth_headers.iter().any(|h| h.contains(TOKEN)));
        assert!(!body.to_string().contains("project-fixture"));
    }
    assert!(!run.stderr.contains(TOKEN));
    assert!(!run.stdout.contains(TOKEN));
    assert!(!run.stderr.contains("project-fixture"));
    assert!(run.stderr.contains("review processed"), "{}", run.stderr);
}

#[test]
fn request_changes_review_returns_validated_comments() {
    let content = format!(
        "```json\n{}\n```",
        json!({
            "decision":"request_changes","summary":"missing validation",
            "comments":[{"file":"server/src/app.cpp","line":2,"issue":"no unit test"}]
        })
    );
    let ctx = setup(vec![make_claim(None, 1)], None, vec![], &content);
    let run = run_reviewer(&base_env(&ctx));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let mcp = ctx.mcp.state.lock().unwrap();
    assert_eq!(mcp.review_args.len(), 1);
    assert_eq!(mcp.review_args[0]["decision"], "request_changes");
    assert_eq!(
        mcp.review_args[0]["comments"],
        json!([{"file":"server/src/app.cpp","line":2,"issue":"no unit test"}])
    );
    assert_eq!(mcp.review_args[0]["review_task_id"], "RT-0001");
}

#[test]
fn model_invalid_json_releases_pending_without_calling_review_pr() {
    let ctx = setup(
        vec![make_claim(None, 1)],
        None,
        vec![],
        "{\"decision\":\"approve\"",
    );
    let run = run_reviewer(&base_env(&ctx));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let mcp = ctx.mcp.state.lock().unwrap();
    assert_eq!(mcp.review_args.len(), 0);
    assert_eq!(mcp.release_args.len(), 1);
    assert_eq!(mcp.release_args[0]["status"], "pending");
    assert_eq!(mcp.release_args[0]["review_task_id"], "RT-0001");
    assert!(mcp.release_args[0]["reason"]
        .as_str()
        .unwrap()
        .contains("valid JSON"));
    assert!(!run.stderr.contains(TOKEN));
}

#[test]
fn maximum_attempts_ends_task_as_failed() {
    let ctx = setup(vec![make_claim(None, 3)], None, vec![], "no json");
    let mut env = base_env(&ctx);
    set_env(&mut env, "REVIEWER_MAX_ATTEMPTS", "3");
    let run = run_reviewer(&env);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let mcp = ctx.mcp.state.lock().unwrap();
    assert_eq!(mcp.release_args.len(), 1);
    assert_eq!(mcp.release_args[0]["status"], "failed");
}

#[test]
fn model_proxy_http_error_releases_pending_and_does_not_leak_token() {
    let ctx = setup(
        vec![make_claim(None, 1)],
        None,
        vec![ProxyReply::Status(
            502,
            "upstream down: project-fixture".into(),
        )],
        "{}",
    );
    let mut env = base_env(&ctx);
    set_env(&mut env, "MODEL_PROXY_TOKEN", "project-fixture");
    let run = run_reviewer(&env);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let mcp = ctx.mcp.state.lock().unwrap();
    assert_eq!(mcp.review_args.len(), 0);
    assert_eq!(mcp.release_args.len(), 1);
    assert_eq!(mcp.release_args[0]["status"], "pending");
    assert!(mcp.release_args[0]["reason"]
        .as_str()
        .unwrap()
        .contains("HTTP 502"));
    let leak_text = format!("{}{}", run.stderr, mcp.release_args[0]);
    assert!(!leak_text.contains("project-fixture"));
    assert!(!run.stderr.contains(TOKEN));
    assert!(!run.stdout.contains(TOKEN));
}

#[test]
fn child_runs_with_sanitized_environment_and_without_supervisor_secrets() {
    let ctx = setup(vec![make_claim(None, 1)], None, vec![], "{}");
    let fixture = write_child_fixture(ctx.work_path(), &approval_content());
    let mut env = base_env(&ctx);
    set_env(
        &mut env,
        "REVIEWER_CHILD_ENTRY",
        fixture.display().to_string(),
    );
    let other_secrets = [
        ("ORCHESTRATOR_TOKEN", "orch_secret_token_999"),
        ("MODEL_PROXY_ADMIN_TOKEN", "admin_secret_888"),
        ("GITHUB_APP_PRIVATE_KEY", "gh_secret_777"),
        ("OPENAI_API_KEY", "provider_secret_666"),
    ];
    for (k, v) in other_secrets {
        set_env(&mut env, k, v);
    }
    let run = run_reviewer(&env);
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
    let request: Value = serde_json::from_str(&request_text).unwrap();
    assert!(request["body"]["model"] == "reviewer");
    let env_text = serde_json::to_string(&report_env).unwrap();
    for secret in [
        TOKEN,
        "orch_secret_token_999",
        "admin_secret_888",
        "gh_secret_777",
        "provider_secret_666",
    ] {
        assert!(!env_text.contains(secret), "secret in child env");
        assert!(!request_text.contains(secret), "secret in child request");
        assert!(!run.stderr.contains(secret), "secret in log");
    }
    let mcp = ctx.mcp.state.lock().unwrap();
    assert_eq!(mcp.review_args.len(), 1);
    assert_eq!(mcp.review_args[0]["decision"], "approve");
}

#[test]
fn stale_or_obsolete_review_pr_is_ignored_without_releasing_or_failing() {
    let ctx = setup(
        vec![make_claim(None, 1)],
        Some(("stale", "head_sha changed")),
        vec![],
        &approval_content(),
    );
    let run = run_reviewer(&base_env(&ctx));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let mcp = ctx.mcp.state.lock().unwrap();
    assert_eq!(mcp.review_args.len(), 1);
    assert_eq!(mcp.release_args.len(), 0);
    assert!(
        run.stderr.contains("review_pr not applicable"),
        "{}",
        run.stderr
    );
}

#[test]
fn no_pending_task_with_once_exits_without_calling_model_or_review_pr() {
    let ctx = setup(vec![], None, vec![], "{}");
    let run = run_reviewer(&base_env(&ctx));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let mcp = ctx.mcp.state.lock().unwrap();
    assert_eq!(
        mcp.calls
            .iter()
            .filter(|(n, _)| n == "claim_review")
            .count(),
        1
    );
    assert_eq!(mcp.review_args.len(), 0);
    assert_eq!(mcp.release_args.len(), 0);
    assert_eq!(ctx.proxy.state.lock().unwrap().requests.len(), 0);
}

#[test]
fn invalid_token_401_fails_fast_with_exit_nonzero() {
    let ctx = setup(vec![], None, vec![], "{}");
    let mut env = base_env(&ctx);
    set_env(&mut env, "REVIEWER_TOKEN", "token_errado");
    let run = run_reviewer(&env);
    assert_ne!(run.code, Some(0));
    assert!(!run.timed_out);
    let mcp = ctx.mcp.state.lock().unwrap();
    assert!(mcp.unauthorized);
    assert!(run.stderr.contains("reviewer failed"), "{}", run.stderr);
    assert!(!run.stderr.contains("token_errado"));
}
