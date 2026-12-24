//! Table-driven characterization of the MCP tool surface: listing, static
//! role/admin checks, archived-project gating and the precedence of static
//! `forbidden` over `profile_forbidden`.
//!
//! The expected table below is an independent oracle. It is written from the
//! documented role surfaces, not derived from the implementation, so that a
//! registry entry that disagrees with the previous hand-written match arms
//! fails here.

use orchestrator::mcp::McpServer;
use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::tools::tool_spec;
use orchestrator::util::random_hex;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

const ROLES: [&str; 7] = [
    "admin",
    "workspace_operator",
    "owner",
    "pm",
    "worker",
    "reviewer",
    "validator",
];

/// Roles without a closed static surface (admin, worker, reviewer,
/// validator) pass the static checks for any tool that is not admin-only or
/// role-exclusive, so `pm`, `workspace_operator` and `owner` are the only
/// roles a closed surface can deny.
const ALL_ROLES: &[&str] = &ROLES;
const NO_OPERATOR: &[&str] = &["admin", "pm", "worker", "reviewer", "validator"];
const NO_PM: &[&str] = &[
    "admin",
    "workspace_operator",
    "owner",
    "worker",
    "reviewer",
    "validator",
];
/// admin, pm, workspace_operator and owner.
const ALL_DOMAIN: &[&str] = &["admin", "pm", "workspace_operator", "owner"];
const OWNER_OPERATOR: &[&str] = &["admin", "workspace_operator", "owner"];
const ADMIN: &[&str] = &["admin"];
const LIFECYCLE: &[&str] = &["admin", "workspace_operator"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Listing {
    /// Listed for every role.
    Shared,
    /// Listed only for `pm`, after the shared tools.
    PmOnly,
}

struct Expected {
    name: &'static str,
    listing: Listing,
    /// Roles that pass every static role check in `call_tool`.
    roles: &'static [&'static str],
    /// Remains available on an archived project.
    read_only: bool,
    /// Project lifecycle tool: skips the project-active gate.
    lifecycle: bool,
}

const fn expected(
    name: &'static str,
    listing: Listing,
    roles: &'static [&'static str],
    read_only: bool,
    lifecycle: bool,
) -> Expected {
    Expected {
        name,
        listing,
        roles,
        read_only,
        lifecycle,
    }
}

