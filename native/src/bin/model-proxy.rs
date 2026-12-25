use anyhow::{ensure, Context, Result};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json, Router,
};
use infra_services::*;
#[path = "proxy/traffic.rs"]
mod traffic;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

struct Gateway {
    dir: PathBuf,
    admin: String,
    projects: HashMap<String, Policy>,
    require_project_token: bool,
    stop_on_ambiguous_5xx: bool,
    legacy: Policy,
    http: reqwest::Client,
    state: Mutex<Store>,
    syncing: AsyncMutex<()>,
}
struct Store {
    providers: HashMap<String, Value>,
    aliases: Value,
    catalog: Value,
    states: HashMap<String, ProjectState>,
}
struct ProjectState {
    file: PathBuf,
    usage: Value,
    gates: HashMap<String, Arc<Gate>>,
}
#[derive(Default)]
struct Policy {
    token: String,
    rpm: Option<f64>,
    slots: Option<u64>,
}
impl Gateway {
    fn policy(&self, id: &str) -> &Policy {
        if id.is_empty() {
            &self.legacy
        } else {
            &self.projects[id]
        }
    }
}

fn projects(admin: &str) -> Result<HashMap<String, Policy>> {
    let parse = |name| -> Result<serde_json::Map<String, Value>> {
        serde_json::from_str(&var(name, "{}")).map_err(|_| anyhow::anyhow!("invalid project map"))
    };
    let mut entries = parse("MODEL_PROXY_PROJECTS")?;
    for (id, token) in parse("MODEL_PROXY_PROJECT_TOKENS")? {
        let policy = entries.entry(id).or_insert_with(|| json!({}));
        ensure!(
            policy.is_object() && policy.get("token").is_none(),
            "invalid project token source"
        );
        policy["token"] = token;
    }
    let mut seen = std::collections::HashSet::new();
    let mut result = HashMap::new();
    for (id, p) in entries {
        ensure!(
            valid_id(&id)
                && id.len() <= 63
                && p.as_object().is_some_and(|o| o.keys().all(|k| matches!(
                    k.as_str(),
                    "token" | "max_concurrent" | "rate_limit_rpm" | "budget_usd"
                ))),
            "invalid project policy"
        );
        // Accept the retired key in existing deployments, but never use its value.
        let token = text(&p, "token");
        ensure!(
            (1..=1024).contains(&token.len())
                && token.bytes().all(|b| b.is_ascii_graphic())
                && token != admin
                && token != "local"
                && seen.insert(token.to_owned()),
            "invalid project token"
        );
        let number = |k: &str| {
            p.get(k)
                .map(|v| v.as_f64().context("invalid project limit"))
                .transpose()
        };
        let rpm = number("rate_limit_rpm")?;
        let slots = number("max_concurrent")?;
        ensure!(
            rpm.is_none_or(|n| (0.001..=1e9).contains(&n))
                && slots.is_none_or(|n| n.fract() == 0. && (1.0..=1e6).contains(&n)),
            "invalid project limits"
        );
        result.insert(
            id,
            Policy {
                token: token.to_owned(),
                rpm,
                slots: slots.map(|n| n as u64),
            },
        );
    }
    Ok(result)
}

fn matches_token(headers: &HeaderMap, expected: &str) -> bool {
    let Some(token) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return false;
    };
    headers.get_all("authorization").iter().count() == 1
        && token.len() == expected.len()
        && token
            .bytes()
            .zip(expected.bytes())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}
struct Gate {
    slots: Arc<Semaphore>,
    queue: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    next: AsyncMutex<tokio::time::Instant>,
}
type App = Arc<Gateway>;
fn error(status: u16, kind: &str) -> Response {
    (
        StatusCode::from_u16(status).unwrap(),
        Json(json!({"error":{"type":kind,"message":kind}})),
    )
        .into_response()
}
fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
}

