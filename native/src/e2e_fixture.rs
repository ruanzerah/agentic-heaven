//! Dependency-free provider mock and E2E assertions used by `e2e/run.sh`.
//!
//! Subcommands: `model`, `check <step>`, `token` and `health`.

use anyhow::{bail, Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::DefaultBodyLimit,
    http::{header::AUTHORIZATION, header::CONTENT_TYPE, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::any,
    Router,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{io::Read, time::Duration};

const MODEL_AUTH: &str = "Bearer provider-test";
const BOLT_TOOLS: &str =
    "bash,codemode,edit,find,grep,list_prs,ls,open_pr,post_chat,read,tool_search,write";
const CHECK_COMMAND: &str = r#"set -eu
test "$(id -u)" = 10001
test -z "${ORCHESTRATOR_TOKEN:-}"
test ! -w /workspace-src/repos/default/.git
test ! -r /data/state.json
test "$DISPLAY" = ":91"
test "$WORKER_DB_HOST" = "worker-db"
getent hosts worker-db >/dev/null
xdpyinfo >/dev/null
scrot /tmp/check.png
test -s /tmp/check.png
for dir in /workspace /data/agent /workspace-shared/incoming/default; do
  test ! -e "$dir/marker" || test "$(cat "$dir/marker")" = "$DISPLAY"
  echo "$DISPLAY" > "$dir/marker"
done
db() { MYSQL_PWD="$WORKER_DB_PASSWORD" mariadb -h "$WORKER_DB_HOST" -P "$WORKER_DB_PORT" -u "$WORKER_DB_USER" "$WORKER_DB_NAME" -NBe "$1"; }
db "CREATE TABLE IF NOT EXISTS marker (id INT PRIMARY KEY, display_id VARCHAR(8)); INSERT IGNORE INTO marker VALUES (1, '$DISPLAY')"
test "$(db 'SELECT display_id FROM marker')" = "$DISPLAY"
echo "$DISPLAY" > "$(git branch --show-current | cut -d/ -f2).txt"
echo CHECK_OK"#;
const CORE_CHECK_COMMAND: &str = r#"set -eu
test "$(id -u)" = 10001
test -z "${ORCHESTRATOR_TOKEN:-}"
test -z "${DISPLAY:-}"
test -z "${WORKER_DB_HOST:-}"
test -z "${WORKER_DB_PASSWORD:-}"
! getent hosts worker-db >/dev/null
test ! -w /workspace-src/repos/__PROJECT__/.git
test ! -r /data/state.json
for dir in /workspace /data/agent /workspace-shared/incoming/__PROJECT__; do
  test ! -e "$dir/marker" || test "$(cat "$dir/marker")" = CORE_OK
  echo CORE_OK > "$dir/marker"
done
echo CORE_OK > "$(git branch --show-current | cut -d/ -f2).txt"
echo CHECK_OK"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixtureProfile {
    Sample,
    Core,
}

impl FixtureProfile {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "sample" => Ok(Self::Sample),
            "core" => Ok(Self::Core),
            other => bail!("invalid E2E_FIXTURE_PROFILE: {other} (expected sample|core)"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixtureConfig {
    pub project_id: String,
    pub profile: FixtureProfile,
}

impl Default for FixtureConfig {
    fn default() -> Self {
        Self {
            project_id: "default".into(),
            profile: FixtureProfile::Sample,
        }
    }
}

impl FixtureConfig {
    pub fn new(project_id: impl Into<String>, profile: FixtureProfile) -> Result<Self> {
        let project_id = project_id.into();
        let valid = !project_id.is_empty()
            && project_id.len() <= 63
            && project_id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && (project_id.as_bytes()[0].is_ascii_lowercase()
                || project_id.as_bytes()[0].is_ascii_digit());
        anyhow::ensure!(valid, "invalid project id: use ^[a-z0-9][a-z0-9-]{{0,62}}$");
        Ok(Self {
            project_id,
            profile,
        })
    }

    pub fn from_env() -> Result<Self> {
        let project_id =
            std::env::var("E2E_FIXTURE_PROJECT_ID").unwrap_or_else(|_| "default".into());
        let profile = std::env::var("E2E_FIXTURE_PROFILE").unwrap_or_else(|_| "sample".into());
        Self::new(project_id, FixtureProfile::parse(&profile)?)
    }

    fn repo_path(&self) -> String {
        format!("/data/workspace/repos/{}", self.project_id)
    }

    fn check_command(&self) -> String {
        match self.profile {
            FixtureProfile::Sample => CHECK_COMMAND.replace("default", &self.project_id),
            FixtureProfile::Core => CORE_CHECK_COMMAND.replace("__PROJECT__", &self.project_id),
        }
    }

    fn is_core(&self) -> bool {
        self.profile == FixtureProfile::Core
    }
}

#[derive(Debug, Serialize, Default)]
struct Delta {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<StreamToolCall>>,
}

#[derive(Debug, Serialize)]
struct StreamToolCall {
    index: u32,
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    function: FunctionCall,
}

#[derive(Debug, Serialize)]
struct FunctionCall {
    name: String,
    arguments: String,
}

#[derive(Debug, Serialize)]
struct Choice {
    index: u32,
    delta: Delta,
    finish_reason: Option<String>,
}

#[derive(Debug, Serialize)]
struct Chunk {
    id: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<Value>,
    object: &'static str,
    choices: Vec<Choice>,
}

struct Step {
    name: &'static str,
    args: String,
    marker: String,
}

fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap()
}

fn bash_check_args(config: &FixtureConfig) -> String {
    format!(r#"{{"command":{}}}"#, json_string(&config.check_command()))
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn find_bolt_label(serialized: &str) -> Option<char> {
    const NEEDLE: &str = "Bolt RPC ";
    let bytes = serialized.as_bytes();
    let mut from = 0;
    while let Some(offset) = serialized[from..].find(NEEDLE) {
        let at = from + offset + NEEDLE.len();
        if at < bytes.len() && (bytes[at] == b'A' || bytes[at] == b'B') {
            let after = at + 1;
            let boundary = after >= bytes.len()
                || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
            if boundary {
                return Some(bytes[at] as char);
            }
        }
        from += offset + 1;
    }
    None
}

fn bolt_label(messages: &[Value]) -> Option<char> {
    for message in messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
    {
        let Some(content) = message.get("content") else {
            continue;
        };
        let serialized = serde_json::to_string(content).unwrap_or_default();
        if let Some(label) = find_bolt_label(&serialized) {
            return Some(label);
        }
    }
    None
}

fn bolt_tools_ok(tools: Option<&Value>) -> bool {
    let Some(Value::Array(items)) = tools else {
        return false;
    };
    let mut names = Vec::with_capacity(items.len());
    for tool in items {
        let Some(name) = tool
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
        else {
            return false;
        };
        names.push(name.to_owned());
    }
    names.sort();
    names.join(",") == BOLT_TOOLS
}

fn content_json(message: &Value) -> String {
    match message.get("content") {
        Some(content) => serde_json::to_string(content).unwrap_or_default(),
        None => "undefined".into(),
    }
}

fn steps_for(bolt: Option<char>, config: &FixtureConfig) -> Vec<Step> {
    let label = bolt
        .map(|c| c.to_string())
        .unwrap_or_else(|| "undefined".into());
    vec![
        Step {
            name: "post_chat",
            args: format!(
                r#"{{"message":{}}}"#,
                json_string(&format!("BOLT_CHAT_OK_{label}"))
            ),
            marker: "message_id".into(),
        },
        Step {
            name: "write",
            args: r#"{"path":"bolt.txt","content":"BOLT_PENDING\n"}"#.into(),
            marker: "bolt.txt".into(),
        },
        Step {
            name: "read",
            args: r#"{"path":"bolt.txt"}"#.into(),
            marker: "BOLT_PENDING".into(),
        },
        Step {
            name: "edit",
            args: format!(
                r#"{{"path":"bolt.txt","edits":[{{"oldText":"BOLT_PENDING","newText":{}}}]}}"#,
                json_string(&format!("BOLT_RPC_OK_{label}"))
            ),
            marker: "bolt.txt".into(),
        },
        Step {
            name: "ls",
            args: "{}".into(),
            marker: "bolt.txt".into(),
        },
        Step {
            name: "find",
            args: r#"{"pattern":"*.txt"}"#.into(),
            marker: "bolt.txt".into(),
        },
        Step {
            name: "grep",
            args: r#"{"pattern":"BOLT_RPC"}"#.into(),
            marker: format!("BOLT_RPC_OK_{label}"),
        },
        Step {
            name: "bash",
            args: bash_check_args(config),
            marker: "CHECK_OK".into(),
        },
        Step {
            name: "codemode",
            args: r#"{"code":"return await tools.read({path:\"bolt.txt\"})"}"#.into(),
            marker: format!("BOLT_RPC_OK_{label}"),
        },
        Step {
            name: "open_pr",
            args: format!(
                r#"{{"title":{}}}"#,
                json_string(&format!("Immediate Bolt {label}"))
            ),
            marker: "pr_id".into(),
        },
    ]
}

fn push_chunk(sse: &mut String, model: &Option<Value>, delta: Delta, finish_reason: Option<&str>) {
    let chunk = Chunk {
        id: "fixture",
        model: model.clone(),
        object: "chat.completion.chunk",
        choices: vec![Choice {
            index: 0,
            delta,
            finish_reason: finish_reason.map(str::to_owned),
        }],
    };
    sse.push_str("data: ");
    sse.push_str(&serde_json::to_string(&chunk).unwrap());
    sse.push_str("\n\n");
}

fn tool_delta(index: u32, name: &str, args: &str) -> Delta {
    Delta {
        tool_calls: Some(vec![StreamToolCall {
            index: 0,
            id: format!("call_{index}"),
            kind: "function",
            function: FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        }]),
        ..Delta::default()
    }
}

fn allowed_path_not_found(headers: &HeaderMap) -> StatusCode {
    if headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) == Some(MODEL_AUTH) {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::UNAUTHORIZED
    }
}

async fn health_handler(uri: Uri, headers: HeaderMap) -> Response {
    if uri.query().is_some() {
        return allowed_path_not_found(&headers).into_response();
    }
    "ok".into_response()
}

async fn completions(
    axum::extract::State(config): axum::extract::State<FixtureConfig>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if uri.query().is_some() {
        return allowed_path_not_found(&headers).into_response();
    }
    if headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(MODEL_AUTH) {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(Body::empty())
            .unwrap();
    }
    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Body::empty())
            .unwrap();
    };
    let messages = request
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let model = request.get("model").cloned();
    let tools = request.get("tools");

    if !truthy(request.get("stream")) {
        let content = if model.as_ref().and_then(Value::as_str) == Some("planner") {
            r#"{"reply":"PM_OK","actions":[]}"#
        } else {
            r#"{"decision":"approve","summary":"ok","comments":[]}"#
        };
        let out = format!(
            r#"{{"choices":[{{"message":{{"role":"assistant","content":{}}}}}]}}"#,
            serde_json::to_string(content).unwrap()
        );
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(out))
            .unwrap();
    }

    let bolt = bolt_label(&messages);
    if bolt.is_some() && !bolt_tools_ok(tools) {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Body::from("unexpected Bolt tool profile"))
            .unwrap();
    }
    let result = messages
        .iter()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("tool"));
    if let Some(result) = result {
        if bolt.is_none()
            && !serde_json::to_string(result)
                .unwrap_or_default()
                .contains("CHECK_OK")
        {
            eprintln!("{}", js_string(result.get("content")));
            return Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Body::from("worker check failed"))
                .unwrap();
        }
    }
    let results: Vec<&Value> = messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
        .collect();
    let steps = steps_for(bolt, &config);
    if bolt.is_some() {
        let failed = results.iter().enumerate().find(|(i, message)| {
            steps
                .get(*i)
                .is_none_or(|step| !content_json(message).contains(&step.marker))
        });
        if let Some((i, _)) = failed {
            eprintln!(
                "unexpected Bolt result: {}",
                steps.get(i).map(|s| s.name).unwrap_or("undefined")
            );
            return Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Body::from("unexpected Bolt tool result"))
                .unwrap();
        }
    }

    let mut sse = String::new();
    push_chunk(
        &mut sse,
        &model,
        Delta {
            role: Some("assistant"),
            ..Delta::default()
        },
        None,
    );
    let step = if bolt.is_some() {
        steps.get(results.len())
    } else {
        None
    };
    if let Some(step) = step {
        push_chunk(
            &mut sse,
            &model,
            tool_delta(results.len() as u32 + 1, step.name, &step.args),
            None,
        );
    } else if result.is_some() {
        push_chunk(
            &mut sse,
            &model,
            Delta {
                content: Some("Verified.".into()),
                ..Delta::default()
            },
            None,
        );
    } else {
        push_chunk(
            &mut sse,
            &model,
            tool_delta(1, "bash", &bash_check_args(&config)),
            None,
        );
    }
    let finish = if result.is_some() && step.is_none() {
        "stop"
    } else {
        "tool_calls"
    };
    push_chunk(&mut sse, &model, Delta::default(), Some(finish));
    sse.push_str("data: [DONE]\n\n");
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/event-stream")
        .body(Body::from(sse))
        .unwrap()
}