/// Every tool, in `tools/list` order for the `pm` role.
fn table() -> Vec<Expected> {
    use Listing::{PmOnly, Shared};
    vec![
        expected("register_project", Shared, LIFECYCLE, false, true),
        expected("list_projects", Shared, ALL_ROLES, true, false),
        expected("get_project", Shared, NO_PM, true, false),
        expected("update_project", Shared, LIFECYCLE, false, true),
        expected("archive_project", Shared, LIFECYCLE, false, true),
        expected("register_profile", Shared, ADMIN, false, false),
        expected("list_profiles", Shared, ADMIN, true, false),
        expected("get_profile", Shared, ADMIN, true, false),
        expected("approve_profile", Shared, ADMIN, false, false),
        expected("select_project_profile", Shared, ADMIN, false, false),
        expected("archive_profile", Shared, ADMIN, false, false),
        expected("create_ticket", Shared, NO_OPERATOR, false, false),
        expected("get_tickets", Shared, ALL_ROLES, true, false),
        expected("update_ticket", Shared, &["admin", "pm"], false, false),
        expected("update_ticket_status", Shared, ALL_ROLES, false, false),
        expected("read_chat", Shared, ALL_ROLES, true, false),
        expected("post_chat", Shared, ALL_ROLES, false, false),
        expected("open_pr", Shared, &["admin", "worker"], false, false),
        expected("list_prs", Shared, ALL_ROLES, true, false),
        expected("get_pr_diff", Shared, ALL_ROLES, true, false),
        expected("wait_for_ci", Shared, ALL_ROLES, true, false),
        expected("review_pr", Shared, &["admin", "reviewer"], false, false),
        expected("log_private_note", Shared, NO_OPERATOR, false, false),
        expected("claim_ticket", Shared, &["admin", "worker"], false, false),
        expected("renew_lease", Shared, &["admin", "worker"], false, false),
        expected("release_lease", Shared, &["admin", "worker"], false, false),
        expected("list_agent_runs", Shared, ADMIN, true, false),
        expected("request_approval", Shared, ADMIN, false, false),
        expected("list_approvals", Shared, ALL_ROLES, true, false),
        expected("decide_approval", Shared, OWNER_OPERATOR, false, false),
        expected("request_validation", Shared, ADMIN, false, false),
        expected(
            "claim_validation",
            Shared,
            &["admin", "validator"],
            false,
            false,
        ),
        expected(
            "record_validation",
            Shared,
            &["admin", "validator"],
            false,
            false,
        ),
        expected("list_validations", Shared, ALL_ROLES, true, false),
        expected(
            "register_artifact",
            Shared,
            &["admin", "validator"],
            false,
            false,
        ),
        expected("list_artifacts", Shared, ALL_ROLES, true, false),
        expected("read_artifact", Shared, ALL_DOMAIN, true, false),
        expected("record_decision", Shared, ADMIN, false, false),
        expected("list_decisions", Shared, ALL_ROLES, true, false),
        expected("select_model", Shared, NO_OPERATOR, false, false),
        expected("request_review", Shared, ADMIN, false, false),
        expected("claim_review", Shared, &["admin", "reviewer"], false, false),
        expected(
            "release_review",
            Shared,
            &["admin", "reviewer"],
            false,
            false,
        ),
        expected("list_review_tasks", Shared, ALL_ROLES, true, false),
        expected("enqueue_merge", Shared, ADMIN, false, false),
        expected("list_merge_queue", Shared, ALL_ROLES, true, false),
        expected("process_merge_queue", Shared, ADMIN, false, false),
        expected("list_files", PmOnly, &["admin", "pm"], true, false),
        expected("read_file", PmOnly, &["admin", "pm"], true, false),
        expected("search_code", PmOnly, &["admin", "pm"], true, false),
    ]
}

/// `owner` runtime baseline: the tools a profile must keep for the role.
const OWNER_BASELINE: [&str; 16] = [
    "list_projects",
    "get_tickets",
    "list_prs",
    "get_pr_diff",
    "wait_for_ci",
    "list_approvals",
    "decide_approval",
    "update_ticket_status",
    "list_validations",
    "list_review_tasks",
    "list_merge_queue",
    "list_artifacts",
    "read_artifact",
    "list_decisions",
    "read_chat",
    "post_chat",
];