#[test]
fn validates_provider_before_persisting() {
    let p = json!({"id":"test","base_url":"https://example.com/v1","api_key":"sentinel","headers":{"x-api-key":"hidden"}});
    let public = snapshot(&provider(p.clone()).unwrap()).to_string();
    assert!(!public.contains("sentinel") && !public.contains("hidden"));
    for (key, bad) in [
        ("base_url", json!("https://alice:password@example.com/v1")),
        ("base_url", json!("file:///etc/passwd")),
        ("headers", json!({"Authorization":"bad"})),
        ("api_key_env", json!("MODEL_PROXY_ADMIN_TOKEN")),
        ("max_concurrent", json!(0)),
    ] {
        let mut candidate = p.clone();
        candidate[key] = bad;
        assert!(provider(candidate).is_err());
    }
}
fn provider(mut p: Value) -> Result<Value> {
    let name = text(&p, "id").trim().to_owned();
    ensure!(valid_id(&name), "invalid provider");
    p["id"] = json!(name);
    let base = url(text(&p, "base_url"))?;
    ensure!(
        base.starts_with("https://") || flag("MODEL_PROXY_ALLOW_INSECURE_HTTP"),
        "HTTPS required"
    );
    p["base_url"] = json!(base);
    if p["wire"].is_null() {
        p["wire"] = json!(if p["responsesOnly"] == true {
            "responses"
        } else {
            "chat"
        })
    }
    ensure!(
        matches!(text(&p, "wire"), "chat" | "responses" | "auto"),
        "invalid wire"
    );
    ensure!(
        p["max_concurrent"].is_null()
            || p["max_concurrent"]
                .as_u64()
                .is_some_and(|n| (1..=1000000).contains(&n)),
        "invalid concurrency"
    );
    ensure!(
        p["rate_limit_rpm"].is_null()
            || p["rate_limit_rpm"]
                .as_f64()
                .is_some_and(|f| f == 0.0 || (0.001..=1e9).contains(&f)),
        "invalid rpm"
    );
    let key = text(&p, "api_key_env");
    ensure!(
        !key.starts_with("MODEL_PROXY_")
            && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "invalid env"
    );
    if !p["headers"].is_null() {
        for (k, v) in p["headers"].as_object().context("headers")? {
            let h = reqwest::header::HeaderName::from_bytes(k.as_bytes())?;
            ensure!(
                !matches!(
                    h.as_str(),
                    "host"
                        | "connection"
                        | "content-length"
                        | "transfer-encoding"
                        | "authorization"
                        | "proxy-authorization"
                        | "upgrade"
                        | "te"
                        | "trailer"
                        | "keep-alive"
                ),
                "forbidden header"
            );
            reqwest::header::HeaderValue::from_str(v.as_str().context("header")?)?;
        }
    }
    p.as_object_mut().unwrap().remove("pricing");
    Ok(p)
}
fn key(p: &Value) -> String {
    var(text(p, "api_key_env"), text(p, "api_key"))
}
fn snapshot(p: &Value) -> Value {
    let mut v = json!({"key_configured":!key(p).is_empty(),"enabled":p["enabled"]!=false});
    for k in [
        "id",
        "name",
        "wire",
        "base_url",
        "rate_limit_rpm",
        "max_concurrent",
        "api_key_env",
    ] {
        if p.get(k).is_some() {
            v[k] = p[k].clone()
        }
    }
    v
}
fn target(s: &str) -> Result<Value> {
    let (provider, model) = s.split_once('/').context("target")?;
    ensure!(
        !provider.trim().is_empty() && !model.trim().is_empty(),
        "empty target"
    );
    Ok(json!({"provider":provider.trim(),"model":model.trim()}))
}
fn alias(v: &Value, providers: &HashMap<String, Value>) -> Result<Value> {
    let list = v
        .as_array()
        .or(v["targets"].as_array())
        .context("targets")?;
    ensure!((1..=32).contains(&list.len()), "invalid targets");
    let mut targets = vec![];
    for t in list {
        let mut t = if let Some(s) = t.as_str() {
            target(s)?
        } else {
            t.clone()
        };
        for k in ["provider", "model", "effort", "wire"] {
            if let Some(s) = t[k].as_str() {
                t[k] = json!(s.trim());
            }
        }
        ensure!(
            providers.contains_key(text(&t, "provider"))
                && (1..=256).contains(&text(&t, "model").trim().len()),
            "invalid target"
        );
        ensure!(
            t["wire"].is_null() || matches!(text(&t, "wire"), "chat" | "responses"),
            "invalid wire"
        );
        let mut clean = json!({});
        for k in ["provider", "model", "effort", "wire"] {
            if t.get(k).is_some() {
                clean[k] = t[k].clone()
            }
        }
        targets.push(clean);
    }
    Ok(json!({"targets":targets}))
}
fn model(provider: &str, item: &Value) -> Option<Value> {
    let id = item["id"].as_str().or(item["slug"].as_str())?.trim();
    if id.is_empty() {
        return None;
    }
    let mut v = json!({"id":id,"name":item["name"].as_str().unwrap_or(id),"object":"model","provider":provider,"owned_by":provider});
    for k in ["context_window", "context_length", "max_context_window"] {
        if item[k].is_u64() {
            v["context_window"] = item[k].clone();
            break;
        }
    }
    if item["max_output_tokens"].is_u64() {
        v["max_output_tokens"] = item["max_output_tokens"].clone()
    }
    let mut efforts = vec![];
    for a in [
        item["supported_reasoning_levels"].as_array(),
        item["reasoning_efforts"].as_array(),
        item["reasoning_options"]
            .as_array()
            .and_then(|l| l.iter().find(|o| o["type"] == "effort"))
            .and_then(|o| o["values"].as_array()),
    ]
    .into_iter()
    .flatten()
    {
        for e in a {
            if let Some(s) = e.as_str().or(e["effort"].as_str()) {
                if s != "none" && !efforts.contains(&s) {
                    efforts.push(s)
                }
            }
        }
    }
    if !efforts.is_empty() {
        v["reasoning_efforts"] = json!(efforts)
    }
    Some(v)
}
fn request(app: &Gateway, p: &Value, path: &str) -> reqwest::RequestBuilder {
    let url = format!("{}{path}", text(p, "base_url"));
    let mut req = if path == "/models" {
        app.http.get(url)
    } else {
        app.http.post(url)
    };
    if let Some(h) = p["headers"].as_object() {
        for (k, v) in h {
            req = req.header(k, v.as_str().unwrap_or(""))
        }
    }
    req.bearer_auth(key(p))
}
async fn collect(mut r: reqwest::Response) -> Result<Vec<u8>> {
    let mut bytes = vec![];
    while let Some(b) = r.chunk().await? {
        ensure!(bytes.len() + b.len() <= 32 << 20, "response too large");
        bytes.extend_from_slice(&b)
    }
    Ok(bytes)
}
async fn sync(app: &Gateway) -> Result<Value> {
    let _lock = app.syncing.lock().await;
    let providers = app.state.lock().unwrap().providers.clone();
    for (name, p) in providers {
        if p["enabled"] == false {
            continue;
        }
        let missing_key = key(&p).is_empty();
        let fetched: Result<Vec<Value>> = async {
            ensure!(!missing_key, "missing key");
            let r = request(app, &p, "/models")
                .timeout(Duration::from_millis(num(
                    "MODEL_PROXY_CATALOG_TIMEOUT_MS",
                    15000,
                    100,
                    600000,
                )))
                .send()
                .await?
                .error_for_status()?;
            let data: Value = serde_json::from_slice(&collect(r).await?)?;
            let items = data["data"]
                .as_array()
                .or(data["models"].as_array())
                .or(data.as_array())
                .context("catalogo")?;
            Ok(items.iter().filter_map(|v| model(&name, v)).collect())
        }
        .await;
        let mut s = app.state.lock().unwrap();
        if s.providers.get(&name) != Some(&p) {
            continue;
        }
        let c = &mut s.catalog;
        let now = json!(chrono::Utc::now());
        let ok = fetched.is_ok();
        let list = c["models"].as_array_mut().context("models")?;
        let models = if let Ok(models) = fetched {
            list.retain(|v| v["provider"] != name);
            list.extend(models.iter().cloned());
            models
        } else {
            list.iter()
                .filter(|v| v["provider"] == name)
                .cloned()
                .collect()
        };
        let updated = if ok {
            &now
        } else {
            &c["providers"][&name]["updated_at"]
        };
        c["providers"][&name] = json!({
            "ok":ok, "error":(!ok).then_some(if missing_key { "missing key" } else { "catalog unavailable" }),
            "updated_at":updated, "model_count":models.len(), "models":models
        });
        c["updated_at"] = now;
        save(&app.dir.join("catalog.json"), c)?;
    }
    Ok(app.state.lock().unwrap().catalog.clone())
}
fn status(s: &Store, id: &str) -> Value {
    let mut aliases = s.aliases.clone();
    let mut unavailable = vec![];
    for (name, a) in aliases.as_object_mut().unwrap() {
        let mut available = false;
        for t in a["targets"].as_array_mut().unwrap() {
            let p = &s.providers[text(t, "provider")];
            let ok = p["enabled"] != false && !key(p).is_empty();
            t["available"] = json!(ok);
            if t["wire"].is_null() {
                t["wire"] = p["wire"].clone()
            }
            available |= ok;
        }
        a["available"] = json!(available);
        if !available {
            unavailable.push(name.clone())
        }
    }
    json!({
        "status": "ok",
        "usage": s.states[id].usage,
        "providers": Value::Array(s.providers.values().map(snapshot).collect()),
        "aliases": aliases,
        "unavailable_aliases": unavailable,
        "catalog": s.catalog,
    })
}
fn update(app: &Gateway, method: &str, path: &[&str], mut body: Value) -> Result<Response> {
    let mut s = app.state.lock().unwrap();
    let name = match (method, path) {
        ("POST", ["providers"]) => text(&body, "id"),
        ("POST", ["aliases"]) => text(&body, "name"),
        ("PUT" | "DELETE", [_, name]) => name,
        _ => return Ok(error(404, "not_found")),
    }
    .trim()
    .to_owned();
    ensure!(valid_id(&name), "id");
    let deleting = method == "DELETE";
    let code = if method == "POST" {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let mut reply = json!({"status":"deleted","id":name,"name":name});
    match path[0] {
        "providers" => {
            let mut providers = s.providers.clone();
            if deleting {
                if s.aliases.as_object().unwrap().values().any(|v| {
                    v["targets"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|t| t["provider"] == name)
                }) {
                    return Ok(error(409, "provider_in_use"));
                }
                if providers.remove(&name).is_none() {
                    return Ok(error(404, "not_found"));
                }
            } else {
                ensure!(
                    body.is_object() && (body["id"].is_null() || text(&body, "id").trim() == name),
                    "id"
                );
                let mut p = providers.get(&name).cloned().unwrap_or(json!({}));
                if body.get("api_key_env").is_some() && body.get("api_key").is_none() {
                    p["api_key"] = Value::Null
                }
                if body.get("responsesOnly").is_some() && body.get("wire").is_none() {
                    p["wire"] = Value::Null
                }
                p.as_object_mut()
                    .unwrap()
                    .append(body.as_object_mut().unwrap());
                p["id"] = json!(name);
                let p = provider(p)?;
                reply = json!({"provider":snapshot(&p),"sync_scheduled":true});
                providers.insert(name.clone(), p);
            }
            let change = s.providers.get(&name).zip(providers.get(&name));
            let reset_gates = deleting
                || change.is_some_and(|(old, new)| {
                    old["max_concurrent"] != new["max_concurrent"]
                        || old["rate_limit_rpm"].as_f64() != new["rate_limit_rpm"].as_f64()
                });
            let compatible = change.is_some_and(|(old, new)| {
                old["base_url"] == new["base_url"] && old["wire"] == new["wire"]
            });
            if reset_gates
                && s.states
                    .values_mut()
                    .any(|state| state.gates.get_mut(&name).is_some_and(Gate::busy))
            {
                return Ok(error(409, "provider_busy"));
            }
            save(
                &app.dir.join("providers.json"),
                &json!({"providers":providers.values().collect::<Vec<_>>()}),
            )?;
            s.providers = providers;
            if reset_gates {
                for state in s.states.values_mut() {
                    state.gates.remove(&name);
                }
            }
            if !compatible {
                s.catalog["models"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|m| m["provider"] != name);
                s.catalog["providers"]
                    .as_object_mut()
                    .unwrap()
                    .remove(&name);
                save(&app.dir.join("catalog.json"), &s.catalog)?;
            }
        }
        "aliases" => {
            let mut aliases = s.aliases.clone();
            if deleting {
                if aliases.as_object_mut().unwrap().remove(&name).is_none() {
                    return Ok(error(404, "not_found"));
                }
            } else {
                let a = alias(&body, &s.providers)?;
                reply = json!({"alias":a});
                aliases[&name] = a
            }
            save(&app.dir.join("aliases.json"), &json!({"aliases":aliases}))?;
            s.aliases = aliases;
        }
        _ => return Ok(error(404, "not_found")),
    }
    Ok((code, Json(reply)).into_response())
}
async fn route(
    State(app): State<App>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    raw: Bytes,
) -> Response {
    let path = uri.path();
    if path == "/health" {
        return Json(json!({"status":"ok"})).into_response();
    }
    let mut id = "";
    if path.starts_with("/admin/") {
        if app.admin.is_empty() {
            return error(503, "admin_disabled");
        }
        if !matches_token(&headers, &app.admin) {
            return error(401, "unauthorized");
        }
    } else if path.starts_with("/v1/")
        && (app.require_project_token || headers.contains_key("authorization"))
        && !(app.projects.is_empty() && app.admin != "local" && matches_token(&headers, "local"))
    {
        let Some((project, _)) = app
            .projects
            .iter()
            .find(|(_, p)| matches_token(&headers, &p.token))
        else {
            return error(401, "unauthorized");
        };
        id = project;
    }
    let body = if raw.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&raw) {
            Ok(v) if v.is_object() => v,
            _ => return error(400, "invalid_json"),
        }
    };
    match (method.as_str(), path) {
        ("GET" | "HEAD", "/v1/models") => {
            let s = app.state.lock().unwrap();
            let info = status(&s, id);
            let mut models = vec![];
            for (name, a) in info["aliases"].as_object().unwrap() {
                models.push(json!({"id":name,"type":"alias","object":"model","created":0,"owned_by":"alias","targets":a["targets"],"available":a["available"]}))
            }
            for v in s.catalog["models"].as_array().unwrap() {
                let mut item = v.clone();
                item["object"] = json!("model");
                item["created"] = json!(0);
                item["owned_by"] = v["provider"].clone();
                item["model"] = v["id"].clone();
                item["id"] = json!(format!("{}/{}", text(v, "provider"), text(v, "id")));
                models.push(item);
            }
            Json(json!({"object":"list","data":models})).into_response()
        }
        ("POST", "/v1/chat/completions" | "/v1/responses") => {
            traffic::forward(app.clone(), id, path == "/v1/responses", body).await
        }
        ("POST", "/admin/sync-catalog") => match sync(&app).await {
            Ok(v) => Json(v).into_response(),
            Err(_) => error(502, "sync_failed"),
        },
        ("GET", p) if p.starts_with("/admin/") => {
            let s = app.state.lock().unwrap();
            let field = &p[7..];
            if matches!(field, "usage" | "status") && !app.projects.is_empty() {
                let usage = |id| s.states[id].usage.clone();
                if let Some(project) = headers.get("x-model-project") {
                    let project = project.to_str().unwrap_or("");
                    if !app.projects.contains_key(project)
                        || headers.get_all("x-model-project").iter().count() != 1
                    {
                        return error(404, "unknown_project");
                    }
                    let reply = if field == "usage" {
                        usage(project)
                    } else {
                        status(&s, project)
                    };
                    return Json(reply).into_response();
                }
                let mut result = if field == "usage" {
                    usage("")
                } else {
                    status(&s, "")
                };
                result["projects"] = json!({});
                for key in app.projects.keys() {
                    result["projects"][key] = if field == "usage" {
                        usage(key)
                    } else {
                        json!({"usage": s.states[key].usage})
                    };
                }
                return Json(result).into_response();
            }
            let mut info = status(&s, "");
            let reply = match field {
                "status" => info,
                "usage" | "catalog" => info[field].take(),
                "aliases" | "providers" => json!({(field):info[field]}),
                _ => return error(404, "not_found"),
            };
            Json(reply).into_response()
        }
        (_, p) if p.starts_with("/admin/") => {
            let parts = p[7..].split('/').collect::<Vec<_>>();
            let response = update(&app, method.as_str(), &parts, body)
                .unwrap_or_else(|_| error(400, "invalid_config"));
            if response.status().is_success() && parts[0] == "providers" && method != Method::DELETE
            {
                tokio::spawn(async move {
                    let _ = sync(&app).await;
                });
            }
            response
        }
        _ => error(404, "not_found"),
    }
}
fn normalize_usage(usage: &mut Value) -> Result<()> {
    fn normalize_counters(counters: &mut serde_json::Map<String, Value>) -> Result<()> {
        for field in [
            "cost_usd",
            "unpriced_requests",
            "unpriced_input_tokens",
            "unpriced_output_tokens",
        ] {
            counters.remove(field);
        }
        ensure!(
            ["requests", "input_tokens", "output_tokens"]
                .iter()
                .all(|k| counters.get(*k).is_some_and(Value::is_u64)),
            "invalid usage"
        );
        Ok(())
    }
    let obj = usage.as_object_mut().context("invalid usage")?;
    normalize_counters(obj)?;
    for key in ["by_provider", "by_alias"] {
        let map = obj
            .get_mut(key)
            .and_then(Value::as_object_mut)
            .context("invalid usage")?;
        for entry in map.values_mut() {
            normalize_counters(entry.as_object_mut().context("invalid usage")?)?;
        }
    }
    Ok(())
}

