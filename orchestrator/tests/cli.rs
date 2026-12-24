use orchestrator::util::random_hex;
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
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

fn spawn_health_server(status: &'static str) -> (u16, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind health server");
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept health probe");
        let mut request = Vec::new();
        let mut buf = [0u8; 512];
        while !request.ends_with(b"\r\n\r\n") {
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
        }
        let request = String::from_utf8_lossy(&request).to_string();
        let body = r#"{"status":"ok"}"#;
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
    let (port, handle) = spawn_health_server("200 OK");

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
    let (port, handle) = spawn_health_server("500 Internal Server Error");

    let (ok, out, err) = run(&["health", "--port", &port.to_string()]);
    assert!(!ok, "health must reject a non-200 response");
    assert!(out.is_empty(), "failed health must not print success JSON");
    assert!(err.contains("health_error"), "unexpected error: {err}");
    let _ = handle.join().expect("health server thread");
}