async fn not_found(headers: HeaderMap) -> StatusCode {
    allowed_path_not_found(&headers)
}

fn model_router(config: FixtureConfig) -> Router {
    Router::new()
        .route("/health", any(health_handler))
        .route("/v1/chat/completions", any(completions))
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(32 << 20))
        .with_state(config)
}

pub async fn serve_model(listener: tokio::net::TcpListener) -> Result<()> {
    serve_model_with_config(listener, FixtureConfig::default()).await
}

pub async fn serve_model_with_config(
    listener: tokio::net::TcpListener,
    config: FixtureConfig,
) -> Result<()> {
    axum::serve(listener, model_router(config)).await?;
    Ok(())
}

pub async fn health(url: &str) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .no_proxy()
        .build()?;
    let response = client.get(url).send().await?;
    anyhow::ensure!(response.status().is_success(), "health check failed");
    Ok(())
}

pub fn parse_token(input: &str) -> Result<String> {
    let value: Value = serde_json::from_str(input).context("invalid token JSON")?;
    let token = value
        .get("token")
        .and_then(Value::as_str)
        .context("missing token")?;
    Ok(token.to_owned())
}

pub fn run_token() -> Result<()> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    println!("{}", parse_token(&input)?);
    Ok(())
}

fn read_stdin() -> Result<String> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    Ok(input)
}

fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn required_field<'a>(value: &'a Value, key: &str) -> Result<&'a Value> {
    value
        .get(key)
        .filter(|field| !field.is_null())
        .with_context(|| format!("missing {key}"))
}

fn field_equals(value: &Value, key: &str, expected: &Value) -> bool {
    required_field(value, key).ok() == Some(expected)
}

fn same_field(left: &Value, right: &Value, key: &str) -> bool {
    match (required_field(left, key), required_field(right, key)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn mount_denied(logs: &str) -> bool {
    for line in logs.split(['\n', '\r']) {
        let line = line.to_ascii_lowercase();
        if let Some(pos) = line.find("mount: ") {
            if line[pos + 7..].contains("permission denied") {
                return true;
            }
        }
    }
    false
}

fn pr_diff(value: &Value) -> Result<&str> {
    value
        .get("diff")
        .and_then(Value::as_str)
        .context("missing diff")
}

fn bolt_ok_lines(diff: &str) -> Vec<String> {
    diff.split('\n')
        .filter_map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            line.starts_with("+BOLT_RPC_OK_").then(|| line.to_string())
        })
        .collect()
}

const ORCHESTRATOR_URL: &str = "http://orchestrator:8765/mcp";
const CONSOLE_URL: &str = "http://console:8080/api/chat";

