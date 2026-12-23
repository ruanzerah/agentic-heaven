use super::*;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

// A process group alone misses setsid() writers. Stop parents before inspecting
// every thread's children, then rescan the subreaper for newly adopted orphans.
// No Git helper is running during this barrier. Only Bolt resumes after delivery.
fn stop_tree(root: i32, baseline: &[i32]) -> Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let supervisor = std::process::id() as i32;
    let mut stopped = std::collections::HashSet::new();
    let mut writers = Vec::<OwnedFd>::new();
    loop {
        let mut pending = Vec::new();
        for pid in AttemptChildren::children()? {
            if !baseline.contains(&pid) && !stopped.contains(&pid) {
                pending.push((pid, supervisor));
            }
        }
        if pending.is_empty() {
            ensure!(stopped.contains(&root), "Bolt missing at delivery");
            break;
        }
        while let Some((pid, parent)) = pending.pop() {
            ensure!(
                std::time::Instant::now() < deadline,
                "timed out suspending writers"
            );
            if !stopped.insert(pid) {
                continue;
            }
            // Pin the target before verifying parentage; never signal a reused PID.
            let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
            ensure!(raw >= 0, "pidfd unavailable at delivery");
            let fd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
            let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
            ensure!(
                status.lines().any(|s| s == format!("PPid:\t{parent}")),
                "unexpected parent"
            );
            ensure!(
                unsafe {
                    libc::syscall(
                        libc::SYS_pidfd_send_signal,
                        fd.as_raw_fd(),
                        libc::SIGSTOP,
                        std::ptr::null::<libc::siginfo_t>(),
                        0,
                    )
                } == 0,
                "failed to suspend writer"
            );
            if pid != root {
                writers.push(fd);
            }
            loop {
                let mut children = Vec::new();
                let mut ready = true;
                for task in fs::read_dir(format!("/proc/{pid}/task"))? {
                    let dir = task?.path();
                    let status = fs::read_to_string(dir.join("status"))?;
                    if !status
                        .lines()
                        .any(|s| s.starts_with("State:\tT") || s.starts_with("State:\tZ"))
                    {
                        ready = false;
                        break;
                    }
                    for child in fs::read_to_string(dir.join("children"))?.split_whitespace() {
                        children.push((child.parse::<i32>()?, pid));
                    }
                }
                if ready {
                    pending.extend(children);
                    break;
                }
                ensure!(std::time::Instant::now() < deadline, "writer still active");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
    // An orphaned, stopped process group can receive SIGHUP + SIGCONT when
    // its parent exits. Terminate writers before Git and before resuming Bolt.
    for fd in writers.iter().rev() {
        ensure!(
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd.as_raw_fd(),
                    libc::SIGKILL,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            } == 0,
            "failed to terminate writer"
        );
    }
    for fd in writers {
        let mut poll = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis() as i32;
        ensure!(
            unsafe { libc::poll(&mut poll, 1, ms) } == 1 && poll.revents & libc::POLLIN != 0,
            "writer did not exit"
        );
    }
    Ok(())
}

pub(super) fn verify_lease(job: &Value, lease: &Value) -> Result<()> {
    for key in [
        "project_id",
        "ticket_id",
        "worker_id",
        "agent_id",
        "durable_task_id",
        "attempt",
    ] {
        if job[key].is_null() || job[key] != lease[key] {
            return Err(Reconciliation.into());
        }
    }
    Ok(())
}

impl Worker {
    pub(super) async fn bolt(
        &self,
        m: &Mcp,
        j: &mut Value,
        project: &Value,
        node: &str,
    ) -> Result<Value> {
        // Once a prompt could have reached the runtime, replay requires
        // reconciliation. Never start another model loop for that task.
        let identity = j.clone();
        let heartbeat = async {
            loop {
                time::sleep(self.interval.min(Duration::from_secs(self.lease / 3))).await;
                match self.renew(m, &identity).await {
                    Err(e) => return anyhow::Error::from(e),
                    Ok(v) => {
                        if let Err(e) = verify_lease(&identity, &v) {
                            return e;
                        }
                    }
                }
            }
        };
        let home = format!(
            "{}/agent/bolt-{}",
            text(&self.config, "dataDir"),
            uuid::Uuid::new_v4()
        );
        let work = async {
            if j.get("bolt_commit").is_none() {
                self.git_step(node, j, project, &home, "prepare").await?;
                let mut descendants = AttemptChildren::begin()?;
                let result = self
                    .rpc(m, j, &home, project, node, &descendants.baseline)
                    .await?;
                descendants.finish()?;
                if !j["pr_id"].is_null() {
                    return Ok(result);
                }
                verify_lease(j, &self.renew(m, j).await?)?;
                let head = self.git_step(node, j, project, &home, "commit").await?;
                j["bolt_commit"] = json!({"head":head,"result":result});
                self.persist(j)?;
            }
            let head = text(&j["bolt_commit"], "head");
            ensure!(
                j["bolt_started"] == true
                    && head.len() == 40
                    && head.bytes().all(|c| c.is_ascii_hexdigit())
                    && j["bolt_commit"]["result"]["status"] == "done",
                Reconciliation
            );
            self.export_checkpoint(node, j, project, &home).await?;
            Ok(j["bolt_commit"]["result"].clone())
        };
        let outcome = tokio::select! {
            biased;
            e=heartbeat => return Err(e),
            r=time::timeout(attempt_limit(),work) => r.context("Bolt timeout").and_then(|v|v),
        };
        match outcome {
            Err(e)
                if j.get("bolt_started").is_none()
                    && !e.is::<Failure>()
                    && !e.is::<Reconciliation>() =>
            {
                log("Bolt startup failed; ending attempt");
                Ok(json!({"status":"failed","settled":{"reason":"bolt_startup"}}))
            }
            other => other,
        }
    }

    async fn export_checkpoint(
        &self,
        node: &str,
        j: &mut Value,
        project: &Value,
        home: &str,
    ) -> Result<()> {
        // Count before spawning so crashes and timeouts also consume the budget.
        let attempts = j["bolt_commit"]["exports"].as_u64().unwrap_or(0);
        ensure!(attempts < 3, Reconciliation);
        j["bolt_commit"]["exports"] = json!(attempts + 1);
        self.persist(j)?;
        self.git_step(node, j, project, home, "bundle").await?;
        Ok(())
    }

    async fn git_step(
        &self,
        node: &str,
        j: &Value,
        project: &Value,
        home: &str,
        action: &str,
    ) -> Result<String> {
        let mut helpers = AttemptChildren::begin()?;
        let mut process = child("WORKER", node)
            .arg("bolt/git.js")
            .env("HOME", home)
            .spawn()?;
        let mut group = ProcessGroupGuard::new(&process)?;
        let mut input = process.stdin.take().unwrap();
        send(
            &mut input,
            json!({"action":action,"job":j,"config":self.config,
            "project":{"project_id":j["project_id"],"repo_path":project["repo_path"]}}),
        )
        .await?;
        drop(input);
        let output = read_cap(process.stdout.take().unwrap(), 64).await?;
        let status = process.wait().await?;
        group.disarm();
        helpers.finish()?;
        if status.code() == Some(42) {
            return Err(Reconciliation.into());
        }
        ensure!(status.success(), "Bolt Git helper failed");
        Ok(String::from_utf8(output)?)
    }

    async fn rpc(
        &self,
        m: &Mcp,
        j: &mut Value,
        home: &str,
        project: &Value,
        node: &str,
        baseline: &[i32],
    ) -> Result<Value> {
        let exe = if unsafe { libc::geteuid() } == 0 {
            "/opt/pi-bolt/pi".to_owned()
        } else {
            var("WORKER_BOLT_BIN", "/opt/pi-bolt/pi")
        };
        let cwd = PathBuf::from(text(&self.config, "workspaceRoot"))
            .join("worktrees")
            .join(&m.project)
            .join(format!("agent-{}", text(j, "agent_id")));
        let extension = std::env::current_dir()?.join("bolt/worker.js");
        let alias = text(j, "model_alias").to_owned();
        // Command::current_dir runs before setpriv. Only the agent can
        // traverse its private checkout with the Compose capability set.
        let mut process = agent_command("/usr/bin/env", &project["stack"])
            .arg("-C").arg(cwd).arg("--").arg(&exe)
            .env("HOME",home).env("PI_CODING_AGENT_DIR",format!("{home}/pi"))
            .env("TERM","dumb").env("GIT_TERMINAL_PROMPT","0").env("GIT_CONFIG_NOSYSTEM","1")
            .env("WORKER_MODEL",json!({"proxy":self.config["modelProxyUrl"],"alias":alias,
                "contextWindow":self.config["modelContextWindow"],"maxTokens":self.config["modelMaxTokens"]}).to_string())
            .args(["--approve","--mode","rpc","--offline","--session-dir",&format!("{home}/sessions"),
                "--no-extensions","-e","builtin:codemode","-e","builtin:tool-search","-e","builtin:mcp","-e"]).arg(extension)
            .args(["--tools","+ls,+find,+grep,+list_prs,+post_chat,+open_pr,+codemode,+tool_search","--model",&format!("agentic-heaven/{alias}"),
                "--thinking",text(j,"effort")]).spawn()?;
        let mut group = ProcessGroupGuard::new(&process)?;
        let mut input = process.stdin.take().unwrap();
        let mut lines = FramedRead::new(
            process.stdout.take().unwrap(),
            LinesCodec::new_with_max_length(4 << 20),
        );
        send(&mut input, json!({"type":"get_state","id":"init"})).await?;
        let state: Value = serde_json::from_str(
            &time::timeout(Duration::from_secs(30), lines.next())
                .await?
                .context("Bolt exited")??,
        )?;
        let model = &state["data"]["model"];
        ensure!(
            response(&state, "init", "get_state")
                && model["provider"] == "agentic-heaven"
                && model["id"] == alias
                && state["data"]["thinkingLevel"] == j["effort"]
                && state["data"]["messageCount"] == 0,
            "invalid Bolt state"
        );
        j["bolt_started"] = json!(true);
        self.persist(j)?;
        // The orchestrator records the intent atomically with lease renewal.
        // An ambiguous response must never trigger a second prompt.
        let lease = m
            .call(
                "renew_lease",
                json!({
                    "ticket_id":j["ticket_id"], "lease_seconds":self.lease,
                    "expected_attempt":j["attempt"], "expected_run_id":j["run_id"], "begin_bolt":true
                }),
            )
            .await?;
        verify_lease(j, &lease)?;
        let profile_prompt = j["effective_profile"]["prompts"]["worker"]
            .as_str()
            .unwrap_or("")
            .trim();
        let task_message = format!(
            "Implement the ticket in this checkout. Read AGENTS.md. The supervisor publishes the PR. Summarize the result. Ticket: {}",
            j["ticket"]
        );
        let message = if profile_prompt.is_empty() {
            task_message
        } else {
            format!("{profile_prompt}\n\n{task_message}")
        };
        send(
            &mut input,
            json!({"type":"prompt","id":"task","message":message}),
        )
        .await?;
        let mut accepted = false;
        let mut turns = 0;
        let mut answer = None;
        let mut queries = std::collections::HashSet::new();
        let mut chat_seq = 0;
        // A suspended descendant can keep stdout open after Bolt exits.
        // Drain ready frames first, then observe the leader independently.
        while let Some(line) = tokio::select! {
            biased;
            line = lines.next() => line,
            status = process.wait() => {
                status?;
                group.disarm();
                None
            }
        } {
            let event: Value = serde_json::from_str(&line?)?;
            match text(&event, "type") {
                "response" if !accepted && response(&event, "task", "prompt") => accepted = true,
                "turn_start" => {
                    turns += 1;
                    ensure!(
                        turns <= self.config["maxTurns"].as_u64().unwrap(),
                        "turn limit reached"
                    );
                    answer = None;
                }
                "extension_ui_request"
                    if accepted
                        && event["method"] == "input"
                        && matches!(
                            text(&event, "title"),
                            "agentic-heaven:list_prs"
                                | "agentic-heaven:post_chat"
                                | "agentic-heaven:open_pr"
                        )
                        && (event["title"] != "agentic-heaven:open_pr"
                            || (turns > 0 && event["placeholder"].is_string())) =>
                {
                    let id = text(&event, "id");
                    ensure!(
                        !id.is_empty()
                            && id.len() <= 128
                            && queries.len() < 100
                            && queries.insert(id.to_owned()),
                        "invalid request"
                    );
                    let reply = if event["title"] == "agentic-heaven:list_prs" {
                        m.call("list_prs", bound_args(j, "list_prs", &json!({}))?)
                            .await?
                    } else if event["title"] == "agentic-heaven:open_pr" {
                        let existing = !j["pr_id"].is_null();
                        if !existing {
                            let raw: Value = serde_json::from_str(text(&event, "placeholder"))?;
                            ensure!(
                                raw.as_object().is_some_and(|fields| fields
                                    .iter()
                                    .all(|(k, v)| matches!(k.as_str(), "title" | "description")
                                        && v.is_string())),
                                "invalid PR fields"
                            );
                            let args = bound_args(j, "open_pr", &raw)?;
                            j["bolt_pr"] =
                                json!({"title":args["title"],"description":args["description"]});
                            stop_tree(group.pgid, baseline)?;
                            verify_lease(j, &self.renew(m, j).await?)?;
                            let head = self.git_step(node, j, project, home, "commit").await?;
                            j["bolt_commit"] = json!({"head":head,"result":{"status":"done","answer":"Explicit Bolt delivery"}});
                            self.persist(j)?;
                            self.export_checkpoint(node, j, project, home).await?;
                            verify_lease(j, &self.renew(m, j).await?)?;
                            j["delivery"] = j["bolt_commit"]["result"].clone();
                            self.persist(j)?;
                            let pr = deliver(m, j, "").await?;
                            ensure!(!pr.is_empty(), Reconciliation);
                            j["pr_id"] = json!(pr);
                            self.persist(j)?;
                            // The RPC child remains unreaped, so its PID is pinned.
                            ensure!(
                                unsafe { libc::kill(group.pgid, libc::SIGCONT) } == 0,
                                "failed to resume Bolt"
                            );
                        }
                        json!({"status":if existing {"existing"} else {"opened"},
                            "pr_id":j["pr_id"],"ticket_id":j["ticket_id"],"branch":j["branch"]})
                    } else {
                        let message = text(&event, "placeholder").trim();
                        ensure!(!message.is_empty(), "empty message");
                        chat_seq += 1;
                        let run_id = text(j, "run_id");
                        ensure!(!run_id.is_empty(), Reconciliation);
                        let request_id = format!("bolt-chat:{run_id}:{chat_seq}");
                        let mut args = bound_args(
                            j,
                            "post_chat",
                            &json!({"message":message,"request_id":request_id}),
                        )?;
                        args["expected_run_id"] = json!(run_id);
                        verify_lease(j, &self.renew(m, j).await?)?;
                        let posted = m.call("post_chat", args).await?;
                        json!({"sent":true,"message_id":posted["message_id"],"sender":j["agent_id"]})
                    };
                    send(
                        &mut input,
                        json!({"type":"extension_ui_response","id":id,"value":reply.to_string()}),
                    )
                    .await?;
                }
                "message_end" => {
                    let msg = &event["message"];
                    if msg["role"] == "assistant" && msg["stopReason"] == "stop" {
                        let content = msg["content"].as_array().context("Bolt response")?;
                        let s: String = content
                            .iter()
                            .filter(|v| v["type"] == "text")
                            .map(|v| text(v, "text"))
                            .collect();
                        ensure!(!s.is_empty() && s.len() <= 200_000, "invalid Bolt text");
                        answer = Some(s);
                    }
                }
                "agent_settled" if accepted && turns > 0 && event["aborted"] == false => {
                    let answer = answer.context("missing final Bolt answer")?;
                    drop(input);
                    stop_process_group(&mut process, &mut group).await;
                    return Ok(json!({"status":"done","answer":answer}));
                }
                "agent_start"
                | "agent_end"
                | "turn_end"
                | "message_start"
                | "message_update"
                | "tool_execution_start"
                | "tool_execution_update"
                | "tool_execution_end" => (),
                _ => anyhow::bail!("unexpected Bolt event"),
            }
        }
        anyhow::bail!("Bolt exited without a result")
    }
}

fn response(event: &Value, id: &str, command: &str) -> bool {
    event["type"] == "response"
        && event["id"] == id
        && event["command"] == command
        && event["success"] == true
}
