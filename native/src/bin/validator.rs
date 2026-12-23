use anyhow::{ensure, Context, Result};
use infra_services::*;
use serde_json::{json, Value};
use std::{
    fs,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, time};

const STACK_ENV_RESERVED_PREFIXES: [&str; 6] = [
    "ORCHESTRATOR_",
    "MODEL_PROXY_",
    "GITHUB_",
    "VALIDATOR_",
    "OPENBOT_",
    "REVIEWER_",
];
const STACK_ENV_SECRET_MARKERS: [&str; 7] = [
    "PASSWORD",
    "PASSWD",
    "SECRET",
    "TOKEN",
    "CREDENTIAL",
    "API_KEY",
    "PRIVATE_KEY",
];
const STACK_ENV_RESERVED: &[&str] = &[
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
    "PATH",
    "HOME",
    "DISPLAY",
    "PROJECT_ID",
    "WORKER_ID",
    "AGENT_ID",
    "NODE_ENV",
    "NODE_OPTIONS",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
];

fn valid_stack_env_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    key.len() <= 64
        && first.is_ascii_uppercase()
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn stack_env_key_allowed(key: &str) -> bool {
    valid_stack_env_key(key)
        && !STACK_ENV_RESERVED.contains(&key)
        && !STACK_ENV_RESERVED_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
        && !STACK_ENV_SECRET_MARKERS
            .iter()
            .any(|marker| key.contains(marker))
}

/// Reads only the host/port environment variables declared by the claim's
/// validated stack descriptor. Values come from the validator process
/// environment; credentials, platform-reserved names and undeclared
/// variables are never passed to phase commands.
fn stack_endpoint_env(stack: &Value) -> serde_json::Map<String, Value> {
    let mut env = serde_json::Map::new();
    let Some(endpoints) = stack["endpoints"].as_array() else {
        return env;
    };
    for endpoint in endpoints {
        for key in [&endpoint["host_env"], &endpoint["port_env"]] {
            let Some(key) = key.as_str() else {
                continue;
            };
            if !stack_env_key_allowed(key) || env.contains_key(key) {
                continue;
            }
            if let Ok(value) = std::env::var(key) {
                if !value.trim().is_empty() {
                    env.insert(key.to_string(), Value::String(value));
                }
            }
        }
    }
    env
}

fn relative(s: &str) -> bool {
    !s.is_empty()
        && !Path::new(s).is_absolute()
        && !s.split(['/', '\\']).any(|p| p == "..")
        && !s.contains('\0')
}

#[test]
fn validate_every_phase_before_checkout() {
    let ok = json!({"name":"a","kind":"lua","cmd":"true"});
    for (key, bad) in [
        ("cwd", json!("../escape")),
        ("cwd", json!("/etc")),
        ("timeout_secs", json!(7201)),
        ("cmd", json!([])),
        ("env", json!({"BAD=KEY":"x"})),
        ("screenshots", json!("yes")),
    ] {
        let mut next = ok.clone();
        next[key] = bad;
        assert!(phases(&json!([ok, next])).is_err());
    }
}
#[test]
fn package_and_agent_paths_are_not_endpoints() {
    for key in [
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
    ] {
        assert!(!stack_env_key_allowed(key), "{key}");
    }
}

#[test]
fn stack_endpoint_env_only_exposes_declared_safe_host_and_port() {
    std::env::set_var("AH_TEST_STACK_HOST", "db");
    std::env::set_var("AH_TEST_STACK_PORT", "3306");
    std::env::set_var("AH_TEST_STACK_SECRET", "do-not-leak");
    std::env::set_var("GITHUB_STACK_HOST", "do-not-leak");
    std::env::set_var("AH_TEST_STACK_UNDECLARED", "do-not-leak");
    let stack = json!({
        "endpoints": [
            {"host_env": "AH_TEST_STACK_HOST", "port_env": "AH_TEST_STACK_PORT"},
            {"host_env": "AH_TEST_STACK_SECRET", "port_env": "GITHUB_STACK_HOST"},
            {"host_env": "bad-key", "port_env": "PATH"}
        ]
    });
    let env = stack_endpoint_env(&stack);
    assert_eq!(
        env.get("AH_TEST_STACK_HOST").and_then(Value::as_str),
        Some("db")
    );
    assert_eq!(
        env.get("AH_TEST_STACK_PORT").and_then(Value::as_str),
        Some("3306")
    );
    assert_eq!(env.len(), 2);
    assert!(!env.contains_key("AH_TEST_STACK_UNDECLARED"));
    assert!(stack_endpoint_env(&json!(null)).is_empty());
    assert!(stack_endpoint_env(&json!({"endpoints": "nope"})).is_empty());
    for key in [
        "AH_TEST_STACK_HOST",
        "AH_TEST_STACK_PORT",
        "AH_TEST_STACK_SECRET",
        "GITHUB_STACK_HOST",
        "AH_TEST_STACK_UNDECLARED",
    ] {
        std::env::remove_var(key);
    }
}