fn normalize_catalog(catalog: &mut Value) -> Result<bool> {
    fn strip_pricing(models: &mut [Value]) -> bool {
        let mut changed = false;
        for model in models.iter_mut().filter_map(Value::as_object_mut) {
            changed |= model.remove("pricing").is_some();
        }
        changed
    }
    let mut changed = strip_pricing(
        catalog["models"]
            .as_array_mut()
            .context("invalid catalog")?,
    );
    for cached in catalog["providers"]
        .as_object_mut()
        .context("invalid catalog")?
        .values_mut()
    {
        if let Some(models) = cached.get_mut("models").and_then(Value::as_array_mut) {
            changed |= strip_pricing(models);
        }
    }
    Ok(changed)
}

fn load_gateway() -> Result<App> {
    let stop_on_ambiguous_5xx = match std::env::var("MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX").as_deref()
    {
        Err(std::env::VarError::NotPresent) | Ok("0") => false,
        Ok("1") => true,
        _ => anyhow::bail!("invalid MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX"),
    };
    let dir = PathBuf::from(var("MODEL_PROXY_DATA_DIR", "/data"));
    std::fs::create_dir_all(&dir)?;
    let seed = var("MODEL_PROXY_CONFIG_FILE", "");
    let config = if !seed.is_empty()
        && (!dir.join("providers.json").exists() || !dir.join("aliases.json").exists())
    {
        load(std::path::Path::new(&seed), Value::Null)?
    } else {
        Value::Null
    };
    let mut providers = HashMap::new();
    for v in load(&dir.join("providers.json"), config.clone())?["providers"]
        .as_array()
        .context("providers")?
    {
        let p = provider(v.clone())?;
        providers.insert(text(&p, "id").to_owned(), p);
    }
    let mut aliases = json!({});
    for (name, v) in load(&dir.join("aliases.json"), config)?["aliases"]
        .as_object()
        .context("aliases")?
    {
        let name = name.trim();
        ensure!(valid_id(name), "invalid alias");
        aliases[name] = alias(v, &providers)?
    }
    let catalog_file = dir.join("catalog.json");
    let mut catalog = load(&catalog_file, json!({"models":[],"providers":{}}))?;
    let catalog_changed = normalize_catalog(&mut catalog)?;
    let admin = var("MODEL_PROXY_ADMIN_TOKEN", "");
    let projects = projects(&admin)?;
    let require_project_token = match std::env::var("MODEL_PROXY_REQUIRE_PROJECT_TOKEN").as_deref()
    {
        Err(std::env::VarError::NotPresent) | Ok("0") => false,
        Ok("1") if !projects.is_empty() => true,
        _ => anyhow::bail!("invalid project policy"),
    };
    let mut states = HashMap::new();
    for id in projects.keys().map(String::as_str).chain([""]) {
        let file = if id.is_empty() {
            dir.join("usage.json")
        } else {
            dir.join(format!("usage-{id}.json"))
        };
        let mut usage = load(
            &file,
            json!({"requests":0,"input_tokens":0,"output_tokens":0,"by_provider":{},"by_alias":{}}),
        )?;
        normalize_usage(&mut usage)?;
        states.insert(
            id.to_owned(),
            ProjectState {
                file,
                usage,
                gates: HashMap::new(),
            },
        );
    }
    save(
        &dir.join("providers.json"),
        &json!({"providers":providers.values().collect::<Vec<_>>()}),
    )?;
    save(&dir.join("aliases.json"), &json!({"aliases":aliases}))?;
    // Rewrite even when no provider can refresh the last-good catalog.
    if catalog_changed {
        save(&catalog_file, &catalog)?;
    }
    Ok(Arc::new(Gateway {
        dir,
        admin,
        projects,
        require_project_token,
        stop_on_ambiguous_5xx,
        legacy: Policy::default(),
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_millis(num(
                "MODEL_PROXY_UPSTREAM_TIMEOUT_MS",
                120000,
                100,
                3600000,
            )))
            .build()?,
        state: Mutex::new(Store {
            providers,
            aliases,
            catalog,
            states,
        }),
        syncing: AsyncMutex::new(()),
    }))
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let port = num("MODEL_PROXY_PORT", 4000, 0, 65535) as u16;
    if std::env::args().nth(1).as_deref() == Some("health") {
        reqwest::get(format!("http://127.0.0.1:{port}/health"))
            .await?
            .error_for_status()?;
        return Ok(());
    }
    let app = load_gateway()?;
    let interval = num("MODEL_PROXY_CATALOG_SYNC_SECS", 3600, 0, 864000);
    {
        let app = app.clone();
        tokio::spawn(async move {
            loop {
                let _ = sync(&app).await;
                if interval == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(interval)).await;
            }
        });
    }
    let listener =
        tokio::net::TcpListener::bind((var("MODEL_PROXY_BIND", "0.0.0.0"), port)).await?;
    println!("http://{}", listener.local_addr()?);
    axum::serve(
        listener,
        Router::new()
            .fallback(route)
            .layer(DefaultBodyLimit::max(32 << 20))
            .with_state(app),
    )
    .await?;
    Ok(())
}
