use rusqlite::Row;
use serde_json::{json, Value};

use crate::errors::OrchestratorError;
use crate::schemas::{profile_schema, validate, ValidationError};
use crate::util::{dumps, loads, sha256_hex};

/// Built-in core profile: generic Linux project with no game-specific
/// commands, database, validation phases or extra permissions. It is used
/// whenever a project has no operator-selected approved profile snapshot.
pub fn builtin_core_profile() -> Value {
    let body = json!({
        "display_name": "Core Linux",
        "prompts": {
            "worker": "You are an implementation worker for a software project.",
            "reviewer": "You are the independent, skeptical reviewer for a software project.",
            "pm": "You are the PM/Brainstormer for a software project and talk to the owner (operator) via Console."
        },
        "commands": {},
        "database": {"required": false, "engine": "", "env": []},
        "validation": {"required": false, "phases": []},
        "permissions": {}
    });
    let content_hash = sha256_hex(&dumps(&body));
    let mut effective = body.as_object().cloned().unwrap_or_default();
    effective.insert("profile_id".into(), json!("core"));
    effective.insert("version".into(), json!(1));
    effective.insert("status".into(), json!("builtin"));
    effective.insert("source".into(), json!("builtin"));
    effective.insert("content_hash".into(), json!(content_hash));
    Value::Object(effective)
}

pub(super) fn row_to_profile(row: &Row<'_>) -> rusqlite::Result<Value> {
    let body_json: String = row.get("profile_json")?;
    let profile = loads(&body_json, Value::Null);
    if !profile.is_object() {
        return Err(rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "profile row is not a JSON object",
            )),
        ));
    }
    Ok(json!({
        "project_id": row.get::<_, String>("project_id")?,
        "profile_id": row.get::<_, String>("profile_id")?,
        "version": row.get::<_, i64>("version")?,
        "status": row.get::<_, String>("status")?,
        "display_name": row.get::<_, String>("display_name")?,
        "content_hash": row.get::<_, String>("content_hash")?,
        "profile": profile,
        "created_at": row.get::<_, String>("created_at")?,
        "updated_at": row.get::<_, String>("updated_at")?,
        "approved_at": row.get::<_, Option<String>>("approved_at")?,
        "approved_by": row.get::<_, Option<String>>("approved_by")?,
    }))
}

/// Stored profile rows are an administrative authority boundary: approval and
/// selection must fail closed if local database writes corrupted the body or
/// its content hash instead of installing an unexpected snapshot.
pub(super) fn validate_stored_profile(
    row: &Value,
    profile_id: &str,
    version: i64,
) -> Result<(), OrchestratorError> {
    let body = &row["profile"];
    if !body.is_object() {
        return Err(OrchestratorError::new(
            "internal_error",
            format!("stored profile {profile_id} v{version} is not a JSON object"),
            500,
        ));
    }
    if let Err(ValidationError(msg)) = validate(&profile_schema(), body, "$.profile") {
        return Err(OrchestratorError::new(
            "internal_error",
            format!("stored profile {profile_id} v{version} failed schema validation: {msg}"),
            500,
        ));
    }
    if let Err(err) = validate_profile_body(body) {
        return Err(OrchestratorError::new(
            "internal_error",
            format!(
                "stored profile {profile_id} v{version} failed validation: {}",
                err.message
            ),
            500,
        ));
    }
    let expected_hash = sha256_hex(&dumps(body));
    if row["content_hash"].as_str() != Some(expected_hash.as_str()) {
        return Err(OrchestratorError::new(
            "internal_error",
            format!("stored profile {profile_id} v{version} content_hash mismatch"),
            500,
        ));
    }
    Ok(())
}

pub(super) fn effective_validation_config(project: &Value) -> Value {
    let selected = !project["profile_id"].as_str().unwrap_or("").is_empty();
    if selected {
        project["effective_profile"]
            .get("validation")
            .cloned()
            .unwrap_or_else(|| json!({}))
    } else {
        project["validation_config"].clone()
    }
}

fn usable_profile_command(cmd: &Value) -> bool {
    cmd.as_str()
        .map(|text| !text.trim().is_empty())
        .unwrap_or_else(|| {
            cmd.as_array()
                .map(|items| !items.is_empty() && items.iter().all(|item| item.is_string()))
                .unwrap_or(false)
        })
}

pub(super) fn effective_ci_config(project: &Value) -> Value {
    let selected = !project["profile_id"].as_str().unwrap_or("").is_empty();
    if selected {
        if let Some(cmd) = project["effective_profile"]
            .get("commands")
            .and_then(|c| c.get("ci"))
        {
            if usable_profile_command(cmd) {
                return json!({"cmd": cmd});
            }
        }
        // The selected approved snapshot is authoritative: when it has no CI
        // command, legacy project ci_config must not run.
        return json!({});
    }
    project["ci_config"].clone()
}

/// Effective smoke command for the CLI smoke runner. Once a profile is
/// selected, only `profile.commands.smoke` counts and the legacy
/// `smoke_test_cmd` column is ignored.
pub fn effective_smoke_config(project: &Value) -> Value {
    let selected = !project["profile_id"].as_str().unwrap_or("").is_empty();
    if selected {
        if let Some(cmd) = project["effective_profile"]
            .get("commands")
            .and_then(|c| c.get("smoke"))
        {
            if usable_profile_command(cmd) {
                return json!({"cmd": cmd});
            }
        }
        return json!({});
    }
    let legacy = project["smoke_test_cmd"].as_str().unwrap_or("");
    if legacy.trim().is_empty() {
        json!({})
    } else {
        json!({"cmd": legacy})
    }
}

