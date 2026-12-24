use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use infra_services::*;
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};

const EMBEDDED_INDEX: &str = include_str!("../../../console/public/index.html");

struct App {
    m: tokio::sync::Mutex<(Mcp, bool)>,
    access: String,
    html: String,
    workspace: bool,
}
#[derive(Debug)]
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
            "forbidden" | "forbidden_tool" | "cross_project" | "profile_forbidden" => 403,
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
fn project_status(project: &Value) -> &str {
    project["status"].as_str().unwrap_or("unknown")
}
async fn snapshot(m: &Mcp, workspace: bool, project_id: &str) -> Result<Value> {
    let project = m
        .call_in_project(project_id, "get_project", json!({}))
        .await?;
    let mut out = json!({
        "project_id": project_id,
        "workspace_mode": workspace,
        "project": {
            "project_id": project["project_id"].as_str().unwrap_or(project_id),
            "status": project_status(&project),
        },
        "counts": {}
    });
    for (key, name) in [
        ("tickets", "get_tickets"),
        ("prs", "list_prs"),
        ("pending_approvals", "list_approvals"),
        ("validations", "list_validations"),
        ("review_tasks", "list_review_tasks"),
        ("merge_queue", "list_merge_queue"),
    ] {
        let rows = m
            .call_in_project(
                project_id,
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
fn project_id(raw: &str) -> Result<String> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if s.is_empty()
        || bytes.len() > 63
        || !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !bytes
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
    {
        return Err(invalid());
    }
    Ok(s.to_owned())
}
fn select_project(
    workspace: bool,
    fixed: &str,
    q: &HashMap<String, String>,
    body: &Value,
    allow_body: bool,
) -> Result<String> {
    if !workspace {
        return Ok(fixed.to_owned());
    }
    let raw = if allow_body {
        match body.get("project_id") {
            Some(v) if !v.is_null() => v.as_str().ok_or_else(invalid)?,
            _ => q.get("project_id").map(String::as_str).unwrap_or(""),
        }
    } else {
        q.get("project_id").map(String::as_str).unwrap_or("")
    };
    project_id(raw)
}
fn with_project(mut response: Response, project: &str) -> Result<Response> {
    let value = HeaderValue::from_str(project).map_err(|_| invalid())?;
    response
        .headers_mut()
        .insert(HeaderName::from_static("x-console-project"), value);
    Ok(response)
}
fn json_with_project(value: Value, project: &str) -> Result<Response> {
    with_project(Json(value).into_response(), project)
}
fn ensure_keys(body: &Value, allowed: &[&str]) -> Result<()> {
    let obj = body.as_object().ok_or_else(invalid)?;
    if obj.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid());
    }
    Ok(())
}
const PROJECT_FIELDS: [&str; 9] = [
    "ci_config",
    "smoke_test_cmd",
    "required_approvals",
    "ticket_ready_mode",
    "human_approval_required",
    "github_repo",
    "model_policy",
    "validation_config",
    "auto_merge",
];
const PROJECT_UPDATE_FIELDS: [&str; 11] = [
    "repo_path",
    "ci_config",
    "smoke_test_cmd",
    "required_approvals",
    "ticket_ready_mode",
    "human_approval_required",
    "github_repo",
    "model_policy",
    "validation_config",
    "auto_merge",
    "refresh_stack",
];
fn validate_project_field(key: &str, value: &Value) -> Result<()> {
    let ok = match key {
        "ci_config" | "model_policy" | "validation_config" => value.is_object(),
        "repo_path" => value
            .as_str()
            .is_some_and(|s| !s.trim().is_empty() && s.encode_utf16().count() <= 4096),
        "smoke_test_cmd" => value
            .as_str()
            .is_some_and(|s| s.encode_utf16().count() <= 4096),
        "required_approvals" => value.as_i64().is_some_and(|n| (1..=5).contains(&n)),
        "ticket_ready_mode" => matches!(value.as_str(), Some("auto" | "manual")),
        "human_approval_required" | "auto_merge" | "refresh_stack" => value.is_boolean(),
        "github_repo" => value
            .as_str()
            .is_some_and(|s| s.encode_utf16().count() <= 200),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(invalid())
    }
}
fn create_project_args(body: &Value) -> Result<(String, Value)> {
    ensure_keys(
        body,
        &[
            "project_id",
            "repo_path",
            "ci_config",
            "smoke_test_cmd",
            "required_approvals",
            "ticket_ready_mode",
            "human_approval_required",
            "github_repo",
            "model_policy",
            "validation_config",
            "auto_merge",
        ],
    )?;
    let id = project_id(field(&body["project_id"], 63, false)?)?;
    let repo_path = field(&body["repo_path"], 4096, false)?;
    let ci_config = match body.get("ci_config") {
        None => json!({}),
        Some(v) if v.is_object() => v.clone(),
        _ => return Err(invalid()),
    };
    let smoke = match body.get("smoke_test_cmd") {
        None => "",
        Some(v) if !v.is_null() => field(v, 4096, true)?,
        _ => return Err(invalid()),
    };
    let approvals = match body.get("required_approvals") {
        None => 1,
        Some(v) => v
            .as_i64()
            .filter(|n| (1..=5).contains(n))
            .ok_or_else(invalid)?,
    };
    let mut args = json!({
        "project_id": id,
        "repo_path": repo_path,
        "ci_config": ci_config,
        "smoke_test_cmd": smoke,
        "required_approvals": approvals,
    });
    for key in &PROJECT_FIELDS[3..] {
        if let Some(v) = body.get(*key) {
            validate_project_field(key, v)?;
            args[*key] = v.clone();
        }
    }
    Ok((id, args))
}
fn update_project_args(id: &str, body: &Value) -> Result<Value> {
    let id = project_id(id)?;
    ensure_keys(body, &PROJECT_UPDATE_FIELDS)?;
    let mut args = json!({"project_id": id});
    let mut count = 0;
    for key in PROJECT_UPDATE_FIELDS {
        if let Some(v) = body.get(key) {
            validate_project_field(key, v)?;
            args[key] = if key == "repo_path" {
                json!(v.as_str().unwrap_or("").trim())
            } else {
                v.clone()
            };
            count += 1;
        }
    }
    if count == 0 {
        return Err(invalid());
    }
    Ok(args)
}
fn archive_project_args(id: &str, body: &Value) -> Result<Value> {
    let id = project_id(id)?;
    ensure_keys(body, &["confirm_project_id"])?;
    let confirm = field(&body["confirm_project_id"], 63, false)?;
    if confirm != id {
        return Err(invalid());
    }
    Ok(json!({"project_id": id, "confirm_project_id": confirm}))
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
        && header("x-console-token") != Some(&app.access)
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
    match (method.as_str(), parts.as_slice()) {
        ("GET", ["status"]) => {
            let m = client(&app).await?;
            let project = select_project(app.workspace, &m.project, &q, &body, false)?;
            Ok(Json(snapshot(&m, app.workspace, &project).await?).into_response())
        }
        ("GET", ["projects"]) => {
            let args = match q.get("status").map(|s| s.trim()).filter(|s| !s.is_empty()) {
                Some("active") => json!({"status":"active"}),
                Some("archived") => json!({"status":"archived"}),
                Some(_) => return Err(invalid()),
                None => json!({}),
            };
            let m = client(&app).await?;
            Ok(Json(m.call_raw("list_projects", args).await?).into_response())
        }
        ("POST", ["projects"]) => {
            if !app.workspace {
                return Err(err("forbidden_tool"));
            }
            let (id, args) = create_project_args(&body)?;
            let m = client(&app).await?;
            let result = m.call_raw("register_project", args).await?;
            json_with_project(result, &id)
        }
        ("GET", ["project"]) => {
            let m = client(&app).await?;
            let project = select_project(app.workspace, &m.project, &q, &body, false)?;
            let result = m
                .call_in_project(&project, "get_project", json!({}))
                .await?;
            Ok(Json(result).into_response())
        }
        ("PATCH", ["projects", id]) => {
            if !app.workspace {
                return Err(err("forbidden_tool"));
            }
            let args = update_project_args(id, &body)?;
            let project = project_id(id)?;
            let m = client(&app).await?;
            let result = m.call_raw("update_project", args).await?;
            json_with_project(result, &project)
        }
        ("POST", ["projects", id, "archive"]) => {
            if !app.workspace {
                return Err(err("forbidden_tool"));
            }
            let args = archive_project_args(id, &body)?;
            let project = project_id(id)?;
            let m = client(&app).await?;
            let result = m.call_raw("archive_project", args).await?;
            json_with_project(result, &project)
        }
        ("GET", ["tickets"]) => {
            let f = filter(&["status", "assignee", "id"], 128)?;
            let args = if f == json!({}) {
                f
            } else {
                json!({"filter":f})
            };
            let m = client(&app).await?;
            let project = select_project(app.workspace, &m.project, &q, &body, false)?;
            Ok(Json(m.call_in_project(&project, "get_tickets", args).await?).into_response())
        }
        ("POST", ["tickets", ticket, "ready"]) => {
            let args = json!({"ticket_id":identifier(ticket)?,"status":"ready","reason":field(&body["reason"],4000,true)?});
            let m = client(&app).await?;
            let project = select_project(app.workspace, &m.project, &q, &body, true)?;
            let result = m
                .call_in_project(&project, "update_ticket_status", args)
                .await?;
            json_with_project(result, &project)
        }
        ("GET", ["chat"]) => {
            let since = q
                .get("since_id")
                .map(|s| s.parse::<u64>())
                .transpose()
                .map_err(|_| invalid())?
                .unwrap_or(0);
            let m = client(&app).await?;
            let project = select_project(app.workspace, &m.project, &q, &body, false)?;
            Ok(Json(
                m.call_in_project(&project, "read_chat", json!({"since_id": since}))
                    .await?,
            )
            .into_response())
        }
        ("POST", ["chat"]) => {
            let mut args = json!({"sender":"owner","message":field(&body["message"],20000,false)?});
            let key = field(&body["request_id"], 200, true)?;
            if !key.is_empty() {
                args["request_id"] = json!(key)
            }
            let m = client(&app).await?;
            let project = select_project(app.workspace, &m.project, &q, &body, true)?;
            let result = m.call_in_project(&project, "post_chat", args).await?;
            json_with_project(result, &project)
        }
        ("GET", ["approvals"]) => {
            let args = filter(&["status"], 32)?;
            let m = client(&app).await?;
            let project = select_project(app.workspace, &m.project, &q, &body, false)?;
            Ok(Json(m.call_in_project(&project, "list_approvals", args).await?).into_response())
        }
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
            let args = json!({"decision":decision,"approval_ids":ids,"note":field(&body["note"],4000,true)?});
            let m = client(&app).await?;
            let project = select_project(app.workspace, &m.project, &q, &body, true)?;
            let result = m.call_in_project(&project, "decide_approval", args).await?;
            json_with_project(result, &project)
        }
        ("GET", ["prs"]) => {
            let args = filter(&["status"], 32)?;
            let m = client(&app).await?;
            let project = select_project(app.workspace, &m.project, &q, &body, false)?;
            Ok(Json(m.call_in_project(&project, "list_prs", args).await?).into_response())
        }
        ("GET", ["prs", pr, "diff"]) => {
            let args = json!({"pr_id":identifier(pr)?});
            let m = client(&app).await?;
            let project = select_project(app.workspace, &m.project, &q, &body, false)?;
            Ok(Json(m.call_in_project(&project, "get_pr_diff", args).await?).into_response())
        }
        ("GET", ["artifacts"]) => {
            let args = filter(&["ticket_id", "pr_id", "validation_id", "kind"], 128)?;
            let m = client(&app).await?;
            let project = select_project(app.workspace, &m.project, &q, &body, false)?;
            Ok(Json(m.call_in_project(&project, "list_artifacts", args).await?).into_response())
        }
        ("GET", ["artifacts", a]) => {
            let args = json!({"artifact_id":identifier(a)?});
            let m = client(&app).await?;
            let project = select_project(app.workspace, &m.project, &q, &body, false)?;
            Ok(Json(m.call_in_project(&project, "read_artifact", args).await?).into_response())
        }
        ("GET", ["artifacts", a, "content"]) => {
            let m = client(&app).await?;
            let project = select_project(app.workspace, &m.project, &q, &body, false)?;
            let value = m
                .call_in_project(
                    &project,
                    "read_artifact",
                    json!({"artifact_id":identifier(a)?}),
                )
                .await?;
            artifact(value)
        }
        _ => Err(err("not_found")),
    }
}
async fn index(State(app): State<Arc<App>>) -> Html<String> {
    Html(app.html.clone())
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let port = num("CONSOLE_PORT", 8080, 0, 65535) as u16;
    if std::env::args().nth(1).as_deref() == Some("health") {
        reqwest::get(format!("http://127.0.0.1:{port}/health"))
            .await?
            .error_for_status()?;
        return Ok(());
    }
    let access = var("CONSOLE_ACCESS_TOKEN", "");
    let bind = var("CONSOLE_BIND", "127.0.0.1");
    anyhow::ensure!(
        !access.is_empty() || matches!(bind.as_str(), "127.0.0.1" | "::1"),
        "CONSOLE_ACCESS_TOKEN is required outside loopback"
    );
    anyhow::ensure!(!access.chars().any(char::is_whitespace), "invalid token");
    let workspace = !var("CONSOLE_WORKSPACE_TOKEN", "").is_empty();
    let mcp = if workspace {
        Mcp::configured_workspace("CONSOLE", "CONSOLE_WORKSPACE_TOKEN")?
    } else {
        Mcp::configured("CONSOLE", "OWNER_TOKEN")?
    };
    let index_override = var("CONSOLE_INDEX", "");
    let html = if index_override.is_empty() {
        EMBEDDED_INDEX.to_owned()
    } else {
        std::fs::read_to_string(&index_override)
            .map_err(|e| anyhow::anyhow!("read CONSOLE_INDEX {index_override}: {e}"))?
    };
    let app = Arc::new(App {
        m: tokio::sync::Mutex::new((mcp, false)),
        access,
        html,
        workspace,
    });
    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"ok":true,"service":"console"})) }),
        )
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/api/{*path}", get(api).post(api).patch(api))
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

    #[test]
    fn project_status_defaults_to_unknown_like_node_adapter() {
        assert_eq!(project_status(&json!({})), "unknown");
        assert_eq!(project_status(&json!({"status":"archived"})), "archived");
    }

    #[test]
    fn workspace_project_selection_requires_explicit_id() {
        let mut q = HashMap::new();
        assert_eq!(
            select_project(false, "default", &q, &json!({}), false).unwrap(),
            "default"
        );
        assert!(select_project(true, "default", &q, &json!({}), false).is_err());
        q.insert("project_id".into(), "proj-a".into());
        assert_eq!(
            select_project(true, "default", &q, &json!({}), false).unwrap(),
            "proj-a"
        );
        assert!(select_project(
            true,
            "default",
            &HashMap::new(),
            &json!({"project_id":"Bad"}),
            true
        )
        .is_err());
        assert!(select_project(
            true,
            "default",
            &HashMap::new(),
            &json!({"project_id":"other"}),
            false
        )
        .is_err());
    }

    #[test]
    fn project_lifecycle_payload_validation() {
        let body = json!({"project_id":"proj-a","repo_path":"/repos/a"});
        let (id, args) = create_project_args(&body).unwrap();
        assert_eq!(id, "proj-a");
        assert_eq!(args["ci_config"], json!({}));
        assert_eq!(args["smoke_test_cmd"], json!(""));
        assert_eq!(args["required_approvals"], json!(1));
        assert!(
            create_project_args(&json!({"project_id":"proj-a","repo_path":"/r","extra":1}))
                .is_err()
        );
        assert!(create_project_args(&json!({"project_id":"proj_a","repo_path":"/r"})).is_err());
        assert!(create_project_args(&json!({"project_id":"proj-a"})).is_err());
        assert!(create_project_args(
            &json!({"project_id":"proj-a","repo_path":"/r","ci_config":null})
        )
        .is_err());
        assert!(create_project_args(
            &json!({"project_id":"proj-a","repo_path":"/r","smoke_test_cmd":null})
        )
        .is_err());
        assert!(create_project_args(
            &json!({"project_id":"proj-a","repo_path":"/r","auto_merge":null})
        )
        .is_err());
        assert!(create_project_args(
            &json!({"project_id":"proj-a","repo_path":"/r","refresh_stack":true})
        )
        .is_err());
        let update =
            update_project_args("proj-a", &json!({"smoke_test_cmd":"cargo test"})).unwrap();
        assert_eq!(update["project_id"], "proj-a");
        assert_eq!(update["smoke_test_cmd"], "cargo test");
        let moved = update_project_args("proj-a", &json!({"repo_path":" /repos/b "})).unwrap();
        assert_eq!(moved["repo_path"], "/repos/b");
        assert!(update_project_args("proj-a", &json!({"repo_path":"   "})).is_err());
        assert!(update_project_args("proj-a", &json!({"repo_path":null})).is_err());
        let refresh = update_project_args("proj-a", &json!({"refresh_stack":true})).unwrap();
        assert_eq!(refresh["refresh_stack"], true);
        assert!(update_project_args("proj-a", &json!({"project_id":"proj-a"})).is_err());
        assert!(update_project_args("proj-a", &json!({})).is_err());
        assert!(update_project_args("proj-a", &json!({"required_approvals":6})).is_err());
        assert!(update_project_args("proj-a", &json!({"ci_config":"nope"})).is_err());
        assert!(update_project_args("proj-a", &json!({"refresh_stack":"yes"})).is_err());
        let archive =
            archive_project_args("proj-a", &json!({"confirm_project_id":"proj-a"})).unwrap();
        assert_eq!(archive["confirm_project_id"], "proj-a");
        assert!(archive_project_args("proj-a", &json!({"confirm_project_id":"proj-b"})).is_err());
        assert!(archive_project_args("proj-a", &json!({})).is_err());
    }
}
