use anyhow::{ensure, Context, Result};
use futures_util::StreamExt;
use infra_services::*;
use serde_json::{json, Value};
use std::{fs, path::PathBuf, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    process::{Child, ChildStdin},
    time,
};
use tokio_util::codec::{FramedRead, LinesCodec};

#[path = "worker/bolt.rs"]
mod bolt;
#[path = "worker/ci_wait.rs"]
mod ci_wait;

const ALLOWED_CHILD_TOOLS: &[&str] = &["open_pr", "list_prs", "post_chat"];
const STACK_ENV_RESERVED_PREFIXES: [&str; 6] = [
    "ORCHESTRATOR_",
    "MODEL_PROXY_",
    "GITHUB_",
    "VALIDATOR_",
    "CONSOLE_",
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

// The worker runs one attempt on a current-thread runtime. Reparent double
// forks and setsid() descendants here, preserving entrypoint services (Xvfb).
struct AttemptChildren {
    baseline: Vec<i32>,
    active: bool,
}

impl AttemptChildren {
    fn children() -> Result<Vec<i32>> {
        let path = format!("/proc/self/task/{}/children", std::process::id());
        Ok(fs::read_to_string(path)?
            .split_whitespace()
            .map(str::parse)
            .collect::<std::result::Result<_, _>>()?)
    }

    fn begin() -> Result<Self> {
        ensure!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == 0,
            "subreaper unavailable"
        );
        Ok(Self {
            baseline: Self::children()?,
            active: true,
        })
    }

    fn finish(&mut self) -> Result<()> {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let mut pending = false;
            for pid in Self::children()? {
                if self.baseline.contains(&pid) {
                    continue;
                }
                pending = true;
                // Only signal our own unreaped children; their PIDs are pinned.
                if unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) } == 0 {
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
            if !pending {
                self.active = false;
                return Ok(());
            }
            ensure!(std::time::Instant::now() < deadline, "active descendants");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
impl Drop for AttemptChildren {
    fn drop(&mut self) {
        if self.active && self.finish().is_err() {
            log("failed to clean up the agent process tree");
            std::process::exit(1);
        }
    }
}

struct ProcessGroupGuard {
    pgid: i32,
    armed: bool,
}

impl ProcessGroupGuard {
    fn new(child: &Child) -> Result<Self> {
        Ok(Self {
            pgid: child.id().context("missing agent PID")? as i32,
            armed: true,
        })
    }

    fn signal(&self, signal: i32) {
        // `child()` creates a new process group before exec. Descendants such
        // as bash, compilers and Xvfb inherit it, so cancellation reaches the
        // whole attempt even when the RPC process is already unresponsive.
        unsafe {
            libc::kill(-self.pgid, signal);
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if self.armed {
            self.signal(libc::SIGKILL);
        }
    }
}

async fn stop_process_group(child: &mut Child, group: &mut ProcessGroupGuard) {
    // Do not signal a recycled PGID once the leader has been reaped.
    // AttemptChildren handles remaining descendants, including other sessions.
    if child.id().is_some() {
        group.signal(libc::SIGTERM);
        if time::timeout(Duration::from_millis(500), child.wait())
            .await
            .is_err()
        {
            group.signal(libc::SIGKILL);
            let _ = time::timeout(Duration::from_secs(2), child.wait()).await;
        }
    }
    group.disarm();
}

struct Worker {
    executor: String,
    config: Value,
    file: PathBuf,
    lease: u64,
    interval: Duration,
}
fn configure() -> Result<Worker> {
    let executor = var("WORKER_EXECUTOR", "q");
    ensure!(
        matches!(executor.as_str(), "q" | "bolt"),
        "invalid executor"
    );
    let project = id(required("PROJECT_ID")?)?;
    ensure!(project == project.to_ascii_lowercase(), "invalid project");
    let worker = id(required("WORKER_ID")?)?;
    let agent = id(required("AGENT_ID")?)?;
    required("ORCHESTRATOR_TOKEN")?;
    let root = var("WORKER_WORKSPACE_ROOT", "/workspace");
    let data = var("WORKER_DATA_DIR", "/data");
    let lease = num("WORKER_LEASE_SECONDS", 300, 30, 3600);
    num("WORKER_BOLT_WAIT_CI_SECONDS", 0, 0, 86400);
    let ms = num(
        "WORKER_RENEW_INTERVAL_MS",
        (lease * 1000 / 3).min(60000),
        50,
        lease * 1000 - 1,
    );
    let config = json!({"projectId":project,"workerId":worker,"agentId":agent,
        "workspaceRoot":root,"sharedRoot":var("WORKER_SHARED_ROOT",&root),
        "sourceRepo":std::env::var("WORKER_SOURCE_REPO").ok(),"dataDir":data,
        "modelProxyUrl":proxy()?,"baseBranch":var("BASE_BRANCH","main"),
        "maxTurns":num("WORKER_MAX_TURNS",80,1,1000),
        "modelContextWindow":num("WORKER_MODEL_CONTEXT_WINDOW",128000,1024,10000000),
        "modelMaxTokens":num("WORKER_MODEL_MAX_TOKENS",16384,128,1000000)});
    Ok(Worker {
        executor,
        config,
        file: PathBuf::from(data).join("state.json"),
        lease,
        interval: Duration::from_millis(ms),
    })
}
fn branch(ticket: &str, attempt: u64) -> String {
    let mut slug = String::new();
    for c in ticket.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_') {
            slug.push(c)
        } else if !slug.ends_with('-') {
            slug.push('-')
        }
    }
    let slug = clip(slug.trim_matches(['.', '-']), 48);
    let slug = slug.trim_end_matches(['.', '-']);
    let slug = if slug.is_empty() { "ticket" } else { slug };
    format!("feat/{slug}-attempt-{attempt}")
}
impl Worker {
    fn startup_wait(&self) -> Duration {
        Duration::from_secs(self.lease / 3)
    }
    fn heartbeat_interval(&self) -> Duration {
        self.interval.min(self.startup_wait())
    }
    fn renewal_margin(&self) -> Duration {
        // The next renewal cannot run before checkout's startup wait and one
        // heartbeat sleep. Server lease timestamps are truncated to whole
        // seconds, so allow up to one second of rounding loss.
        self.startup_wait() + self.heartbeat_interval() + Duration::from_secs(1)
    }
    fn validate_state(&self, state: &Value) -> Result<()> {
        let j = &state["job"];
        let p = &state["pending_claim"];
        ensure!(
            state["version"] == 1 && state.get("job").is_some() && (j.is_null() || p.is_null()),
            "invalid state"
        );
        if !j.is_null() {
            ensure!(
                j["project_id"] == self.config["projectId"]
                    && j["agent_id"] == self.config["agentId"]
                    && j["worker_id"] == self.config["workerId"]
                    && !text(j, "ticket_id").is_empty()
                    && !text(j, "durable_task_id").is_empty(),
                "out-of-scope job"
            );
            if let Some(intent) = j.get("reclaim_intent") {
                ensure!(j.get("ci_wait").is_none(), Reconciliation);
                verify_q_identity(j, intent)?;
                ensure!(
                    intent["previous_run_id"] == j["run_id"]
                        && intent["expected_previous_attempt"] == j["lease"]["attempt"]
                        && !text(intent, "claim_key").trim().is_empty()
                        && matches!(intent["lease_seconds"].as_u64(), Some(30..=3600)),
                    Reconciliation
                );
            }
            if let Some(receipts) = j.get("chat_receipts") {
                validate_chat_receipts(j, receipts)?;
            }
        }
        if !p.is_null() {
            ensure!(
                p["project_id"] == self.config["projectId"] && !text(p, "key").is_empty(),
                "invalid claim"
            );
        }
        Ok(())
    }

    fn persist(&self, job: &Value) -> Result<()> {
        save(
            &self.file,
            &json!({"version":1,"job":job,"pending_claim":null}),
        )
    }
    async fn claim(&self, m: &Mcp, mut p: Value) -> Result<Value> {
        let replay = !p.is_null();
        if !replay {
            p = json!({"key":format!("claim-{}",uuid::Uuid::new_v4()),"project_id":m.project,"ticket_id":std::env::var("WORKER_TICKET_ID").ok(),"created_at":chrono::Utc::now()});
            p["executor"] = json!(self.executor);
            p["lease_seconds"] = json!(self.lease);
            save(
                &self.file,
                &json!({"version":1,"job":null,"pending_claim":p}),
            )?;
        } else {
            log("resuming pending claim")
        }
        // Older pending claims did not record the requested duration.
        let seconds = p["lease_seconds"].as_u64().unwrap_or(self.lease);
        let mut args = json!({"lease_seconds":seconds,"claim_key":p["key"]});
        if p["ticket_id"].is_string() {
            args["ticket_id"] = p["ticket_id"].clone()
        }
        let c = match m.call("claim_ticket", args).await {
            Err(e) if e.0 == "no_ready_ticket" => {
                fs::remove_file(&self.file)?;
                log("no ready ticket");
                return Ok(Value::Null);
            }
            v => v?,
        };
        let ticket = text(&c["ticket"], "ticket_id");
        let attempt = c["run"]["attempt"]
            .as_u64()
            .or(c["lease"]["attempt"].as_u64())
            .or(c["ticket"]["attempts"].as_u64())
            .unwrap_or(1);
        let alias = text(&c["model_decision"], "model_alias");
        ensure!(
            !ticket.is_empty()
                && attempt > 0
                && !alias.is_empty()
                && c["lease"].is_object()
                && c["run"].is_object(),
            "incomplete claim"
        );
        let durable = c["run"]["durable_task_id"]
            .as_str()
            .or(c["lease"]["durable_task_id"].as_str())
            .map(String::from)
            .unwrap_or_else(|| format!("{}/{ticket}/attempt-{attempt}", m.project));
        let request = format!("worker:{durable}:initial");
        let now = chrono::Utc::now();
        let executor = if attempt == 1 && p["executor"] == "bolt" {
            "bolt"
        } else {
            "q"
        };
        let mut j = json!({"executor":executor,"project_id":m.project,"worker_id":self.config["workerId"],"agent_id":self.config["agentId"],
        "ticket_id":ticket,"ticket":c["ticket"],"branch":branch(ticket,attempt),"attempt":attempt,"durable_task_id":durable,
        "run_id":c["run"]["run_id"],"lease":c["lease"],"lease_expires_at":c["lease"]["expires_at"],
        "model_alias":alias,"effort":c["model_decision"]["effort"].as_str().unwrap_or("low"),
        "effective_profile":c["effective_profile"],
        "request_id":request,"conversation_id":null,"active_kind":"input","active_request_id":request,
        "continues":0,"pr_id":null,"created_at":now,"updated_at":now});
        if replay {
            ensure!(
                !text(&j, "run_id").is_empty()
                    && c["run"]["attempt"] == attempt
                    && c["lease"]["attempt"] == attempt
                    && (p["ticket_id"].is_null() || p["ticket_id"] == ticket),
                Reconciliation
            );
            verify_q_identity(&j, &c["run"])?;
            verify_q_identity(&j, &c["lease"])?;
            // Keep pending_claim until the fresh checkout can start safely.
            self.refresh_replay(m, &mut j).await?;
        }
        self.persist(&j)?;
        Ok(j)
    }
    fn renewal_args(&self, j: &Value) -> Value {
        // Q keeps the original conversation and branch across explicit reclaims.
        let attempt = if j["executor"] == "bolt" {
            &j["attempt"]
        } else {
            &j["lease"]["attempt"]
        };
        json!({"ticket_id":j["ticket_id"],"lease_seconds":self.lease,
            "expected_attempt":attempt,"expected_run_id":j["run_id"]})
    }
    async fn renew(&self, m: &Mcp, j: &Value) -> Result<Value, Failure> {
        m.call("renew_lease", self.renewal_args(j)).await
    }
    fn accept_renewal(&self, j: &mut Value, lease: Value) -> Result<()> {
        if j["executor"] == "bolt" {
            bolt::verify_lease(j, &lease)?;
        } else {
            ensure!(lease["attempt"] == j["lease"]["attempt"], Reconciliation);
            verify_q_identity(j, &lease)?;
        }
        let expiry = chrono::DateTime::parse_from_rfc3339(text(&lease, "expires_at"))
            .map_err(|_| Reconciliation)?;
        ensure!(
            expiry > chrono::Utc::now() + self.renewal_margin(),
            Reconciliation
        );
        j["lease_expires_at"] = lease["expires_at"].clone();
        j["lease"] = lease;
        Ok(())
    }
    async fn refresh_replay(&self, m: &Mcp, j: &mut Value) -> Result<()> {
        // Replaying a claim returns the existing lease without extending it.
        match self.renew(m, j).await {
            Ok(lease) => self.accept_renewal(j, lease),
            Err(e) if e.0 == "checkpoint_mismatch" => Err(Reconciliation.into()),
            Err(e) => Err(e.into()),
        }
    }
    async fn recover(&self, m: &Mcp, j: &mut Value) -> Result<bool> {
        // A lost claim response may already have replaced the old lease.
        if j.get("reclaim_intent").is_some() {
            return self.reclaim_q(m, j).await;
        }
        // A committed release removes the lease. Replay its receipt before renewal.
        if j["executor"] == "bolt" && j.get("release_intent").is_some() {
            release_bolt(m, j).await?;
            return Ok(false);
        }
        match self.renew(m, j).await {
            Ok(v) => self.accept_renewal(j, v)?,
            // The tool ownership refusal is distinct from HTTP 401/403
            // and JSON-RPC -32001, which the client translates to unauthorized.
            Err(e) if e.0 == "forbidden" && e.1 == "lease belongs to another worker/agent" => {
                log("lease transferred; discarding only the local job");
                return Ok(false);
            }
            Err(e) if e.0 == "checkpoint_mismatch" => return Err(Reconciliation.into()),
            Err(e) if matches!(e.0.as_str(), "lease_expired" | "not_found") => {
                // An inactive run on a live lease also returns lease_expired.
                if j["executor"] == "bolt"
                    || (e.0 == "lease_expired" && e.1 != "lease expired; claim again")
                {
                    return Err(Reconciliation.into());
                }
                let tickets = m
                    .call("get_tickets", json!({"filter":{"id":j["ticket_id"]}}))
                    .await?;
                let Some(ticket) = tickets
                    .as_array()
                    .context("tickets")?
                    .iter()
                    .find(|t| t["ticket_id"] == j["ticket_id"])
                else {
                    return Ok(false);
                };
                ensure!(
                    ticket["project_id"] == j["project_id"]
                        && ticket["attempts"] == j["lease"]["attempt"],
                    Reconciliation
                );
                match text(ticket, "status") {
                    "in_review" | "changes_requested" | "done" | "blocked" => {
                        release(m, j, "completed", "resumed after delivery", false).await?;
                        return Ok(false);
                    }
                    "ready" | "in_progress" => {}
                    _ => return Ok(false),
                }
                return self.reclaim_q(m, j).await;
            }
            Err(e) => return Err(e.into()),
        }
        self.persist(j)?;
        Ok(true)
    }
    async fn reclaim_q(&self, m: &Mcp, j: &mut Value) -> Result<bool> {
        verify_q_identity(j, &j["lease"])?;
        let previous = j["lease"]["attempt"].as_u64().ok_or(Reconciliation)?;
        ensure!(
            (j["executor"].is_null() || j["executor"] == "q")
                && previous > 0
                && !text(j, "run_id").is_empty(),
            Reconciliation
        );
        let replay = j.get("reclaim_intent").is_some();
        if !replay {
            j["reclaim_intent"] = json!({
                "project_id":j["project_id"], "worker_id":j["worker_id"], "agent_id":j["agent_id"],
                "previous_run_id":j["run_id"], "expected_previous_attempt":previous,
                "ticket_id":j["ticket_id"], "durable_task_id":j["durable_task_id"],
                "claim_key":format!("claim-{}", uuid::Uuid::new_v4()), "lease_seconds":self.lease
            });
            self.persist(j)?;
        }
        let intent = &j["reclaim_intent"];
        let args = json!({
            "ticket_id":intent["ticket_id"], "durable_task_id":intent["durable_task_id"],
            "claim_key":intent["claim_key"], "lease_seconds":intent["lease_seconds"],
            "expected_previous_attempt":intent["expected_previous_attempt"]
        });
        let c = match m.call("claim_ticket", args).await {
            Err(e) if e.0 == "checkpoint_mismatch" => return Err(Reconciliation.into()),
            Err(e) if matches!(e.0.as_str(), "invalid_state" | "not_found") => return Ok(false),
            r => r?,
        };
        verify_q_identity(j, &c["lease"])?;
        verify_q_identity(j, &c["run"])?;
        ensure!(
            c["ticket"]["ticket_id"] == j["ticket_id"]
                && c["ticket"]["project_id"] == j["project_id"]
                && c["run"]["attempt"] == c["lease"]["attempt"]
                && c["ticket"]["attempts"] == c["lease"]["attempt"]
                && c["lease"]["attempt"]
                    .as_u64()
                    .and_then(|a| a.checked_sub(1))
                    == Some(previous)
                && !text(&c["run"], "run_id").is_empty()
                && c["run"]["run_id"] != j["run_id"],
            Reconciliation
        );
        j["lease"] = c["lease"].clone();
        j["lease_expires_at"] = c["lease"]["expires_at"].clone();
        j["run_id"] = c["run"]["run_id"].clone();
        j["ticket"] = c["ticket"].clone();
        if c["effective_profile"].is_object() {
            j["effective_profile"] = c["effective_profile"].clone();
        }
        j.as_object_mut()
            .ok_or(Reconciliation)?
            .remove("reclaim_intent");
        if replay {
            // If renewal fails or the lease expires, recover from the confirmed run.
            self.persist(j)?;
            self.refresh_replay(m, j).await?;
        }
        self.persist(j)?;
        log("lease reacquired");
        Ok(true)
    }
    async fn cycle(&self, m: &Mcp) -> Result<bool> {
        let state = load(&self.file, json!({"version":1,"job":null}))?;
        self.validate_state(&state)?;
        let mut j = state["job"].clone();
        if j.get("ci_wait").is_some() {
            return self.wait_ci(m, &mut j).await;
        }
        if j["executor"] == "bolt"
            && j.get("bolt_started").is_some()
            && j["delivery"].is_null()
            && (j.get("bolt_commit").is_none()
                || j["bolt_commit"]["exports"].as_u64().unwrap_or(0) >= 3)
        {
            return Err(Reconciliation.into());
        }
        let fresh = j.is_null();
        if fresh {
            j = self.claim(m, state["pending_claim"].clone()).await?;
            if j.is_null() {
                return Ok(false);
            }
        } else if !self.recover(m, &mut j).await? {
            self.persist(&Value::Null)?;
            return Ok(true);
        }
        if j["delivery"].is_null() {
            let mut children = AttemptChildren::begin()?;
            let result = self.agent(m, &mut j, fresh).await;
            children.finish()?;
            let result = result?;
            j["delivery"] = result;
            self.persist(&j)?;
        }
        let r = &j["delivery"];
        let answer = text(r, "answer").to_owned();
        let done = r["status"] == "done" && r["commitError"].is_null();
        let mut reason = if r["status"] == "failed" {
            text(&r["settled"], "reason").to_owned()
        } else {
            "pr_failed".to_owned()
        };
        let mut status = "failed";
        let mut pr = String::new();
        if done {
            if j["executor"] == "bolt" {
                bolt::verify_lease(&j, &self.renew(m, &j).await?)?;
            } else {
                let lease = match self.renew(m, &j).await {
                    Ok(v) => v,
                    Err(e) if e.0 == "checkpoint_mismatch" => return Err(Reconciliation.into()),
                    Err(e) => return Err(e.into()),
                };
                self.accept_renewal(&mut j, lease)?;
                self.persist(&j)?;
            }
            match deliver(m, &j, &answer).await {
                Ok(v) => {
                    pr = v;
                    reason = "done".to_owned();
                    status = "completed"
                }
                Err(e) if e.0 == "checkpoint_mismatch" => return Err(Reconciliation.into()),
                Err(e) if j["executor"] == "bolt" && !e.transport() && !e.auth() => {
                    return Err(Reconciliation.into());
                }
                Err(e) if !e.auth() && !e.transport() => log("PR declined"),
                Err(e) => return Err(e.into()),
            }
        }
        let note = format!(
            "ticket={}\nbranch={}\nresult={reason}\npr={pr}\n{answer}",
            text(&j, "ticket_id"),
            text(&j, "branch")
        );
        if j["executor"] == "bolt" {
            j["release_intent"] = json!({"request_id":format!("bolt-release:{}",uuid::Uuid::new_v4()),
                "final_status":status,"note":clip(&note,4000)});
            let seconds = num("WORKER_BOLT_WAIT_CI_SECONDS", 0, 0, 86400);
            if status == "completed" && seconds > 0 {
                j["ci_wait"] = json!({"pr":pr,"id":uuid::Uuid::new_v4().to_string(),
                    "deadline":chrono::Utc::now().timestamp_millis()+seconds as i64*1000});
                self.persist(&j)?;
                return self.wait_ci(m, &mut j).await;
            }
            self.persist(&j)?;
            release_bolt(m, &j).await?;
        } else {
            release(m, &j, status, &clip(&note, 4000), true).await?;
        }
        self.persist(&Value::Null)?;
        Ok(true)
    }
    async fn agent(&self, m: &Mcp, j: &mut Value, fresh: bool) -> Result<Value> {
        let projects = m.call("list_projects", json!({})).await?;
        let project = projects
            .as_array()
            .context("projects")?
            .iter()
            .find(|v| v["project_id"] == m.project)
            .context("project missing")?;
        let node = worker_node();
        if j["executor"] == "bolt" {
            return self.bolt(m, j, project, &node).await;
        }
        ensure!(
            j.get("executor").is_none() || j["executor"] == "q",
            "invalid executor"
        );
        let mut cmd = agent_command(&node, &project["stack"]);
        cmd.arg("src/agent-child.js")
            .env(
                "HOME",
                format!("{}/agent/home", text(&self.config, "dataDir")),
            )
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("NODE_ENV", "production")
            .env("TERM", "dumb");
        let mut process = cmd.spawn()?;
        let mut process_group = ProcessGroupGuard::new(&process)?;
        let mut input = process.stdin.take().unwrap();
        let mut lines = FramedRead::new(
            process.stdout.take().unwrap(),
            LinesCodec::new_with_max_length(4 << 20),
        );
        send(&mut input,json!({"type":"open","config":self.config,"job":j,"fresh":fresh,"project":{"project_id":m.project,"repo_path":project["repo_path"],"effective_profile":project["effective_profile"],"stack":project["stack"]}})).await?;
        let mut running = false;
        let renewal = self.renewal_args(j);
        let opened = tokio::sync::Notify::new();
        let work = async {
            while let Some(line) = lines.next().await {
                let msg: Value = serde_json::from_str(&line?)?;
                validate_child_message(&msg)?;
                match text(&msg, "type") {
                    "opened" if !running => {
                        running = true;
                        opened.notify_one();
                        send(&mut input, json!({"type":"run"})).await?;
                    }
                    "job_patch" => {
                        for key in [
                            "conversation_id",
                            "active_kind",
                            "active_request_id",
                            "continues",
                            "last_submission_id",
                        ] {
                            if let Some(v) = msg["patch"].get(key) {
                                ensure!(
                                    v.is_null()
                                        || v.is_u64()
                                        || v.as_str().is_some_and(|s| s.len() < 1024),
                                    "invalid patch"
                                );
                                j[key] = v.clone();
                            }
                        }
                        self.persist(j)?;
                    }
                    "mcp_call" if running => {
                        let name = text(&msg, "name");
                        let mut args = bound_args(j, name, &msg["args"])?;
                        let response = if name == "post_chat" {
                            let request_id = text(&args, "request_id").to_owned();
                            let sender = text(&args, "sender").to_owned();
                            let message = text(&args, "message").to_owned();
                            if let Some(receipt) = chat_receipt(j, &request_id).cloned() {
                                ensure!(
                                    receipt["sender"].as_str() == Some(sender.as_str())
                                        && receipt["message"].as_str() == Some(message.as_str()),
                                    Reconciliation
                                );
                                json!({"type":"mcp_response","id":msg["id"],"ok":true,"result":chat_response(&receipt)})
                            } else {
                                let run_id = text(j, "run_id").to_owned();
                                ensure!(!run_id.is_empty(), Reconciliation);
                                let lease = match self.renew(m, j).await {
                                    Ok(v) => v,
                                    Err(e) if e.0 == "checkpoint_mismatch" => {
                                        return Err(Reconciliation.into())
                                    }
                                    Err(e) => return Err(e.into()),
                                };
                                self.accept_renewal(j, lease)?;
                                self.persist(j)?;
                                args["expected_run_id"] = json!(run_id);
                                match m.call("post_chat", args.clone()).await {
                                    Ok(posted) => {
                                        let receipt =
                                            chat_receipt_entry(j, &request_id, &args, &posted)?;
                                        let result = chat_response(&receipt);
                                        remember_chat_receipt(j, receipt)?;
                                        self.persist(j)?;
                                        json!({"type":"mcp_response","id":msg["id"],"ok":true,"result":result})
                                    }
                                    Err(e) if e.auth() => return Err(e.into()),
                                    Err(e) if e.0 == "lease_expired" => {
                                        if e.1 == "lease expired; claim again" {
                                            return Err(e.into());
                                        }
                                        return Err(Reconciliation.into());
                                    }
                                    Err(e) if e.0 == "checkpoint_mismatch" => {
                                        return Err(Reconciliation.into())
                                    }
                                    Err(e) => {
                                        json!({"type":"mcp_response","id":msg["id"],"ok":false,"error":{"name":"McpToolError","code":e.0,"message":e.1}})
                                    }
                                }
                            }
                        } else if name == "open_pr" {
                            let run_id = text(j, "run_id").to_owned();
                            ensure!(!run_id.is_empty(), Reconciliation);
                            let lease = match self.renew(m, j).await {
                                Ok(v) => v,
                                Err(e) if e.0 == "checkpoint_mismatch" => {
                                    return Err(Reconciliation.into())
                                }
                                Err(e) => return Err(e.into()),
                            };
                            self.accept_renewal(j, lease)?;
                            self.persist(j)?;
                            args["expected_attempt"] = j["lease"]["attempt"].clone();
                            args["expected_run_id"] = json!(run_id);
                            match m.call("open_pr", args).await {
                                Ok(v) => {
                                    if checked_child_open_pr(j, &v).is_err() {
                                        return Err(Reconciliation.into());
                                    }
                                    // Q commits again after an explicit open, even on a clean tree.
                                    // Keep the server's original head alongside its PR ID.
                                    j["pr_id"] = v["pr_id"].clone();
                                    j["q_opened_head"] = v["head_sha"].clone();
                                    self.persist(j)?;
                                    json!({"type":"mcp_response","id":msg["id"],"ok":true,"result":v})
                                }
                                Err(e) if e.auth() => return Err(e.into()),
                                Err(e) if e.0 == "lease_expired" => {
                                    if e.1 == "lease expired; claim again" {
                                        return Err(e.into());
                                    }
                                    return Err(Reconciliation.into());
                                }
                                Err(e) if e.0 == "checkpoint_mismatch" => {
                                    return Err(Reconciliation.into())
                                }
                                Err(e) => {
                                    json!({"type":"mcp_response","id":msg["id"],"ok":false,"error":{"name":"McpToolError","code":e.0,"message":e.1}})
                                }
                            }
                        } else {
                            match m.call(name, args).await {
                                Ok(v) => {
                                    json!({"type":"mcp_response","id":msg["id"],"ok":true,"result":v})
                                }
                                Err(e) if e.auth() => return Err(e.into()),
                                Err(e) => {
                                    json!({"type":"mcp_response","id":msg["id"],"ok":false,"error":{"name":"McpToolError","code":e.0,"message":e.1}})
                                }
                            }
                        };
                        send(&mut input, response).await?;
                    }
                    "result" if running => {
                        let r = &msg["result"];
                        ensure!(
                            matches!(text(r, "status"), "done" | "failed"),
                            "invalid result"
                        );
                        return Ok(r.clone());
                    }
                    _ => anyhow::bail!("agent protocol failure"),
                }
            }
            anyhow::bail!("agent exited")
        };
        let renewals = async {
            // Start the normal heartbeat after checkout; a slow checkout
            // still gets a renewal before the initial lease can expire.
            let _ = time::timeout(self.startup_wait(), opened.notified()).await;
            loop {
                time::sleep(self.heartbeat_interval()).await;
                if let Err(e) = m.call("renew_lease", renewal.clone()).await {
                    log("lease lost");
                    return e;
                }
            }
        };
        let result = tokio::select! {biased; e=renewals=>Err(e.into()),r=time::timeout(attempt_limit(),work)=>r?};
        let _ = time::timeout(Duration::from_secs(2), async {
            send(
                &mut input,
                json!({"type":if result.is_ok(){"close"}else{"abort"}}),
            )
            .await?;
            drop(input);
            process.wait().await?;
            Ok::<_, anyhow::Error>(())
        })
        .await;
        stop_process_group(&mut process, &mut process_group).await;
        result
    }
}
fn agent_command(exe: &str, stack: &Value) -> tokio::process::Command {
    let mut cmd = child("WORKER", exe);
    for key in [
        "MODEL_PROXY_TOKEN",
        "DISPLAY",
        "WORKER_DB_HOST",
        "WORKER_DB_PORT",
        "WORKER_DB_NAME",
        "WORKER_DB_USER",
        "WORKER_DB_PASSWORD",
        "WORKER_LOG_LEVEL",
    ] {
        if let Ok(v) = std::env::var(key) {
            cmd.env(key, v);
        }
    }
    if let Some(endpoints) = stack["endpoints"].as_array() {
        let mut seen = std::collections::HashSet::new();
        for endpoint in endpoints {
            for key in [&endpoint["host_env"], &endpoint["port_env"]] {
                let Some(key) = key.as_str() else {
                    continue;
                };
                if !stack_env_key_allowed(key) || !seen.insert(key) {
                    continue;
                }
                if let Ok(v) = std::env::var(key) {
                    if !v.trim().is_empty() {
                        cmd.env(key, v);
                    }
                }
            }
        }
    }
    cmd
}
fn worker_node() -> String {
    if unsafe { libc::geteuid() } == 0 {
        "/usr/local/bin/node".to_owned()
    } else {
        var("WORKER_NODE", "/usr/local/bin/node")
    }
}
fn attempt_limit() -> Duration {
    Duration::from_secs(num("WORKER_TIMEOUT_SECONDS", 7200, 1, 86400))
}
const MAX_CHAT_RECEIPTS: usize = 32;

fn valid_request_id(value: &str) -> bool {
    (8..=200).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn valid_message_id(value: &Value) -> bool {
    value.as_u64().is_some_and(|id| id > 0)
        || value
            .as_str()
            .is_some_and(|id| !id.is_empty() && id.len() <= 128)
}

fn valid_chat_text(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|message| !message.is_empty() && message.chars().count() <= 20_000)
}

fn validate_chat_receipts(j: &Value, receipts: &Value) -> Result<()> {
    let list = receipts.as_array().context("invalid chat receipts")?;
    ensure!(list.len() <= MAX_CHAT_RECEIPTS, "invalid chat receipts");
    let mut seen = std::collections::HashSet::new();
    for receipt in list {
        let fields = receipt.as_object().context("invalid chat receipt")?;
        ensure!(
            fields.len() == 6
                && fields.keys().all(|key| matches!(
                    key.as_str(),
                    "request_id"
                        | "project_id"
                        | "message_id"
                        | "sender"
                        | "message"
                        | "created_at"
                ))
                && valid_request_id(text(receipt, "request_id"))
                && seen.insert(text(receipt, "request_id").to_owned())
                && receipt["project_id"] == j["project_id"]
                && receipt["sender"] == j["agent_id"]
                && valid_message_id(&receipt["message_id"])
                && valid_chat_text(&receipt["message"])
                && receipt["created_at"]
                    .as_str()
                    .is_some_and(|at| !at.is_empty() && at.len() <= 128),
            "invalid chat receipt"
        );
    }
    Ok(())
}

fn chat_receipt<'a>(j: &'a Value, request_id: &str) -> Option<&'a Value> {
    j.get("chat_receipts")?
        .as_array()?
        .iter()
        .find(|receipt| receipt["request_id"] == request_id)
}