/// Tools each non-admin role needs at runtime. When a profile supplies a
/// permission list for a role, it must include every baseline tool; otherwise
/// a restricted profile would break the role's own control flow.
fn profile_role_baseline(role: &str) -> &'static [&'static str] {
    match role {
        "worker" => &[
            "list_projects",
            "claim_ticket",
            "get_tickets",
            "renew_lease",
            "release_lease",
            "open_pr",
            "list_prs",
            "wait_for_ci",
            "post_chat",
        ],
        "reviewer" => &["claim_review", "review_pr", "release_review"],
        "validator" => &["claim_validation", "register_artifact", "record_validation"],
        "pm" => &[
            "list_projects",
            "create_ticket",
            "get_tickets",
            "update_ticket",
            "update_ticket_status",
            "read_chat",
            "post_chat",
            "list_prs",
            "get_pr_diff",
            "wait_for_ci",
            "list_approvals",
            "list_validations",
            "list_review_tasks",
            "list_merge_queue",
            "list_artifacts",
            "read_artifact",
            "log_private_note",
            "list_decisions",
            "select_model",
            "list_files",
            "read_file",
            "search_code",
        ],
        "owner" => &[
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
        ],
        _ => &[],
    }
}

pub(super) fn validate_profile_body(body: &Value) -> Result<(), OrchestratorError> {
    if let Some(permissions) = body.get("permissions") {
        let Some(permissions) = permissions.as_object() else {
            return Err(OrchestratorError::new(
                "validation_error",
                "profile permissions must be an object mapping roles to tool lists",
                400,
            ));
        };
        for (role, list) in permissions {
            let Some(items) = list.as_array() else {
                return Err(OrchestratorError::new(
                    "validation_error",
                    format!("profile permissions for role {role} must be an array of tool names"),
                    400,
                ));
            };
            if items.iter().any(|item| !item.is_string()) {
                return Err(OrchestratorError::new(
                    "validation_error",
                    format!("profile permissions for role {role} must contain only tool names"),
                    400,
                ));
            }
            let missing: Vec<&str> = profile_role_baseline(role)
                .iter()
                .copied()
                .filter(|required| !items.iter().any(|item| item.as_str() == Some(*required)))
                .collect();
            if !missing.is_empty() {
                return Err(OrchestratorError::new(
                    "validation_error",
                    format!(
                        "profile permissions for role {role} must include required baseline tools: {}",
                        missing.join(", ")
                    ),
                    400,
                ));
            }
        }
    }
    let required = body["validation"]["required"].as_bool().unwrap_or(false);
    let phase_count = body["validation"]["phases"]
        .as_array()
        .map(|phases| phases.len())
        .unwrap_or(0);
    if required && phase_count == 0 {
        return Err(OrchestratorError::new(
            "validation_error",
            "profile validation.required=true requires at least one phase",
            400,
        ));
    }
    Ok(())
}

/// Validates the operator-selected snapshot stored in `projects.profile_json`.
/// The snapshot is an authority boundary for commands, prompts, validation
/// phases and permissions: metadata must match the project columns, the body
/// must satisfy the profile schema and baselines, and the recomputed content
/// hash must match the snapshot metadata.
pub(super) fn validate_project_profile_snapshot(
    profile_id: &str,
    profile_version: i64,
    snapshot: &Value,
) -> Result<Value, String> {
    let Some(object) = snapshot.as_object() else {
        return Err("project selected profile snapshot is not a JSON object".into());
    };
    let snapshot_profile_id = object.get("profile_id").and_then(Value::as_str);
    if snapshot_profile_id != Some(profile_id) {
        return Err(format!(
            "project selected profile snapshot profile_id {snapshot_profile_id:?} does not match project profile_id {profile_id:?}"
        ));
    }
    if object.get("version").and_then(Value::as_i64) != Some(profile_version) {
        return Err(format!(
            "project selected profile snapshot version does not match project profile_version {profile_version}"
        ));
    }
    if object.get("status").and_then(Value::as_str) != Some("approved") {
        return Err("project selected profile snapshot status is not approved".into());
    }
    if object.get("source").and_then(Value::as_str) != Some("snapshot") {
        return Err("project selected profile snapshot source is not snapshot".into());
    }
    let Some(recorded_hash) = object.get("content_hash").and_then(Value::as_str) else {
        return Err("project selected profile snapshot content_hash is missing".into());
    };
    let mut body = object.clone();
    for key in ["profile_id", "version", "status", "source", "content_hash"] {
        body.remove(key);
    }
    let body = Value::Object(body);
    if let Err(ValidationError(msg)) = validate(&profile_schema(), &body, "$.effective_profile") {
        return Err(format!(
            "project selected profile snapshot failed schema validation: {msg}"
        ));
    }
    if let Err(err) = validate_profile_body(&body) {
        return Err(format!(
            "project selected profile snapshot failed validation: {}",
            err.message
        ));
    }
    if recorded_hash != sha256_hex(&dumps(&body)) {
        return Err("project selected profile snapshot content_hash mismatch".into());
    }
    Ok(snapshot.clone())
}
