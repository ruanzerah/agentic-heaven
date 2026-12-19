use anyhow::{ensure, Context, Result};
use futures_util::StreamExt;
use infra_services::*;
use serde_json::{json, Value};
use std::{fs, path::PathBuf, time::Duration};
use tokio::{io::AsyncWriteExt, process::ChildStdin, time};
use tokio_util::codec::{FramedRead, LinesCodec};

struct Worker {
    config: Value,
    file: PathBuf,
    lease: u64,
    interval: Duration,
}
fn configure() -> Result<Worker> {
    let project = id(required("PROJECT_ID")?)?;
    ensure!(project == project.to_ascii_lowercase(), "projeto invalido");
    let worker = id(required("WORKER_ID")?)?;
    let agent = id(required("AGENT_ID")?)?;
    required("ORCHESTRATOR_TOKEN")?;
    let root = var("WORKER_WORKSPACE_ROOT", "/workspace");
    let data = var("WORKER_DATA_DIR", "/data");
    let lease = num("WORKER_LEASE_SECONDS", 300, 30, 3600);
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
    fn persist(&self, job: &Value) -> Result<()> {
        save(
            &self.file,
            &json!({"version":1,"job":job,"pending_claim":null}),
        )
    }
    async fn claim(&self, m: &Mcp, mut p: Value) -> Result<Value> {
        if p.is_null() {
            p = json!({"key":format!("claim-{}",uuid::Uuid::new_v4()),"project_id":m.project,"ticket_id":std::env::var("WORKER_TICKET_ID").ok(),"created_at":chrono::Utc::now()});
            save(
                &self.file,
                &json!({"version":1,"job":null,"pending_claim":p}),
            )?;
        } else {
            log("retomando claim pendente")
        }
        ensure!(
            p["project_id"] == m.project && p["key"].is_string(),
            "claim invalido"
        );
        let mut args = json!({"lease_seconds":self.lease,"claim_key":p["key"]});
        if p["ticket_id"].is_string() {
            args["ticket_id"] = p["ticket_id"].clone()
        }
        let c = match m.call("claim_ticket", args).await {
            Err(e) if e.0 == "no_ready_ticket" => {
                fs::remove_file(&self.file)?;
                log("nenhum ticket pronto");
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
            "claim incompleto"
        );
        let durable = c["run"]["durable_task_id"]
            .as_str()
            .or(c["lease"]["durable_task_id"].as_str())
            .map(String::from)
            .unwrap_or_else(|| format!("{}/{ticket}/attempt-{attempt}", m.project));
        let request = format!("worker:{durable}:initial");
        let now = chrono::Utc::now();
        let j = json!({"project_id":m.project,"worker_id":self.config["workerId"],"agent_id":self.config["agentId"],
        "ticket_id":ticket,"ticket":c["ticket"],"branch":branch(ticket,attempt),"attempt":attempt,"durable_task_id":durable,
        "run_id":c["run"]["run_id"],"lease":c["lease"],"lease_expires_at":c["lease"]["expires_at"],
        "model_alias":alias,"effort":c["model_decision"]["effort"].as_str().unwrap_or("low"),
        "request_id":request,"conversation_id":null,"active_kind":"input","active_request_id":request,
        "continues":0,"pr_id":null,"created_at":now,"updated_at":now});
        self.persist(&j)?;
        Ok(j)
    }
    async fn renew(&self, m: &Mcp, j: &Value) -> Result<Value, Failure> {
        m.call(
            "renew_lease",
            json!({"ticket_id":j["ticket_id"],"lease_seconds":self.lease}),
        )
        .await
    }
    async fn recover(&self, m: &Mcp, j: &mut Value) -> Result<bool> {
        ensure!(
            j["project_id"] == m.project
                && j["agent_id"] == self.config["agentId"]
                && j["worker_id"] == self.config["workerId"]
                && j["ticket_id"].is_string()
                && j["durable_task_id"].is_string(),
            "job fora de escopo"
        );
        match self.renew(m, j).await {
            Ok(v) => j["lease"] = v,
            // A recusa de posse da ferramenta distingue-se de HTTP 401/403
            // e JSON-RPC -32001, que o cliente traduz para unauthorized.
            Err(e) if e.0 == "forbidden" && e.1 == "lease pertence a outro worker/agente" => {
                log("lease transferido; descartando somente o job local");
                return Ok(false);
            }
            Err(e) if matches!(e.0.as_str(), "lease_expired" | "not_found") => {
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
                match text(ticket, "status") {
                    "in_review" | "changes_requested" | "done" | "blocked" => {
                        release(m, j, "completed", "retomada apos entrega").await?;
                        return Ok(false);
                    }
                    "ready" | "in_progress" => {}
                    _ => return Ok(false),
                }
                let c=match m.call("claim_ticket",json!({"ticket_id":j["ticket_id"],"lease_seconds":self.lease,"durable_task_id":j["durable_task_id"]})).await{
                Err(e) if matches!(e.0.as_str(),"invalid_state"|"not_found")=>return Ok(false),
                r=>r?
            };
                ensure!(
                    c["ticket"]["ticket_id"] == j["ticket_id"],
                    "ticket divergente"
                );
                j["lease"] = c["lease"].clone();
                j["run_id"] = c["run"]["run_id"].clone();
                j["ticket"] = c["ticket"].clone();
                log("lease re-adquirido");
            }
            Err(e) => return Err(e.into()),
        }
        j["lease_expires_at"] = j["lease"]["expires_at"].clone();
        self.persist(j)?;
        Ok(true)
    }
    async fn cycle(&self, m: &Mcp) -> Result<bool> {
        let state = load(&self.file, json!({"version":1,"job":null}))?;
        ensure!(
            state["version"] == 1 && state.get("job").is_some(),
            "estado invalido"
        );
        let mut j = state["job"].clone();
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
            let result = self.agent(m, &mut j, fresh).await?;
            j["delivery"] = result;
            self.persist(&j)?;
        }
        let r = &j["delivery"];
        let mut reason = if r["status"] == "failed" {
            text(&r["settled"], "reason")
        } else {
            "pr_failed"
        };
        let mut status = "failed";
        let mut pr = String::new();
        if r["status"] == "done" && r["commitError"].is_null() {
            match deliver(m, &j, text(r, "answer")).await {
                Ok(v) => {
                    pr = v;
                    reason = "done";
                    status = "completed"
                }
                Err(e) if !e.auth() && !e.transport() => log("PR recusada"),
                Err(e) => return Err(e.into()),
            }
        }
        let note = format!(
            "ticket={}\nbranch={}\nresultado={reason}\npr={pr}\n{}",
            text(&j, "ticket_id"),
            text(&j, "branch"),
            text(r, "answer")
        );
        release(m, &j, status, &clip(&note, 4000)).await?;
        self.persist(&Value::Null)?;
        Ok(true)
    }
    async fn agent(&self, m: &Mcp, j: &mut Value, fresh: bool) -> Result<Value> {
        let projects = m.call("list_projects", json!({})).await?;
        let project = projects
            .as_array()
            .context("projetos")?
            .iter()
            .find(|v| v["project_id"] == m.project)
            .context("projeto ausente")?;
        let node = if unsafe { libc::geteuid() } == 0 {
            "/usr/local/bin/node".to_owned()
        } else {
            var("WORKER_NODE", "/usr/local/bin/node")
        };
        let mut cmd = child("WORKER", &node);
        cmd.arg("src/agent-child.js")
            .env(
                "HOME",
                format!("{}/agent/home", text(&self.config, "dataDir")),
            )
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("NODE_ENV", "production")
            .env("TERM", "dumb");
        for key in [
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
        let mut process = cmd.spawn()?;
        let mut input = process.stdin.take().unwrap();
        let mut lines = FramedRead::new(
            process.stdout.take().unwrap(),
            LinesCodec::new_with_max_length(4 << 20),
        );
        send(&mut input,json!({"type":"open","config":self.config,"job":j,"fresh":fresh,"project":{"project_id":m.project,"repo_path":project["repo_path"]}})).await?;
        let mut running = false;
        let ticket = j["ticket_id"].clone();
        let opened = tokio::sync::Notify::new();
        let work = async {
            while let Some(line) = lines.next().await {
                let msg: Value = serde_json::from_str(&line?)?;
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
                                    "patch invalido"
                                );
                                j[key] = v.clone();
                            }
                        }
                        self.persist(j)?;
                    }
                    "mcp_call" if running => {
                        let name = text(&msg, "name");
                        let args = bound_args(j, name, &msg["args"])?;
                        let response = match m.call(name, args).await {
                            Ok(v) => {
                                if name == "open_pr" {
                                    j["pr_id"] = v["pr_id"].clone();
                                    self.persist(j)?
                                }
                                json!({"type":"mcp_response","id":msg["id"],"ok":true,"result":v})
                            }
                            Err(e) if e.auth() => return Err(e.into()),
                            Err(e) => {
                                json!({"type":"mcp_response","id":msg["id"],"ok":false,"error":{"name":"McpToolError","code":e.0,"message":e.1}})
                            }
                        };
                        send(&mut input, response).await?;
                    }
                    "result" if running => {
                        let r = &msg["result"];
                        ensure!(
                            matches!(text(r, "status"), "done" | "failed"),
                            "resultado invalido"
                        );
                        return Ok(r.clone());
                    }
                    _ => anyhow::bail!("falha no protocolo do agente"),
                }
            }
            anyhow::bail!("agente encerrado")
        };
        let renewals = async {
            // Start the normal heartbeat after checkout; a slow checkout
            // still gets a renewal before the initial lease can expire.
            let _ = time::timeout(Duration::from_secs(self.lease / 3), opened.notified()).await;
            loop {
                time::sleep(self.interval.min(Duration::from_secs(self.lease / 3))).await;
                if let Err(e) = m
                    .call(
                        "renew_lease",
                        json!({"ticket_id":ticket,"lease_seconds":self.lease}),
                    )
                    .await
                {
                    log("lease perdido");
                    return e;
                }
            }
        };
        let result = tokio::select! {biased; e=renewals=>Err(e.into()),r=work=>r};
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
        result
    }
}
fn bound_args(j: &Value, name: &str, raw: &Value) -> Result<Value> {
    Ok(match name {
        "list_prs" => json!({"status":"open"}),
        "open_pr" => {
            json!({"ticket_id":j["ticket_id"],"branch":j["branch"],"title":clip(text(raw,"title"),300),"description":clip(text(raw,"description"),20000)})
        }
        "post_chat" => json!({"sender":j["agent_id"],"message":clip(text(raw,"message"),20000)}),
        _ => anyhow::bail!("tool proibida"),
    })
}
async fn send(pipe: &mut ChildStdin, v: Value) -> Result<()> {
    let mut buf = serde_json::to_vec(&v)?;
    buf.push(b'\n');
    time::timeout(Duration::from_secs(10), pipe.write_all(&buf)).await??;
    Ok(())
}
async fn deliver(m: &Mcp, j: &Value, answer: &str) -> Result<String, Failure> {
    for pass in 0..2 {
        let prs = m.call("list_prs", json!({"status":"open"})).await?;
        if let Some(pr) = prs.as_array().and_then(|list| {
            list.iter().find(|p| {
                p["branch"] == j["branch"]
                    && p["status"] == "open"
                    && p["ticket_id"] == j["ticket_id"]
            })
        }) {
            return Ok(text(pr, "pr_id").into());
        }
        if pass == 1 {
            break;
        }
        let desc = format!(
            "{}\n\nResultado do worker:\n{answer}",
            text(&j["ticket"], "description")
        );
        let args = json!({"ticket_id":j["ticket_id"],"branch":j["branch"],"title":clip(text(&j["ticket"],"title"),300),"description":clip(&desc,20000)});
        match m.call("open_pr", args).await {
            Err(e) if e.0 == "conflict" => continue,
            v => return Ok(text(&v?, "pr_id").into()),
        }
    }
    Err(Failure("conflict".into(), String::new()))
}
async fn release(m: &Mcp, j: &Value, status: &str, note: &str) -> Result<()> {
    match m
        .call(
            "release_lease",
            json!({"ticket_id":j["ticket_id"],"final_status":status,"note":note}),
        )
        .await
    {
        Err(e) if e.0 == "not_found" => {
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
            "layout de dados invalido"
        );
    } else {
        fs::create_dir_all(data)?;
    }
    let m = Mcp::new("WORKER", "ORCHESTRATOR_TOKEN").await?;
    let once = flag("WORKER_ONCE");
    loop {
        match w.cycle(&m).await {
            Err(e) if fatal(&e) || once => return Err(e),
            Err(_) => log("falha no ciclo; estado preservado"),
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
        log("configuracao invalida");
        std::process::exit(2)
    };
    let mut term =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
    tokio::select! {
        _=term.recv()=>{},
        _=tokio::signal::ctrl_c()=>{},
        r=run(w)=>if let Err(e)=r{log(&format!("worker falhou: {e}"));std::process::exit(1)}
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
    assert_eq!(
        bound_args(&j, "post_chat", &raw).unwrap()["sender"],
        "agent"
    );
    assert!(bound_args(&j, "review_pr", &raw).is_err());
}