struct Fixture {
    service: Arc<OrchestratorService>,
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
            "orch-tool-registry-{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("orchestrator.db").to_string_lossy().to_string();
        let service = Arc::new(OrchestratorService::new(&db_path).unwrap());
        let admin_token = service.issue_admin_token().unwrap();
        let admin = service.authenticate(Some(&admin_token)).unwrap();
        Self {
            service,
            tmp,
            admin,
        }
    }

    fn register_project(&self, project_id: &str) {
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
                    "required_approvals": 1,
                    "human_approval_required": false
                }),
            )
            .expect("register_project");
    }

    fn archive_project(&self, project_id: &str) {
        self.service
            .call_tool(
                &self.admin,
                "archive_project",
                &json!({"project_id": project_id, "confirm_project_id": project_id}),
            )
            .expect("archive_project");
    }

    /// Raw token for a role; `alpha` is the token's project scope.
    fn raw_token(&self, role: &str) -> String {
        self.raw_project_token("alpha", role)
    }

    fn raw_project_token(&self, project_id: &str, role: &str) -> String {
        if role == "workspace_operator" {
            let (token, _) = self.service.issue_workspace_operator_token("ops").unwrap();
            return token;
        }
        if role == "admin" {
            return self.service.issue_admin_token().unwrap();
        }
        let agent_id = format!("agent-{role}");
        self.service
            .issue_worker_token(project_id, role, &agent_id, role, "")
            .expect("issue token")
    }

    fn token(&self, role: &str) -> AuthContext {
        let token = self.raw_token(role);
        self.service.authenticate(Some(&token)).unwrap()
    }

    fn listed_names(&self, token: &str) -> Vec<String> {
        let server = McpServer::new(Arc::clone(&self.service));
        server
            .handle(
                &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
                Some(token),
            )
            .expect("response")["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect()
    }

    /// Selects a restricted profile whose `owner` permissions are exactly
    /// the baseline.
    fn restrict_owner_to_baseline(&self) {
        let profile = json!({
            "display_name": "Restricted",
            "permissions": {"owner": OWNER_BASELINE}
        });
        for (tool, args) in [
            (
                "register_profile",
                json!({
                    "project_id": "alpha", "profile_id": "restricted", "version": 1, "profile": profile
                }),
            ),
            (
                "approve_profile",
                json!({
                    "project_id": "alpha", "profile_id": "restricted", "version": 1
                }),
            ),
            (
                "select_project_profile",
                json!({
                    "project_id": "alpha", "profile_id": "restricted", "version": 1
                }),
            ),
        ] {
            self.service
                .call_tool(&self.admin, tool, &args)
                .unwrap_or_else(|err| panic!("{tool}: {err:?}"));
        }
    }
}

/// Builds arguments that satisfy `schema`, using `project_id` wherever the
/// schema asks for a project id.
fn valid_args(schema: &Value, project_id: &str) -> Value {
    fn sample(schema: &Value, key: Option<&str>, project_id: &str) -> Value {
        if let Some(options) = schema.get("oneOf").and_then(Value::as_array) {
            return sample(&options[0], key, project_id);
        }
        if let Some(options) = schema.get("enum").and_then(Value::as_array) {
            return options[0].clone();
        }
        if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
            return match pattern {
                orchestrator::schemas::PROJECT_PATTERN => {
                    if key == Some("project_id") {
                        json!(project_id)
                    } else {
                        json!("sample-1")
                    }
                }
                "^feat/[a-zA-Z0-9._/-]+$" => json!("feat/sample"),
                orchestrator::schemas::CLAIM_KEY_PATTERN => json!("sample-key-1"),
                "^[0-9a-f]{40}$" => json!("0".repeat(40)),
                other => panic!("unsupported pattern {other}"),
            };
        }
        match schema.get("type").and_then(Value::as_str) {
            Some("object") => {
                let mut object = serde_json::Map::new();
                let props = schema.get("properties").and_then(Value::as_object);
                let required = schema
                    .get("required")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                for key in required {
                    let prop = props
                        .as_ref()
                        .and_then(|props| props.get(&key))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    object.insert(key.clone(), sample(&prop, Some(&key), project_id));
                }
                Value::Object(object)
            }
            Some("array") => {
                let min = schema.get("minItems").and_then(Value::as_u64).unwrap_or(0) as usize;
                let item = schema
                    .get("items")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "string"}));
                Value::Array((0..min).map(|_| sample(&item, None, project_id)).collect())
            }
            Some("string") => {
                let min = schema.get("minLength").and_then(Value::as_u64).unwrap_or(0) as usize;
                Value::String("x".repeat(min))
            }
            Some("integer") => {
                let min = schema.get("minimum").and_then(Value::as_i64).unwrap_or(0);
                let max = schema.get("maximum").and_then(Value::as_i64);
                json!(max.map_or(min, |max| min.min(max)))
            }
            Some("boolean") => json!(false),
            _ => panic!("unsupported schema {schema}"),
        }
    }
    sample(schema, None, project_id)
}

