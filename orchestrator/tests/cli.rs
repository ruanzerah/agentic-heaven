use orchestrator::util::random_hex;
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::thread;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_orchestrator")
}

fn run(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(bin()).args(args).output().expect("bin");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn spawn_health_server(
    status: &'static str,
    body: &'static str,
) -> (u16, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind health server");
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept health probe");
        let mut reader = BufReader::new(stream.try_clone().expect("clone health stream"));
        let mut request = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            request.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        let content_length = request
            .to_ascii_lowercase()
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let mut request_body = vec![0u8; content_length];
        if content_length > 0 {
            reader
                .read_exact(&mut request_body)
                .expect("read health request body");
            request.push_str(&String::from_utf8_lossy(&request_body));
        }
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("write health response");
        stream.flush().expect("flush health response");
        request
    });
    (port, handle)
}

#[test]
fn cli_end_to_end_admin_flow() {
    let tmp = std::env::temp_dir().join(format!(
        "orch-rs-cli-{}-{}",
        std::process::id(),
        random_hex(6)
    ));
    fs::create_dir_all(&tmp).unwrap();
    let db = tmp.join("orch.db");
    let db_str = db.to_string_lossy().to_string();
    let repo = tmp.join("repo");
    fs::create_dir_all(&repo).unwrap();

    let (ok, out, _) = run(&["--db", &db_str, "init"]);
    assert!(ok, "init failed");
    let init: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(init["status"], "initialized");

    let (ok, out, err) = run(&["--db", &db_str, "issue-admin-token"]);
    assert!(ok, "issue-admin-token failed: {err}");
    let token = serde_json::from_str::<Value>(&out).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(token.starts_with("adm_"));

    let (ok, out, err) = run(&[
        "--db",
        &db_str,
        "register-project",
        "--token",
        &token,
        "--project-id",
        "project-a",
        "--repo-path",
        &repo.to_string_lossy(),
        "--ci-cmd",
        "echo ci",
        "--smoke-test-cmd",
        "true",
        "--ticket-ready-mode",
        "auto",
        "--human-approval-required",
        "--github-repo",
        "example/project",
    ]);
    assert!(ok, "register-project failed: {err}");
    let project: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(project["project_id"], "project-a");
    assert_eq!(project["ticket_ready_mode"], "auto");
    assert_eq!(project["human_approval_required"], true);
    assert_eq!(project["github_repo"], "example/project");

    let (ok, out, err) = run(&[
        "--db",
        &db_str,
        "issue-worker-token",
        "--project-id",
        "project-a",
        "--worker-id",
        "w-1",
        "--agent-id",
        "agent-1",
    ]);
    assert!(ok, "issue-worker-token failed: {err}");
    let worker_token = serde_json::from_str::<Value>(&out).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    // Generic call-tool: admin creates a ready ticket; worker claims it via lease.
    let create_payload = serde_json::json!({
        "project_id": "project-a",
        "payload": {
            "type": "feature",
            "title": "cli ticket",
            "description": "desc",
            "acceptance_criteria": ["works"],
            "depends_on": [],
            "status": "ready",
            "priority": "urgent"
        }
    })
    .to_string();
    let (ok, out, err) = run(&[
        "--db",
        &db_str,
        "call-tool",
        "--token",
        &token,
        "--name",
        "create_ticket",
        "--args-json",
        &create_payload,
    ]);
    assert!(ok, "create_ticket via call-tool failed: {err}");
    let created: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(created["ticket_id"], "T-0001");
    assert_eq!(created["status"], "ready");
    let claim_payload = r#"{"project_id":"project-a","lease_seconds":60}"#;
    let (ok, out, err) = run(&[
        "--db",
        &db_str,
        "call-tool",
        "--token",
        &worker_token,
        "--name",
        "claim_ticket",
        "--args-json",
        claim_payload,
    ]);
    assert!(ok, "claim_ticket via call-tool failed: {err}");
    let claimed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(claimed["ticket"]["status"], "in_progress");
    assert_eq!(claimed["lease"]["worker_id"], "w-1");

    // Agent command must not allow reading private notes.
    let (ok, _, err) = run(&["--db", &db_str, "read-private-notes", "--token", &token]);
    assert!(ok, "read-private-notes admin should succeed: {err}");
    let (ok, _, _) = run(&[
        "--db",
        &db_str,
        "read-private-notes",
        "--token",
        &worker_token,
    ]);
    assert!(!ok, "worker must not read private notes");

    // Nonexistent command returns a JSON error and exit != 0.
    let (ok, _, err) = run(&["--db", &db_str, "does-not-exist"]);
    assert!(!ok);
    assert!(err.contains("usage_error"));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn health_command_probes_http_health_without_opening_db() {
    let tmp = std::env::temp_dir().join(format!(
        "orch-rs-health-{}-{}",
        std::process::id(),
        random_hex(6)
    ));
    fs::create_dir_all(&tmp).unwrap();
    let db = tmp.join("unused.db");
    let db_str = db.to_string_lossy().to_string();
    let (port, handle) = spawn_health_server("200 OK", r#"{"status":"ok"}"#);

    let (ok, out, err) = run(&["--db", &db_str, "health", "--port", &port.to_string()]);
    assert!(ok, "health failed: {err}");
    let health: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(health["status"], "ok");
    assert!(!db.exists(), "health must not create or open the database");
    let request = handle.join().expect("health server thread");
    assert!(
        request.starts_with("GET /health HTTP/1.1\r\n"),
        "unexpected probe request: {request}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn health_command_fails_on_unhealthy_server() {
    let (port, handle) =
        spawn_health_server("500 Internal Server Error", r#"{"error":"unhealthy"}"#);

    let (ok, out, err) = run(&["health", "--port", &port.to_string()]);
    assert!(!ok, "health must reject a non-200 response");
    assert!(out.is_empty(), "failed health must not print success JSON");
    assert!(err.contains("health_error"), "unexpected error: {err}");
    let _ = handle.join().expect("health server thread");
}

#[test]
fn health_command_rejects_invalid_ports() {
    for port in ["not-a-port", "99999", "0", "-1", ""] {
        let (ok, out, err) = run(&["health", "--port", port]);
        assert!(!ok, "health must reject --port {port:?}");
        assert!(out.is_empty(), "failed health must not print success JSON");
        assert!(
            err.contains("usage_error"),
            "--port {port:?} should be a usage error: {err}"
        );
        assert!(
            err.contains("invalid --port"),
            "--port {port:?} should name the invalid option: {err}"
        );
    }
    let (ok, _, err) = run(&["health", "--port"]);
    assert!(!ok, "health must reject a missing --port value");
    assert!(err.contains("usage_error"), "unexpected error: {err}");
}

#[test]
fn health_command_rejects_invalid_timeouts() {
    for timeout in [
        "not-a-number",
        "0",
        "7201",
        "18446744073709551615",
        "-1",
        "",
    ] {
        let (ok, out, err) = run(&["health", "--timeout-secs", timeout]);
        assert!(!ok, "health must reject --timeout-secs {timeout:?}");
        assert!(out.is_empty(), "failed health must not print success JSON");
        assert!(
            err.contains("usage_error"),
            "--timeout-secs {timeout:?} should be a usage error: {err}"
        );
        assert!(
            err.contains("invalid --timeout-secs"),
            "--timeout-secs {timeout:?} should name the invalid option: {err}"
        );
        assert!(
            !err.contains("panicked"),
            "--timeout-secs {timeout:?} must not panic: {err}"
        );
    }
    let (ok, _, err) = run(&["health", "--timeout-secs"]);
    assert!(!ok, "health must reject a missing --timeout-secs value");
    assert!(err.contains("usage_error"), "unexpected error: {err}");

    for timeout in ["1", "7200"] {
        let (port, handle) = spawn_health_server("200 OK", r#"{"status":"ok"}"#);
        let (ok, out, err) = run(&[
            "health",
            "--port",
            &port.to_string(),
            "--timeout-secs",
            timeout,
        ]);
        assert!(ok, "--timeout-secs {timeout} should be accepted: {err}");
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["status"], "ok");
        let _ = handle.join().expect("health server thread");
    }
}

#[test]
fn health_command_prints_json_null_body() {
    let (port, handle) = spawn_health_server("200 OK", "null");

    let (ok, out, err) = run(&["health", "--port", &port.to_string(), "--output", "body"]);
    assert!(ok, "body probe failed: {err}");
    assert_eq!(out.trim(), "null");
    let _ = handle.join().expect("health server thread");
}

#[test]
fn health_command_supports_status_and_body_probes() {
    let (port, handle) = spawn_health_server("401 Unauthorized", r#"{"error":"unauthorized"}"#);
    let (ok, out, err) = run(&[
        "health",
        "--host",
        "127.0.0.1",
        "--port",
        &port.to_string(),
        "--path",
        "/v1/chat/completions",
        "--method",
        "POST",
        "--token",
        "project-token",
        "--body-json",
        r#"{"model":"worker-fast"}"#,
        "--timeout-secs",
        "10",
        "--output",
        "status",
    ]);
    assert!(ok, "status probe failed: {err}");
    assert_eq!(out.trim(), "401");
    let request = handle.join().expect("health server thread");
    assert!(
        request.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"),
        "unexpected probe request: {request}"
    );
    let lower = request.to_ascii_lowercase();
    assert!(
        lower.contains("authorization: bearer project-token"),
        "missing bearer token header: {request}"
    );
    assert!(
        request.contains(r#"{"model":"worker-fast"}"#),
        "missing request body: {request}"
    );

    let (port, handle) = spawn_health_server(
        "200 OK",
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"invalid token"}}"#,
    );
    let (ok, out, err) = run(&[
        "health",
        "--port",
        &port.to_string(),
        "--path",
        "/mcp",
        "--method",
        "POST",
        "--body-json",
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
        "--output",
        "body",
    ]);
    assert!(ok, "body probe failed: {err}");
    let body: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(body["error"]["code"], -32001);
    let _ = handle.join().expect("health server thread");
}
