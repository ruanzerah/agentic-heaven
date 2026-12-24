use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env, fs, io::Write, os::unix::fs::OpenOptionsExt, path::Path, process::Stdio, time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};
pub mod e2e_fixture;
pub mod model;
pub use model::review;

pub fn var(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.into())
}
pub fn required(key: &str) -> Result<String> {
    let v = var(key, "");
    ensure!(
        !v.is_empty() && !v.chars().any(char::is_whitespace),
        "{key} is required"
    );
    Ok(v)
}
pub fn num(key: &str, default: u64, min: u64, max: u64) -> u64 {
    let n = var(key, &default.to_string()).parse().unwrap_or(u64::MAX);
    if !(min..=max).contains(&n) {
        eprintln!("{key} is invalid");
        std::process::exit(2)
    }
    n
}
pub fn flag(key: &str) -> bool {
    matches!(
        var(key, "").to_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}
pub fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
pub fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}
pub fn log(msg: &str) {
    eprintln!("{}", json!({"msg":msg,"ts":chrono::Utc::now()}))
}
pub fn save(path: &Path, v: &Value) -> Result<()> {
    let parent = path.parent().context("state has no directory")?;
    let tmp = parent.join(format!(".state-{}", uuid::Uuid::new_v4()));
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(&serde_json::to_vec(v)?)?;
    f.sync_all()?;
    fs::rename(tmp, path)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}
