//! Durable intent and reconciliation for external GitHub side effects.
//!
//! All GitHub and git traffic uses local mock servers; no network access.

use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::util::{random_hex, sha256_hex};
use orchestrator::workspace::WorkspaceManager;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn test_key() -> &'static str {
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        let output = Command::new("openssl")
            .args([
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
            ])
            .output()
            .expect("openssl required for throwaway test key");
        assert!(output.status.success());
        String::from_utf8(output.stdout).expect("PEM")
    })
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_ok(dir: &Path, args: &[&str]) {
    let _ = git_in(dir, args);
}

fn init_repo_with_base(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git_in(dir, &["init", "-b", "main"]);
    git_in(dir, &["config", "user.name", "Test"]);
    git_in(dir, &["config", "user.email", "test@localhost"]);
    fs::write(dir.join("app.txt"), "v1\n").unwrap();
    git_in(dir, &["add", "."]);
    git_in(dir, &["commit", "-m", "init"]);
}

#[derive(Clone, Debug)]
struct RemotePr {
    number: i64,
    branch: String,
    head_sha: String,
    state: String,
    merged: bool,
    html_url: String,
    title: String,
}

impl RemotePr {
    fn to_json(&self) -> Value {
        json!({
            "number": self.number,
            "state": self.state,
            "merged": self.merged,
            "merged_at": if self.merged { json!("2026-01-01T00:00:00Z") } else { Value::Null },
            "html_url": self.html_url,
            "title": self.title,
            "head": {"ref": self.branch, "sha": self.head_sha},
            "base": {"ref": "main"},
        })
    }
}

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    path: String,
    body: String,
}

struct ApiState {
    prs: Vec<RemotePr>,
    next_number: i64,
    create_head_sha: String,
    requests: Vec<RecordedRequest>,
    fail_patch: bool,
}

type ApiHook = Arc<dyn Fn(&str, &str) + Send + Sync>;

struct MockGitHub {
    addr: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    state: Arc<Mutex<ApiState>>,
}

fn read_http_request(
    stream: &mut TcpStream,
) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 1024 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let headers: HashMap<String, String> = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        })
        .collect();
    let length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if headers
        .get("expect")
        .map(|v| v.eq_ignore_ascii_case("100-continue"))
        .unwrap_or(false)
    {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").ok()?;
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(length);
    Some((method, path, headers, body))
}

fn write_http_json(stream: &mut TcpStream, status: u16, value: &Value) {
    let payload = serde_json::to_string(value).unwrap();
    let reply = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    let _ = stream.write_all(reply.as_bytes());
}

impl MockGitHub {
    fn start(prs: Vec<RemotePr>, create_head_sha: &str, hook: Option<ApiHook>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock api");
        let addr = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let next_number = prs.iter().map(|p| p.number).max().unwrap_or(0) + 1;
        let state = Arc::new(Mutex::new(ApiState {
            prs,
            next_number,
            create_head_sha: create_head_sha.to_string(),
            requests: Vec::new(),
            fail_patch: false,
        }));
        let state_thread = Arc::clone(&state);
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Handle each connection concurrently so a test hook can
                        // block one request (reconciler) while another thread
                        // (open_pr retry) completes GitHub calls.
                        let state_conn = Arc::clone(&state_thread);
                        let hook_conn = hook.clone();
                        thread::spawn(move || {
                            let Some((method, target, _headers, body)) =
                                read_http_request(&mut stream)
                            else {
                                return;
                            };
                            let body_text = String::from_utf8_lossy(&body).to_string();
                            let (path, _query) = target.split_once('?').unwrap_or((&target, ""));
                            if let Some(hook) = hook_conn.as_ref() {
                                hook(&method, path);
                            }
                            let mut st = state_conn.lock().unwrap();
                            st.requests.push(RecordedRequest {
                                method: method.clone(),
                                path: target.clone(),
                                body: body_text.clone(),
                            });
                            let response = Self::route(&mut st, &method, path, &body_text);
                            drop(st);
                            write_http_json(&mut stream, response.0, &response.1);
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
            state,
        }
    }

    fn route(st: &mut ApiState, method: &str, path: &str, body: &str) -> (u16, Value) {
        if method == "GET" && path == "/repos/o/r/installation" {
            return (200, json!({"id": 42}));
        }
        if method == "POST" && path == "/app/installations/42/access_tokens" {
            return (201, json!({"token": "test-installation-token"}));
        }
        if method == "GET" && path == "/repos/o/r/pulls" {
            let list: Vec<Value> = st
                .prs
                .iter()
                .filter(|p| p.state == "open")
                .map(RemotePr::to_json)
                .collect();
            return (200, json!(list));
        }
        if method == "POST" && path == "/repos/o/r/pulls" {
            let payload: Value = serde_json::from_str(body).unwrap_or(Value::Null);
            let branch = payload["head"].as_str().unwrap_or("").to_string();
            if st
                .prs
                .iter()
                .any(|p| p.branch == branch && p.state == "open")
            {
                return (422, json!({"message": "A pull request already exists"}));
            }
            let number = st.next_number;
            st.next_number += 1;
            let pr = RemotePr {
                number,
                branch,
                head_sha: st.create_head_sha.clone(),
                state: "open".to_string(),
                merged: false,
                html_url: format!("https://github.com/o/r/pull/{number}"),
                title: payload["title"].as_str().unwrap_or("").to_string(),
            };
            let value = pr.to_json();
            st.prs.push(pr);
            return (201, value);
        }
        if let Some(rest) = path.strip_prefix("/repos/o/r/pulls/") {
            let Ok(number) = rest.parse::<i64>() else {
                return (404, json!({"message": "not found"}));
            };
            if method == "GET" {
                return match st.prs.iter().find(|p| p.number == number) {
                    Some(pr) => (200, pr.to_json()),
                    None => (404, json!({"message": "Not Found"})),
                };
            }
            if method == "PATCH" {
                if st.fail_patch {
                    return (500, json!({"message": "patch failure"}));
                }
                let payload: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                let Some(pr) = st.prs.iter_mut().find(|p| p.number == number) else {
                    return (404, json!({"message": "Not Found"}));
                };
                if payload["state"].as_str() == Some("closed") {
                    pr.state = "closed".to_string();
                }
                if let Some(title) = payload["title"].as_str() {
                    pr.title = title.to_string();
                }
                return (200, pr.to_json());
            }
        }
        if method == "POST" && path == "/repos/o/r/check-runs" {
            return (201, json!({"id": 1}));
        }
        (
            404,
            json!({"message": format!("unexpected {method} {path}")}),
        )
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.state.lock().unwrap().requests.clone()
    }

    fn pr(&self, number: i64) -> Option<RemotePr> {
        self.state
            .lock()
            .unwrap()
            .prs
            .iter()
            .find(|p| p.number == number)
            .cloned()
    }
}

impl Drop for MockGitHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct GitHttpServer {
    addr: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    saw_auth: Arc<AtomicBool>,
    receive_requests: Arc<AtomicUsize>,
}

fn read_http_bytes(
    stream: &mut TcpStream,
) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
    read_http_request(stream)
}

