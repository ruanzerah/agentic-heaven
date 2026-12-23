use axum::{
    extract::State,
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use infra_services::{decode, Failure};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Command as StdCommand, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::process::Command as TokioCommand;

const TOKEN: &str = "val_secret_token_123";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "validator-test-{prefix}-{}-{}",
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

#[derive(Default)]
struct MockState {
    validations: HashMap<String, Value>,
    claims: Vec<Value>,
    records: Vec<Value>,
    artifacts: Vec<Value>,
    calls: Vec<Value>,
    seq: u64,
}

struct MockOptions {
    token: String,
    agent_id: String,
    project_id: String,
    repo_path: String,
    checkout_source: String,
    checkout_source_relative: bool,
    branch: String,
    claim_validation_config: Option<Value>,
    claim_stack: Option<Value>,
}

#[derive(Clone)]
struct MockCtx {
    state: Arc<Mutex<MockState>>,
    options: Arc<MockOptions>,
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

fn call_tool(ctx: &MockCtx, name: &str, args: &Value) -> Result<Value, (String, String)> {
    let mut st = ctx.state.lock().unwrap();
    st.calls.push(json!({"name": name, "args": args}));
    match name {
        "claim_validation" => {
            let requested = args["validation_id"].as_str();
            let found_id: Option<String>;
            let mut resumed = false;
            if let Some(req) = requested {
                match st.validations.get(req) {
                    None => return Err(("not_found".into(), "validation does not exist".into())),
                    Some(found) => {
                        let status = found["status"].as_str().unwrap_or("");
                        let own =
                            found["claimed_by"].as_str() == Some(ctx.options.agent_id.as_str());
                        if status == "running" && own {
                            resumed = true;
                        } else if status == "pending" {
                        } else {
                            return Err((
                                "invalid_state".into(),
                                "validation is not pending".into(),
                            ));
                        }
                        found_id = Some(req.to_string());
                    }
                }
            } else if let Some((id, _)) = st.validations.iter().find(|(_, v)| {
                v["status"] == "running"
                    && v["claimed_by"].as_str() == Some(ctx.options.agent_id.as_str())
            }) {
                found_id = Some(id.clone());
                resumed = true;
            } else {
                let mut pending: Vec<String> = st
                    .validations
                    .iter()
                    .filter(|(_, v)| v["status"] == "pending")
                    .map(|(id, _)| id.clone())
                    .collect();
                pending.sort();
                found_id = pending.first().cloned();
            }
            let Some(id) = found_id else {
                return Ok(json!({
                    "project_id": ctx.options.project_id,
                    "claimed": false,
                    "validation": null
                }));
            };
            let now = "2026-01-01T00:00:00Z";
            let snapshot = {
                let found = st.validations.get_mut(&id).unwrap();
                if !resumed {
                    found["status"] = json!("running");
                    found["started_at"] = json!(now);
                    found["claimed_by"] = json!(ctx.options.agent_id);
                    found["claimed_at"] = json!(now);
                }
                found.clone()
            };
            st.claims
                .push(json!({"validation_id": id, "resumed": resumed, "at": now}));
            let cfg = ctx
                .options
                .claim_validation_config
                .clone()
                .unwrap_or_else(|| snapshot["validation_config"].clone());
            let mut out = json!({
                "project_id": ctx.options.project_id,
                "claimed": true,
                "resumed": resumed,
                "validation": snapshot,
                "repo_path": ctx.options.repo_path,
                "checkout_source": ctx.options.checkout_source,
                "checkout_source_relative": ctx.options.checkout_source_relative,
                "branch": ctx.options.branch,
                "base_branch": "main",
                "head_sha": snapshot["head_sha"],
                "pr_head_sha": snapshot["head_sha"],
                "validation_config": cfg
            });
            if let Some(stack) = &ctx.options.claim_stack {
                out["stack"] = stack.clone();
            }
            Ok(out)
        }
        "record_validation" => {
            let id = args["validation_id"].as_str().unwrap_or("").to_string();
            let Some(found) = st.validations.get(&id) else {
                return Err(("not_found".into(), "validation does not exist".into()));
            };
            if found["claimed_by"].as_str() != Some(ctx.options.agent_id.as_str()) {
                return Err((
                    "forbidden".into(),
                    "validation belongs to another validator".into(),
                ));
            }
            if matches!(found["status"].as_str(), Some("pass" | "fail")) {
                return Err(("invalid_state".into(), "validation already finished".into()));
            }
            let found = st.validations.get_mut(&id).unwrap();
            let status = args["status"].as_str().unwrap_or("").to_string();
            found["status"] = json!(status);
            if !args["phases"].is_null() {
                found["phases"] = args["phases"].clone();
            }
            if !args["summary"].is_null() {
                found["summary"] = args["summary"].clone();
            }
            if status == "pass" || status == "fail" {
                found["finished_at"] = json!("2026-01-01T00:00:01Z");
            }
            let snapshot = found.clone();
            st.records.push(args.clone());
            Ok(snapshot)
        }
        "register_artifact" => {
            st.seq += 1;
            let record = json!({
                "project_id": args["project_id"],
                "artifact_id": format!("ART-{:04}", st.seq),
                "ticket_id": args["ticket_id"],
                "pr_id": args["pr_id"],
                "validation_id": args["validation_id"],
                "kind": args["kind"],
                "path": args["path"],
                "mime": args["mime"],
                "metadata": args["metadata"],
                "created_at": "2026-01-01T00:00:00Z"
            });
            st.artifacts.push(record.clone());
            Ok(record)
        }
        _ => Err(("unknown_tool".into(), format!("unknown tool: {name}"))),
    }
}

async fn mcp_handler(State(ctx): State<MockCtx>, headers: HeaderMap, body: String) -> Response {
    let auth = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if auth != format!("Bearer {}", ctx.options.token) {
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
    match payload["method"].as_str() {
        Some("initialize") => axum::Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-orchestrator", "version": "0.1.0"}
            }
        }))
        .into_response(),
        Some("tools/call") => {
            let name = payload["params"]["name"].as_str().unwrap_or("");
            let args = &payload["params"]["arguments"];
            match call_tool(&ctx, name, args) {
                Ok(value) => axum::Json(tool_ok(&id, value)).into_response(),
                Err((code, message)) => axum::Json(tool_err(&id, &code, &message)).into_response(),
            }
        }
        _ => axum::Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "unknown method"}
        }))
        .into_response(),
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = StdCommand::new("git")
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn create_git_repo(base: &Path) -> (PathBuf, String, String) {
    let repo = base.join("source-repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    fs::write(repo.join("app.txt"), "v1\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "init"]);
    let first_sha = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-b", "feat/t1"]);
    fs::write(repo.join("app.txt"), "v2\n").unwrap();
    git(&repo, &["commit", "-am", "second"]);
    let second_sha = git(&repo, &["rev-parse", "HEAD"]);
    (repo, first_sha, second_sha)
}

