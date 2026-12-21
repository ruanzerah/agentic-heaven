use orchestrator::util::random_hex;
use serde_json::Value;
use std::fs;
use std::process::Command;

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
        "ruanzerah/exodus",
    ]);
    assert!(ok, "register-project failed: {err}");
    let project: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(project["project_id"], "project-a");
    assert_eq!(project["ticket_ready_mode"], "auto");
    assert_eq!(project["human_approval_required"], true);
    assert_eq!(project["github_repo"], "ruanzerah/exodus");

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