#[test]
fn table_covers_every_listed_tool_exactly_once() {
    let names: Vec<&str> = table().iter().map(|tool| tool.name).collect();
    let mut unique = names.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), names.len(), "duplicate tool in the table");
    assert_eq!(names.len(), 50);
    for name in &names {
        tool_spec(name).expect("tool of the table has no spec");
    }
}

#[test]
fn tools_list_matches_the_table_for_every_role() {
    let f = Fixture::new();
    f.register_project("alpha");
    for role in ROLES {
        let token = f.raw_token(role);
        let server = McpServer::new(Arc::clone(&f.service));
        let response = server
            .handle(
                &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
                Some(&token),
            )
            .expect("response");
        let tools = response["result"]["tools"].as_array().expect("tools");
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        let expected: Vec<&str> = table()
            .iter()
            .filter(|tool| tool.listing == Listing::Shared || role == "pm")
            .map(|tool| tool.name)
            .collect();
        assert_eq!(names, expected, "tools/list for {role}");
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            assert!(
                !tool["description"].as_str().unwrap_or("").is_empty(),
                "{name} has no description"
            );
            assert_eq!(
                tool["inputSchema"],
                tool_spec(name).unwrap().input_schema(),
                "{name}"
            );
        }
    }
}

#[test]
fn static_role_surface_matches_the_table() {
    let f = Fixture::new();
    f.register_project("alpha");
    // Empty arguments fail schema validation for every tool that takes a
    // project, so an allowed call stops before any handler runs.
    for tool in table() {
        for role in ROLES {
            let ctx = f.token(role);
            let result = f.service.call_tool(&ctx, tool.name, &json!({}));
            if tool.roles.contains(&role) {
                let unexpected = match &result {
                    Ok(_) => false,
                    Err(err) => err.code != "validation_error",
                };
                assert!(
                    !unexpected,
                    "{role} must pass the static checks for {}: {result:?}",
                    tool.name
                );
            } else {
                let err = result.expect_err(&format!("{role} must be denied {}", tool.name));
                assert_eq!(
                    err.code, "forbidden",
                    "{role} must be denied {}, got {err:?}",
                    tool.name
                );
            }
        }
    }
}

#[test]
fn static_denial_reports_the_first_failing_check() {
    let f = Fixture::new();
    f.register_project("alpha");
    // (role, tool, message): a closed-surface denial is reported before the
    // admin-only check, and role-exclusive tools report the caller's role.
    for (role, name, message) in [
        (
            "owner",
            "list_profiles",
            "tool list_profiles not allowed for role owner",
        ),
        (
            "worker",
            "list_profiles",
            "tool list_profiles is exclusive to operator/admin",
        ),
        (
            "pm",
            "claim_ticket",
            "tool claim_ticket not allowed for role pm",
        ),
        (
            "reviewer",
            "decide_approval",
            "tool decide_approval not allowed for role reviewer",
        ),
        (
            "worker",
            "read_artifact",
            "tool read_artifact not allowed for role worker",
        ),
    ] {
        let ctx = f.token(role);
        let err = f.service.call_tool(&ctx, name, &json!({})).expect_err(name);
        assert_eq!(err.code, "forbidden", "{role} {name}");
        assert_eq!(err.message, message, "{role} {name}");
    }
}