fn phases(raw: &Value) -> Result<Vec<Value>> {
    let items = raw.as_array().context("missing phases")?;
    ensure!((1..=20).contains(&items.len()), "invalid number of phases");
    for p in items {
        ensure!(
            (1..=128).contains(&text(p, "name").len())
                && matches!(
                    text(p, "kind"),
                    "build" | "lua" | "server" | "visual" | "smoke"
                ),
            "invalid phase"
        );
        ensure!(
            p.get("cwd")
                .is_none_or(|s| s.as_str().is_some_and(|s| s.len() <= 512 && relative(s))),
            "invalid cwd"
        );
        ensure!(
            p.get("timeout_secs")
                .is_none_or(|s| s.as_u64().is_some_and(|n| (1..=7200).contains(&n))),
            "invalid timeout"
        );
        ensure!(
            p.get("screenshots").is_none_or(Value::is_boolean),
            "invalid screenshots"
        );
        match &p["cmd"] {
            Value::String(s) => ensure!(!s.trim().is_empty() && s.len() <= 8192, "invalid cmd"),
            Value::Array(a) => ensure!(
                (1..=64).contains(&a.len())
                    && a.iter()
                        .all(|v| v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 2048)),
                "invalid argv"
            ),
            _ => anyhow::bail!("invalid cmd"),
        }
        if let Some(env) = p.get("env") {
            let vars = env.as_object().context("invalid env")?;
            ensure!(vars.len() <= 32, "env too large");
            for (k, v) in vars {
                ensure!(
                    !k.is_empty()
                        && !k.as_bytes()[0].is_ascii_digit()
                        && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        && v.as_str().is_some_and(|s| s.len() <= 4096),
                    "invalid env"
                );
            }
        }
    }
    Ok(items.clone())
}

