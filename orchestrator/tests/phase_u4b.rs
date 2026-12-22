use orchestrator::errors::OrchestratorError;
use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::util::random_hex;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

struct Fixture {
    service: OrchestratorService,
    tmp: PathBuf,
    admin: AuthContext,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

impl Fixture {
    fn new() -> Self {
        let tmp = std::env::temp_dir().join(format!(
            "orch-phase-u4b-{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("orchestrator.db").to_string_lossy().to_string();
        let service = OrchestratorService::new(&db_path).unwrap();
        let admin_token = service.issue_admin_token().unwrap();
        let admin = service.authenticate(Some(&admin_token)).unwrap();
        Self {
            service,
            tmp,
            admin,
        }
    }

    fn register_project(&self, project_id: &str) -> Value {
        let repo = self.tmp.join(project_id);
        fs::create_dir_all(&repo).unwrap();
        self.service
            .call_tool(
                &self.admin,
                "register_project",
                &json!({
                    "project_id": project_id,
                    "repo_path": repo.to_string_lossy(),
                    "ci_config": {"cmd": "true"},
                    "smoke_test_cmd": "true",
                    "required_approvals": 1
                }),
            )
            .expect("register_project")
    }

    fn operator(&self, operator_id: &str) -> (String, AuthContext) {
        let (token, _) = self
            .service
            .issue_workspace_operator_token(operator_id)
            .unwrap();
        let ctx = self.service.authenticate(Some(&token)).unwrap();
        (token, ctx)
    }

    fn ticket(&self, project_id: &str, title: &str, status: &str) -> Value {
        let payload = json!({
            "type": "feature",
            "title": title,
            "description": "desc",
            "acceptance_criteria": ["works"],
            "depends_on": [],
            "status": "backlog"
        });
        let ticket = self
            .service
            .call_tool(
                &self.admin,
                "create_ticket",
                &json!({"project_id": project_id, "payload": payload}),
            )
            .expect("create_ticket");
        if status != "backlog" {
            let ticket_id = ticket["ticket_id"].as_str().unwrap().to_string();
            let project_id = project_id.to_string();
            self.service
                .db
                .with_tx(|conn| {
                    conn.execute(
                        "UPDATE tickets SET status = ?1 WHERE project_id = ?2 AND ticket_id = ?3",
                        rusqlite::params![status, project_id, ticket_id],
                    )
                    .map_err(orchestrator::db::db_err)?;
                    Ok(())
                })
                .unwrap();
        }
        ticket
    }

    fn err(&self, ctx: &AuthContext, name: &str, args: Value) -> OrchestratorError {
        self.service
            .call_tool(ctx, name, &args)
            .expect_err("expected error")
    }
}

#[test]
fn workspace_operator_manages_projects_with_closed_surface() {
    let f = Fixture::new();
    f.register_project("alpha");
    f.register_project("beta");
    let (token, ops) = f.operator("ops");
    assert_eq!(ops.role, "workspace_operator");
    assert_eq!(ops.agent_id, "ops");

    let listed = f
        .service
        .call_tool(&ops, "list_projects", &json!({}))
        .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 2);
    let got = f
        .service
        .call_tool(&ops, "get_project", &json!({"project_id": "alpha"}))
        .unwrap();
    assert_eq!(got["project_id"], "alpha");
    assert_eq!(got["status"], "active");

    let updated = f
        .service
        .call_tool(
            &ops,
            "update_project",
            &json!({"project_id": "alpha", "smoke_test_cmd": "echo ok"}),
        )
        .unwrap();
    assert_eq!(updated["smoke_test_cmd"], "echo ok");

    let created = f
        .service
        .call_tool(
            &ops,
            "register_project",
            &json!({
                "project_id": "gamma",
                "repo_path": f.tmp.join("gamma").to_string_lossy(),
                "ci_config": {"cmd": "true"},
                "smoke_test_cmd": "true",
                "required_approvals": 1
            }),
        )
        .unwrap();
    assert_eq!(created["project_id"], "gamma");

    let wrong = f.err(
        &ops,
        "archive_project",
        json!({"project_id": "gamma", "confirm_project_id": "alpha"}),
    );
    assert_eq!(wrong.code, "validation_error");
    assert_eq!(wrong.status, 400);

    let archived = f
        .service
        .call_tool(
            &ops,
            "archive_project",
            &json!({"project_id": "gamma", "confirm_project_id": "gamma"}),
        )
        .unwrap();
    assert_eq!(archived["status"], "archived");
    // Idempotent.
    let again = f
        .service
        .call_tool(
            &ops,
            "archive_project",
            &json!({"project_id": "gamma", "confirm_project_id": "gamma"}),
        )
        .unwrap();
    assert_eq!(again["status"], "archived");

    let active = f
        .service
        .call_tool(&ops, "list_projects", &json!({"status": "active"}))
        .unwrap();
    let active_ids: Vec<&str> = active
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["project_id"].as_str().unwrap())
        .collect();
    assert_eq!(active_ids, vec!["alpha", "beta"]);
    let archived_list = f
        .service
        .call_tool(&ops, "list_projects", &json!({"status": "archived"}))
        .unwrap();
    assert_eq!(archived_list.as_array().unwrap().len(), 1);
    assert_eq!(archived_list[0]["project_id"], "gamma");