impl GitHttpServer {
    fn start(project_root: &Path, deny_receive: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind git server");
        let addr = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let saw_auth = Arc::new(AtomicBool::new(false));
        let saw_auth_thread = Arc::clone(&saw_auth);
        let receive_requests = Arc::new(AtomicUsize::new(0));
        let receive_thread = Arc::clone(&receive_requests);
        let exec_path = Command::new("git")
            .arg("--exec-path")
            .output()
            .expect("git --exec-path");
        let backend = PathBuf::from(String::from_utf8_lossy(&exec_path.stdout).trim())
            .join("git-http-backend");
        let root = project_root.to_path_buf();
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => break,
                };
                let Some((method, target, headers, body)) = read_http_bytes(&mut stream) else {
                    continue;
                };
                if headers.contains_key("authorization") {
                    saw_auth_thread.store(true, Ordering::Relaxed);
                }
                let (path, query) = target.split_once('?').unwrap_or((&target, ""));
                if method == "POST" && path.ends_with("/git-receive-pack") {
                    receive_thread.fetch_add(1, Ordering::Relaxed);
                    if deny_receive {
                        let reply = "HTTP/1.1 403 Forbidden\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndenied";
                        let _ = stream.write_all(reply.as_bytes());
                        continue;
                    }
                }
                let mut cmd = Command::new(&backend);
                cmd.env("GIT_PROJECT_ROOT", &root)
                    .env("GIT_HTTP_EXPORT_ALL", "1")
                    .env("PATH_INFO", path)
                    .env("QUERY_STRING", query)
                    .env("REQUEST_METHOD", &method)
                    .env(
                        "CONTENT_TYPE",
                        headers.get("content-type").cloned().unwrap_or_default(),
                    )
                    .env("CONTENT_LENGTH", body.len().to_string())
                    .env("REMOTE_USER", "git")
                    .env("REMOTE_ADDR", "127.0.0.1")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                if let Some(protocol) = headers.get("git-protocol") {
                    cmd.env("GIT_PROTOCOL", protocol);
                }
                let mut child = match cmd.spawn() {
                    Ok(child) => child,
                    Err(_) => {
                        let _ = stream.write_all(
                            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        continue;
                    }
                };
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(&body);
                }
                let Ok(output) = child.wait_with_output() else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                };
                let stdout = output.stdout;
                let (head_end, sep_len) = if let Some(pos) =
                    stdout.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    (pos, 4)
                } else if let Some(pos) = stdout.windows(2).position(|w| w == b"\n\n") {
                    (pos, 2)
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                };
                let head = String::from_utf8_lossy(&stdout[..head_end]).to_string();
                let mut status = "200 OK".to_string();
                let mut content_type = "application/octet-stream".to_string();
                for line in head.lines() {
                    if let Some((key, value)) = line.split_once(':') {
                        if key.trim().eq_ignore_ascii_case("status") {
                            status = value.trim().to_string();
                        } else if key.trim().eq_ignore_ascii_case("content-type") {
                            content_type = value.trim().to_string();
                        }
                    }
                }
                let body_out = &stdout[head_end + sep_len..];
                let reply_head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body_out.len()
                );
                let _ = stream.write_all(reply_head.as_bytes());
                let _ = stream.write_all(body_out);
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
            saw_auth,
            receive_requests,
        }
    }

    fn saw_auth(&self) -> bool {
        self.saw_auth.load(Ordering::Relaxed)
    }

    fn receive_count(&self) -> usize {
        self.receive_requests.load(Ordering::Relaxed)
    }
}

