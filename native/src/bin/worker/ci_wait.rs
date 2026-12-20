use super::*;

impl Worker {
    pub(super) async fn wait_ci(&self, m: &Mcp, j: &mut Value) -> Result<bool> {
        ensure!(
            j["executor"] == "bolt"
                && j["project_id"] == m.project
                && j["agent_id"] == self.config["agentId"]
                && j["worker_id"] == self.config["workerId"]
                && j["delivery"]["status"] == "done"
                && j["bolt_commit"]["head"].is_string()
                && !text(&j["ci_wait"], "pr").is_empty(),
            "espera CI fora de escopo"
        );
        if j["ci_wait"]["released"] != true {
            release(m, j, "completed", text(&j["ci_wait"], "note")).await?;
            j["ci_wait"]["released"] = json!(true);
            self.persist(j)?;
        }
        if j["ci_wait"]["parked"] != true {
            self.ci_task(j).await?;
            j["ci_wait"]["parked"] = json!(true);
            self.persist(j)?;
        }
        if j["ci_wait"]["status"].is_null() {
            let deadline = j["ci_wait"]["deadline"].as_i64().context("prazo CI")?;
            let left = deadline
                .saturating_sub(chrono::Utc::now().timestamp_millis())
                .clamp(0, 86400000);
            let observe = async {
                loop {
                    let ci = m
                        .call("wait_for_ci", json!({"pr_id":j["ci_wait"]["pr"]}))
                        .await?;
                    ensure!(
                        ci["project_id"] == m.project && ci["pr_id"] == j["ci_wait"]["pr"],
                        "CI divergente"
                    );
                    if ci["head_sha"] != j["bolt_commit"]["head"] {
                        return Ok::<_, anyhow::Error>("stale");
                    }
                    match text(&ci, "status") {
                        "pass" => return Ok("pass"),
                        "fail" => return Ok("fail"),
                        "pending" | "running" => time::sleep(Duration::from_secs(2)).await,
                        _ => anyhow::bail!("status CI invalido"),
                    }
                }
            };
            let status = if left == 0 {
                drop(observe);
                "timeout"
            } else {
                time::timeout(Duration::from_millis(left as u64), observe)
                    .await
                    .unwrap_or(Ok("timeout"))?
            };
            j["ci_wait"]["status"] = json!(status);
            self.persist(j)?;
        }
        self.ci_task(j).await?;
        log(&format!("CI Bolt: {}", text(&j["ci_wait"], "status")));
        self.persist(&Value::Null)?;
        Ok(true)
    }

    async fn ci_task(&self, j: &Value) -> Result<()> {
        let w = &j["ci_wait"];
        let id = uuid::Uuid::parse_str(text(w, "id"))?;
        let db = format!("{}/agent/ci-{id}.sqlite", text(&self.config, "dataDir"));
        let mut children = AttemptChildren::begin()?;
        let mut cmd = child("WORKER", &worker_node());
        cmd.arg("bolt/ci.js").arg(db);
        let key = json!([
            j["project_id"],
            j["durable_task_id"],
            w["pr"],
            j["bolt_commit"]["head"]
        ]);
        let input = serde_json::to_vec(&json!({"key":key.to_string(),"status":w["status"]}))?;
        communicate(cmd, &input, 10000, 1024).await?;
        children.finish()
    }
}