#[test]
fn archived_projects_keep_read_only_tools_and_gate_mutations() {
    let f = Fixture::new();
    f.register_project("old");
    f.archive_project("old");
    // Archiving revokes every worker token of the project, so no request can
    // authenticate as `pm` afterwards. The context is built directly to pin
    // the gate the service applies to the role.
    let pm = AuthContext {
        project_id: Some("old".to_string()),
        agent_id: "agent-pm".to_string(),
        worker_id: Some("pm".to_string()),
        role: "pm".to_string(),
    };
    let gate_message = "project old is archived and read-only";
    for tool in table() {
        for role in ["admin", "pm"] {
            if !tool.roles.contains(&role) {
                continue;
            }
            let ctx = if role == "pm" { &pm } else { &f.token(role) };
            let args = valid_args(&tool_spec(tool.name).unwrap().input_schema(), "old");
            let result = f.service.call_tool(&ctx, tool.name, &args);
            let gated = match &result {
                Ok(_) => false,
                Err(err) => err.code == "invalid_state" && err.message == gate_message,
            };
            let must_pass_gate = tool.read_only || tool.lifecycle;
            assert_eq!(
                gated, !must_pass_gate,
                "{role} {} on an archived project: {result:?}",
                tool.name
            );
        }
    }
}

/// The archived-project test above cannot tell the static gate from the
/// handlers' own archived check: both return `invalid_state` with the same
/// message. This pins the registry metadata that selects the gate, so a
/// mutating tool marked `read_only` fails here even though its handler would
/// still refuse the call.
#[test]
fn archived_gate_metadata_matches_the_table() {
    for tool in table() {
        let spec = tool_spec(tool.name).expect(tool.name);
        assert_eq!(spec.read_only, tool.read_only, "{} read_only", tool.name);
        assert_eq!(spec.lifecycle, tool.lifecycle, "{} lifecycle", tool.name);
        assert_eq!(
            spec.requires_active_project(),
            !(tool.read_only || tool.lifecycle),
            "{} requires an active project",
            tool.name
        );
    }
    assert_eq!(
        table()
            .iter()
            .filter(|tool| !(tool.read_only || tool.lifecycle))
            .count(),
        27
    );
}

#[test]
fn static_forbidden_precedes_profile_forbidden() {
    let f = Fixture::new();
    f.register_project("alpha");
    f.restrict_owner_to_baseline();
    let owner = f.token("owner");
    for tool in table() {
        let args = if tool.name == "list_projects" {
            json!({})
        } else {
            json!({"project_id": "alpha"})
        };
        let result = f.service.call_tool(&owner, tool.name, &args);
        let statically_allowed = tool.roles.contains(&"owner");
        let in_profile = OWNER_BASELINE.contains(&tool.name);
        match (statically_allowed, in_profile) {
            (false, _) => {
                let err = result.expect_err(&format!("owner denied {}", tool.name));
                assert_eq!(err.code, "forbidden", "owner {}", tool.name);
            }
            (true, false) => {
                let err = result.expect_err(&format!("owner profile-denied {}", tool.name));
                assert_eq!(err.code, "profile_forbidden", "owner {}", tool.name);
            }
            (true, true) => {
                let reaches_handler = match &result {
                    Ok(_) => true,
                    Err(err) => err.code == "validation_error",
                };
                assert!(
                    reaches_handler,
                    "owner {} must reach the handler or schema validation: {result:?}",
                    tool.name
                );
            }
        }
    }
}

#[test]
fn unknown_tools_are_neither_listed_nor_dispatchable() {
    let f = Fixture::new();
    f.register_project("alpha");
    let listed = f.listed_names(&f.raw_token("admin"));
    assert!(!listed.iter().any(|name| name == "read_private_notes"));
    let names: Vec<String> = table().iter().map(|tool| tool.name.to_string()).collect();
    assert!(!names.iter().any(|name| name == "read_private_notes"));
    assert!(tool_spec("read_private_notes").is_none());
    for role in ROLES {
        let ctx = f.token(role);
        let result =
            f.service
                .call_tool(&ctx, "read_private_notes", &json!({"project_id": "alpha"}));
        match role {
            "pm" | "workspace_operator" | "owner" => {
                let err = result.expect_err("closed-surface roles reject unknown tools");
                assert_eq!(err.code, "forbidden", "{role}");
            }
            _ => {
                let err = result.expect_err("unknown tool");
                assert_eq!(err.code, "unknown_tool", "{role}");
            }
        }
    }
}