impl Drop for GitHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct Fixture {
    tmp: PathBuf,
    workspace: PathBuf,
    db_path: String,
    service: OrchestratorService,
    admin: AuthContext,
    worker: AuthContext,
    ticket_id: String,
    run_id: String,
    head_sha: String,
    _api: MockGitHub,
    _git: GitHttpServer,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

impl Fixture {
    fn new(prs: Vec<RemotePr>, deny_receive: bool, hook: Option<ApiHook>) -> Self {
        let tmp = std::env::temp_dir().join(format!(
            "orch-ext-eff-{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        fs::create_dir_all(&tmp).unwrap();
        let workspace = tmp.join("workspace");
        std::env::set_var("ORCHESTRATOR_WORKSPACE_ROOT", &workspace);
        std::env::remove_var("ORCHESTRATOR_INBOXES");
        std::env::remove_var("ORCHESTRATOR_WORKERS_ROOT");
        let wm = WorkspaceManager::new(&workspace.to_string_lossy()).unwrap();

        let seed = tmp.join("seed");
        init_repo_with_base(&seed);
        let remote_root = tmp.join("remote");
        fs::create_dir_all(remote_root.join("o")).unwrap();
        let bare = remote_root.join("o/r.git");
        git_ok(
            &tmp,
            &[
                "clone",
                "--bare",
                &seed.to_string_lossy(),
                &bare.to_string_lossy(),
            ],
        );
        git_ok(&bare, &["config", "http.receivepack", "true"]);

        let git_server = GitHttpServer::start(&remote_root, deny_receive);
        let cache = wm.repo_cache_path("proj").unwrap();
        init_repo_with_base(&cache);
        git_in(
            &cache,
            &[
                "remote",
                "add",
                "origin",
                &format!("{}/o/r.git", git_server.addr),
            ],
        );
        git_in(&cache, &["checkout", "-b", "feat/T-0001"]);
        fs::write(cache.join("app.txt"), "v2\n").unwrap();
        git_in(&cache, &["add", "."]);
        git_in(&cache, &["commit", "-m", "feature"]);
        let head_sha = git_in(&cache, &["rev-parse", "HEAD"]);

        std::env::set_var("GITHUB_APP_ID", "12345");
        std::env::set_var("GITHUB_APP_INSTALLATION_ID", "42");
        std::env::set_var("GITHUB_APP_PRIVATE_KEY", test_key());
        std::env::set_var("GITHUB_APP_PRIVATE_KEY_B64", "");
        let api = MockGitHub::start(prs, &head_sha, hook);
        std::env::set_var("GITHUB_API_URL", &api.addr);
        std::env::set_var("GITHUB_WEB_URL", &git_server.addr);

        let db_path = tmp.join("orchestrator.db").to_string_lossy().to_string();
        let service = OrchestratorService::new(&db_path).unwrap();
        let token = service.issue_admin_token().unwrap();
        let admin = service.authenticate(Some(&token)).unwrap();
        service
            .call_tool(
                &admin,
                "register_project",
                &json!({
                    "project_id": "proj",
                    "repo_path": seed.to_string_lossy(),
                    "ci_config": {"cmd": "true"},
                    "smoke_test_cmd": "true",
                    "required_approvals": 1,
                    "ticket_ready_mode": "auto",
                    "human_approval_required": true,
                    "github_repo": "o/r",
                }),
            )
            .expect("register_project");
        let worker_token = service
            .issue_worker_token("proj", "agent-w", "agent-w", "worker", "")
            .expect("issue worker token");
        let worker = service.authenticate(Some(&worker_token)).unwrap();
        let ticket = service
            .call_tool(
                &admin,
                "create_ticket",
                &json!({
                    "project_id": "proj",
                    "payload": {
                        "type": "feature",
                        "title": "feature github",
                        "description": "desc",
                        "acceptance_criteria": ["works"],
                        "depends_on": [],
                        "status": "ready"
                    }
                }),
            )
            .unwrap();
        let ticket_id = ticket["ticket_id"].as_str().unwrap().to_string();
        service
            .call_tool(
                &worker,
                "claim_ticket",
                &json!({"project_id": "proj", "ticket_id": ticket_id}),
            )
            .unwrap();
        let runs = service
            .call_tool(&admin, "list_agent_runs", &json!({"project_id": "proj"}))
            .unwrap();
        let run_id = runs[0]["run_id"].as_str().unwrap().to_string();
        Self {
            tmp,
            workspace,
            db_path,
            service,
            admin,
            worker,
            ticket_id,
            run_id,
            head_sha,
            _api: api,
            _git: git_server,
        }
    }

    fn open_pr_args(&self) -> Value {
        json!({
            "project_id": "proj",
            "ticket_id": self.ticket_id,
            "branch": "feat/T-0001",
            "title": "feature",
            "description": "desc",
            "expected_attempt": 1,
            "expected_run_id": self.run_id,
        })
    }

    fn effect_rows(&self) -> Vec<(String, String, Option<i64>, String, String)> {
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT effect_id, status, pr_number, head_sha, last_error \
                 FROM external_effects ORDER BY created_at, effect_id",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        rows
    }

    fn count(&self, sql: &str) -> i64 {
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn add_remote_pr(&self, number: i64, branch: &str, head_sha: &str) {
        let mut st = self._api.state.lock().unwrap();
        st.prs.push(RemotePr {
            number,
            branch: branch.to_string(),
            head_sha: head_sha.to_string(),
            state: "open".into(),
            merged: false,
            html_url: format!("https://github.com/o/r/pull/{number}"),
            title: "existing".into(),
        });
        st.next_number = st.next_number.max(number + 1);
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_effect(
        &self,
        effect_id: &str,
        ticket_id: &str,
        branch: &str,
        attempt: Option<i64>,
        run_id: &str,
        head_sha: &str,
        pr_number: Option<i64>,
        status: &str,
    ) {
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        let now = "2026-01-01T00:00:00Z";
        conn.execute(
            "INSERT INTO external_effects(project_id, effect_id, kind, ticket_id, agent_id, \
             worker_id, branch, base_branch, expected_attempt, expected_run_id, status, \
             github_repo, head_sha, pr_number, pr_url, last_error, created_at, updated_at) \
             VALUES('proj', ?1, 'github_open_pr', ?2, 'agent-w', 'agent-w', ?3, 'main', ?4, ?5, ?6, \
             'o/r', ?7, ?8, '', '', ?9, ?9)",
            rusqlite::params![
                effect_id,
                ticket_id,
                branch,
                attempt,
                run_id,
                status,
                head_sha,
                pr_number,
                now
            ],
        )
        .unwrap();
    }

    fn effect_status_generation(&self, effect_id: &str) -> (String, i64) {
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.query_row(
            "SELECT status, generation FROM external_effects WHERE project_id='proj' AND effect_id=?1",
            [effect_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }
}

fn setup_env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[test]
fn github_open_pr_records_durable_intent_and_applies_it() {
    let _guard = setup_env_lock();
    let f = Fixture::new(vec![], false, None);
    let pr = f
        .service
        .call_tool(&f.worker, "open_pr", &f.open_pr_args())
        .unwrap();
    assert_eq!(pr["status"], "open");
    assert_eq!(pr["github_sync"]["status"], "synced");
    assert_eq!(pr["github_pr_number"], 1);

    let rows = f.effect_rows();
    assert_eq!(rows.len(), 1);
    let (effect_id, status, pr_number, head_sha, last_error) = &rows[0];
    assert!(effect_id.starts_with("gh-open-pr"));
    assert_eq!(status, "applied");
    assert_eq!(*pr_number, Some(1));
    assert_eq!(head_sha, &f.head_sha);
    assert!(last_error.is_empty());
    assert_eq!(
        f.count("SELECT COUNT(*) FROM prs WHERE project_id='proj' AND github_pr_number=1"),
        1
    );
    assert_eq!(
        f.count(
            "SELECT COUNT(*) FROM audit_log WHERE project_id='proj' AND action='external_effect_intent'"
        ),
        1
    );
    assert!(
        f._git.saw_auth(),
        "git push should use temporary auth header"
    );
    assert!(f._git.receive_count() >= 1);
    let requests = f._api.requests();
    assert!(requests
        .iter()
        .any(|r| r.method == "POST" && r.path == "/repos/o/r/pulls"));
    assert!(requests
        .iter()
        .any(|r| r.method == "POST" && r.path == "/repos/o/r/check-runs"));
    let _ = &f.admin;
    let _ = &f.workspace;
}

#[test]
fn github_open_pr_fence_loss_compensates_orphaned_remote_pr() {
    let _guard = setup_env_lock();
    let hook_ran = Arc::new(Mutex::new(String::new()));
    let hook_ran_thread = Arc::clone(&hook_ran);
    // Placeholder fixture is constructed first to know the DB path; use a
    // deferred DB path resolved from ORCHESTRATOR_WORKSPACE_ROOT's parent.
    let hook: ApiHook = Arc::new(move |method, path| {
        if method == "POST" && path == "/repos/o/r/pulls" {
            let workspace = std::env::var("ORCHESTRATOR_WORKSPACE_ROOT").unwrap_or_default();
            let db_path = Path::new(&workspace)
                .parent()
                .map(|p| p.join("orchestrator.db"))
                .unwrap_or_default();
            let result = (|| -> Result<usize, rusqlite::Error> {
                let conn = rusqlite::Connection::open(db_path)?;
                conn.busy_timeout(Duration::from_secs(5))?;
                conn.execute("UPDATE leases SET expires_at = '2000-01-01T00:00:00Z'", [])
            })();
            *hook_ran_thread.lock().unwrap() = match result {
                Ok(1) => "ok".to_string(),
                Ok(n) => format!("changed={n}"),
                Err(err) => format!("error: {err}"),
            };
        }
    });
    let f = Fixture::new(vec![], false, Some(hook));
    let err = f
        .service
        .call_tool(&f.worker, "open_pr", &f.open_pr_args())
        .unwrap_err();
    assert_eq!(err.code, "checkpoint_mismatch");
    assert_eq!(*hook_ran.lock().unwrap(), "ok");

    let rows = f.effect_rows();
    assert_eq!(rows.len(), 1);
    let (_, status, pr_number, _, last_error) = &rows[0];
    assert_eq!(status, "compensated");
    assert_eq!(*pr_number, Some(1));
    assert!(
        last_error.contains("closed orphaned remote PR #1"),
        "unexpected error: {last_error}"
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM prs WHERE project_id='proj'"),
        0
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM tickets WHERE project_id='proj' AND status='in_progress'"),
        1
    );
    let remote = f._api.pr(1).expect("remote PR");
    assert_eq!(remote.state, "closed");
    assert!(f._api.requests().iter().any(|r| {
        r.method == "PATCH" && r.path == "/repos/o/r/pulls/1" && r.body.contains("\"closed\"")
    }));
}

#[test]
fn github_open_pr_push_failure_keeps_pending_intent_for_reconcile() {
    let _guard = setup_env_lock();
    let f = Fixture::new(vec![], true, None);
    let err = f
        .service
        .call_tool(&f.worker, "open_pr", &f.open_pr_args())
        .unwrap_err();
    assert!(err.status >= 400);
    let rows = f.effect_rows();
    assert_eq!(rows.len(), 1);
    let (_, status, pr_number, head_sha, last_error) = &rows[0];
    assert_eq!(status, "pending");
    assert_eq!(*pr_number, None);
    assert_eq!(head_sha, &f.head_sha);
    assert!(!last_error.is_empty(), "push failure should be recorded");
    assert_eq!(
        f.count("SELECT COUNT(*) FROM prs WHERE project_id='proj'"),
        0
    );
    assert!(f
        ._api
        .requests()
        .iter()
        .all(|r| !(r.method == "POST" && r.path == "/repos/o/r/pulls")));

    let summary = f.service.reconcile_external_effects(Some("proj")).unwrap();
    assert_eq!(summary["examined"], 1);
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["pending"], 0);
    let rows = f.effect_rows();
    assert_eq!(rows[0].1, "failed");
    assert!(rows[0].4.contains("no remote PR found"));
}

#[test]
fn reconcile_external_effects_handles_fence_adoption_and_anomalies() {
    let _guard = setup_env_lock();
    let sha = |c: char| c.to_string().repeat(40);
    let prs = vec![
        RemotePr {
            number: 10,
            branch: "feat/active".into(),
            head_sha: sha('a'),
            state: "open".into(),
            merged: false,
            html_url: "https://github.com/o/r/pull/10".into(),
            title: "active".into(),
        },
        RemotePr {
            number: 11,
            branch: "feat/adopt".into(),
            head_sha: sha('b'),
            state: "open".into(),
            merged: false,
            html_url: "https://github.com/o/r/pull/11".into(),
            title: "adopt".into(),
        },
        RemotePr {
            number: 12,
            branch: "feat/advanced".into(),
            head_sha: sha('d'),
            state: "open".into(),
            merged: false,
            html_url: "https://github.com/o/r/pull/12".into(),
            title: "advanced".into(),
        },
        RemotePr {
            number: 13,
            branch: "feat/merged".into(),
            head_sha: sha('e'),
            state: "closed".into(),
            merged: true,
            html_url: "https://github.com/o/r/pull/13".into(),
            title: "merged".into(),
        },
        RemotePr {
            number: 14,
            branch: "feat/closed".into(),
            head_sha: sha('f'),
            state: "closed".into(),
            merged: false,
            html_url: "https://github.com/o/r/pull/14".into(),
            title: "closed".into(),
        },
    ];
    let f = Fixture::new(prs, false, None);
    {
        let conn = rusqlite::Connection::open(&f.db_path).unwrap();
        let now = "2026-01-01T00:00:00Z";
        conn.execute(
            "INSERT INTO prs(project_id, pr_id, ticket_id, author_agent_id, branch, base_branch, \
             title, description, head_sha, diff_text, status, ci_status, merge_conflict, \
             github_pr_number, github_pr_url, created_at, updated_at) \
             VALUES('proj', 'PR-adopt', ?1, 'agent-w', 'feat/adopt', 'main', 't', 'd', ?2, '', \
             'open', 'pending', 0, 11, 'https://github.com/o/r/pull/11', ?3, ?3)",
            rusqlite::params![&f.ticket_id, sha('b'), now],
        )
        .unwrap();
        let insert = |effect_id: &str,
                      ticket_id: &str,
                      branch: &str,
                      attempt: Option<i64>,
                      run_id: &str,
                      head_sha: &str,
                      pr_number: Option<i64>| {
            conn.execute(
                "INSERT INTO external_effects(project_id, effect_id, kind, ticket_id, agent_id, \
                 worker_id, branch, base_branch, expected_attempt, expected_run_id, status, \
                 github_repo, head_sha, pr_number, pr_url, last_error, created_at, updated_at) \
                 VALUES('proj', ?1, 'github_open_pr', ?2, 'agent-w', 'agent-w', ?3, 'main', ?4, ?5, \
                 'pending', 'o/r', ?6, ?7, '', '', ?8, ?8)",
                rusqlite::params![
                    effect_id,
                    ticket_id,
                    branch,
                    attempt,
                    run_id,
                    head_sha,
                    pr_number,
                    now
                ],
            )
            .unwrap();
        };
        insert(
            "fx-active",
            &f.ticket_id,
            "feat/active",
            Some(1),
            &f.run_id,
            &sha('a'),
            Some(10),
        );
        insert(
            "fx-adopt",
            &f.ticket_id,
            "feat/adopt",
            None,
            "",
            &sha('b'),
            None,
        );
        insert(
            "fx-advanced",
            &f.ticket_id,
            "feat/advanced",
            None,
            "",
            &sha('c'),
            Some(12),
        );
        insert(
            "fx-merged",
            &f.ticket_id,
            "feat/merged",
            None,
            "",
            &sha('e'),
            Some(13),
        );
        insert(
            "fx-closed",
            &f.ticket_id,
            "feat/closed",
            None,
            "",
            &sha('f'),
            Some(14),
        );
    }

    let summary = f.service.reconcile_external_effects(Some("proj")).unwrap();
    assert_eq!(summary["examined"], 5);
    assert_eq!(summary["reconciled"], 1);
    assert_eq!(summary["compensated"], 1);
    assert_eq!(summary["superseded"], 1);
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["pending"], 1);
    assert_eq!(summary["errors"].as_array().unwrap().len(), 1);
    let conn = rusqlite::Connection::open(&f.db_path).unwrap();
    let status_of = |id: &str| -> String {
        conn.query_row(
            "SELECT status FROM external_effects WHERE project_id='proj' AND effect_id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(status_of("fx-active"), "pending");
    assert_eq!(status_of("fx-adopt"), "reconciled");
    assert_eq!(status_of("fx-advanced"), "superseded");
    assert_eq!(status_of("fx-merged"), "failed");
    assert_eq!(status_of("fx-closed"), "compensated");
    let adopt_number: Option<i64> = conn
        .query_row(
            "SELECT pr_number FROM external_effects WHERE effect_id='fx-adopt'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(adopt_number, Some(11));

    assert_eq!(f._api.pr(10).unwrap().state, "open");
    assert_eq!(f._api.pr(12).unwrap().state, "open");
    let requests = f._api.requests();
    assert!(!requests
        .iter()
        .any(|r| r.path == "/repos/o/r/pulls/10" && r.method == "PATCH"));
    assert!(!requests
        .iter()
        .any(|r| r.path == "/repos/o/r/pulls/12" && r.method == "PATCH"));

    let again = f.service.reconcile_external_effects(Some("proj")).unwrap();
    assert_eq!(again["examined"], 1);
    assert_eq!(again["pending"], 1);
    assert_eq!(again["compensated"], 0);
}

fn block_get_pr_hook(
    number: i64,
) -> (
    ApiHook,
    std::sync::mpsc::Receiver<()>,
    Arc<(Mutex<bool>, Condvar)>,
) {
    let (tx, rx) = std::sync::mpsc::channel();
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let held = Arc::new(AtomicBool::new(false));
    let gate_hook = Arc::clone(&gate);
    let target = format!("/repos/o/r/pulls/{number}");
    let hook: ApiHook = Arc::new(move |method, path| {
        if method == "GET" && path == target && !held.swap(true, Ordering::SeqCst) {
            let _ = tx.send(());
            let (lock, cv) = &*gate_hook;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = cv.wait(released).unwrap();
            }
        }
    });
    (hook, rx, gate)
}

fn release_blocked_get(gate: &Arc<(Mutex<bool>, Condvar)>) {
    let (lock, cv) = &**gate;
    *lock.lock().unwrap() = true;
    cv.notify_all();
}

#[test]
fn reconcile_does_not_close_pr_reused_by_second_attempt() {
    let _guard = setup_env_lock();
    let (hook, reached, gate) = block_get_pr_hook(10);
    let f = Fixture::new(vec![], false, Some(hook));
    f.add_remote_pr(10, "feat/T-0001", &f.head_sha);
    f.insert_effect(
        "stale-e1",
        &f.ticket_id,
        "feat/T-0001",
        Some(1),
        &f.run_id,
        &f.head_sha,
        Some(10),
        "pending",
    );

    let summary = thread::scope(|scope| {
        let reconciler = scope.spawn(|| f.service.reconcile_external_effects(Some("proj")));
        reached
            .recv_timeout(Duration::from_secs(10))
            .expect("reconciler reached get_pr");
        f.service
            .call_tool(
                &f.worker,
                "release_lease",
                &json!({
                    "project_id": "proj",
                    "ticket_id": f.ticket_id,
                    "final_status": "failed",
                    "expected_attempt": 1,
                    "expected_run_id": f.run_id,
                }),
            )
            .expect("release attempt 1");
        let claimed = f
            .service
            .call_tool(
                &f.worker,
                "claim_ticket",
                &json!({"project_id": "proj", "ticket_id": f.ticket_id}),
            )
            .expect("claim attempt 2");
        let attempt = claimed["lease"]["attempt"].as_i64().unwrap();
        assert_eq!(attempt, 2);
        let run_id = claimed["run"]["run_id"].as_str().unwrap().to_string();
        let pr = f
            .service
            .call_tool(
                &f.worker,
                "open_pr",
                &json!({
                    "project_id": "proj",
                    "ticket_id": f.ticket_id,
                    "branch": "feat/T-0001",
                    "title": "retry",
                    "description": "retry",
                    "expected_attempt": attempt,
                    "expected_run_id": run_id,
                }),
            )
            .expect("second attempt open_pr");
        assert_eq!(pr["github_pr_number"], 10);
        release_blocked_get(&gate);
        reconciler.join().unwrap().unwrap()
    });

    assert_eq!(summary["compensated"], 0);
    let (e1_status, _) = f.effect_status_generation("stale-e1");
    assert_eq!(e1_status, "superseded");
    let applied: Vec<_> = f
        .effect_rows()
        .into_iter()
        .filter(|(_, status, pr, _, _)| status == "applied" && *pr == Some(10))
        .collect();
    assert_eq!(applied.len(), 1, "second attempt effect should be applied");
    let local = f.count(
        "SELECT COUNT(*) FROM prs WHERE project_id='proj' AND branch='feat/T-0001' \
         AND status='open' AND github_pr_number=10",
    );
    assert_eq!(local, 1);
    assert_eq!(f._api.pr(10).unwrap().state, "open");
    assert!(!f._api.requests().iter().any(|r| {
        r.method == "PATCH" && r.path == "/repos/o/r/pulls/10" && r.body.contains("\"closed\"")
    }));
}

#[test]
fn reconcile_skips_stale_admin_snapshot_after_same_effect_retry() {
    let _guard = setup_env_lock();
    let (hook, reached, gate) = block_get_pr_hook(10);
    let f = Fixture::new(vec![], false, Some(hook));
    f.add_remote_pr(10, "feat/T-0001", &f.head_sha);
    let effect_id = format!(
        "gh-open-pr:{}",
        sha256_hex(&format!(
            "proj\n{}\nfeat/T-0001\nhead:{}",
            f.ticket_id, f.head_sha
        ))
    );
    f.insert_effect(
        &effect_id,
        &f.ticket_id,
        "feat/T-0001",
        None,
        "",
        &f.head_sha,
        Some(10),
        "pending",
    );

    let summary = thread::scope(|scope| {
        let reconciler = scope.spawn(|| f.service.reconcile_external_effects(Some("proj")));
        reached
            .recv_timeout(Duration::from_secs(10))
            .expect("reconciler reached get_pr");
        let pr = f
            .service
            .call_tool(
                &f.admin,
                "open_pr",
                &json!({
                    "project_id": "proj",
                    "ticket_id": f.ticket_id,
                    "branch": "feat/T-0001",
                    "title": "admin retry",
                    "description": "admin retry",
                }),
            )
            .expect("admin retry");
        assert_eq!(pr["github_pr_number"], 10);
        release_blocked_get(&gate);
        reconciler.join().unwrap().unwrap()
    });

    assert_eq!(summary["examined"], 1);
    assert_eq!(summary["compensated"], 0);
    assert_eq!(summary["skipped"], 1);
    assert_eq!(summary["pending"], 0);
    let (status, generation) = f.effect_status_generation(&effect_id);
    assert_eq!(status, "applied");
    assert_eq!(generation, 2);
    assert_eq!(f._api.pr(10).unwrap().state, "open");
    assert!(!f._api.requests().iter().any(|r| {
        r.method == "PATCH" && r.path == "/repos/o/r/pulls/10" && r.body.contains("\"closed\"")
    }));
}

#[test]
fn reconcile_does_not_close_pr_owned_by_parallel_applied_effect() {
    let _guard = setup_env_lock();
    let f = Fixture::new(vec![], false, None);
    f.add_remote_pr(10, "feat/T-0001", &f.head_sha);
    f.insert_effect(
        "stale-e1",
        &f.ticket_id,
        "feat/T-0001",
        Some(1),
        &f.run_id,
        &f.head_sha,
        Some(10),
        "pending",
    );
    f.insert_effect(
        "live-e2",
        &f.ticket_id,
        "feat/T-0001",
        Some(1),
        &f.run_id,
        &f.head_sha,
        Some(10),
        "applied",
    );
    {
        let conn = rusqlite::Connection::open(&f.db_path).unwrap();
        let now = "2026-01-01T00:00:00Z";
        conn.execute(
            "INSERT INTO prs(project_id, pr_id, ticket_id, author_agent_id, branch, base_branch, \
             title, description, head_sha, diff_text, status, ci_status, merge_conflict, \
             github_pr_number, github_pr_url, created_at, updated_at) \
             VALUES('proj', 'PR-e2', ?1, 'agent-w', 'feat/T-0001', 'main', 't', 'd', ?2, '', \
             'open', 'pending', 0, 10, 'https://github.com/o/r/pull/10', ?3, ?3)",
            rusqlite::params![&f.ticket_id, &f.head_sha, now],
        )
        .unwrap();
    }
    let summary = f.service.reconcile_external_effects(Some("proj")).unwrap();
    assert_eq!(summary["compensated"], 0);
    assert_eq!(summary["superseded"], 1);
    assert_eq!(f.effect_status_generation("stale-e1").0, "superseded");
    assert_eq!(f.effect_status_generation("live-e2").0, "applied");
    assert_eq!(
        f.count("SELECT COUNT(*) FROM prs WHERE pr_id='PR-e2' AND status='open'"),
        1
    );
    assert_eq!(f._api.pr(10).unwrap().state, "open");
    assert!(!f._api.requests().iter().any(|r| {
        r.method == "PATCH" && r.path == "/repos/o/r/pulls/10" && r.body.contains("\"closed\"")
    }));
}

#[test]
fn reconcile_does_not_adopt_closed_local_pr_row() {
    let _guard = setup_env_lock();
    let f = Fixture::new(vec![], false, None);
    f.add_remote_pr(20, "feat/T-0001", &f.head_sha);
    f.insert_effect(
        "e-closed-local",
        &f.ticket_id,
        "feat/T-0001",
        None,
        "",
        &f.head_sha,
        Some(20),
        "pending",
    );
    {
        let conn = rusqlite::Connection::open(&f.db_path).unwrap();
        let now = "2026-01-01T00:00:00Z";
        conn.execute(
            "INSERT INTO prs(project_id, pr_id, ticket_id, author_agent_id, branch, base_branch, \
             title, description, head_sha, diff_text, status, ci_status, merge_conflict, \
             github_pr_number, github_pr_url, created_at, updated_at) \
             VALUES('proj', 'PR-old', ?1, 'agent-w', 'feat/T-0001', 'main', 't', 'd', ?2, '', \
             'closed', 'pending', 0, 20, 'https://github.com/o/r/pull/20', ?3, ?3)",
            rusqlite::params![&f.ticket_id, &f.head_sha, now],
        )
        .unwrap();
    }
    f.service
        .call_tool(
            &f.worker,
            "release_lease",
            &json!({
                "project_id": "proj",
                "ticket_id": f.ticket_id,
                "final_status": "failed",
                "expected_attempt": 1,
                "expected_run_id": f.run_id,
            }),
        )
        .expect("release lease");
    let summary = f.service.reconcile_external_effects(Some("proj")).unwrap();
    assert_eq!(summary["reconciled"], 0);
    assert_eq!(summary["compensated"], 1);
    assert_eq!(
        f.effect_status_generation("e-closed-local").0,
        "compensated"
    );
    assert_eq!(f._api.pr(20).unwrap().state, "closed");
    assert_eq!(
        f.count("SELECT COUNT(*) FROM prs WHERE pr_id='PR-old' AND status='closed'"),
        1
    );
}

#[test]
fn admin_open_pr_without_attempt_records_head_fence_and_applies() {
    let _guard = setup_env_lock();
    let f = Fixture::new(vec![], false, None);
    let pr = f
        .service
        .call_tool(
            &f.admin,
            "open_pr",
            &json!({
                "project_id": "proj",
                "ticket_id": f.ticket_id,
                "branch": "feat/T-0001",
                "title": "admin",
                "description": "admin",
            }),
        )
        .expect("admin open_pr");
    assert_eq!(pr["github_pr_number"], 1);
    assert_eq!(pr["github_sync"]["status"], "synced");
    let rows = f.effect_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, "applied");
    assert_eq!(rows[0].2, Some(1));
    assert_eq!(
        f.count(
            "SELECT COUNT(*) FROM external_effects WHERE project_id='proj' \
             AND expected_attempt IS NULL AND expected_run_id=''"
        ),
        1
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM prs WHERE project_id='proj' AND status='open' AND github_pr_number=1"),
        1
    );
}

#[test]
fn admin_open_pr_without_attempt_compensates_after_final_tx_failure() {
    let _guard = setup_env_lock();
    let hook: ApiHook = Arc::new(|method, path| {
        if method == "POST" && path == "/repos/o/r/pulls" {
            let workspace = std::env::var("ORCHESTRATOR_WORKSPACE_ROOT").unwrap_or_default();
            let db_path = Path::new(&workspace)
                .parent()
                .map(|p| p.join("orchestrator.db"))
                .unwrap_or_default();
            if let Ok(conn) = rusqlite::Connection::open(db_path) {
                let _ = conn.busy_timeout(Duration::from_secs(5));
                let _ = conn.execute(
                    "UPDATE tickets SET status='ready' WHERE project_id='proj' AND status='in_progress'",
                    [],
                );
            }
        }
    });
    let f = Fixture::new(vec![], false, Some(hook));
    let err = f
        .service
        .call_tool(
            &f.admin,
            "open_pr",
            &json!({
                "project_id": "proj",
                "ticket_id": f.ticket_id,
                "branch": "feat/T-0001",
                "title": "admin",
                "description": "admin",
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_state");
    let rows = f.effect_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, "pending");
    assert_eq!(rows[0].2, Some(1));
    assert_eq!(f._api.pr(1).unwrap().state, "open");
    assert_eq!(
        f.count("SELECT COUNT(*) FROM prs WHERE project_id='proj'"),
        0
    );
    assert!(rows[0].4.contains("active fence still owns"));

    f.service
        .call_tool(
            &f.worker,
            "release_lease",
            &json!({
                "project_id": "proj",
                "ticket_id": f.ticket_id,
                "final_status": "failed",
                "expected_attempt": 1,
                "expected_run_id": f.run_id,
            }),
        )
        .expect("release lease");
    let summary = f.service.reconcile_external_effects(Some("proj")).unwrap();
    assert_eq!(summary["compensated"], 1);
    let rows = f.effect_rows();
    assert_eq!(rows[0].1, "compensated");
    assert_eq!(rows[0].2, Some(1));
    assert_eq!(f._api.pr(1).unwrap().state, "closed");
    assert!(f._api.requests().iter().any(|r| {
        r.method == "PATCH" && r.path == "/repos/o/r/pulls/1" && r.body.contains("\"closed\"")
    }));
}

#[test]
fn reconcile_skips_stale_snapshot_after_worker_same_effect_retry() {
    let _guard = setup_env_lock();
    let (hook, reached, gate) = block_get_pr_hook(10);
    let f = Fixture::new(vec![], false, Some(hook));
    f.add_remote_pr(10, "feat/T-0001", &f.head_sha);
    let effect_id = format!(
        "gh-open-pr:{}",
        sha256_hex(&format!(
            "proj\n{}\nfeat/T-0001\nattempt:1:run:{}",
            f.ticket_id, f.run_id
        ))
    );
    f.insert_effect(
        &effect_id,
        &f.ticket_id,
        "feat/T-0001",
        Some(1),
        &f.run_id,
        &f.head_sha,
        Some(10),
        "pending",
    );

    let summary = thread::scope(|scope| {
        let reconciler = scope.spawn(|| f.service.reconcile_external_effects(Some("proj")));
        reached
            .recv_timeout(Duration::from_secs(10))
            .expect("reconciler reached get_pr");
        let pr = f
            .service
            .call_tool(
                &f.worker,
                "open_pr",
                &json!({
                    "project_id": "proj",
                    "ticket_id": f.ticket_id,
                    "branch": "feat/T-0001",
                    "title": "retry same attempt",
                    "description": "retry same attempt",
                    "expected_attempt": 1,
                    "expected_run_id": f.run_id,
                }),
            )
            .expect("worker retry same effect");
        assert_eq!(pr["github_pr_number"], 10);
        release_blocked_get(&gate);
        reconciler.join().unwrap().unwrap()
    });

    assert_eq!(summary["examined"], 1);
    assert_eq!(summary["compensated"], 0);
    assert_eq!(summary["skipped"], 1);
    assert_eq!(summary["pending"], 0);
    let (status, generation) = f.effect_status_generation(&effect_id);
    assert_eq!(status, "applied");
    assert_eq!(generation, 2);
    assert_eq!(
        f.count(
            "SELECT COUNT(*) FROM prs WHERE project_id='proj' AND branch='feat/T-0001' \
             AND status='open' AND github_pr_number=10"
        ),
        1
    );
    assert_eq!(f._api.pr(10).unwrap().state, "open");
    assert!(!f._api.requests().iter().any(|r| {
        r.method == "PATCH" && r.path == "/repos/o/r/pulls/10" && r.body.contains("\"closed\"")
    }));
}

#[test]
fn reconcile_supersedes_stale_effect_while_parallel_fenced_effect_pending() {
    let _guard = setup_env_lock();
    let f = Fixture::new(vec![], false, None);
    f.add_remote_pr(10, "feat/T-0001", &f.head_sha);
    f.insert_effect(
        "stale-e1",
        &f.ticket_id,
        "feat/T-0001",
        Some(1),
        "old-run",
        &f.head_sha,
        Some(10),
        "pending",
    );
    f.insert_effect(
        "live-e2",
        &f.ticket_id,
        "feat/T-0001",
        Some(1),
        &f.run_id,
        &f.head_sha,
        Some(10),
        "pending",
    );

    let summary = f.service.reconcile_external_effects(Some("proj")).unwrap();

    assert_eq!(summary["compensated"], 0);
    assert_eq!(summary["superseded"], 1);
    assert_eq!(summary["pending"], 1);
    assert_eq!(f.effect_status_generation("stale-e1").0, "superseded");
    assert_eq!(f.effect_status_generation("live-e2").0, "pending");
    assert_eq!(f._api.pr(10).unwrap().state, "open");
    assert!(!f._api.requests().iter().any(|r| {
        r.method == "PATCH" && r.path == "/repos/o/r/pulls/10" && r.body.contains("\"closed\"")
    }));
}

#[test]
fn reconcile_same_timestamp_admin_intents_use_effect_id_as_tie_breaker() {
    let _guard = setup_env_lock();
    let f = Fixture::new(vec![], false, None);
    f.add_remote_pr(10, "feat/T-0001", &f.head_sha);
    f.insert_effect(
        "fx-a-older-id",
        &f.ticket_id,
        "feat/T-0001",
        None,
        "",
        &f.head_sha,
        Some(10),
        "pending",
    );
    f.insert_effect(
        "fx-b-newer-id",
        &f.ticket_id,
        "feat/T-0001",
        None,
        "",
        &f.head_sha,
        Some(10),
        "pending",
    );
    f.service
        .call_tool(
            &f.worker,
            "release_lease",
            &json!({
                "project_id": "proj",
                "ticket_id": f.ticket_id,
                "final_status": "failed",
                "expected_attempt": 1,
                "expected_run_id": f.run_id,
            }),
        )
        .expect("release lease");

    let summary = f.service.reconcile_external_effects(Some("proj")).unwrap();

    assert_eq!(summary["examined"], 2);
    assert_eq!(summary["superseded"], 1);
    assert_eq!(summary["compensated"], 1);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["pending"], 0);
    assert_eq!(f.effect_status_generation("fx-a-older-id").0, "superseded");
    assert_eq!(f.effect_status_generation("fx-b-newer-id").0, "compensated");
    assert_eq!(f._api.pr(10).unwrap().state, "closed");
    assert_eq!(
        f._api
            .requests()
            .iter()
            .filter(|r| r.method == "PATCH"
                && r.path == "/repos/o/r/pulls/10"
                && r.body.contains("\"closed\""))
            .count(),
        1
    );
}