fn chat_response(receipt: &Value) -> Value {
    json!({
        "project_id": receipt["project_id"],
        "message_id": receipt["message_id"],
        "sender": receipt["sender"],
        "message": receipt["message"],
        "created_at": receipt["created_at"],
    })
}

fn chat_receipt_entry(j: &Value, request_id: &str, args: &Value, posted: &Value) -> Result<Value> {
    ensure!(
        posted.is_object()
            && posted["project_id"] == j["project_id"]
            && posted["sender"] == args["sender"]
            && posted["message"] == args["message"]
            && valid_message_id(&posted["message_id"])
            && posted["created_at"]
                .as_str()
                .is_some_and(|at| !at.is_empty() && at.len() <= 128),
        Reconciliation
    );
    Ok(json!({
        "request_id": request_id,
        "project_id": posted["project_id"],
        "message_id": posted["message_id"],
        "sender": posted["sender"],
        "message": posted["message"],
        "created_at": posted["created_at"],
    }))
}

fn remember_chat_receipt(j: &mut Value, receipt: Value) -> Result<()> {
    let list = j
        .as_object_mut()
        .context("invalid job")?
        .entry("chat_receipts")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("invalid chat receipts")?;
    list.push(receipt);
    if list.len() > MAX_CHAT_RECEIPTS {
        list.remove(0);
    }
    Ok(())
}

