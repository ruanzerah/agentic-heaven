use super::*;
use axum::body::Body;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::{sleep, sleep_until, Instant};
#[path = "translate.rs"]
mod translate;

impl Gate {
    pub(super) fn busy(self: &mut Arc<Self>) -> bool {
        // The store lock prevents new clones. Pending requests (including
        // queue waits and retries) hold the gate; a stream keeps only a slot.
        let Some(gate) = Arc::get_mut(self) else {
            return true;
        };
        Arc::get_mut(&mut gate.slots).is_none() || *gate.next.get_mut() > Instant::now()
    }

    fn new(p: &Value, policy: &Policy) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(
                p["max_concurrent"]
                    .as_u64()
                    .unwrap_or(1_000_000)
                    .min(policy.slots.unwrap_or(1_000_000)) as usize,
            )),
            queue: Arc::new(Semaphore::new(
                num("MODEL_PROXY_MAX_QUEUE", 32, 0, 1000000) as usize
            )),
            bytes: Arc::new(Semaphore::new(num(
                "MODEL_PROXY_MAX_QUEUE_BYTES",
                64 << 20,
                0,
                u32::MAX as u64,
            ) as usize)),
            next: AsyncMutex::new(Instant::now()),
        }
    }
    async fn acquire(&self, rpm: f64, bytes: usize) -> Option<OwnedSemaphorePermit> {
        let pace = if rpm > 0. {
            Duration::from_secs_f64(60. / rpm)
        } else {
            Duration::ZERO
        };
        if let Ok(mut next) = self.next.try_lock() {
            if *next <= Instant::now() {
                if let Ok(slot) = self.slots.clone().try_acquire_owned() {
                    *next = Instant::now() + pace;
                    return Some(slot);
                }
            }
        }
        // Keep the wait and upstream request in the HTTP handler future.
        // Hyper drops it on disconnect, releasing these permits and the
        // pending semaphore wait without a detached forwarding task.
        let _queue = self.queue.clone().try_acquire_owned().ok()?;
        let _bytes = self
            .bytes
            .clone()
            .try_acquire_many_owned(bytes.try_into().ok()?)
            .ok()?;
        let mut next = self.next.lock().await;
        let slot = self.slots.clone().acquire_owned().await.ok()?;
        sleep_until(*next).await;
        *next = Instant::now() + pace;
        Some(slot)
    }
}
#[tokio::test]
async fn provider_edits_preserve_gates_and_require_idle_projects_to_reset() -> Result<()> {
    let p = provider(json!({"id":"p","base_url":"https://example.com","max_concurrent":2}))?;
    let accounts = ["a", "b"]
        .into_iter()
        .map(|id| {
            let gate = Arc::new(Gate::new(&p, &Policy::default()));
            (
                id.to_owned(),
                Account {
                    file: PathBuf::new(),
                    usage: json!({}),
                    reserved: 0.,
                    failed: false,
                    gates: HashMap::from([("p".to_owned(), gate)]),
                },
            )
        })
        .collect();
    let app = Gateway {
        dir: std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()),
        admin: String::new(),
        projects: HashMap::new(),
        require_project_token: false,
        stop_on_ambiguous_5xx: false,
        legacy: Policy::default(),
        downgrade: String::new(),
        http: reqwest::Client::new(),
        syncing: AsyncMutex::new(()),
        state: Mutex::new(Store {
            providers: HashMap::from([("p".to_owned(), p)]),
            aliases: json!({}),
            catalog: json!({"models":[],"providers":{}}),
            accounts,
        }),
    };
    std::fs::create_dir(&app.dir)?;
    let gate = |id: &str| app.state.lock().unwrap().accounts[id].gates["p"].clone();
    let edit = |method, body| update(&app, method, &["providers", "p"], body).map(|r| r.status());
    let stream = gate("b").acquire(0., 1).await.unwrap();
    assert_eq!(edit("PUT", json!({"name":"renamed"}))?, StatusCode::OK);
    assert_eq!(gate("b").slots.available_permits(), 1);
    let file = app.dir.join("providers.json");
    let saved = std::fs::read(&file)?;
    assert_eq!(
        edit("PUT", json!({"max_concurrent":3}))?,
        StatusCode::CONFLICT
    );
    assert_eq!(edit("DELETE", json!({}))?, StatusCode::CONFLICT);
    drop(stream);
    let pending = gate("b");
    assert_eq!(edit("DELETE", json!({}))?, StatusCode::CONFLICT);
    drop(pending);
    drop(gate("a").acquire(1., 1).await.unwrap());
    assert_eq!(
        edit("PUT", json!({"rate_limit_rpm":5}))?,
        StatusCode::CONFLICT
    );
    assert_eq!(std::fs::read(file)?, saved);
    *gate("a").next.lock().await = Instant::now();
    assert_eq!(edit("PUT", json!({"max_concurrent":3}))?, StatusCode::OK);
    assert!(app
        .state
        .lock()
        .unwrap()
        .accounts
        .values()
        .all(|a| a.gates.is_empty()));
    std::fs::remove_dir_all(app.dir)?;
    Ok(())
}