pub fn load(path: &Path, default: Value) -> Result<Value> {
    match fs::read(path) {
        Ok(b) => Ok(serde_json::from_slice(&b)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(default),
        Err(e) => Err(e.into()),
    }
}
pub fn url(raw: &str) -> Result<String> {
    let u = reqwest::Url::parse(raw)?;
    ensure!(
        matches!(u.scheme(), "https" | "http")
            && u.username().is_empty()
            && u.password().is_none()
            && u.query().is_none()
            && u.fragment().is_none(),
        "invalid URL"
    );
    Ok(raw.trim_end_matches('/').into())
}
pub fn proxy() -> Result<String> {
    let mut base = url(&var("MODEL_PROXY_URL", "http://model-proxy:4000/v1"))?;
    if !base.ends_with("/v1") {
        base.push_str("/v1")
    }
    Ok(base)
}
pub fn id(s: String) -> Result<String> {
    ensure!(
        !s.is_empty()
            && s.len() <= 63
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
        "invalid id"
    );
    Ok(s)
}
pub fn child(role: &str, exe: &str) -> Command {
    let mut cmd = if unsafe { libc::geteuid() } == 0 {
        let mut c = Command::new("/usr/bin/setpriv");
        c.args([
            format!(
                "--reuid={}",
                num(&format!("{role}_CHILD_UID"), 10001, 1, 65535)
            ),
            format!(
                "--regid={}",
                num(&format!("{role}_CHILD_GID"), 10001, 1, 65535)
            ),
        ]);
        c.args(["--clear-groups", "--", exe]);
        c
    } else {
        Command::new(exe)
    };
    cmd.env_clear()
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        )
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        .env("TMPDIR", "/tmp")
        .kill_on_drop(true)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    cmd
}
pub async fn read_cap(mut r: impl tokio::io::AsyncRead + Unpin, limit: u64) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    (&mut r).take(limit + 1).read_to_end(&mut out).await?;
    ensure!(out.len() as u64 <= limit, "output exceeded limit");
    Ok(out)
}
pub async fn communicate(mut cmd: Command, input: &[u8], ms: u64, limit: u64) -> Result<Vec<u8>> {
    let mut p = cmd.spawn()?;
    let mut stdin = p.stdin.take().unwrap();
    let stdout = p.stdout.take().unwrap();
    tokio::time::timeout(Duration::from_millis(ms), async {
        stdin.write_all(input).await?;
        drop(stdin);
        let out = read_cap(stdout, limit).await?;
        ensure!(p.wait().await?.success(), "child failed");
        Ok(out)
    })
    .await
    .context("timeout")?
}
#[derive(Debug)]
pub struct Failure(pub String, pub String);
impl Failure {
    pub fn auth(&self) -> bool {
        matches!(
            self.0.as_str(),
            "unauthorized" | "forbidden" | "cross_project"
        )
    }
    pub fn transport(&self) -> bool {
        matches!(self.0.as_str(), "transport" | "rpc")
    }
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}: {}", self.0, self.1)
    }
}
impl std::error::Error for Failure {}
pub fn fatal(err: &anyhow::Error) -> bool {
    err.downcast_ref::<Failure>().is_some_and(Failure::auth)
}
fn fail(code: &str) -> Failure {
    Failure(code.into(), String::new())
}
pub fn decode(v: Value) -> Result<Value, Failure> {
    if let Some(e) = v.get("error") {
        return Err(fail(
            if e["code"] == -32001 || e["data"]["code"] == "unauthorized" {
                "unauthorized"
            } else {
                "rpc"
            },
        ));
    }
    let r = &v["result"];
    let body = r["content"][0]["text"]
        .as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .or_else(|| r.get("structuredContent").cloned())
        .ok_or_else(|| fail("rpc"))?;
    if r["isError"] == true {
        return Err(Failure(
            text(&body, "code").into(),
            clip(text(&body, "message"), 1200),
        ));
    }
    Ok(body)
}
#[derive(Clone)]
pub struct Mcp {
    pub project: String,
    pub role: String,
    pub workspace: bool,
    endpoint: String,
    token: String,
    client: reqwest::Client,
}
impl Mcp {
    pub async fn new(role: &str, token_key: &str) -> Result<Self> {
        let m = Self::configured(role, token_key)?;
        m.handshake().await?;
        Ok(m)
    }
    /// Validates configuration (project, URL and token) without touching the control plane.
    /// For supervisors that need to expose UI/health even when the server is
    /// temporarily unavailable; the handshake is left to `handshake`.
    pub fn configured(role: &str, token_key: &str) -> Result<Self> {
        let key = if role == "WORKER" {
            "PROJECT_ID".into()
        } else {
            format!("{role}_PROJECT_ID")
        };
        let project = id(var(&key, "default"))?;
        ensure!(project == project.to_ascii_lowercase(), "invalid project");
        Self::build(role, token_key, project, false)
    }
    /// Workspace operator mode: no fixed project; each domain call must carry
    /// an explicit `project_id`. Used by Console when CONSOLE_WORKSPACE_TOKEN
    /// is configured.
    pub fn configured_workspace(role: &str, token_key: &str) -> Result<Self> {
        Self::build(role, token_key, String::new(), true)
    }
    fn build(role: &str, token_key: &str, project: String, workspace: bool) -> Result<Self> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_millis(num(
                &format!("{role}_MCP_TIMEOUT_MS"),
                if role == "WORKER" { 30000 } else { 10000 },
                100,
                600000,
            )))
            .build()?;
        Ok(Self {
            project,
            role: role.into(),
            workspace,
            endpoint: url(&required("ORCHESTRATOR_MCP_URL")?)?,
            token: required(token_key)?,
            client,
        })
    }
    pub async fn handshake(&self) -> Result<(), Failure> {
        self.rpc("initialize",json!({"protocolVersion":"2025-03-26","clientInfo":{"name":self.role,"version":"1"},"capabilities":{}})).await?;
        self.rpc("notifications/initialized", json!({})).await?;
        Ok(())
    }
    async fn rpc(&self, method: &str, params: Value) -> Result<Value, Failure> {
        let mut body = json!({"jsonrpc":"2.0","method":method,"params":params});
        let notify = method.starts_with("notifications/");
        if !notify {
            body["id"] = json!(uuid::Uuid::new_v4().to_string())
        }
        let mut r = self
            .client
            .post(&self.endpoint)
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .map_err(|_| fail("transport"))?;
        if matches!(r.status().as_u16(), 401 | 403) {
            return Err(fail("unauthorized"));
        }
        if !r.status().is_success() {
            return Err(fail("transport"));
        }
        if notify {
            return Ok(Value::Null);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = r.chunk().await.map_err(|_| fail("transport"))? {
            if bytes.len() + chunk.len() > 64 * 1024 * 1024 {
                return Err(fail("transport"));
            }
            bytes.extend_from_slice(&chunk)
        }
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| fail("rpc"))?;
        if v.get("error").is_some() {
            return decode(v);
        }
        Ok(v)
    }
    pub async fn call(&self, name: &str, mut args: Value) -> Result<Value, Failure> {
        if name != "list_projects" {
            ensure_object(&mut args)?;
            args["project_id"] = json!(self.project)
        }
        self.call_raw(name, args).await
    }
    /// Calls a workspace/project lifecycle tool (or any tool) without injecting
    /// a fixed project. Arguments are validated as an object and the token is
    /// redacted from error messages.
    pub async fn call_raw(&self, name: &str, args: Value) -> Result<Value, Failure> {
        if !args.is_object() {
            return Err(fail("validation_error"));
        }
        let v = self
            .rpc("tools/call", json!({"name":name,"arguments":args}))
            .await?;
        decode(v).map_err(|mut e| {
            e.1 = e.1.replace(&self.token, "[redacted]");
            e
        })
    }
    /// Calls a project-scoped tool with an explicit project_id (workspace
    /// operator mode and Console workspace selection).
    pub async fn call_in_project(
        &self,
        project_id: &str,
        name: &str,
        mut args: Value,
    ) -> Result<Value, Failure> {
        if project_id.is_empty() {
            return Err(fail("validation_error"));
        }
        ensure_object(&mut args)?;
        args["project_id"] = json!(project_id);
        self.call_raw(name, args).await
    }
}
fn ensure_object(args: &mut Value) -> Result<(), Failure> {
    if args.is_object() {
        Ok(())
    } else {
        Err(fail("validation_error"))
    }
}