fn bound_args(j: &Value, name: &str, raw: &Value) -> Result<Value> {
    Ok(match name {
        "list_prs" => json!({"status":"open"}),
        "open_pr" => {
            json!({"ticket_id":j["ticket_id"],"branch":j["branch"],"title":clip(text(raw,"title"),300),"description":clip(text(raw,"description"),20000)})
        }
        "post_chat" => {
            let request_id = text(raw, "request_id");
            ensure!(valid_request_id(request_id), "invalid chat request_id");
            json!({"sender":j["agent_id"],"message":clip(text(raw,"message"),20000),"request_id":request_id})
        }
        _ => anyhow::bail!("tool not allowed"),
    })
}

fn validate_child_message(msg: &Value) -> Result<()> {
    ensure!(msg.is_object(), "invalid agent message");
    let mut keys = msg.as_object().unwrap().keys();
    match text(msg, "type") {
        "opened" => {
            ensure!(
                keys.all(|key| matches!(
                    key.as_str(),
                    "type" | "checkoutDir" | "reused" | "conversation_id"
                )) && msg["checkoutDir"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty() && s.len() <= 4096)
                    && msg["reused"].is_boolean(),
                "invalid agent handshake"
            );
        }
        "job_patch" => {
            ensure!(
                keys.all(|key| matches!(key.as_str(), "type" | "patch")),
                "unexpected patch fields"
            );
            let patch = msg["patch"].as_object().context("invalid agent patch")?;
            ensure!(patch.len() <= 5, "agent patch too large");
            for (key, value) in patch {
                ensure!(
                    matches!(
                        key.as_str(),
                        "conversation_id"
                            | "active_kind"
                            | "active_request_id"
                            | "continues"
                            | "last_submission_id"
                    ),
                    "forbidden patch field"
                );
                let valid = match key.as_str() {
                    "continues" => value.as_u64().is_some_and(|n| n <= 100),
                    "conversation_id" | "last_submission_id" => {
                        value.is_null()
                            || value.as_u64().is_some()
                            || value
                                .as_str()
                                .is_some_and(|s| !s.is_empty() && s.len() <= 1024)
                    }
                    _ => {
                        value.is_null()
                            || value
                                .as_str()
                                .is_some_and(|s| !s.is_empty() && s.len() <= 1024)
                    }
                };
                ensure!(valid, "invalid patch value");
            }
        }
        "mcp_call" => ensure!(
            keys.all(|key| matches!(key.as_str(), "type" | "id" | "name" | "args"))
                && msg["id"].as_u64().is_some_and(|id| id > 0)
                && ALLOWED_CHILD_TOOLS.contains(&text(msg, "name"))
                && msg["args"].is_object(),
            "invalid MCP call"
        ),
        "result" => {
            let result = &msg["result"];
            ensure!(
                keys.all(|key| matches!(key.as_str(), "type" | "result"))
                    && matches!(text(result, "status"), "done" | "failed")
                    && result
                        .get("answer")
                        .is_none_or(|v| { v.as_str().is_some_and(|s| s.len() <= 200_000) })
                    && result.get("settled").is_none_or(Value::is_object)
                    && result
                        .get("commitError")
                        .is_none_or(|v| v.is_null() || v.is_object()),
                "invalid agent result"
            );
        }
        _ => anyhow::bail!("forbidden agent message type"),
    }
    Ok(())
}
async fn send(pipe: &mut ChildStdin, v: Value) -> Result<()> {
    let mut buf = serde_json::to_vec(&v)?;
    buf.push(b'\n');
    time::timeout(Duration::from_secs(10), pipe.write_all(&buf)).await??;
    Ok(())
}
fn pr_mismatch() -> Failure {
    Failure("checkpoint_mismatch".into(), String::new())
}