struct Check {
    client: reqwest::Client,
    admin: String,
    owner: Option<String>,
    orchestrator_url: String,
    console_url: String,
    config: FixtureConfig,
}

impl Check {
    fn with_urls(
        admin: String,
        owner: Option<String>,
        orchestrator_url: &str,
        console_url: &str,
        config: FixtureConfig,
    ) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .no_proxy()
            .build()?;
        Ok(Self {
            client,
            admin,
            owner,
            orchestrator_url: orchestrator_url.to_string(),
            console_url: console_url.to_string(),
            config,
        })
    }

    fn owner_token(&self) -> &str {
        self.owner.as_deref().unwrap_or(&self.admin)
    }

    async fn call_as(&self, name: &str, args: Value, token: Option<&str>) -> Result<Value> {
        let mut arguments = serde_json::Map::new();
        arguments.insert("project_id".into(), json!(self.config.project_id));
        if let Some(object) = args.as_object() {
            for (key, value) in object {
                arguments.insert(key.clone(), value.clone());
            }
        } else if !args.is_null() {
            bail!("{name}: invalid arguments");
        }
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": name, "arguments": Value::Object(arguments)}
        });
        let token = token.unwrap_or(&self.admin);
        let response = self
            .client
            .post(&self.orchestrator_url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .json(&body)
            .send()
            .await
            .with_context(|| format!("{name}: request failed"))?;
        let raw = response
            .text()
            .await
            .with_context(|| format!("{name}: response failed"))?;
        let value: Value = serde_json::from_str(&raw)
            .with_context(|| format!("{name}: invalid response: {raw}"))?;
        if let Some(error) = value.get("error") {
            if truthy(Some(error)) {
                bail!("{name}: {}", serde_json::to_string(error)?);
            }
        }
        let result = value
            .get("result")
            .context(format!("{name}: missing result"))?;
        if truthy(result.get("isError")) {
            let shown = if value.get("error").is_some_and(|e| !e.is_null()) {
                value.get("error").cloned().unwrap_or(Value::Null)
            } else {
                result.get("content").cloned().unwrap_or(Value::Null)
            };
            bail!("{name}: {}", serde_json::to_string(&shown)?);
        }
        let text = result
            .get("content")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
            .with_context(|| format!("{name}: missing result content"))?;
        serde_json::from_str(text).with_context(|| format!("{name}: invalid result JSON"))
    }

    async fn call(&self, name: &str, args: Value) -> Result<Value> {
        self.call_as(name, args, None).await
    }

    async fn call_owner(&self, name: &str, args: Value) -> Result<Value> {
        self.call_as(name, args, Some(self.owner_token())).await
    }

    async fn ticket(&self, title: &str) -> Result<Value> {
        let acceptance = if self.config.is_core() {
            "Prove core Linux execution without a display or a private database"
        } else {
            "Prove access to the display and the private database"
        };
        self.call(
            "create_ticket",
            json!({
                "payload": {
                    "type": "feature",
                    "title": title,
                    "description": "Isolation test",
                    "acceptance_criteria": [acceptance],
                    "depends_on": [],
                    "status": "ready"
                }
            }),
        )
        .await
    }
}

pub async fn run_check(step: &str, input: &str) -> Result<()> {
    let config = FixtureConfig::from_env()?;
    run_check_with_urls_for(step, input, ORCHESTRATOR_URL, CONSOLE_URL, config).await
}

pub async fn run_check_with_urls(
    step: &str,
    input: &str,
    orchestrator_url: &str,
    console_url: &str,
) -> Result<()> {
    run_check_with_urls_for(
        step,
        input,
        orchestrator_url,
        console_url,
        FixtureConfig::default(),
    )
    .await
}