fn make_validation(id: &str, head_sha: &str, config: &Value) -> Value {
    json!({
        "project_id": "default",
        "validation_id": id,
        "ticket_id": "T-1",
        "pr_id": "PR-1",
        "head_sha": head_sha,
        "status": "pending",
        "phases": [],
        "summary": "",
        "requested_at": "2026-01-01T00:00:00Z",
        "started_at": null,
        "finished_at": null,
        "claimed_by": "",
        "claimed_at": null,
        "validation_config": config
    })
}

struct SetupOptions {
    validation_id: String,
    validation_config: Value,
    head_sha: Option<String>,
    claim_validation_config: Option<Value>,
    claim_stack: Option<Value>,
    checkout_source: Option<String>,
    checkout_source_relative: bool,
    extra_env: Vec<(String, String)>,
    phase_path: Option<String>,
    visual_harness: Option<String>,
    screenshot_helper: Option<String>,
}

impl Default for SetupOptions {
    fn default() -> Self {
        Self {
            validation_id: "VAL-0001".into(),
            validation_config: json!({
                "phases": [{"name": "smoke", "kind": "smoke", "cmd": "true"}]
            }),
            head_sha: None,
            claim_validation_config: None,
            claim_stack: None,
            checkout_source: None,
            checkout_source_relative: false,
            extra_env: vec![],
            phase_path: None,
            visual_harness: None,
            screenshot_helper: None,
        }
    }
}

fn with_phases(phases: Value) -> SetupOptions {
    SetupOptions {
        validation_config: json!({"phases": phases}),
        ..Default::default()
    }
}