fn q_pr_head(j: &Value) -> Result<&str, Failure> {
    let head = if j.get("q_opened_head").is_some() {
        if text(j, "pr_id").trim().is_empty() {
            return Err(pr_mismatch());
        }
        text(j, "q_opened_head")
    } else {
        text(&j["delivery"], "commitHead")
    };
    if head.len() != 40
        || !head.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        || head.bytes().all(|b| b == b'0')
        || text(j, "branch").trim().is_empty()
    {
        return Err(pr_mismatch());
    }
    Ok(head)
}

fn checked_child_open_pr(j: &Value, pr: &Value) -> Result<String, Failure> {
    let pr_id = text(pr, "pr_id");
    let head = text(pr, "head_sha");
    let valid_head = head.len() == 40
        && head.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && !head.bytes().all(|b| b == b'0');
    if pr["project_id"] != j["project_id"]
        || pr["ticket_id"] != j["ticket_id"]
        || pr["branch"] != j["branch"]
        || pr["author_agent_id"] != j["agent_id"]
        || pr["status"] != "open"
        || pr_id.trim().is_empty()
        || (!j["pr_id"].is_null() && j["pr_id"] != pr["pr_id"])
        || !valid_head
    {
        return Err(pr_mismatch());
    }
    Ok(pr_id.into())
}