// The helper runs without supervisor credentials. It owns the command group
// so it can kill descendants even when the supervisor has no CAP_KILL.
async fn phase() -> Result<()> {
    ensure!(
        std::env::var_os("ORCHESTRATOR_TOKEN").is_none(),
        "invalid environment"
    );
    let req: Value = serde_json::from_slice(&read_cap(tokio::io::stdin(), 2 << 20).await?)?;
    let p = &req["phase"];
    let root = fs::canonicalize(text(&req, "checkout"))?;
    let cwd = root.join(p["cwd"].as_str().unwrap_or(".")).canonicalize()?;
    ensure!(cwd.starts_with(&root), "invalid cwd");
    let out = PathBuf::from(text(&req, "dir"));
    fs::create_dir_all(&out)?;
    let mut argv: Vec<String> = if let Some(s) = p["cmd"].as_str() {
        vec!["/bin/bash".into(), "-c".into(), s.into()]
    } else {
        serde_json::from_value(p["cmd"].clone())?
    };
    let visual = p["kind"] == "visual";
    let shots = out.join("screenshots");
    if visual {
        fs::create_dir_all(&shots)?;
        argv.splice(
            0..0,
            [
                "/bin/bash".into(),
                text(&req, "harness").into(),
                "--".into(),
            ],
        );
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .env_clear()
        .current_dir(cwd)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for env in [&req["base"], &p["env"], &req["extra"]] {
        if let Some(map) = env.as_object() {
            for (k, v) in map {
                cmd.env(k, v.as_str().context("env")?);
            }
        }
    }
    let secs = req["secs"].as_u64().context("timeout")?;
    let cap = req["cap"].as_u64().context("cap")? as usize;
    let mut proc = cmd.spawn()?;
    let pid = proc.id().context("pid")? as i32;
    let mut stdout = proc.stdout.take().unwrap();
    let mut stderr = proc.stderr.take().unwrap();
    let mut bytes = Vec::new();
    let (mut a, mut b) = ([0u8; 8192], [0u8; 8192]);
    let (mut open_a, mut open_b) = (true, true);
    let deadline = time::sleep(Duration::from_secs(secs));
    tokio::pin!(deadline);
    let mut status = None;
    let timed_out = loop {
        use tokio::io::AsyncReadExt;
        tokio::select! {
            _=&mut deadline=>break true,
            r=proc.wait(),if status.is_none()=>{
                status=Some(r?);
                unsafe{libc::kill(-pid,libc::SIGKILL);}
                deadline.as_mut().reset(time::Instant::now()+Duration::from_secs(1));
            },
            n=stdout.read(&mut a),if open_a=>{
                let n=n?;open_a=n>0;bytes.extend_from_slice(&a[..n.min(cap-bytes.len())]);
            },
            n=stderr.read(&mut b),if open_b=>{
                let n=n?;open_b=n>0;bytes.extend_from_slice(&b[..n.min(cap-bytes.len())]);
            }
        }
        if status.is_some() && !open_a && !open_b {
            break false;
        }
    };
    if status.is_none() {
        // Give the visual harness time to reap its WM and X server.
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
        }
        let waited = time::timeout(Duration::from_secs(2), proc.wait()).await;
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        match waited {
            Ok(status) => status?,
            Err(_) => proc.wait().await?,
        };
    }
    let exit = status.and_then(|s| s.code()).unwrap_or(-1);
    let mut images = vec![];
    if visual && p["screenshots"] != false {
        for entry in fs::read_dir(&shots)?.take(100) {
            let f = entry?;
            let name = f.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".png") || !f.file_type()?.is_file() || name.len() > 200 {
                continue;
            }
            let mut header = [0u8; 24];
            let mut file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(f.path())?;
            if file.read_exact(&mut header).is_err()
                || &header[..8] != b"\x89PNG\r\n\x1a\n"
                || &header[12..16] != b"IHDR"
            {
                continue;
            }
            let width = u32::from_be_bytes(header[16..20].try_into()?);
            let height = u32::from_be_bytes(header[20..24].try_into()?);
            if width > 0 && height > 0 {
                images
                    .push(json!({"filename":name,"width":width,"height":height,"phase":p["name"]}))
            }
        }
        images.sort_by(|a, b| text(a, "filename").cmp(text(b, "filename")));
        images.truncate(99);
    }
    let ok =
        !timed_out && exit == 0 && (!visual || p["screenshots"] == false || !images.is_empty());
    let summary = if timed_out {
        format!("timeout after {secs}s")
    } else {
        format!("exit={exit}, {} screenshot(s)", images.len())
    };
    let log = format!(
        "head_sha: {}\ntimed_out: {timed_out}\n{summary}\n{}",
        text(&req, "sha"),
        String::from_utf8_lossy(&bytes)
    );
    fs::write(out.join("phase.log"), &log.as_bytes()[..cap.min(log.len())])?;
    println!("{}", json!({"ok":ok,"summary":summary,"images":images}));
    Ok(())
}