struct Setup {
    tmp: TempDir,
    work_dir: PathBuf,
    repo: PathBuf,
    #[allow(dead_code)]
    second_sha: String,
    validation_id: String,
    env: Vec<(String, String)>,
    state: Arc<Mutex<MockState>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Setup {
    async fn new(options: SetupOptions) -> Self {
        let tmp = TempDir::new("validator-test");
        let root = tmp.path();
        let work_dir = root.join("work");
        let artifacts_dir = root.join("artifacts");
        fs::create_dir_all(&work_dir).unwrap();
        fs::create_dir_all(&artifacts_dir).unwrap();
        let (repo, first_sha, second_sha) = create_git_repo(root);
        let head_sha = options.head_sha.unwrap_or(first_sha);
        let config = options.validation_config;
        let validation = make_validation(&options.validation_id, &head_sha, &config);
        let mut validations = HashMap::new();
        validations.insert(options.validation_id.clone(), validation);
        let state = Arc::new(Mutex::new(MockState {
            validations,
            ..Default::default()
        }));
        let mock_options = Arc::new(MockOptions {
            token: TOKEN.into(),
            agent_id: "validator-1".into(),
            project_id: "default".into(),
            repo_path: repo.to_string_lossy().into_owned(),
            checkout_source: options
                .checkout_source
                .clone()
                .unwrap_or_else(|| repo.to_string_lossy().into_owned()),
            checkout_source_relative: options.checkout_source_relative,
            branch: "feat/t1".into(),
            claim_validation_config: options.claim_validation_config.clone(),
            claim_stack: options.claim_stack.clone(),
        });
        let ctx = MockCtx {
            state: state.clone(),
            options: mock_options,
        };
        let app = Router::new()
            .route("/mcp", post(mcp_handler))
            .with_state(ctx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let validator_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("validator");
        let default_phase_path =
            std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
        let mut env = vec![
            (
                "ORCHESTRATOR_MCP_URL".to_string(),
                format!("http://127.0.0.1:{}/mcp", addr.port()),
            ),
            ("ORCHESTRATOR_TOKEN".to_string(), TOKEN.to_string()),
            ("VALIDATOR_PROJECT_ID".to_string(), "default".to_string()),
            ("VALIDATOR_AGENT_ID".to_string(), "validator-1".to_string()),
            ("VALIDATOR_ONCE".to_string(), "1".to_string()),
            (
                "VALIDATOR_SOURCE_ROOT".to_string(),
                root.to_string_lossy().into_owned(),
            ),
            (
                "VALIDATOR_WORK_DIR".to_string(),
                work_dir.to_string_lossy().into_owned(),
            ),
            (
                "VALIDATOR_ARTIFACTS_DIR".to_string(),
                artifacts_dir.to_string_lossy().into_owned(),
            ),
            (
                "VALIDATOR_PHASE_PATH".to_string(),
                options.phase_path.unwrap_or(default_phase_path),
            ),
            (
                "VALIDATOR_VISUAL_HARNESS".to_string(),
                options.visual_harness.unwrap_or_else(|| {
                    validator_root
                        .join("bin/visual-harness.sh")
                        .to_string_lossy()
                        .into_owned()
                }),
            ),
            (
                "VALIDATOR_SCREENSHOT_HELPER".to_string(),
                options.screenshot_helper.unwrap_or_else(|| {
                    validator_root
                        .join("bin/validator-screenshot")
                        .to_string_lossy()
                        .into_owned()
                }),
            ),
            ("VALIDATOR_MCP_TIMEOUT_MS".to_string(), "5000".to_string()),
            ("VALIDATOR_LOG_LEVEL".to_string(), "debug".to_string()),
        ];
        env.extend(options.extra_env);
        Self {
            tmp,
            work_dir,
            repo,
            second_sha,
            validation_id: options.validation_id,
            env,
            state,
            server,
        }
    }

    fn tmp_path(&self) -> &Path {
        self.tmp.path()
    }

    fn validator_command(&self) -> TokioCommand {
        let mut cmd = TokioCommand::new(env!("CARGO_BIN_EXE_validator"));
        cmd.env_clear();
        for (key, value) in &self.env {
            cmd.env(key, value);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    async fn run_validator(&self, extra: &[(&str, &str)]) -> Output {
        let mut cmd = self.validator_command();
        for (key, value) in extra {
            cmd.env(key, value);
        }
        cmd.kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(45), cmd.output()).await {
            Ok(result) => result.unwrap(),
            Err(_) => panic!("timeout waiting for validator"),
        }
    }

    fn set_validation_config(&self, config: Value) {
        let mut st = self.state.lock().unwrap();
        st.validations.get_mut(&self.validation_id).unwrap()["validation_config"] = config;
    }

    fn validations(&self) -> HashMap<String, Value> {
        self.state.lock().unwrap().validations.clone()
    }

    fn validation(&self, id: &str) -> Value {
        self.validations().get(id).cloned().unwrap()
    }

    fn records(&self) -> Vec<Value> {
        self.state.lock().unwrap().records.clone()
    }

    fn artifacts(&self) -> Vec<Value> {
        self.state.lock().unwrap().artifacts.clone()
    }

    fn claims(&self) -> Vec<Value> {
        self.state.lock().unwrap().claims.clone()
    }
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn process_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
        if let Some(pos) = stat.rfind(") ") {
            if stat[pos + 2..].starts_with('Z') {
                return false;
            }
        }
    }
    true
}

fn write_script(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

fn png_bytes(width: u32, height: u32) -> Vec<u8> {
    let mut b = vec![0u8; 33];
    b[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    b[8..12].copy_from_slice(&13u32.to_be_bytes());
    b[12..16].copy_from_slice(b"IHDR");
    b[16..20].copy_from_slice(&width.to_be_bytes());
    b[20..24].copy_from_slice(&height.to_be_bytes());
    b
}

#[test]
fn phase_process_requires_json_and_dropped_credentials() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_validator"))
        .arg("phase")
        .env_clear()
        .env("ORCHESTRATOR_TOKEN", "sentinel")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("sentinel"));
}

#[test]
fn auth_error_classification_matches_validator_contract() {
    let auth = |code: &str| Failure(code.into(), String::new()).auth();
    assert!(auth("unauthorized"));
    assert!(auth("forbidden"));
    assert!(auth("cross_project"));
    assert!(!auth("profile_forbidden"));
    assert!(!auth("invalid_state"));

    let rpc = json!({
        "error": {"code": -32001, "message": "invalid token", "data": {"code": "unauthorized"}}
    });
    assert!(decode(rpc).unwrap_err().auth());

    let tool = |code: &str| {
        json!({
            "result": {
                "content": [{"type": "text", "text": format!("{{\"code\":\"{code}\",\"message\":\"detail\"}}")}],
                "isError": true
            }
        })
    };
    assert!(decode(tool("forbidden")).unwrap_err().auth());
    assert!(decode(tool("cross_project")).unwrap_err().auth());
    let profile = decode(tool("profile_forbidden")).unwrap_err();
    assert_eq!(profile.0, "profile_forbidden");
    assert!(!profile.auth());
    let stale = decode(tool("invalid_state")).unwrap_err();
    assert_eq!(stale.0, "invalid_state");
    assert!(!stale.auth());
}

#[tokio::test]
async fn unauthorized_handshake_fails_without_leaking_token() {
    let ctx = Setup::new(SetupOptions::default()).await;
    let out = ctx
        .run_validator(&[("ORCHESTRATOR_TOKEN", "wrong_token_sentinel")])
        .await;
    assert!(!out.status.success(), "unauthorized validator must fail");
    let stderr = stderr_of(&out);
    assert!(!stderr.contains("wrong_token_sentinel"));
    assert!(!stderr.contains(TOKEN));
    assert!(ctx.claims().is_empty());
    assert!(ctx.records().is_empty());
}

#[tokio::test]
async fn validation_passes_phases_checks_out_head_and_registers_artifacts() {
    let phases = json!([
        {
            "name": "build",
            "kind": "build",
            "cmd": [
                "/bin/bash",
                "-c",
                "set -eu; if env | grep -q '^ORCHESTRATOR_TOKEN='; then echo LEAK-$FOO; exit 9; fi; echo build-ok; echo FOO=$FOO; git rev-parse HEAD; cat app.txt"
            ],
            "env": {"FOO": "bar"}
        },
        {"name": "lua", "kind": "lua", "cmd": ["/bin/sh", "-c", "echo lua-ok"]},
        {"name": "server", "kind": "server", "cmd": "printf 'server-ok\\n'"},
        {"name": "smoke", "kind": "smoke", "cmd": "true"}
    ]);
    let ctx = Setup::new(with_phases(phases)).await;
    let out = ctx.run_validator(&[]).await;
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_eq!(ctx.validation("VAL-0001")["status"], "pass");
    let records = ctx.records();
    assert_eq!(records.len(), 4);
    let statuses: Vec<_> = records[..3]
        .iter()
        .map(|r| r["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, vec!["running", "running", "running"]);
    let final_record = records.last().unwrap();
    assert_eq!(final_record["status"], "pass");
    let final_phases = final_record["phases"].as_array().unwrap();
    let phase_statuses: Vec<_> = final_phases
        .iter()
        .map(|p| p["status"].as_str().unwrap())
        .collect();
    assert_eq!(phase_statuses, vec!["pass", "pass", "pass", "pass"]);
    for phase in final_phases {
        assert!(!phase["artifacts"].as_array().unwrap().is_empty());
    }
    assert!(final_record["summary"]
        .as_str()
        .unwrap()
        .contains("4/4 phases pass"));

    let artifacts = ctx.artifacts();
    let mut kinds: Vec<_> = artifacts
        .iter()
        .map(|a| a["kind"].as_str().unwrap().to_string())
        .collect();
    kinds.sort();
    assert_eq!(kinds, vec!["log", "log", "log", "log", "report"]);
    for artifact in &artifacts {
        assert_eq!(artifact["validation_id"], "VAL-0001");
        assert_eq!(artifact["ticket_id"], "T-1");
        assert_eq!(artifact["pr_id"], "PR-1");
        let path = artifact["path"].as_str().unwrap();
        assert!(Path::new(path).exists(), "artifact missing: {path}");
        let content = fs::read_to_string(path).unwrap();
        assert!(!content.contains(TOKEN), "token leaked into artifact");
    }
    let build_log = fs::read_to_string(artifacts[0]["path"].as_str().unwrap()).unwrap();
    assert!(build_log.contains("build-ok"));
    assert!(build_log.contains("FOO=bar"));
    assert!(build_log.contains(&ctx.repo_first_sha()));
    assert!(build_log.contains("v1"));
    assert!(!build_log.contains("v2\n"));
    assert!(!build_log.contains("LEAK-bar"));
    let lua_log = fs::read_to_string(artifacts[1]["path"].as_str().unwrap()).unwrap();
    assert!(lua_log.contains("lua-ok"));
    let leftover: Vec<_> = fs::read_dir(&ctx.work_dir).unwrap().collect();
    assert!(leftover.is_empty(), "checkout was not cleaned");
}

impl Setup {
    fn repo_first_sha(&self) -> String {
        git(&self.repo, &["rev-parse", "main"]).trim().to_string()
    }
}

#[tokio::test]
async fn validator_executes_effective_validation_config_from_claim() {
    let options = SetupOptions {
        validation_config: json!({
            "phases": [{"name": "legacy", "kind": "build", "cmd": "exit 9"}]
        }),
        claim_validation_config: Some(json!({
            "required": true,
            "phases": [{"name": "profile-build", "kind": "build", "cmd": "echo effective-profile-phase"}]
        })),
        ..Default::default()
    };
    let ctx = Setup::new(options).await;
    let out = ctx.run_validator(&[]).await;
    assert!(out.status.success(), "{}", stderr_of(&out));
    let records = ctx.records();
    let final_record = records.last().unwrap();
    assert_eq!(final_record["status"], "pass");
    let names: Vec<_> = final_record["phases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["profile-build"]);
    let log = fs::read_to_string(ctx.artifacts()[0]["path"].as_str().unwrap()).unwrap();
    assert!(log.contains("effective-profile-phase"));
}

#[tokio::test]
async fn validator_exposes_only_declared_stack_endpoint_env_to_phases() {
    let options = SetupOptions {
        validation_config: json!({
            "phases": [{
                "name": "stack",
                "kind": "smoke",
                "cmd": "test \"$PROJECT_DB_HOST\" = db && test \"$PROJECT_DB_PORT\" = 3306 && test -z \"${PROJECT_DB_PASSWORD:-}\" && test -z \"${WORKER_DB_PASSWORD:-}\""
            }]
        }),
        claim_stack: Some(json!({
            "mode": "compose",
            "services": [{"name": "db", "role": "database"}],
            "endpoints": [
                {"service": "db", "host_env": "PROJECT_DB_HOST", "port_env": "PROJECT_DB_PORT", "port": 3306},
                {"service": "db", "host_env": "WORKER_DB_PASSWORD", "port_env": "PROJECT_EXTRA_PORT", "port": 3307}
            ]
        })),
        extra_env: vec![
            ("PROJECT_DB_HOST".into(), "db".into()),
            ("PROJECT_DB_PORT".into(), "3306".into()),
            ("PROJECT_DB_PASSWORD".into(), "secret-marker".into()),
            ("WORKER_DB_PASSWORD".into(), "secret-marker".into()),
        ],
        ..Default::default()
    };
    let ctx = Setup::new(options).await;
    let out = ctx.run_validator(&[]).await;
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_eq!(ctx.validation("VAL-0001")["status"], "pass");
    for artifact in ctx.artifacts() {
        let content = fs::read_to_string(artifact["path"].as_str().unwrap()).unwrap();
        assert!(
            !content.contains("secret-marker"),
            "secret leaked into artifact"
        );
    }
}

#[tokio::test]
async fn validator_excludes_agent_and_package_paths_from_stack_endpoints() {
    let keys = [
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
    let endpoints: Vec<_> = keys
        .iter()
        .map(|key| json!({"host_env": "PROJECT_DB_HOST", "port_env": key}))
        .collect();
    let mut cmd = String::from("set -eu; test \"$PROJECT_DB_HOST\" = db\n");
    for key in keys {
        if key == "XDG_CACHE_HOME" || key == "XDG_CONFIG_HOME" {
            cmd.push_str(&format!("test \"${{{key}:-}}\" != /fixture/operator\n"));
        } else {
            cmd.push_str(&format!("test -z \"${{{key}:-}}\"\n"));
        }
    }
    let mut extra_env: Vec<(String, String)> = keys
        .iter()
        .map(|k| ((*k).to_string(), "/fixture/operator".to_string()))
        .collect();
    extra_env.push(("PROJECT_DB_HOST".into(), "db".into()));
    let options = SetupOptions {
        validation_config: json!({
            "phases": [{"name": "stack-paths", "kind": "smoke", "cmd": cmd}]
        }),
        claim_stack: Some(json!({"endpoints": endpoints})),
        extra_env,
        ..Default::default()
    };
    let ctx = Setup::new(options).await;
    let out = ctx.run_validator(&[]).await;
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_eq!(ctx.validation("VAL-0001")["status"], "pass");
}

#[tokio::test]
async fn failure_interrupts_following_phases_marks_skip_and_records_failure() {
    let options = with_phases(json!([
        {"name": "build", "kind": "build", "cmd": "echo failed >&2; exit 3"},
        {"name": "lua", "kind": "lua", "cmd": "echo must-not-run"},
        {"name": "smoke", "kind": "smoke", "cmd": "true"}
    ]));
    let ctx = Setup::new(options).await;
    let out = ctx.run_validator(&[]).await;
    assert!(out.status.success(), "{}", stderr_of(&out));
    let records = ctx.records();
    let final_record = records.last().unwrap();
    assert_eq!(final_record["status"], "fail");
    let phases: Vec<_> = final_record["phases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["name"].as_str().unwrap().to_string(),
                p["status"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        phases,
        vec![
            ("build".into(), "fail".into()),
            ("lua".into(), "skip".into()),
            ("smoke".into(), "skip".into())
        ]
    );
    assert!(final_record["phases"][0]["summary"]
        .as_str()
        .unwrap()
        .contains("exit=3"));
    assert!(final_record["summary"]
        .as_str()
        .unwrap()
        .contains("phase build failed"));
    let artifacts = ctx.artifacts();
    let mut kinds: Vec<_> = artifacts
        .iter()
        .map(|a| a["kind"].as_str().unwrap().to_string())
        .collect();
    kinds.sort();
    assert_eq!(kinds, vec!["log", "report"]);
    let log = fs::read_to_string(artifacts[0]["path"].as_str().unwrap()).unwrap();
    assert!(log.contains("failed"));
    assert!(!log.contains("must-not-run"));
    assert_eq!(ctx.validation("VAL-0001")["status"], "fail");
}

#[tokio::test]
async fn timeout_terminates_process_and_fails_phase() {
    let options = with_phases(json!([
        {"name": "long", "kind": "smoke", "cmd": ["/bin/sleep", "10"], "timeout_secs": 1}
    ]));
    let ctx = Setup::new(options).await;
    let started = Instant::now();
    let out = ctx.run_validator(&[]).await;
    let elapsed = started.elapsed();
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(
        elapsed < Duration::from_secs(8),
        "timeout took too long: {elapsed:?}"
    );
    let records = ctx.records();
    let final_record = records.last().unwrap();
    assert_eq!(final_record["status"], "fail");
    assert!(final_record["phases"][0]["summary"]
        .as_str()
        .unwrap()
        .contains("timeout after 1s"));
    let log = fs::read_to_string(ctx.artifacts()[0]["path"].as_str().unwrap()).unwrap();
    assert!(log.contains("timed_out: true"));
}

#[tokio::test]
async fn visual_timeout_terminates_wm_together_with_harness() {
    let options = with_phases(json!([
        {"name": "visual", "kind": "visual", "screenshots": false, "timeout_secs": 2, "cmd": "sleep 30"}
    ]));
    let ctx = Setup::new(options).await;
    let fake_bin = ctx.tmp_path().join("fake-bin");
    write_script(
        &fake_bin.join("Xvfb"),
        "#!/bin/sh\necho 77 >&3\nexec sleep 30\n",
    );
    write_script(&fake_bin.join("xdpyinfo"), "#!/bin/sh\nexit 0\n");
    let marker = ctx.tmp_path().join("wm.pid");
    let phase_path = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let wm_cmd = format!("echo $$ > '{}'; exec sleep 30", marker.display());
    let out = ctx
        .run_validator(&[
            ("VALIDATOR_PHASE_PATH", &phase_path),
            ("VALIDATOR_WM_CMD", &wm_cmd),
            ("VALIDATOR_WM_SETTLE_SECS", "0"),
        ])
        .await;
    assert!(out.status.success(), "{}", stderr_of(&out));
    let records = ctx.records();
    let final_record = records.last().unwrap();
    assert!(final_record["phases"][0]["summary"]
        .as_str()
        .unwrap()
        .contains("timeout"));
    let pid: i32 = fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
    assert!(pid > 1);
    let mut alive = true;
    for _ in 0..40 {
        if !process_alive(pid) {
            alive = false;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    if alive {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    assert!(!alive, "WM process {pid} survived visual timeout");
}

#[tokio::test]
async fn resume_after_sigkill_cleans_abandoned_validation_checkout() {
    let options = with_phases(json!([
        {"name": "build", "kind": "build", "cmd": "pwd > \"$MARKER\"; sleep 0.3"}
    ]));
    let ctx = Setup::new(options).await;
    let marker = ctx.tmp_path().join("checkout-marker");
    ctx.set_validation_config(json!({
        "phases": [{
            "name": "build",
            "kind": "build",
            "cmd": "pwd > \"$MARKER\"; sleep 0.3",
            "env": {"MARKER": marker.to_string_lossy()}
        }]
    }));
    let mut first = ctx.validator_command().kill_on_drop(true).spawn().unwrap();
    let mut seen = false;
    for _ in 0..200 {
        if marker.exists() {
            seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    if !seen {
        let _ = first.kill().await;
        let _ = first.wait().await;
        panic!("phase never wrote checkout marker");
    }
    unsafe {
        libc::kill(first.id().unwrap() as i32, libc::SIGKILL);
    }
    let status = first.wait().await.unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    // Let the orphaned phase helper from the killed supervisor finish its sleep.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let checkout = fs::read_to_string(&marker).unwrap().trim().to_string();
    assert!(checkout.starts_with(&ctx.work_dir.to_string_lossy().to_string()));
    assert!(Path::new(&checkout).exists());

    let second = ctx.run_validator(&[]).await;
    assert!(second.status.success(), "{}", stderr_of(&second));
    assert_eq!(ctx.claims().last().unwrap()["resumed"], true);
    assert_eq!(ctx.records().last().unwrap()["status"], "pass");
    assert!(!Path::new(&checkout).exists());
}

#[tokio::test]
async fn invalid_configuration_fails_closed_without_running_anything() {
    let options = with_phases(json!([
        {"name": "escape", "kind": "smoke", "cmd": "true", "cwd": "../outside"}
    ]));
    let ctx = Setup::new(options).await;
    let out = ctx.run_validator(&[]).await;
    assert!(out.status.success(), "{}", stderr_of(&out));
    let records = ctx.records();
    let final_record = records.last().unwrap();
    assert_eq!(final_record["status"], "fail");
    assert_eq!(final_record["phases"][0]["name"], "config");
    assert_eq!(final_record["phases"][0]["status"], "fail");
    assert!(final_record["summary"]
        .as_str()
        .unwrap()
        .contains("invalid cwd"));
    let kinds: Vec<_> = ctx
        .artifacts()
        .iter()
        .map(|a| a["kind"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, vec!["report"]);
    assert_eq!(ctx.claims().len(), 1);
}

#[tokio::test]
async fn missing_head_sha_in_trusted_cache_fails_at_checkout() {
    let options = SetupOptions {
        head_sha: Some("0".repeat(40)),
        ..Default::default()
    };
    let ctx = Setup::new(options).await;
    let out = ctx.run_validator(&[]).await;
    assert!(out.status.success(), "{}", stderr_of(&out));
    let records = ctx.records();
    let final_record = records.last().unwrap();
    assert_eq!(final_record["status"], "fail");
    assert_eq!(final_record["phases"][0]["name"], "checkout");
    assert_eq!(final_record["phases"][0]["status"], "fail");
    assert_eq!(final_record["phases"][1]["status"], "skip");
    assert!(final_record["summary"]
        .as_str()
        .unwrap()
        .contains("trusted checkout"));
    let artifacts = ctx.artifacts();
    let mut kinds: Vec<_> = artifacts
        .iter()
        .map(|a| a["kind"].as_str().unwrap().to_string())
        .collect();
    kinds.sort();
    assert_eq!(kinds, vec!["log", "report"]);
    assert!(fs::read_to_string(artifacts[0]["path"].as_str().unwrap())
        .unwrap()
        .contains("trusted checkout"));
}

#[tokio::test]
async fn visual_phase_uses_harness_and_registers_valid_screenshots() {
    let options = with_phases(json!([{
        "name": "visual",
        "kind": "visual",
        "cmd": [
            "/bin/bash",
            "-c",
            "set -eu; test -n \"$DISPLAY\"; echo \"display=$DISPLAY\"; \"$VALIDATOR_SCREENSHOT_HELPER\" app-test; echo visual-ok"
        ],
        "screenshots": true
    }]));
    let ctx = Setup::new(options).await;
    let fake_bin = ctx.tmp_path().join("fake-bin");
    let png_fixture = ctx.tmp_path().join("fixture.png");
    fs::write(&png_fixture, png_bytes(2, 3)).unwrap();
    write_script(
        &fake_bin.join("Xvfb"),
        "#!/bin/bash\nif [ \"$1\" = \"-displayfd\" ]; then echo 77 >&3; fi\nexec /bin/sleep 30\n",
    );
    write_script(&fake_bin.join("xdpyinfo"), "#!/bin/sh\nexit 0\n");
    write_script(
        &fake_bin.join("scrot"),
        &format!(
            "#!/bin/bash\nout=\"${{@: -1}}\"\ncp '{}' \"$out\"\n",
            png_fixture.display()
        ),
    );
    let phase_path = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = ctx
        .run_validator(&[
            ("VALIDATOR_PHASE_PATH", &phase_path),
            ("VALIDATOR_WM_CMD", "exec /bin/sleep 30"),
            ("VALIDATOR_WM_SETTLE_SECS", "0"),
        ])
        .await;
    assert!(out.status.success(), "{}", stderr_of(&out));
    let records = ctx.records();
    let final_record = records.last().unwrap();
    assert_eq!(final_record["status"], "pass", "{final_record}");
    assert_eq!(final_record["phases"][0]["status"], "pass");
    assert!(final_record["phases"][0]["summary"]
        .as_str()
        .unwrap()
        .contains("3 screenshot"));
    let artifacts = ctx.artifacts();
    let screenshots: Vec<_> = artifacts
        .iter()
        .filter(|a| a["kind"] == "screenshot")
        .collect();
    assert_eq!(screenshots.len(), 3);
    let filenames: Vec<_> = screenshots
        .iter()
        .map(|a| a["metadata"]["filename"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        filenames,
        vec!["00-initial.png", "99-final.png", "app-test.png"]
    );
    let mut paths = std::collections::HashSet::new();
    for shot in &screenshots {
        assert_eq!(shot["mime"], "image/png");
        assert_eq!(shot["metadata"]["width"], 2);
        assert_eq!(shot["metadata"]["height"], 3);
        let path = shot["path"].as_str().unwrap();
        assert!(Path::new(path).exists());
        assert!(
            paths.insert(path.to_string()),
            "screenshots must be distinct files"
        );
    }
    let log_artifact = artifacts
        .iter()
        .find(|a| a["kind"] == "log")
        .expect("missing phase log");
    let log = fs::read_to_string(log_artifact["path"].as_str().unwrap()).unwrap();
    assert!(log.contains("display=:77"));
    assert!(log.contains("visual-ok"));
}

#[tokio::test]
async fn relative_checkout_source_escaping_source_root_fails_closed() {
    let options = SetupOptions {
        checkout_source: Some("../outside".into()),
        checkout_source_relative: true,
        validation_config: json!({
            "phases": [{"name": "smoke", "kind": "smoke", "cmd": "echo must-not-run"}]
        }),
        ..Default::default()
    };
    let ctx = Setup::new(options).await;
    let out = ctx.run_validator(&[]).await;
    assert!(out.status.success(), "{}", stderr_of(&out));
    let records = ctx.records();
    let final_record = records.last().unwrap();
    assert_eq!(final_record["status"], "fail");
    assert_eq!(final_record["phases"][0]["name"], "checkout");
    assert!(final_record["summary"]
        .as_str()
        .unwrap()
        .contains("invalid relative checkout_source"));
    let log = fs::read_to_string(ctx.artifacts()[0]["path"].as_str().unwrap()).unwrap();
    assert!(!log.contains("must-not-run"));
}

#[tokio::test]
async fn background_processes_from_phase_are_terminated_at_the_end() {
    let pid_dir = TempDir::new("validator-bgpid");
    let pid_file = pid_dir.path().join("bg.pid");
    let options = with_phases(json!([{
        "name": "bg",
        "kind": "smoke",
        "cmd": "sleep 30 >/dev/null 2>&1 & echo $! > \"$BG_PID_FILE\"; exit 0",
        "env": {"BG_PID_FILE": pid_file.to_string_lossy()}
    }]));
    let ctx = Setup::new(options).await;
    let out = ctx.run_validator(&[]).await;
    assert!(out.status.success(), "{}", stderr_of(&out));
    let records = ctx.records();
    let final_record = records.last().unwrap();
    assert_eq!(final_record["status"], "pass", "{final_record}");
    let pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid > 0, "invalid pid: {pid}");
    let mut alive = true;
    for _ in 0..40 {
        if !process_alive(pid) {
            alive = false;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    if alive {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    assert!(!alive, "background process {pid} survived the phase");
}