pub async fn run_check_with_urls_for(
    step: &str,
    input: &str,
    orchestrator_url: &str,
    console_url: &str,
    config: FixtureConfig,
) -> Result<()> {
    let trimmed = input.trim();
    let mut lines = trimmed.split('\n');
    let admin = lines.next().unwrap_or("").to_string();
    let owner = lines.next().map(str::to_string);
    let check = Check::with_urls(admin, owner, orchestrator_url, console_url, config)?;
    match step {
        "start" => {
            let phases = vec![
                json!({"name": "build", "kind": "build", "cmd": "echo 'int main(){}' | c++ -x c++ - -o check"}),
                json!({"name": "lua", "kind": "lua", "cmd": "lua5.1 -e 'assert(2+2==4)'"}),
                json!({"name": "server", "kind": "server", "cmd": r#"python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); s.listen()'"#}),
                json!({"name": "visual", "kind": "visual", "cmd": r#"xdpyinfo >/dev/null && "$VALIDATOR_SCREENSHOT_HELPER" scenario"#}),
                json!({"name": "smoke", "kind": "smoke", "cmd": "./check && grep -qx :91 T-*-attempt-*.txt"}),
            ];
            let (ci_config, validation_config) = if check.config.is_core() {
                (json!({}), json!({"required": false, "phases": []}))
            } else {
                (
                    json!({"cmd": "grep -qx :91 T-*-attempt-*.txt"}),
                    json!({"required": true, "phases": phases}),
                )
            };
            check
                .call(
                    "register_project",
                    json!({
                        "repo_path": check.config.repo_path(),
                        "ticket_ready_mode": "auto",
                        "human_approval_required": true,
                        "required_approvals": 1,
                        "smoke_test_cmd": "",
                        "ci_config": ci_config,
                        "validation_config": validation_config
                    }),
                )
                .await?;
            check.ticket("First").await?;
        }
        "chat" | "reply" => {
            let url = check.console_url.as_str();
            let http = reqwest::Client::builder().no_proxy().build()?;
            if step == "chat" {
                let response = http.get(url).send().await?;
                anyhow::ensure!(
                    response.status().as_u16() == 401,
                    "unauthenticated chat status"
                );
                let response = http
                    .post(url)
                    .bearer_auth("ui-test")
                    .json(&json!({"message": "Status?"}))
                    .send()
                    .await?;
                let status = response.status();
                let text = response.text().await?;
                anyhow::ensure!(status.as_u16() == 200, "{text}");
            } else {
                let response = http
                    .get(url)
                    .bearer_auth("ui-test")
                    .header(CONTENT_TYPE, "application/json")
                    .send()
                    .await?;
                let chat: Value = response.json().await.context("chat JSON")?;
                let list = chat.as_array().context("chat is not an array")?;
                let found = list.iter().any(|message| {
                    message.get("sender").and_then(Value::as_str) == Some("pm")
                        && message.get("message").and_then(Value::as_str) == Some("PM_OK")
                });
                anyhow::ensure!(found, "{}", serde_json::to_string(&chat)?);
                println!("E2E_CHAT_OK");
            }
        }
        "validate" => {
            let prs = check.call("list_prs", json!({})).await?;
            let list = prs.as_array().context("list_prs is not an array")?;
            anyhow::ensure!(list.len() == 1, "expected one PR");
            let pr = &list[0];
            anyhow::ensure!(
                field_equals(pr, "author_agent_id", &json!("worker")),
                "unexpected PR author"
            );
            let pr_id = required_field(pr, "pr_id")?.clone();
            let ci = check
                .call("wait_for_ci", json!({"pr_id": pr_id.clone()}))
                .await?;
            anyhow::ensure!(same_field(&ci, pr, "head_sha"), "CI head mismatch");
            if ci.get("status").and_then(Value::as_str) != Some("pass") {
                let logs = js_string(ci.get("logs"));
                let lower = logs.to_ascii_lowercase();
                let diagnostic = if mount_denied(&logs) {
                    "mount denied"
                } else if lower.contains("bwrap:") {
                    "bubblewrap startup"
                } else if lower.contains("cgroup") {
                    "cgroup"
                } else {
                    "unclassified CI failure"
                };
                bail!(
                    "CI {} status={} head={}: {}",
                    js_string(ci.get("ci_id")),
                    js_string(ci.get("status")),
                    js_string(ci.get("head_sha")),
                    diagnostic
                );
            }
            if check.config.is_core() {
                let validations = check
                    .call("list_validations", json!({"pr_id": pr_id.clone()}))
                    .await?;
                let validations = validations
                    .as_array()
                    .context("validations is not an array")?;
                anyhow::ensure!(
                    validations.is_empty(),
                    "core profile created unexpected validations"
                );
                let artifacts = check
                    .call("list_artifacts", json!({"pr_id": pr_id}))
                    .await?;
                let artifacts = artifacts.as_array().context("artifacts is not an array")?;
                anyhow::ensure!(
                    artifacts.is_empty(),
                    "core profile created unexpected artifacts"
                );
            } else {
                check
                    .call("request_validation", json!({"pr_id": pr_id}))
                    .await?;
            }
        }
        "merge" => {
            let prs = check.call("list_prs", json!({})).await?;
            let pr = prs
                .as_array()
                .and_then(|list| list.first())
                .context("missing PR")?;
            let pr_id = required_field(pr, "pr_id")?.clone();
            let head_sha = required_field(pr, "head_sha")?.clone();
            let validations = check
                .call("list_validations", json!({"pr_id": pr_id.clone()}))
                .await?;
            if check.config.is_core() {
                let validations = validations
                    .as_array()
                    .context("validations is not an array")?;
                anyhow::ensure!(
                    validations.is_empty(),
                    "core profile created unexpected validations"
                );
                let artifacts = check
                    .call("list_artifacts", json!({"pr_id": pr_id.clone()}))
                    .await?;
                let artifacts = artifacts.as_array().context("artifacts is not an array")?;
                anyhow::ensure!(
                    artifacts.is_empty(),
                    "core profile created unexpected artifacts"
                );
            } else {
                let validation = validations
                    .as_array()
                    .and_then(|list| list.first())
                    .context("missing validation")?;
                anyhow::ensure!(
                    same_field(validation, pr, "head_sha"),
                    "validation head mismatch"
                );
                anyhow::ensure!(
                    field_equals(validation, "status", &json!("pass")),
                    "{}",
                    serde_json::to_string(validation)?
                );
                let phases = validation
                    .get("phases")
                    .and_then(Value::as_array)
                    .context("missing phases")?;
                let statuses: Vec<Value> = phases
                    .iter()
                    .map(|p| required_field(p, "status").cloned())
                    .collect::<Result<_>>()?;
                anyhow::ensure!(
                    statuses == vec![json!("pass"); 5],
                    "unexpected validation phases"
                );
                let shots = check
                    .call(
                        "list_artifacts",
                        json!({
                            "pr_id": pr_id.clone(),
                            "validation_id": required_field(validation, "validation_id")?.clone(),
                            "kind": "screenshot"
                        }),
                    )
                    .await?;
                let shots = shots.as_array().context("artifacts is not an array")?;
                anyhow::ensure!(shots.len() == 3, "expected three screenshots");
                let artifact_id = js_string(shots[0].get("artifact_id"));
                let png = check
                    .call_owner("read_artifact", json!({"artifact_id": artifact_id}))
                    .await?;
                anyhow::ensure!(
                    field_equals(&png, "encoding", &json!("base64")),
                    "png encoding"
                );
                anyhow::ensure!(
                    png.get("content")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.starts_with("iVBOR")),
                    "png signature"
                );
            }
            let approval = check
                .call("request_approval", json!({"pr_id": pr_id.clone()}))
                .await?;
            anyhow::ensure!(
                same_field(&approval, pr, "head_sha"),
                "approval head mismatch"
            );
            match check
                .call("enqueue_merge", json!({"pr_id": pr_id.clone()}))
                .await
            {
                Ok(_) => bail!("enqueue_merge accepted without approval"),
                Err(err) => anyhow::ensure!(
                    format!("{err:#}").to_ascii_lowercase().contains("approval"),
                    "unexpected enqueue_merge error: {err:#}"
                ),
            }
            check
                .call_owner(
                    "decide_approval",
                    json!({
                        "approval_ids": [required_field(&approval, "approval_id")?],
                        "decision": "approve"
                    }),
                )
                .await?;
            check
                .call("enqueue_merge", json!({"pr_id": pr_id.clone()}))
                .await?;
            let processed = check.call("process_merge_queue", json!({})).await?;
            let actions = processed
                .get("actions")
                .and_then(Value::as_array)
                .context("missing merge actions")?;
            anyhow::ensure!(
                actions
                    .first()
                    .is_some_and(|a| field_equals(a, "status", &json!("merged"))),
                "{}",
                serde_json::to_string(&processed)?
            );
            let tickets = check.call("get_tickets", json!({})).await?;
            anyhow::ensure!(
                tickets
                    .as_array()
                    .and_then(|list| list.first())
                    .is_some_and(|t| field_equals(t, "status", &json!("done"))),
                "ticket is not done"
            );
            println!("E2E_ONE_OK {}", js_string(Some(&head_sha)));
            check.ticket("Second").await?;
            check.ticket("Third").await?;
        }
        "queue" => {
            let prs = check.call("list_prs", json!({"status": "open"})).await?;
            let list = prs.as_array().context("list_prs is not an array")?;
            anyhow::ensure!(list.len() == 2, "expected two open PRs");
            let authors: Vec<Value> = list
                .iter()
                .map(|p| required_field(p, "author_agent_id").cloned())
                .collect::<Result<_>>()?;
            anyhow::ensure!(
                authors == vec![json!("worker"), json!("worker")],
                "unexpected queue authors"
            );
            for key in ["head_sha", "branch", "ticket_id"] {
                let values: Vec<&Value> = list
                    .iter()
                    .map(|p| required_field(p, key))
                    .collect::<Result<_>>()?;
                let mut seen: Vec<&Value> = Vec::new();
                for value in values {
                    if !seen.contains(&value) {
                        seen.push(value);
                    }
                }
                anyhow::ensure!(seen.len() == 2, "duplicate {key}");
            }
            for pr in list {
                let sha = required_field(pr, "head_sha")?;
                let sha = sha.as_str().context("missing head_sha")?;
                anyhow::ensure!(
                    sha.len() == 40
                        && sha
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                    "invalid head_sha"
                );
                let diff = check
                    .call(
                        "get_pr_diff",
                        json!({"pr_id": required_field(pr, "pr_id")?}),
                    )
                    .await?;
                let diff = pr_diff(&diff)?;
                let expected = if check.config.is_core() {
                    "+CORE_OK"
                } else {
                    "+:91"
                };
                anyhow::ensure!(diff.contains(expected), "{diff}");
            }
            println!("E2E_QUEUE_OK");
        }
        "bolt-start" => {
            check.ticket("Bolt RPC A").await?;
            check.ticket("Bolt RPC B").await?;
        }
        "bolt-check" => {
            let tickets = check.call("get_tickets", json!({})).await?;
            let tickets = tickets.as_array().context("tickets is not an array")?;
            let prs = check.call("list_prs", json!({"status": "open"})).await?;
            let prs = prs.as_array().context("PRs is not an array")?;
            let messages = check.call("read_chat", json!({})).await?;
            let messages = messages.as_array().context("messages is not an array")?;
            let mut deliveries: Vec<Value> = Vec::new();
            for id in ["A", "B"] {
                let title = format!("Bolt RPC {id}");
                let target = tickets
                    .iter()
                    .find(|t| t.get("title").and_then(Value::as_str) == Some(title.as_str()))
                    .context(format!("missing ticket {title}"))?;
                anyhow::ensure!(
                    field_equals(target, "attempts", &json!(1)),
                    "unexpected attempts"
                );
                let ticket_id = required_field(target, "ticket_id")?;
                let matches: Vec<&Value> = prs
                    .iter()
                    .filter(|p| p.get("ticket_id") == Some(ticket_id))
                    .collect();
                anyhow::ensure!(matches.len() == 1, "expected one PR for {title}");
                let pr = matches[0];
                deliveries.push(pr.clone());
                anyhow::ensure!(
                    field_equals(pr, "title", &json!(format!("Immediate Bolt {id}"))),
                    "unexpected PR title"
                );
                let diff = check
                    .call(
                        "get_pr_diff",
                        json!({"pr_id": required_field(pr, "pr_id")?}),
                    )
                    .await?;
                let diff = pr_diff(&diff)?;
                let lines = bolt_ok_lines(diff);
                anyhow::ensure!(
                    lines == vec![format!("+BOLT_RPC_OK_{id}")],
                    "unexpected Bolt diff"
                );
                let marker = format!("BOLT_CHAT_OK_{id}");
                let senders: Vec<Value> = messages
                    .iter()
                    .filter(|m| field_equals(m, "message", &json!(marker)))
                    .map(|m| required_field(m, "sender").cloned())
                    .collect::<Result<_>>()?;
                anyhow::ensure!(
                    senders == vec![required_field(pr, "author_agent_id")?.clone()],
                    "unexpected Bolt chat marker"
                );
            }
            let authors: Vec<Value> = deliveries
                .iter()
                .map(|p| required_field(p, "author_agent_id").cloned())
                .collect::<Result<_>>()?;
            anyhow::ensure!(
                authors == vec![json!("worker"), json!("worker")],
                "unexpected Bolt authors"
            );
            anyhow::ensure!(
                deliveries[0].get("head_sha") != deliveries[1].get("head_sha"),
                "duplicate Bolt head_sha"
            );
            anyhow::ensure!(
                deliveries[0].get("branch") != deliveries[1].get("branch"),
                "duplicate Bolt branch"
            );
            println!("E2E_BOLT_OK");
        }
        _ => bail!("unknown step"),
    }
    Ok(())
}

pub async fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("model") => {
            let config = FixtureConfig::from_env()?;
            let listener = tokio::net::TcpListener::bind(("0.0.0.0", 4000)).await?;
            serve_model_with_config(listener, config).await
        }
        Some("check") => {
            let step = args.get(1).context("usage: e2e-fixture check <step>")?;
            let input = read_stdin()?;
            run_check(step, &input).await
        }
        Some("token") => run_token(),
        Some("health") => health("http://127.0.0.1:4000/health").await,
        _ => bail!("usage: e2e-fixture <model|check <step>|token|health>"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_diff_requires_diff_string() {
        assert_eq!(pr_diff(&json!({"diff": "+x"})).unwrap(), "+x");
        assert!(pr_diff(&json!({})).is_err());
        assert!(pr_diff(&json!({"diff": 1})).is_err());
    }

    #[test]
    fn bolt_label_requires_word_boundary() {
        assert_eq!(find_bolt_label(r#""Bolt RPC A""#), Some('A'));
        assert_eq!(find_bolt_label(r#""Bolt RPC B\n""#), Some('B'));
        assert_eq!(find_bolt_label(r#""Bolt RPC AB""#), None);
        assert_eq!(find_bolt_label(r#""Bolt RPC_""#), None);
        let messages = vec![
            json!({"role": "user", "content": "Bolt RPC X"}),
            json!({"role": "user", "content": "Bolt RPC B"}),
        ];
        assert_eq!(bolt_label(&messages), Some('B'));
    }

    #[test]
    fn mount_denied_matches_same_line_only() {
        assert!(mount_denied("mount: /x: permission denied"));
        assert!(mount_denied("MNT: mount: /x Permission Denied"));
        assert!(!mount_denied("mount: /x\npermission denied"));
        assert!(!mount_denied("permission denied"));
    }

    #[test]
    fn bolt_ok_lines_filters_and_normalizes_crlf() {
        let diff = "diff --git\r\n+BOLT_RPC_OK_A\r\n+BOLT_RPC_OK_OTHER\n-BOLT_RPC_OK_A\n";
        assert_eq!(
            bolt_ok_lines(diff),
            vec!["+BOLT_RPC_OK_A", "+BOLT_RPC_OK_OTHER"]
        );
    }

    #[test]
    fn steps_preserve_exact_names_markers_and_argument_order() {
        let steps = steps_for(Some('B'), &FixtureConfig::default());
        let names: Vec<&str> = steps.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            vec![
                "post_chat",
                "write",
                "read",
                "edit",
                "ls",
                "find",
                "grep",
                "bash",
                "codemode",
                "open_pr"
            ]
        );
        assert_eq!(steps[0].args, r#"{"message":"BOLT_CHAT_OK_B"}"#);
        assert_eq!(
            steps[1].args,
            r#"{"path":"bolt.txt","content":"BOLT_PENDING\n"}"#
        );
        assert_eq!(steps[2].args, r#"{"path":"bolt.txt"}"#);
        assert_eq!(
            steps[3].args,
            r#"{"path":"bolt.txt","edits":[{"oldText":"BOLT_PENDING","newText":"BOLT_RPC_OK_B"}]}"#
        );
        assert_eq!(steps[4].args, "{}");
        assert_eq!(steps[5].args, r#"{"pattern":"*.txt"}"#);
        assert_eq!(steps[6].args, r#"{"pattern":"BOLT_RPC"}"#);
        assert!(steps[7].args.starts_with(r#"{"command":"set -eu\n"#));
        assert_eq!(
            steps[8].args,
            r#"{"code":"return await tools.read({path:\"bolt.txt\"})"}"#
        );
        assert_eq!(steps[9].args, r#"{"title":"Immediate Bolt B"}"#);
    }

    #[test]
    fn required_fields_distinguish_missing_from_null() {
        let left = json!({"a": null});
        let right = json!({});
        assert!(!same_field(&left, &right, "a"));
        assert!(!same_field(&right, &left, "a"));
        assert!(!field_equals(&left, "a", &json!("x")));
        assert!(!field_equals(&right, "a", &Value::Null));
        assert!(!field_equals(&left, "a", &Value::Null));
        assert!(required_field(&left, "a").is_err());
        assert!(required_field(&right, "a").is_err());
        let valid = json!({"a": 1});
        assert!(field_equals(&valid, "a", &json!(1)));
        assert!(required_field(&valid, "a").is_ok());
    }

    #[test]
    fn fixture_config_defaults_and_validates_project_and_profile() {
        let default = FixtureConfig::default();
        assert_eq!(default.project_id, "default");
        assert_eq!(default.profile, FixtureProfile::Sample);
        assert_eq!(default.check_command(), CHECK_COMMAND);
        assert_eq!(default.repo_path(), "/data/workspace/repos/default");

        let core = FixtureConfig::new("beta", FixtureProfile::Core).unwrap();
        assert_eq!(core.repo_path(), "/data/workspace/repos/beta");
        let command = core.check_command();
        assert!(command.contains("test -z \"${DISPLAY:-}\""));
        assert!(command.contains("test -z \"${WORKER_DB_HOST:-}\""));
        assert!(command.contains("! getent hosts worker-db"));
        assert!(command.contains("/workspace-src/repos/beta/.git"));
        assert!(command.contains("/workspace-shared/incoming/beta"));
        assert!(!command.contains(":91"));
        assert!(!command.contains("mariadb"));
        assert!(!command.contains("scrot"));

        let sample = FixtureConfig::new("alpha", FixtureProfile::Sample).unwrap();
        let command = sample.check_command();
        assert!(command.contains("/workspace-src/repos/alpha/.git"));
        assert!(command.contains("/workspace-shared/incoming/alpha"));
        assert!(command.contains(":91"));
        assert!(FixtureConfig::new("Upper", FixtureProfile::Sample).is_err());
        assert!(FixtureConfig::new("a/b", FixtureProfile::Core).is_err());
        assert!(FixtureConfig::new("", FixtureProfile::Core).is_err());
        assert!(FixtureProfile::parse("other").is_err());
        assert_eq!(FixtureProfile::parse("core").unwrap(), FixtureProfile::Core);
        assert_eq!(
            FixtureProfile::parse("sample").unwrap(),
            FixtureProfile::Sample
        );
    }
}