fn checked_pr(j: &Value, pr: &Value) -> Result<String, Failure> {
    let mismatch = if j["executor"] == "bolt" {
        text(&j["bolt_commit"], "head").len() != 40 || pr["head_sha"] != j["bolt_commit"]["head"]
    } else {
        pr["project_id"] != j["project_id"] || pr["head_sha"] != q_pr_head(j)?
    };
    if mismatch
        || pr["branch"] != j["branch"]
        || pr["ticket_id"] != j["ticket_id"]
        || pr["author_agent_id"] != j["agent_id"]
        || text(pr, "pr_id").trim().is_empty()
        || (!j["pr_id"].is_null() && j["pr_id"] != pr["pr_id"])
        || pr["status"] != "open"
    {
        return Err(pr_mismatch());
    }
    Ok(text(pr, "pr_id").into())
}

fn existing_pr<'a>(j: &Value, prs: &'a Value) -> Result<Option<&'a Value>, Failure> {
    if j["executor"] == "bolt" {
        return Ok(prs.as_array().and_then(|list| {
            list.iter().find(|p| {
                p["branch"] == j["branch"]
                    && p["status"] == "open"
                    && p["ticket_id"] == j["ticket_id"]
            })
        }));
    }
    // A partial match is evidence of a conflict, not permission to open another PR.
    let mut candidate = None;
    for pr in prs.as_array().ok_or_else(pr_mismatch)? {
        if pr["project_id"] != j["project_id"] || pr["status"] != "open" {
            return Err(pr_mismatch());
        }
        if pr["ticket_id"] == j["ticket_id"]
            || pr["branch"] == j["branch"]
            || (!j["pr_id"].is_null() && pr["pr_id"] == j["pr_id"])
        {
            if candidate.is_some() {
                return Err(pr_mismatch());
            }
            candidate = Some(pr);
        }
    }
    Ok(candidate)
}