fn count(v: &Value, k: &str) -> u64 {
    v[k].as_u64().unwrap_or(0)
}
fn cost(price: &Value, (input, output): (u64, u64)) -> f64 {
    (input as f64 * price["input_per_million"].as_f64().unwrap_or(0.)
        + output as f64 * price["output_per_million"].as_f64().unwrap_or(0.))
        / 1e6
}
#[test]
fn estimate_includes_system_and_rejects_empty_direct_target() {
    let empty = estimate(&json!({})).0;
    assert!(empty >= 1);
    assert!(estimate(&json!({"system":"a".repeat(100)})).0 > empty);
    assert!(target("p/ ").is_err());
}

fn estimate(v: &Value) -> (u64, u64) {
    let mut prompt = json!({});
    for k in [
        "messages",
        "input",
        "instructions",
        "system",
        "tools",
        "tool_choice",
        "reasoning",
        "reasoning_effort",
    ] {
        if let Some(field) = v.get(k) {
            prompt[k] = field.clone()
        }
    }
    let output = ["max_tokens", "max_completion_tokens", "max_output_tokens"]
        .iter()
        .map(|k| count(v, k))
        .find(|&n| n > 0)
        .unwrap_or_else(|| {
            num(
                "MODEL_PROXY_BUDGET_DEFAULT_OUTPUT_TOKENS",
                1024,
                1,
                100000000,
            )
        });
    (
        (prompt.to_string().encode_utf16().count() as u64)
            .div_ceil(4)
            .max(1),
        output,
    )
}
fn add(v: &mut Value, tokens: (u64, u64), amount: f64, unpriced: bool) {
    for (k, n) in [
        ("requests", 1),
        ("input_tokens", tokens.0),
        ("output_tokens", tokens.1),
    ] {
        v[k] = json!(count(v, k).saturating_add(n));
        if unpriced {
            let k = format!("unpriced_{k}");
            v[&k] = json!(count(v, &k).saturating_add(n))
        }
    }
    v["cost_usd"] = json!(v["cost_usd"].as_f64().unwrap_or(0.) + amount);
}
// Owned by the HTTP body until EOF or cancellation. A dropped pending
// request may have reached the provider, so settle its estimate by default.
struct Charge {
    app: App,
    project: String,
    alias: String,
    provider: String,
    price: Value,
    tokens: (u64, u64),
    reported: (u64, u64),
    budget: bool,
    reserved: f64,
    bill: bool,
    slot: Option<OwnedSemaphorePermit>,
}
impl Charge {
    fn complete(&mut self) {
        if !self.budget {
            self.tokens = self.reported;
        }
    }
    fn usage(&mut self, v: &Value) {
        let u = if v["usage"].is_object() {
            &v["usage"]
        } else {
            &v["response"]["usage"]
        };
        let tokens = (
            count(u, "input_tokens").max(count(u, "prompt_tokens")),
            count(u, "output_tokens").max(count(u, "completion_tokens")),
        );
        if tokens.0 > 0 {
            self.reported.0 = tokens.0;
            self.tokens.0 = tokens.0;
        }
        if tokens.1 > 0 {
            self.reported.1 = tokens.1;
            self.tokens.1 = tokens.1;
        }
    }
}
impl Drop for Charge {
    fn drop(&mut self) {
        let mut store = self.app.state.lock().unwrap();
        let s = store.accounts.get_mut(&self.project).unwrap();
        s.reserved = (s.reserved - self.reserved).max(0.);
        if !self.bill {
            return;
        }
        let amount = cost(&self.price, self.tokens);
        let free = !priced(&self.price);
        let u = &mut s.usage;
        add(u, self.tokens, amount, free);
        add(
            &mut u["by_provider"][&self.provider],
            self.tokens,
            amount,
            free,
        );
        add(&mut u["by_alias"][&self.alias], self.tokens, amount, free);
        u["updated_at"] = json!(chrono::Utc::now());
        if save(&s.file, u).is_err() {
            s.failed = true;
            log("failed to persist usage")
        }
    }
}
struct Stream {
    response: reqwest::Response,
    charge: Charge,
    buffer: Vec<u8>,
    translation: Option<translate::Chat>,
    eof: bool,
}
impl Stream {
    async fn chunk(&mut self) -> Result<Option<Bytes>> {
        loop {
            if self.eof {
                return Ok(None);
            }
            let next = self.response.chunk().await?;
            if let Some(b) = &next {
                self.buffer.extend_from_slice(b)
            } else {
                self.eof = true;
                self.buffer.extend_from_slice(b"\n\n")
            }
            ensure!(self.buffer.len() <= 16 << 20, "event too large");
            let mut out = String::new();
            let mut start = 0;
            for (i, b) in self.buffer.iter().enumerate() {
                if *b != b'\n' || i <= start {
                    continue;
                }
                if self.buffer[i - 1] != b'\n' && !(i >= 2 && self.buffer[i - 2..i] == *b"\n\r") {
                    continue;
                }
                let raw = std::str::from_utf8(&self.buffer[start..i])?;
                start = i + 1;
                let data = raw
                    .lines()
                    .filter_map(|l| l.strip_prefix("data:"))
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join("\n");
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(&data) {
                    self.charge.usage(&v);
                    if let Some(chat) = &mut self.translation {
                        out.push_str(&chat.event(&v)?)
                    }
                }
            }
            self.buffer.drain(..start);
            if self.translation.is_none() {
                if self.eof {
                    self.charge.complete();
                }
                return Ok(next);
            }
            if self.eof {
                ensure!(
                    self.translation.as_ref().unwrap().done,
                    "stream interrupted"
                );
                if !self.translation.as_ref().unwrap().failed {
                    self.charge.complete();
                }
            }
            if !out.is_empty() {
                return Ok(Some(out.into()));
            }
        }
    }
    fn response(self) -> Response {
        let stream = futures_util::stream::try_unfold(self, |mut s| async move {
            Ok::<_, anyhow::Error>(s.chunk().await?.map(|b| (b, s)))
        });
        (
            [
                ("content-type", "text/event-stream"),
                ("cache-control", "no-cache"),
            ],
            Body::from_stream(stream),
        )
            .into_response()
    }
}
fn targets(s: &Store, model: &str) -> Vec<Value> {
    if let Some(list) = s.aliases[model]["targets"].as_array() {
        return list.clone();
    }
    if let Ok(t) = target(model) {
        if s.providers.contains_key(text(&t, "provider")) {
            return vec![t];
        }
    }
    if let Some(v) = s.catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == model)
    {
        return vec![json!({"provider":v["provider"],"model":model})];
    }
    vec![]
}
pub async fn forward(app: App, project: &str, responses: bool, body: Value) -> Response {
    let policy = app.policy(project);
    let limit = policy.limit;
    let model = text(&body, "model").trim();
    if model.is_empty() {
        return error(400, "missing_model");
    }
    let (targets, alias) = {
        let s = app.state.lock().unwrap();
        (targets(&s, model), s.aliases.get(model).map(|_| model))
    };
    if targets.is_empty() {
        return error(404, "unknown_model");
    }
    let budget = limit > 0. && alias != Some(app.downgrade.as_str());
    let stream = body["stream"] == true;
    let mut last = (503, "provider_unavailable");
    let attempts = num("MODEL_PROXY_MAX_ATTEMPTS", 2, 1, 10);
    let retry = num("MODEL_PROXY_RETRY_BASE_MS", 500, 0, 60000);
    let mut targets = targets.into_iter().peekable();
    'target: while let Some(t) = targets.next() {
        let name = text(&t, "provider");
        let (p, price, gate) = {
            let mut s = app.state.lock().unwrap();
            let Some(p) = s.providers.get(name).cloned() else {
                continue;
            };
            if p["enabled"] == false || key(&p).is_empty() {
                continue;
            }
            let price = pricing(&s, &t, &p);
            if budget && !priced(&price) {
                last = (402, "pricing_missing");
                continue;
            }
            let gate = s
                .accounts
                .get_mut(project)
                .unwrap()
                .gates
                .entry(name.to_owned())
                .or_insert_with(|| Arc::new(Gate::new(&p, policy)))
                .clone();
            (p, price, gate)
        };
        let wire = t["wire"].as_str().unwrap_or(text(&p, "wire")) == "responses";
        let endpoint = if wire {
            "/responses"
        } else {
            "/chat/completions"
        };
        let value = translate::prepare(&body, &t, responses, wire, budget);
        let buf = serde_json::to_vec(&value).unwrap();
        let tokens = estimate(&body);
        let reserved = if budget { cost(&price, tokens) } else { 0. };
        let mut retry_after = None;
        for attempt in 0..attempts {
            if attempt > 0 {
                sleep(
                    retry_after
                        .take()
                        .unwrap_or_else(|| Duration::from_millis(retry * (1 << (attempt - 1)))),
                )
                .await
            }
            {
                let mut s = app.state.lock().unwrap();
                if s.providers.get(name) != Some(&p) {
                    continue 'target;
                }
                let s = s.accounts.get_mut(project).unwrap();
                if s.failed {
                    return error(503, "usage_unavailable");
                }
                let spent = s.usage["cost_usd"].as_f64().unwrap_or(0.);
                if budget
                    && (spent + s.reserved >= limit || spent + s.reserved + reserved > limit + 1e-9)
                {
                    return error(402, "budget_exhausted");
                }
                s.reserved += reserved;
            }
            let mut charge = Charge {
                app: app.clone(),
                project: project.to_owned(),
                alias: alias.unwrap_or("direct").to_owned(),
                provider: name.to_owned(),
                price: price.clone(),
                tokens,
                reported: (0, 0),
                budget,
                reserved,
                bill: false,
                slot: None,
            };
            let rpm = p["rate_limit_rpm"]
                .as_f64()
                .filter(|n| *n > 0.)
                .unwrap_or(f64::INFINITY)
                .min(policy.rpm.unwrap_or(f64::INFINITY));
            let Some(slot) = gate.acquire(rpm, buf.len()).await else {
                last = (429, "queue_full");
                continue 'target;
            };
            charge.slot = Some(slot);
            {
                let s = app.state.lock().unwrap();
                if s.accounts[project].failed {
                    return error(503, "usage_unavailable");
                }
                if s.providers.get(name) != Some(&p) || pricing(&s, &t, &p) != price {
                    continue 'target;
                }
                let s = &s.accounts[project];
                let spent = s.usage["cost_usd"].as_f64().unwrap_or(0.);
                if budget && (spent >= limit || spent + s.reserved > limit + 1e-9) {
                    return error(402, "budget_exhausted");
                }
            }
            charge.bill = true;
            last = (502, "upstream_failed");
            let mut r = match request(&app, &p, endpoint)
                .header("content-type", "application/json")
                .body(buf.clone())
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) if e.is_connect() => {
                    charge.bill = false;
                    continue;
                }
                Err(_) => return error(502, "upstream_transport"),
            };
            if app.stop_on_ambiguous_5xx && r.status().is_server_error() {
                // Leave billing enabled so Charge::drop settles the estimate once.
                return (
                    r.status(),
                    Json(json!({"error": {
                        "type": "upstream_ambiguous",
                        "message": "Possible upstream charge; reconcile before retrying."
                    }})),
                )
                    .into_response();
            }
            if !r.status().is_success() {
                charge.bill = false;
                let status = r.status().as_u16();
                if matches!(status, 429 | 502..=504) && attempt + 1 < attempts {
                    retry_after = r
                        .headers()
                        .get("retry-after")
                        .and_then(|h| h.to_str().ok())
                        .and_then(|s| s.parse::<u64>().ok())
                        .filter(|n| *n > 0)
                        .map(|n| Duration::from_secs(n.min(10)));
                    continue;
                }
                if targets.peek().is_some()
                    && matches!(status, 401 | 403 | 404 | 408 | 409 | 429 | 500 | 502..=504)
                {
                    continue 'target;
                }
                if status < 400 {
                    return error(502, "upstream_error");
                }
                charge.tokens = (0, 0);
                charge.bill = true;
                let mut bytes = Vec::new();
                while let Ok(Some(chunk)) = r.chunk().await {
                    if bytes.len() + chunk.len() > 1 << 20 {
                        return error(status, "upstream_error");
                    }
                    bytes.extend_from_slice(&chunk);
                }
                if let Ok(payload) = serde_json::from_slice::<Value>(&bytes) {
                    let encoded = payload.to_string();
                    let reflected = |secret: &str| {
                        let quoted = json!(secret).to_string();
                        !secret.is_empty() && encoded.contains(&quoted[1..quoted.len() - 1])
                    };
                    let header_leak = p["headers"].as_object().is_some_and(|headers| {
                        headers.values().filter_map(Value::as_str).any(reflected)
                    });
                    if payload.is_object() && !reflected(&key(&p)) && !header_leak {
                        return (r.status(), Json(payload)).into_response();
                    }
                }
                return error(status, "upstream_error");
            }
            if value["stream"] == true {
                let mut s = Stream {
                    response: r,
                    charge,
                    buffer: vec![],
                    translation: (wire && !responses).then(|| translate::Chat::new(model)),
                    eof: false,
                };
                if stream {
                    return s.response();
                }
                loop {
                    match s.chunk().await {
                        Ok(Some(_)) => continue,
                        Ok(None) => break,
                        Err(_) => return error(502, "stream_failure"),
                    }
                }
                let chat = s.translation.unwrap();
                if chat.failed {
                    return error(502, "upstream_error");
                }
                return Json(chat.finish()).into_response();
            }
            let Ok(bytes) = collect(r).await else {
                return error(502, "upstream_failure");
            };
            let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
                continue 'target;
            };
            if !v.is_object()
                || (!wire && !v["choices"].is_array())
                || (wire && !v["output"].is_array())
            {
                continue 'target;
            }
            charge.usage(&v);
            charge.complete();
            if responses && !wire {
                return translate::reverse(&v, model, stream);
            }
            return Json(v).into_response();
        }
    }
    error(last.0, last.1)
}