async fn command(exe: &str, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let mut cmd = child("VALIDATOR", exe);
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/etc/validator.gitconfig")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .env("HOME", "/nonexistent");
    communicate(
        cmd,
        input,
        num("VALIDATOR_GIT_TIMEOUT_SECS", 300, 10, 7200) * 1000,
        1 << 20,
    )
    .await
}
struct Validation<'a> {
    m: &'a Mcp,
    v: &'a Value,
    root: String,
    work: String,
    sha: String,
    stack_env: serde_json::Map<String, Value>,
}
impl Validation<'_> {
    async fn artifact(&self, path: &str, kind: &str, mime: &str, meta: Value) -> Result<Value> {
        let a=self.m.call("register_artifact",json!({"validation_id":self.v["validation_id"],"ticket_id":self.v["ticket_id"],"pr_id":self.v["pr_id"],"kind":kind,"path":path,"mime":mime,"metadata":meta})).await?;
        ensure!(a["artifact_id"].is_string(), "invalid artifact");
        Ok(a["artifact_id"].clone())
    }
    async fn record(&self, status: &str, entries: &[Value], summary: &str) -> Result<()> {
        let args = json!({"validation_id":self.v["validation_id"],"status":status,"phases":entries,"summary":summary});
        if status != "running" {
            let path = format!("{}/validation-report.json", self.root);
            let report = json!({"head_sha":self.sha,"validation_id":self.v["validation_id"],"status":status,"phases":entries,"summary":summary});
            command(
                "/usr/bin/tee",
                &[&path],
                &serde_json::to_vec_pretty(&report)?,
            )
            .await?;
            self.artifact(
                &path,
                "report",
                "application/json",
                json!({"status":status}),
            )
            .await?;
        }
        self.m.call("record_validation", args).await?;
        Ok(())
    }
    async fn checkout(&self, c: &Value) -> Result<()> {
        ensure!(
            [40, 64].contains(&self.sha.len()) && self.sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid head_sha"
        );
        let raw = c["checkout_source"]
            .as_str()
            .or(c["repo_path"].as_str())
            .context("checkout_source")?;
        let source = if c["checkout_source_relative"] == true {
            ensure!(relative(raw), "invalid relative checkout_source");
            let root = fs::canonicalize(var(
                "VALIDATOR_SOURCE_ROOT",
                &var("VALIDATOR_WORKSPACE_ROOT", "/workspace-src"),
            ))?;
            let src = root.join(raw).canonicalize()?;
            ensure!(src.starts_with(root), "invalid relative checkout_source");
            src
        } else {
            ensure!(
                Path::new(raw).is_absolute(),
                "invalid absolute checkout_source"
            );
            PathBuf::from(raw)
        };
        let checkout = format!("{}/checkout", self.work);
        let mut dirs = vec![self.work.clone()];
        for dir in ["home", "tmp", "xdg-cache", "xdg-config", "xdg-runtime"] {
            dirs.push(format!("{}/{dir}", self.work));
        }
        for d in dirs {
            command("/bin/mkdir", &["-p", "--", &d], &[]).await?;
        }
        command(
            "/usr/bin/git",
            &[
                "clone",
                "--no-checkout",
                "--no-local",
                "--",
                source.to_str().context("source")?,
                &checkout,
            ],
            &[],
        )
        .await?;
        command(
            "/usr/bin/git",
            &[
                "-C", &checkout, "checkout", "--detach", "--force", &self.sha,
            ],
            &[],
        )
        .await?;
        let head = command("/usr/bin/git", &["-C", &checkout, "rev-parse", "HEAD"], &[]).await?;
        ensure!(
            std::str::from_utf8(&head)?.trim() == self.sha,
            "head mismatch"
        );
        command(
            "/usr/bin/git",
            &["-C", &checkout, "remote", "remove", "origin"],
            &[],
        )
        .await?;
        Ok(())
    }
    async fn execute(&self, p: &Value, index: usize) -> Result<Value> {
        let secs = p["timeout_secs"]
            .as_u64()
            .unwrap_or_else(|| num("VALIDATOR_DEFAULT_PHASE_TIMEOUT_SECS", 900, 1, 7200));
        let dir = format!("{}/{:02}", self.root, index + 1);
        let mut base = json!({"HOME":format!("{}/home",self.work),"TMPDIR":format!("{}/tmp",self.work),"LANG":"C","LC_ALL":"C","TERM":"dumb","USER":"validator","LOGNAME":"validator",
        "PATH":var("VALIDATOR_PHASE_PATH","/usr/local/bin:/usr/bin:/bin"),"XDG_CACHE_HOME":format!("{}/xdg-cache",self.work),
        "XDG_CONFIG_HOME":format!("{}/xdg-config",self.work),"XDG_RUNTIME_DIR":format!("{}/xdg-runtime",self.work)});
        if let Some(map) = base.as_object_mut() {
            for (key, value) in self.stack_env.iter() {
                map.insert(key.clone(), value.clone());
            }
        }
        let extra = if p["kind"] == "visual" {
            json!({"VALIDATOR_GROUP_MANAGED":"1","VALIDATOR_SCREENSHOT_DIR":format!("{dir}/screenshots"),"VALIDATOR_SCREENSHOT_HELPER":var("VALIDATOR_SCREENSHOT_HELPER","/app/bin/validator-screenshot"),
        "VALIDATOR_SCREENSHOTS":if p["screenshots"]==false{"0"}else{"1"},"VALIDATOR_WM_CMD":var("VALIDATOR_WM_CMD",""),
        "VALIDATOR_WM_SETTLE_SECS":var("VALIDATOR_WM_SETTLE_SECS","1"),"VALIDATOR_VISUAL_SCREEN":var("VALIDATOR_VISUAL_SCREEN","1280x800x24")})
        } else {
            Value::Null
        };
        let req = json!({"phase":p,"dir":dir,"checkout":format!("{}/checkout",self.work),"base":base,"extra":extra,"sha":self.sha,
        "secs":secs,"cap":num("VALIDATOR_MAX_LOG_BYTES",2<<20,1024,64<<20),"harness":var("VALIDATOR_VISUAL_HARNESS","/app/bin/visual-harness.sh")});
        let mut cmd = child(
            "VALIDATOR",
            std::env::current_exe()?.to_str().context("exe")?,
        );
        cmd.arg("phase");
        let out = communicate(cmd, &serde_json::to_vec(&req)?, (secs + 15) * 1000, 1 << 20).await?;
        let result: Value = serde_json::from_slice(&out)?;
        let mut ids = vec![
            self.artifact(
                &format!("{dir}/phase.log"),
                "log",
                "text/plain",
                json!({"phase":p["name"],"kind":p["kind"]}),
            )
            .await?,
        ];
        for image in result["images"].as_array().context("screenshots")? {
            let name = text(image, "filename");
            ensure!(
                !name.contains('/') && name.ends_with(".png"),
                "invalid image"
            );
            ids.push(
                self.artifact(
                    &format!("{dir}/screenshots/{name}"),
                    "screenshot",
                    "image/png",
                    image.clone(),
                )
                .await?,
            );
        }
        Ok(
            json!({"name":p["name"],"status":if result["ok"]==true{"pass"}else{"fail"},"summary":result["summary"],"artifacts":ids}),
        )
    }
    async fn validate(&self, c: &Value) -> Result<()> {
        command("/bin/rm", &["-rf", "--", &self.work], &[]).await?;
        command("/bin/rm", &["-rf", "--", &self.root], &[]).await?;
        command("/bin/mkdir", &["-p", "--", &self.root], &[]).await?;
        let defs = match phases(&c["validation_config"]["phases"]) {
            Ok(v) => v,
            Err(e) => {
                return self
                    .record(
                        "fail",
                        &[json!({"name":"config","status":"fail","summary":e.to_string()})],
                        &e.to_string(),
                    )
                    .await
            }
        };
        let mut entries: Vec<_> = defs
            .iter()
            .map(|p| json!({"name":p["name"],"status":"pending"}))
            .collect();
        if let Err(e) = self.checkout(c).await {
            let summary = format!("trusted checkout failed: {e}");
            let path = format!("{}/checkout.log", self.root);
            command("/usr/bin/tee", &[&path], summary.as_bytes()).await?;
            let artifact = self
                .artifact(&path, "log", "text/plain", json!({"phase":"checkout"}))
                .await?;
            for entry in &mut entries {
                entry["status"] = json!("skip")
            }
            entries.insert(
                0,
                json!({"name":"checkout","status":"fail","summary":summary,"artifacts":[artifact]}),
            );
            return self.record("fail", &entries, &summary).await;
        }
        for (i, p) in defs.iter().enumerate() {
            entries[i] = match self.execute(p, i).await {
                Ok(v) => v,
                Err(e) if e.is::<Failure>() => return Err(e),
                Err(_) => json!({"name":p["name"],"status":"fail","summary":"execution failed"}),
            };
            if entries[i]["status"] != "pass" {
                for entry in &mut entries[i + 1..] {
                    entry["status"] = json!("skip")
                }
                return self
                    .record(
                        "fail",
                        &entries,
                        &format!(
                            "phase {} failed: {}",
                            text(p, "name"),
                            text(&entries[i], "summary")
                        ),
                    )
                    .await;
            }
            if i + 1 < defs.len() {
                self.record("running", &entries, "phase completed").await?
            }
        }
        self.record(
            "pass",
            &entries,
            &format!("{0}/{0} phases passed", entries.len()),
        )
        .await
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("phase") {
        return phase().await;
    }
    let m = Mcp::new("VALIDATOR", "ORCHESTRATOR_TOKEN").await?;
    loop {
        let c = m.call("claim_validation", json!({})).await?;
        if c["claimed"] == true {
            let v = &c["validation"];
            ensure!(v["project_id"] == m.project, "invalid project");
            let key = id(text(v, "validation_id").into())?;
            let job = Validation {
                m: &m,
                v,
                root: format!(
                    "{}/{}/{key}",
                    var("VALIDATOR_ARTIFACTS_DIR", "/artifacts"),
                    m.project
                ),
                work: format!(
                    "{}/{}-{}-{key}",
                    var("VALIDATOR_WORK_DIR", "/work"),
                    m.project.len(),
                    m.project
                ),
                sha: c["head_sha"].as_str().unwrap_or(text(v, "head_sha")).into(),
                stack_env: stack_endpoint_env(&c["stack"]),
            };
            let result = job.validate(&c).await;
            command("/bin/rm", &["-rf", "--", &job.work], &[]).await?;
            result?;
        }
        if flag("VALIDATOR_ONCE") {
            return Ok(());
        }
        if c["claimed"] != true {
            time::sleep(Duration::from_millis(num(
                "VALIDATOR_POLL_MS",
                2000,
                50,
                3600000,
            )))
            .await
        }
    }
}