async fn deliver(m: &Mcp, j: &Value, answer: &str) -> Result<String, Failure> {
    let bolt = j["executor"] == "bolt";
    let mut github_linked = false;
    if !bolt {
        q_pr_head(j)?;
        let projects = m.call("list_projects", json!({})).await?;
        let project = projects
            .as_array()
            .and_then(|list| list.iter().find(|p| p["project_id"] == m.project))
            .ok_or_else(|| Failure("not_found".into(), "project missing".into()))?;
        github_linked = !text(project, "github_repo").trim().is_empty();
    }
    for pass in 0..2 {
        let prs = m.call("list_prs", json!({"status":"open"})).await?;
        if let Some(pr) = existing_pr(j, &prs)? {
            return checked_pr(j, pr);
        }
        if !j["pr_id"].is_null() || (!bolt && pass == 1) {
            return Err(pr_mismatch());
        }
        if pass == 1 {
            break;
        }
        let desc = format!(
            "{}\n\nWorker result:\n{answer}",
            text(&j["ticket"], "description")
        );
        let mut args = json!({"ticket_id":j["ticket_id"],"branch":j["branch"],"title":clip(text(&j["ticket"],"title"),300),"description":clip(&desc,20000),
            "expected_attempt":if bolt { j["attempt"].clone() } else { j["lease"]["attempt"].clone() },
            "expected_run_id":j["run_id"].clone()});
        if bolt {
            args["expected_local_head"] = j["bolt_commit"]["head"].clone();
            args["bolt_checkpoint"] = json!(true);
            for key in ["title", "description"] {
                let value = text(&j["bolt_pr"], key).trim();
                if !value.is_empty() {
                    args[key] = json!(value);
                }
            }
        } else if !github_linked {
            args["expected_local_head"] = json!(q_pr_head(j)?);
        }
        match m.call("open_pr", args).await {
            Err(e) if e.0 == "conflict" => continue,
            // Another process may have opened the PR, moving the ticket to
            // in_review before open_pr checks the branch for conflicts.
            Err(e) if !bolt && e.0 == "invalid_state" => continue,
            v => return checked_pr(j, &v?),
        }
    }
    Err(Failure("conflict".into(), String::new()))
}
async fn release_bolt(m: &Mcp, j: &Value) -> Result<()> {
    let intent = &j["release_intent"];
    let status = text(intent, "final_status");
    ensure!(
        !text(j, "run_id").is_empty()
            && j["attempt"] == 1
            && matches!(status, "failed" | "completed")
            && !text(intent, "request_id").is_empty(),
        Reconciliation
    );
    let args = json!({"ticket_id":j["ticket_id"],"expected_run_id":j["run_id"],
        "expected_attempt":j["attempt"],"final_status":status,
        "note":intent["note"],"request_id":intent["request_id"]});
    let receipt = match m.call("release_lease", args).await {
        Err(e) if !e.auth() && !e.transport() => return Err(Reconciliation.into()),
        r => r?,
    };
    ensure!(
        receipt["released"] == true
            && receipt["runs_updated"] == 1
            && receipt["project_id"] == j["project_id"]
            && receipt["ticket_id"] == j["ticket_id"]
            && receipt["run_id"] == j["run_id"]
            && receipt["attempt"] == j["attempt"]
            && receipt["final_status"] == status
            && matches!(
                (status, text(&receipt, "ticket_status")),
                ("failed", "ready")
                    | (
                        "completed",
                        "in_review" | "changes_requested" | "done" | "blocked"
                    )
            ),
        Reconciliation
    );
    Ok(())
}
fn verify_q_identity(job: &Value, record: &Value) -> Result<()> {
    for key in [
        "project_id",
        "ticket_id",
        "agent_id",
        "worker_id",
        "durable_task_id",
    ] {
        ensure!(record[key] == job[key], Reconciliation);
    }
    Ok(())
}
async fn release(m: &Mcp, j: &Value, status: &str, note: &str, live: bool) -> Result<()> {
    let args = json!({"ticket_id":j["ticket_id"],"final_status":status,"note":note,
        "expected_attempt":j["lease"]["attempt"],"expected_run_id":j["run_id"]});
    match m.call("release_lease", args).await {
        // A committed release deletes the lease. Terminal recovery may also
        // find a lease that expired before cleanup; the ticket state proves
        // whether the release effect was already applied.
        Err(e) if e.0 == "not_found" || (!live && e.0 == "lease_expired") => {
            let tickets = m
                .call("get_tickets", json!({"filter":{"id":j["ticket_id"]}}))
                .await?;
            let ticket = tickets
                .as_array()
                .and_then(|rows| rows.iter().find(|t| t["ticket_id"] == j["ticket_id"]));
            match (status, ticket.map(|t| text(t, "status"))) {
                ("failed", Some("ready"))
                | ("completed", Some("in_review" | "changes_requested" | "done" | "blocked")) => {
                    Ok(())
                }
                _ => Err(e.into()),
            }
        }
        r => {
            r?;
            Ok(())
        }
    }
}
#[derive(Debug)]
struct Reconciliation;
impl std::fmt::Display for Reconciliation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Worker interrupted: reconciliation required")
    }
}
impl std::error::Error for Reconciliation {}