    // Admin-only tools stay forbidden to the workspace operator.
    for (name, args) in [
        (
            "register_profile",
            json!({
                "project_id": "alpha",
                "profile_id": "core",
                "version": 1,
                "profile": {"display_name": "Core"}
            }),
        ),
        (
            "create_ticket",
            json!({
                "project_id": "alpha",
                "payload": {
                    "type": "feature",
                    "title": "x",
                    "description": "d",
                    "acceptance_criteria": ["a"],
                    "depends_on": [],
                    "status": "backlog"
                }
            }),
        ),
        (
            "request_review",
            json!({"project_id": "alpha", "pr_id": "PR-1"}),
        ),
        (
            "enqueue_merge",
            json!({"project_id": "alpha", "pr_id": "PR-1"}),
        ),
    ] {
        let err = f.err(&ops, name, args);
        assert_eq!(err.code, "forbidden", "{name}");
        assert_eq!(err.status, 403, "{name}");
    }

    // Revocation invalidates the token immediately.
    let revoked = f.service.revoke_workspace_operator_token("ops").unwrap();
    assert_eq!(revoked["status"], "revoked");
    let err = f.service.authenticate(Some(&token)).unwrap_err();
    assert_eq!(err.code, "unauthorized");
    // Rotation issues a new token with the same operator identity.
    let (new_token, _) = f.service.issue_workspace_operator_token("ops").unwrap();
    assert_ne!(new_token, token);
    let new_ctx = f.service.authenticate(Some(&new_token)).unwrap();
    assert_eq!(new_ctx.role, "workspace_operator");
}

#[test]
fn archive_rejects_in_flight_work_and_then_enforces_read_only() {
    let f = Fixture::new();
    f.register_project("alpha");
    let ticket = f.ticket("alpha", "work", "in_progress");
    let ticket_id = ticket["ticket_id"].as_str().unwrap().to_string();

    let worker_token = f
        .service
        .issue_worker_token("alpha", "w1", "worker-1", "worker", "")
        .unwrap();
    assert!(f.service.authenticate(Some(&worker_token)).is_ok());

    let blocked = f.err(
        &f.admin,
        "archive_project",
        json!({"project_id": "alpha", "confirm_project_id": "alpha"}),
    );
    assert_eq!(blocked.code, "invalid_state");
    assert_eq!(blocked.status, 409);
    assert!(blocked.message.contains("active_tickets=1"));

    f.service
        .db
        .with_tx(|conn| {
            conn.execute(
                "UPDATE tickets SET status = 'done' WHERE project_id = 'alpha' AND ticket_id = ?1",
                rusqlite::params![ticket_id],
            )
            .map_err(orchestrator::db::db_err)?;
            Ok(())
        })
        .unwrap();
    let archived = f
        .service
        .call_tool(
            &f.admin,
            "archive_project",
            &json!({"project_id": "alpha", "confirm_project_id": "alpha"}),
        )
        .unwrap();
    assert_eq!(archived["status"], "archived");

    // Existing scoped tokens are revoked and new ones cannot be issued.
    assert_eq!(
        f.service
            .authenticate(Some(&worker_token))
            .unwrap_err()
            .code,
        "unauthorized"
    );
    let err = f
        .service
        .issue_worker_token("alpha", "w1", "worker-1", "worker", "")
        .unwrap_err();
    assert_eq!(err.code, "invalid_state");
    assert_eq!(err.status, 409);

    let tickets = f
        .service
        .call_tool(&f.admin, "get_tickets", &json!({"project_id": "alpha"}))
        .unwrap();
    assert_eq!(tickets.as_array().unwrap().len(), 1);

    // Mutations are rejected while archived.
    let create = f.err(
        &f.admin,
        "create_ticket",
        json!({
            "project_id": "alpha",
            "payload": {
                "type": "feature",
                "title": "blocked",
                "description": "d",
                "acceptance_criteria": ["a"],
                "depends_on": [],
                "status": "backlog"
            }
        }),
    );
    assert_eq!(create.code, "invalid_state");
    assert_eq!(create.status, 409);
    let update = f.err(
        &f.admin,
        "update_project",
        json!({"project_id": "alpha", "smoke_test_cmd": "echo nope"}),
    );
    assert_eq!(update.code, "invalid_state");
    assert_eq!(update.status, 409);
    let audit = f
        .service
        .call_tool(&f.admin, "get_tickets", &json!({"project_id": "alpha"}))
        .unwrap();
    assert_eq!(audit.as_array().unwrap().len(), 1);
}

#[test]
fn scoped_tokens_cannot_manage_or_read_other_projects() {
    let f = Fixture::new();
    f.register_project("alpha");
    f.register_project("beta");
    let owner = f
        .service
        .issue_worker_token("alpha", "owner-1", "owner-1", "owner", "")
        .unwrap();
    let owner_ctx = f.service.authenticate(Some(&owner)).unwrap();

    let own = f
        .service
        .call_tool(&owner_ctx, "get_project", &json!({"project_id": "alpha"}))
        .unwrap();
    assert_eq!(own["project_id"], "alpha");
    let cross = f.err(&owner_ctx, "get_project", json!({"project_id": "beta"}));
    assert_eq!(cross.code, "cross_project");
    assert_eq!(cross.status, 403);

    for (name, args) in [
        (
            "register_project",
            json!({
                "project_id": "gamma",
                "repo_path": f.tmp.join("gamma").to_string_lossy(),
                "ci_config": {"cmd": "true"},
                "smoke_test_cmd": "true",
                "required_approvals": 1
            }),
        ),
        (
            "update_project",
            json!({"project_id": "alpha", "smoke_test_cmd": "true"}),
        ),
        (
            "archive_project",
            json!({"project_id": "alpha", "confirm_project_id": "alpha"}),
        ),
    ] {
        let err = f.err(&owner_ctx, name, args);
        assert_eq!(err.code, "forbidden", "{name}");
        assert_eq!(err.status, 403, "{name}");
    }
    let own_list = f
        .service
        .call_tool(&owner_ctx, "list_projects", &json!({}))
        .unwrap();
    assert_eq!(own_list.as_array().unwrap().len(), 1);
    assert_eq!(own_list[0]["project_id"], "alpha");
    let archived_filter = f
        .service
        .call_tool(&owner_ctx, "list_projects", &json!({"status": "archived"}))
        .unwrap();
    assert!(archived_filter.as_array().unwrap().is_empty());
}
