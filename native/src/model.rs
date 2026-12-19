use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    decision: String,
    #[serde(default)]
    summary: String,
    comments: Vec<Comment>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Comment {
    file: String,
    line: u64,
    issue: String,
}

pub fn review(value: Value, max: usize, issue_limit: usize) -> Result<Value> {
    let r: Review = serde_json::from_value(value).context("decisao de revisao invalida")?;
    ensure!(
        matches!(r.decision.as_str(), "approve" | "request_changes")
            && (r.decision == "approve" || !r.comments.is_empty()),
        "decisao sem justificativa"
    );
    ensure!(
        r.summary.chars().count() <= 4000
            && !r.summary.chars().any(char::is_control)
            && r.comments.len() <= max,
        "limite de revisao"
    );
    let mut comments = vec![];
    for c in r.comments {
        ensure!(
            !c.file.trim().is_empty()
                && c.file.chars().count() <= 512
                && !c.file.chars().any(char::is_control)
                && (1..=10_000_000).contains(&c.line)
                && !c.issue.trim().is_empty()
                && c.issue.chars().count() <= issue_limit
                && !c
                    .issue
                    .chars()
                    .any(|v| v.is_control() && !matches!(v, '\n' | '\r' | '\t')),
            "comentario invalido"
        );
        comments.push(json!({"file":c.file.trim(),"line":c.line,"issue":c.issue.trim()}))
    }
    Ok(json!({"decision":r.decision,"comments":comments}))
}

// Somente o filho sem token pode fazer a chamada de inferencia.
pub async fn infer() -> Result<()> {
    ensure!(
        env::var_os("REVIEWER_TOKEN").is_none() && env::var_os("PM_TOKEN").is_none(),
        "ambiente invalido"
    );
    let req: Value = serde_json::from_slice(&read_cap(tokio::io::stdin(), 32 << 20).await?)?;
    let mut response = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(
            req["timeout"].as_u64().context("timeout")?,
        ))
        .build()?
        .post(format!("{}/chat/completions", proxy()?))
        .json(&req["body"])
        .send()
        .await?;
    if !response.status().is_success() {
        println!("{}", json!({"status":response.status().as_u16()}));
        return Ok(());
    }
    let mut bytes = vec![];
    while let Some(chunk) = response.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= 4 << 20, "resposta grande");
        bytes.extend_from_slice(&chunk)
    }
    let data: Value = serde_json::from_slice(&bytes)?;
    let c = &data["choices"][0]["message"]["content"];
    let out = match c {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().map(|v| text(v, "text")).collect(),
        _ => anyhow::bail!("conteudo invalido"),
    };
    println!("{}", json!({"content":out}));
    Ok(())
}

// Hook restrito a builds debug para fixtures de teste. A imagem de producao
// usa release e sempre executa `infer` do proprio binario.
fn child_entry(role: &str) -> Option<String> {
    #[cfg(debug_assertions)]
    {
        return env::var(format!("{role}_CHILD_ENTRY"))
            .ok()
            .filter(|s| !s.trim().is_empty());
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = role;
        None
    }
}

pub async fn ask(role: &str, decision: &Value, messages: Value) -> Result<Value> {
    let alias = text(decision, "model_alias");
    ensure!(!alias.trim().is_empty(), "modelo ausente");
    let ms = num(&format!("{role}_REQUEST_TIMEOUT_MS"), 180000, 1000, 1800000);
    let dir = var(&format!("{role}_WORK_DIR"), "/work");
    let mut cmd = match child_entry(role) {
        Some(entry) => child(role, &entry),
        None => {
            let mut c = child(role, env::current_exe()?.to_str().context("binario")?);
            c.arg("infer");
            c
        }
    };
    cmd.env("HOME", &dir)
        .env("MODEL_PROXY_URL", proxy()?)
        .env("NODE_ENV", "production")
        .current_dir(dir)
        .stderr(Stdio::null());
    let req = json!({"timeout":ms,"body":{
        "messages":messages,"stream":false,"model":alias,
        "max_tokens":num(&format!("{role}_MAX_TOKENS"),4096,128,128000),
        "reasoning_effort":decision["effort"].as_str().unwrap_or("high")
    }});
    let out = communicate(cmd, &serde_json::to_vec(&req)?, ms + 5000, 4 << 20).await?;
    let v: Value = serde_json::from_slice(&out)?;
    if let Some(status) = v["status"].as_u64() {
        anyhow::bail!("HTTP {status}")
    }
    let raw = text(&v, "content").trim();
    let raw = raw
        .strip_prefix("```json")
        .or_else(|| raw.strip_prefix("```"))
        .and_then(|s| s.strip_suffix("```"))
        .unwrap_or(raw);
    serde_json::from_str(raw).context("modelo nao retornou JSON valido")
}