async fn run(w: Worker) -> Result<()> {
    let data = w.file.parent().unwrap();
    if unsafe { libc::geteuid() } == 0 {
        use std::os::unix::fs::MetadataExt;
        let dir = fs::symlink_metadata(data)?;
        let agent = fs::symlink_metadata(data.join("agent"))?;
        let gid = num("WORKER_CHILD_GID", 10001, 1, 65535) as u32;
        ensure!(
            dir.is_dir()
                && dir.uid() == 0
                && dir.gid() == gid
                && dir.mode() & 0o777 == 0o750
                && agent.is_dir()
                && agent.uid() == num("WORKER_CHILD_UID", 10001, 1, 65535) as u32
                && agent.gid() == gid
                && agent.mode() & 0o777 == 0o700,
            "invalid data layout"
        );
    } else {
        fs::create_dir_all(data)?;
    }
    match load(&w.file, json!({"version":1,"job":null})) {
        Ok(state) => {
            w.validate_state(&state)?;
            if state["job"].get("ci_wait").is_none() {
                w.sweep_ci_dbs().await?;
            }
        }
        Err(e) => log(&format!("state unreadable; skipping CI sweep: {e}")),
    }
    let m = Mcp::new("WORKER", "ORCHESTRATOR_TOKEN").await?;
    let once = flag("WORKER_ONCE");
    loop {
        match w.cycle(&m).await {
            Err(e) if fatal(&e) || once || e.is::<Reconciliation>() => return Err(e),
            Err(_) => log("cycle failed; state preserved"),
            Ok(true) if !once => continue,
            Ok(_) if once => return Ok(()),
            _ => {}
        }
        time::sleep(Duration::from_millis(num(
            "WORKER_IDLE_POLL_MS",
            5000,
            10,
            3600000,
        )))
        .await;
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let Ok(w) = configure() else {
        log("invalid configuration");
        std::process::exit(2)
    };
    let mut term =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
    tokio::select! {
        _=term.recv()=>{},
        _=tokio::signal::ctrl_c()=>{},
        r=run(w)=>if let Err(e)=r{log(&format!("worker failed: {e}"));std::process::exit(1)}
    }
}
#[test]
fn q_checks_list_and_open_pr_receipts() {
    let head = "a".repeat(40);
    let job = json!({"executor":"q", "project_id":"project", "ticket_id":"T-1",
        "branch":"feat/t", "pr_id":"PR-1", "agent_id":"worker", "delivery":{"commitHead":head}});
    let pr = json!({"project_id":"project", "ticket_id":"T-1", "branch":"feat/t",
        "pr_id":"PR-1", "author_agent_id":"worker", "head_sha":head, "status":"open"});
    assert_eq!(checked_pr(&job, &pr).unwrap(), "PR-1");
    for key in [
        "project_id",
        "ticket_id",
        "branch",
        "pr_id",
        "author_agent_id",
        "head_sha",
        "status",
    ] {
        let mut other = pr.clone();
        other[key] = json!("other");
        assert_eq!(
            checked_pr(&job, &other).unwrap_err().0,
            "checkpoint_mismatch",
            "{key}"
        );
    }
    let mut foreign = pr.clone();
    foreign["project_id"] = json!("other");
    for invalid in [json!([foreign]), json!({}), Value::Null] {
        assert_eq!(
            existing_pr(&job, &invalid).unwrap_err().0,
            "checkpoint_mismatch"
        );
    }
}

#[test]
fn child_cannot_override_claim() {
    let j = json!({"agent_id":"agent","ticket_id":"T-1","branch":"feat/a"});
    let raw = json!({"ticket_id":"T-2","branch":"main","sender":"owner","project_id":"other"});
    let args = bound_args(&j, "open_pr", &raw).unwrap();
    assert_eq!(args["ticket_id"], "T-1");
    assert_eq!(args["branch"], "feat/a");
    assert!(args.get("project_id").is_none());
    for bad in [
        json!({"message":"hi"}),
        json!({"message":"hi","request_id":"short"}),
        json!({"message":"hi","request_id":"bad space in id"}),
        json!({"message":"hi","request_id":"q".repeat(201)}),
    ] {
        assert!(bound_args(&j, "post_chat", &bad).is_err(), "{bad}");
    }
    let raw = json!({"message":"hi","sender":"owner","request_id":"q-chat:0123456789abcdef"});
    let args = bound_args(&j, "post_chat", &raw).unwrap();
    assert_eq!(args["sender"], "agent");
    assert_eq!(args["request_id"], "q-chat:0123456789abcdef");
    assert!(args.get("project_id").is_none());
    assert!(bound_args(&j, "review_pr", &raw).is_err());
}

#[test]
fn chat_receipts_are_validated_and_bounded() {
    let job = json!({"project_id":"default","agent_id":"agent","run_id":"run-1"});
    let args = json!({"sender":"agent","message":"progress","request_id":"q-chat:abcdef0123"});
    let posted = json!({"project_id":"default","message_id":7,"sender":"agent",
        "message":"progress","created_at":"2026-01-01T00:00:00Z"});
    let receipt = chat_receipt_entry(&job, "q-chat:abcdef0123", &args, &posted).unwrap();
    assert_eq!(chat_response(&receipt), posted);
    validate_chat_receipts(&job, &json!([receipt])).unwrap();
    for mutated in [
        json!({"project_id":"other","message_id":7,"sender":"agent","message":"progress",
            "created_at":"2026-01-01T00:00:00Z","request_id":"q-chat:abcdef0123"}),
        json!({"project_id":"default","message_id":0,"sender":"agent","message":"progress",
            "created_at":"2026-01-01T00:00:00Z","request_id":"q-chat:abcdef0123"}),
        json!({"project_id":"default","message_id":7,"sender":"other","message":"progress",
            "created_at":"2026-01-01T00:00:00Z","request_id":"q-chat:abcdef0123"}),
        json!({"project_id":"default","message_id":7,"sender":"agent","message":"",
            "created_at":"2026-01-01T00:00:00Z","request_id":"q-chat:abcdef0123"}),
        json!({"project_id":"default","message_id":7,"sender":"agent","message":"progress",
            "created_at":"2026-01-01T00:00:00Z","request_id":"q-chat:abcdef0123","extra":1}),
    ] {
        assert!(
            validate_chat_receipts(&job, &json!([mutated])).is_err(),
            "{mutated}"
        );
    }
    let mut first = chat_receipt_entry(&job, "q-chat:abcdef0123", &args, &posted).unwrap();
    let duplicate = first.clone();
    let mut j = job.clone();
    remember_chat_receipt(&mut j, first.clone()).unwrap();
    assert!(validate_chat_receipts(&j, &json!([duplicate, duplicate.clone()])).is_err());
    for index in 0..MAX_CHAT_RECEIPTS + 5 {
        let id = format!("q-chat:{index:010}");
        first["request_id"] = json!(id);
        remember_chat_receipt(&mut j, first.clone()).unwrap();
    }
    let list = j["chat_receipts"].as_array().unwrap();
    assert_eq!(list.len(), MAX_CHAT_RECEIPTS);
    assert_eq!(list[0]["request_id"], "q-chat:0000000005");
    validate_chat_receipts(&j, &j["chat_receipts"]).unwrap();
    let job = json!({"project_id":"default","agent_id":"agent"});
    let other = json!({"project_id":"default","message_id":7,"sender":"other",
        "message":"progress","created_at":"2026-01-01T00:00:00Z"});
    assert!(chat_receipt_entry(&job, "q-chat:abcdef0123", &args, &other).is_err());
}

#[test]
fn child_protocol_rejects_unknown_or_privileged_messages() {
    assert!(validate_child_message(&json!({
        "type":"mcp_call","id":1,"name":"open_pr","args":{}
    }))
    .is_ok());
    for message in [
        json!({"type":"mcp_call","id":1,"name":"delete_project","args":{}}),
        json!({"type":"mcp_call","id":"1","name":"open_pr","args":{}}),
        json!({"type":"mcp_call","id":2,"name":"open_pr","args":[],"project_id":"other"}),
        json!({"type":"job_patch","patch":{"project_id":"other"}}),
        json!({"type":"result","result":{"status":"running"}}),
        json!({"type":"shutdown","signal":"SIGKILL"}),
    ] {
        assert!(
            validate_child_message(&message).is_err(),
            "accepted {message}"
        );
    }
}

#[tokio::test]
async fn cancellation_kills_the_agent_process_group() {
    use std::process::Stdio;

    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args(["-c", "exec sleep 60"])
        .env_clear()
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut process = cmd.spawn().unwrap();
    let mut group = ProcessGroupGuard::new(&process).unwrap();
    stop_process_group(&mut process, &mut group).await;
    assert!(process.try_wait().unwrap().is_some());
    assert!(!group.armed);
    assert_eq!(unsafe { libc::kill(-group.pgid, 0) }, -1);
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn attempt_children_reaps_descendants_and_preserves_baseline() {
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    // Subreaper state and adopted children belong to the whole process.
    const ISOLATED: &str = "ATTEMPT_CHILDREN_TEST_PID";
    if std::env::var_os(ISOLATED).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .env(ISOLATED, std::process::id().to_string())
            .args([
                "--exact",
                "attempt_children_reaps_descendants_and_preserves_baseline",
                "--nocapture",
            ])
            .process_group(0)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("cleanup verified"));
        return;
    }
    assert_eq!(
        std::env::var(ISOLATED).unwrap(),
        unsafe { libc::getppid() }.to_string()
    );
    assert_eq!(unsafe { libc::getpgrp() }, std::process::id() as i32);

    // The launcher exits so Linux reparents its child to the main thread,
    // even when libtest runs this function on another thread. Each sleeper
    // has its own expiry in case the isolated test itself is interrupted.
    fn adopted(script: &str) -> i32 {
        let output = Command::new("/bin/sh")
            .args(["-c", script])
            .output()
            .unwrap();
        assert!(output.status.success());
        let pid = String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(AttemptChildren::children().unwrap().contains(&pid));
        pid
    }

    unsafe { libc::alarm(10) };
    let mut cleanup = AttemptChildren::begin().unwrap();
    assert!(cleanup.baseline.is_empty());
    let control = adopted("/bin/sleep 15 >/dev/null 2>&1 & echo $!");
    let mut attempt = AttemptChildren::begin().unwrap();
    assert_eq!(attempt.baseline, [control]);
    let ordinary = adopted("/bin/sleep 15 >/dev/null 2>&1 & echo $!");
    let detached = adopted("/usr/bin/setsid /bin/sleep 15 >/dev/null 2>&1 & echo $!");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while unsafe { libc::getsid(detached) } != detached {
        assert!(std::time::Instant::now() < deadline, "setsid failed");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(unsafe { libc::getpgid(ordinary) }, unsafe {
        libc::getpgrp()
    });
    for pid in [ordinary, detached] {
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            0
        );
    }

    attempt.finish().unwrap();
    for pid in [ordinary, detached] {
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
    assert_eq!(AttemptChildren::children().unwrap(), [control]);
    assert_eq!(
        unsafe { libc::waitpid(control, std::ptr::null_mut(), libc::WNOHANG) },
        0
    );
    cleanup.finish().unwrap();
    assert!(AttemptChildren::children().unwrap().is_empty());
    println!("cleanup verified");
}

#[cfg(test)]
fn renewal_test_worker() -> Worker {
    Worker {
        executor: "q".into(),
        config: json!({}),
        file: PathBuf::from("/tmp/unused-worker-state.json"),
        lease: 30,
        interval: Duration::from_millis(29_999),
    }
}

#[cfg(test)]
fn renewal_test_job(expiry: &str) -> Value {
    let lease = json!({
        "project_id":"p","ticket_id":"T-1","agent_id":"a","worker_id":"w",
        "attempt":1,"durable_task_id":"p/T-1/attempt-1",
        "acquired_at":expiry,"renewed_at":expiry,"expires_at":expiry
    });
    json!({
        "executor":"q","project_id":"p","ticket_id":"T-1","agent_id":"a","worker_id":"w",
        "durable_task_id":"p/T-1/attempt-1","run_id":"RUN-1",
        "lease":lease,"lease_expires_at":"1970-01-01T00:00:00Z"
    })
}

#[test]
fn renewal_accepts_whole_second_expiry_with_capped_heartbeat_interval() {
    // The real MCP server emits whole-second expirations. Mid-second, a 30s
    // lease has < 29.999s left even though the heartbeat retries every 10s.
    while !(200..=600).contains(&chrono::Utc::now().timestamp_subsec_millis()) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let now = chrono::Utc::now();
    let expiry = chrono::DateTime::from_timestamp(now.timestamp() + 30, 0).unwrap();
    let expiry_text = expiry.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    assert!(!expiry_text.contains('.'));
    let w = renewal_test_worker();
    let mut job = renewal_test_job(&expiry_text);
    let lease = job["lease"].clone();
    w.accept_renewal(&mut job, lease.clone()).unwrap();
    assert_eq!(job["lease"], lease);
    assert_eq!(job["lease_expires_at"], expiry_text);
}

#[test]
fn renewal_rejects_insufficient_whole_second_expiry() {
    let now = chrono::Utc::now();
    // 20s is below startup wait (10s) + heartbeat (10s) + 1s precision.
    let expiry = chrono::DateTime::from_timestamp(now.timestamp() + 20, 0).unwrap();
    let expiry_text = expiry.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let w = renewal_test_worker();
    let mut job = renewal_test_job(&expiry_text);
    let before = job.clone();
    let lease = job["lease"].clone();
    let err = w.accept_renewal(&mut job, lease).unwrap_err();
    assert!(err.is::<Reconciliation>());
    assert_eq!(job, before);
}
