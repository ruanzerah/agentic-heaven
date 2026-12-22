use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use infra_services::*;
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};

struct App {
    m: tokio::sync::Mutex<(Mcp, bool)>,
    access: String,
    html: String,
}
struct Error(Failure);
impl From<Failure> for Error {
    fn from(e: Failure) -> Self {
        Self(e)
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let Failure(mut code, mut msg) = self.0;
        let status = match code.as_str() {
            "unauthorized" => 401,
            "forbidden" | "cross_project" | "profile_forbidden" => 403,
            "validation_error" => 400,
            "not_found" => 404,
            "conflict" | "invalid_state" => 409,
            "rpc" | "transport" => {
                code = "control_plane_unavailable".into();
                msg = "control plane unavailable".into();
                502
            }
            _ => 502,
        };
        (
            StatusCode::from_u16(status).unwrap(),
            Json(json!({"error":{"code":code,"message":msg}})),
        )
            .into_response()
    }
}
fn err(code: &str) -> Error {
    Error(Failure(code.into(), code.into()))
}
fn invalid() -> Error {
    err("validation_error")
}
type Result<T> = std::result::Result<T, Error>;
fn field(v: &Value, max: usize, optional: bool) -> Result<&str> {
    if optional && v.is_null() {
        return Ok("");
    }
    let s = v.as_str().ok_or_else(invalid)?;
    if s.encode_utf16().count() > max || (!optional && s.trim().is_empty()) {
        return Err(invalid());
    }
    Ok(s.trim())
}
async fn client(app: &App) -> Result<Mcp> {
    let mut guard = app.m.lock().await;
    let (m, ready) = &mut *guard;
    if !*ready {
        m.handshake().await?;
        *ready = true;
    }
    Ok(m.clone())
}
async fn snapshot(m: &Mcp) -> Result<Value> {
    let mut out = json!({"project_id":m.project,"counts":{}});
    for (key, name) in [
        ("tickets", "get_tickets"),
        ("prs", "list_prs"),
        ("pending_approvals", "list_approvals"),
        ("validations", "list_validations"),
        ("review_tasks", "list_review_tasks"),
        ("merge_queue", "list_merge_queue"),
    ] {
        let rows = m
            .call(
                name,
                if key == "pending_approvals" {
                    json!({"status":"pending"})
                } else {
                    json!({})
                },
            )
            .await?;
        let list = rows.as_array().ok_or_else(|| err("rpc"))?;
        if key == "prs" {
            out["counts"]["open_prs"] = json!(list.iter().filter(|p| p["status"] == "open").count())
        } else {
            out["counts"][key] = json!(list.len())
        }
        out[key] = rows;
    }
    Ok(out)
}
fn artifact(v: Value) -> Result<Response> {
    let mime = v["mime"].as_str().unwrap_or("").to_ascii_lowercase();
    let mime = match mime.as_str() {
        m @ ("image/png" | "image/jpeg" | "image/webp" | "image/gif") => m,
        m if m.starts_with("text/") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    };
    let content = text(&v, "content");
    let encoding = v["encoding"].as_str().unwrap_or("utf8");
    let bytes = if encoding == "base64" {
        STANDARD.decode(content).map_err(|_| err("rpc"))?
    } else {
        content.as_bytes().to_vec()
    };
    Ok((
        [
            ("content-type", mime),
            ("x-content-type-options", "nosniff"),
            ("content-security-policy", "default-src 'none'; sandbox"),
            ("x-artifact-kind", text(&v, "kind")),
            ("x-artifact-encoding", encoding),
        ],
        bytes,
    )
        .into_response())
}
async fn api(
    State(app): State<Arc<App>>,
    Path(path): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    method: Method,
    headers: HeaderMap,
    raw: Bytes,
) -> Result<Response> {
    let header = |k: &str| headers.get(k).and_then(|v| v.to_str().ok());
    if !app.access.is_empty()
        && header("authorization").and_then(|s| s.strip_prefix("Bearer ")) != Some(&app.access)
        && header("x-openbot-token") != Some(&app.access)
    {
        return Err(err("unauthorized"));
    }
    let body: Value = if raw.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&raw).map_err(|_| invalid())?
    };
    if !body.is_object() {
        return Err(invalid());
    }
    let filter = |keys: &[&str], max: usize| -> Result<Value> {
        let mut f = json!({});
        for &key in keys {
            if let Some(s) = q.get(key).filter(|s| !s.is_empty()) {
                if s.encode_utf16().count() > max {
                    return Err(invalid());
                }
                f[key] = json!(s)
            }
        }
        Ok(f)
    };
    let parts = path.split('/').collect::<Vec<_>>();
    let identifier = |s: &str| -> Result<String> { Ok(field(&json!(s), 64, false)?.to_owned()) };
    let (tool, args) = match (method.as_str(), parts.as_slice()) {
        ("GET", ["status"]) => {
            let m = client(&app).await?;
            return Ok(Json(snapshot(&m).await?).into_response());
        }
        ("GET", ["tickets"]) => {
            let f = filter(&["status", "assignee", "id"], 128)?;
            (
                "get_tickets",
                if f == json!({}) {
                    f
                } else {
                    json!({"filter":f})
                },
            )
        }
        ("POST", ["tickets", ticket, "ready"]) => (
            "update_ticket_status",
            json!({"ticket_id":identifier(ticket)?,"status":"ready","reason":field(&body["reason"],4000,true)?}),
        ),
        ("GET", ["chat"]) => (
            "read_chat",
            json!({"since_id":q.get("since_id").map(|s|s.parse::<u64>()).transpose().map_err(|_|invalid())?.unwrap_or(0)}),
        ),
        ("POST", ["chat"]) => {
            let mut args = json!({"sender":"owner","message":field(&body["message"],20000,false)?});
            let key = field(&body["request_id"], 200, true)?;
            if !key.is_empty() {
                args["request_id"] = json!(key)
            }
            ("post_chat", args)
        }
        ("GET", ["approvals"]) => ("list_approvals", filter(&["status"], 32)?),
        ("POST", ["approvals", "decide"]) => {
            let ids = body["approval_ids"]
                .as_array()
                .filter(|v| (1..=100).contains(&v.len()))
                .ok_or_else(invalid)?;
            let ids = ids
                .iter()
                .map(|v| field(v, 64, false))
                .collect::<Result<Vec<_>>>()?;
            let decision = text(&body, "decision");
            if !matches!(decision, "approve" | "reject") {
                return Err(invalid());
            }
            (
                "decide_approval",
                json!({"decision":decision,"approval_ids":ids,"note":field(&body["note"],4000,true)?}),
            )
        }
        ("GET", ["prs"]) => ("list_prs", filter(&["status"], 32)?),
        ("GET", ["prs", pr, "diff"]) => ("get_pr_diff", json!({"pr_id":identifier(pr)?})),
        ("GET", ["artifacts"]) => (
            "list_artifacts",
            filter(&["ticket_id", "pr_id", "validation_id", "kind"], 128)?,
        ),
        ("GET", ["artifacts", a]) => ("read_artifact", json!({"artifact_id":identifier(a)?})),
        ("GET", ["artifacts", a, "content"]) => {
            let m = client(&app).await?;
            return artifact(
                m.call("read_artifact", json!({"artifact_id":identifier(a)?}))
                    .await?,
            );
        }
        _ => return Err(err("not_found")),
    };
    let m = client(&app).await?;
    Ok(Json(m.call(tool, args).await?).into_response())
}
async fn index(State(app): State<Arc<App>>) -> Html<String> {
    Html(app.html.clone())
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let port = num("OPENBOT_PORT", 8080, 0, 65535) as u16;
    if std::env::args().nth(1).as_deref() == Some("health") {
        reqwest::get(format!("http://127.0.0.1:{port}/health"))
            .await?
            .error_for_status()?;
        return Ok(());
    }
    let access = var("OPENBOT_ACCESS_TOKEN", "");
    let bind = var("OPENBOT_BIND", "127.0.0.1");
    anyhow::ensure!(
        !access.is_empty() || matches!(bind.as_str(), "127.0.0.1" | "::1"),
        "OPENBOT_ACCESS_TOKEN is required outside loopback"
    );
    anyhow::ensure!(!access.chars().any(char::is_whitespace), "invalid token");
    let app = Arc::new(App {
        m: tokio::sync::Mutex::new((Mcp::configured("OPENBOT", "OWNER_TOKEN")?, false)),
        access,
        html: std::fs::read_to_string(var("OPENBOT_INDEX", "/app/public/index.html"))?,
    });
    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"ok":true,"service":"openbot"})) }),
        )
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/api/{*path}", get(api).post(api))
        .layer(DefaultBodyLimit::max(1 << 20))
        .layer(axum::middleware::map_response(
            |mut r: Response| async move {
                r.headers_mut()
                    .insert("cache-control", "no-store".parse().unwrap());
                r
            },
        ))
        .with_state(app);
    let listener = tokio::net::TcpListener::bind((bind, port)).await?;
    println!("http://{}", listener.local_addr()?);
    axum::serve(listener, router).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_forbidden_maps_to_403() {
        let response = Error(Failure(
            "profile_forbidden".into(),
            "profile denies tool".into(),
        ))
        .into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}
