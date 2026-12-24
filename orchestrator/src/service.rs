use base64::Engine as _;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::ci::run_ci;
use crate::db::{db_err, Database};
use crate::errors::OrchestratorError;
use crate::github::{self, GitHubApp};
use crate::rule_engine::{self, Availability, ManualOverride, RuleDecision, RuleInput};
use crate::schemas::{profile_schema, validate, validate_tool, ValidationError};
use crate::stack;
use crate::util::{
    dumps, loads, now_minus_secs, now_plus_secs, now_utc, random_hex, sha256_hex, token_hash,
};
use crate::workspace::{RemoteAuth, WorkspaceManager};

#[derive(Clone, Debug)]
pub struct AuthContext {
    pub project_id: Option<String>,
    pub agent_id: String,
    pub worker_id: Option<String>,
    pub role: String,
}

impl AuthContext {
    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }
}

/// Roles that act as the human operator surface (OpenBot): the legacy fixed
/// project `owner` and the workspace-level `workspace_operator`. Both share
/// operator semantics across chat, ticket promotion and artifact reads.
fn is_operator_role(role: &str) -> bool {
    matches!(role, "owner" | "workspace_operator")
}

/// Removes the temporary root-owned checkout used by CI even on loop error/panic;
/// it is never a worker-writable directory.
/// Maximum time a merge queue entry may stay in `processing`
/// before being considered orphaned (process crashed mid-merge) and returning
/// to `queued` on the next recovery.
const MERGE_PROCESSING_LEASE_SECS: u64 = 300;

/// Renews the `started_at` lease of the merge queue entry while the merge
/// is in progress. When leaving scope (including panic), stops the thread and
/// waits for it to finish; updates only the entry owned by the `claim_token`.
struct MergeLeaseGuard {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MergeLeaseGuard {
    fn start(db_path: String, project_id: String, queue_id: i64, claim_token: String) -> Self {
        let interval = Duration::from_secs((MERGE_PROCESSING_LEASE_SECS / 3).max(1));
        Self::start_with_interval(db_path, project_id, queue_id, claim_token, interval)
    }

    fn start_with_interval(
        db_path: String,
        project_id: String,
        queue_id: i64,
        claim_token: String,
        interval: Duration,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let handle = std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                std::thread::park_timeout(interval);
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = Connection::open(&db_path) else {
                    break;
                };
                let _ = conn.busy_timeout(Duration::from_secs(30));
                let now = now_utc();
                let _ = conn.execute(
                    "UPDATE merge_queue SET started_at = ?1 \
                     WHERE project_id = ?2 AND queue_id = ?3 AND status = 'processing' \
                     AND claim_token = ?4",
                    params![now, project_id, queue_id, claim_token],
                );
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MergeLeaseGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

/// Exclusive per-project file lock (flock) around all merge queue
/// processing. Guarantees exclusivity even if the SQLite lease expires while
/// the old process is still alive/paused: while the lock is held, another
/// execution does not recover or claim entries; if the process dies, the
/// kernel releases the lock and the next execution recovers `processing`.
struct MergeQueueFileLock {
    file: fs::File,
}

impl MergeQueueFileLock {
    fn open_file(path: &Path) -> Result<fs::File, OrchestratorError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|err| {
                    OrchestratorError::new(
                        "internal_error",
                        format!("failed to create merge queue lock directory: {err}"),
                        500,
                    )
                })?;
            }
        }
        fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|err| {
                OrchestratorError::new(
                    "internal_error",
                    format!("failed to open merge queue lock: {err}"),
                    500,
                )
            })
    }

    /// Acquires the lock, blocking until active processing finishes. Used
    /// by mutations that need to serialize with an in-progress merge
    /// (push_observed/enqueue_merge/request_changes), so they never alter a
    /// `processing` entry of another live execution.
    fn acquire(path: &Path) -> Result<Self, OrchestratorError> {
        let file = Self::open_file(path)?;
        use std::os::unix::io::AsRawFd;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self { file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(OrchestratorError::new(
                "internal_error",
                format!("failed to acquire merge queue lock: {err}"),
                500,
            ));
        }
    }

    fn try_acquire(path: &Path) -> Result<Option<Self>, OrchestratorError> {
        let file = Self::open_file(path)?;
        use std::os::unix::io::AsRawFd;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(Some(Self { file }));
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            Ok(None)
        } else {
            Err(OrchestratorError::new(
                "internal_error",
                format!("failed to acquire merge queue lock: {err}"),
                500,
            ))
        }
    }
}

impl Drop for MergeQueueFileLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Exclusive per-project/branch file lock (flock) serializing external-effect
/// mutations (open_pr intent/remote/final commit and reconciliation) across
/// threads and processes (serve plus CLI reconcile-external-effects).
struct ExternalEffectLock {
    file: fs::File,
}

impl ExternalEffectLock {
    fn acquire(path: &Path) -> Result<Self, OrchestratorError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|err| {
                    OrchestratorError::new(
                        "internal_error",
                        format!("failed to create external effect lock directory: {err}"),
                        500,
                    )
                })?;
            }
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|err| {
                OrchestratorError::new(
                    "internal_error",
                    format!("failed to open external effect lock: {err}"),
                    500,
                )
            })?;
        use std::os::unix::io::AsRawFd;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self { file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(OrchestratorError::new(
                "internal_error",
                format!("failed to acquire external effect lock: {err}"),
                500,
            ));
        }
    }
}

impl Drop for ExternalEffectLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

struct CiCheckoutGuard {
    path: PathBuf,
}

impl CiCheckoutGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn path_str(&self) -> String {
        self.path.to_string_lossy().to_string()
    }
}

impl Drop for CiCheckoutGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn s<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or("")
}

fn i(args: &Value, key: &str) -> i64 {
    args.get(key).and_then(Value::as_i64).unwrap_or(0)
}

/// Built-in core profile: generic Linux project with no game-specific
/// commands, database, validation phases or extra permissions. It is used
/// whenever a project has no operator-selected approved profile snapshot.
pub fn builtin_core_profile() -> Value {
    let body = json!({
        "display_name": "Core Linux",
        "prompts": {
            "worker": "You are an implementation worker for a software project.",
            "reviewer": "You are the independent, skeptical reviewer for a software project.",
            "pm": "You are the PM/Brainstormer for a software project and talk to the owner (operator) via OpenBot."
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

fn row_to_profile(row: &Row<'_>) -> rusqlite::Result<Value> {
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
fn validate_stored_profile(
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

fn effective_validation_config(project: &Value) -> Value {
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

fn effective_ci_config(project: &Value) -> Value {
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

fn validate_profile_body(body: &Value) -> Result<(), OrchestratorError> {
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
fn validate_project_profile_snapshot(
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

fn row_to_project(row: &Row<'_>) -> rusqlite::Result<Value> {
    let ci_config_json: String = row.get("ci_config_json")?;
    let model_policy_json: String = row.get("model_policy_json")?;
    let validation_config_json: String = row.get("validation_config_json")?;
    let profile_id: String = row.get("profile_id")?;
    let profile_version: i64 = row.get("profile_version")?;
    let profile_json: String = row.get("profile_json")?;
    let effective_profile = if profile_id.is_empty() {
        builtin_core_profile()
    } else {
        let snapshot_error = |reason: &str| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    reason.to_string(),
                )),
            )
        };
        if profile_json.trim().is_empty() {
            return Err(snapshot_error(
                "project selected profile snapshot is missing",
            ));
        }
        let loaded = loads(&profile_json, Value::Null);
        match validate_project_profile_snapshot(&profile_id, profile_version, &loaded) {
            Ok(profile) => profile,
            Err(reason) => return Err(snapshot_error(&reason)),
        }
    };
    let stack_json: String = row.get("stack_json")?;
    let project_stack = if stack_json.trim().is_empty() {
        stack::generic_stack()
    } else {
        let loaded = loads(&stack_json, Value::Null);
        match stack::validate_stored(&loaded) {
            Ok(descriptor) => descriptor,
            Err(reason) => {
                return Err(rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("project stack descriptor invalid: {reason}"),
                    )),
                ));
            }
        }
    };
    Ok(json!({
        "project_id": row.get::<_, String>("project_id")?,
        "repo_path": row.get::<_, String>("repo_path")?,
        "ci_config": loads(&ci_config_json, json!({})),
        "smoke_test_cmd": row.get::<_, String>("smoke_test_cmd")?,
        "required_approvals": row.get::<_, i64>("required_approvals")?,
        "ticket_ready_mode": row.get::<_, String>("ticket_ready_mode")?,
        "human_approval_required": row.get::<_, i64>("human_approval_required")? != 0,
        "github_repo": row.get::<_, String>("github_repo")?,
        "model_policy": loads(&model_policy_json, json!({})),
        "validation_config": loads(&validation_config_json, json!({})),
        "auto_merge": row.get::<_, i64>("auto_merge")? != 0,
        "profile_id": profile_id,
        "profile_version": profile_version,
        "effective_profile": effective_profile,
        "stack": project_stack,
        "round": row.get::<_, i64>("round")?,
        "status": row.get::<_, String>("status")?,
        "created_at": row.get::<_, String>("created_at")?,
        "updated_at": row.get::<_, String>("updated_at")?,
    }))
}

fn row_to_ticket(row: &Row<'_>) -> rusqlite::Result<Value> {
    let target_files_json: String = row.get("target_files_json")?;
    let contracts_json: String = row.get("contracts_json")?;
    let acceptance_json: String = row.get("acceptance_json")?;
    let depends_on_json: String = row.get("depends_on_json")?;
    Ok(json!({
        "project_id": row.get::<_, String>("project_id")?,
        "ticket_id": row.get::<_, String>("ticket_id")?,
        "type": row.get::<_, String>("type")?,
        "title": row.get::<_, String>("title")?,
        "description": row.get::<_, String>("description")?,
        "target_files": loads(&target_files_json, json!([])),
        "contracts": loads(&contracts_json, json!({})),
        "acceptance_criteria": loads(&acceptance_json, json!([])),
        "depends_on": loads(&depends_on_json, json!([])),
        "difficulty": row.get::<_, String>("difficulty")?,
        "priority": row.get::<_, String>("priority")?,
        "attempts": row.get::<_, i64>("attempts")?,
        "assignee": row.get::<_, Option<String>>("assignee")?,
        "status": row.get::<_, String>("status")?,
        "created_at": row.get::<_, String>("created_at")?,
        "updated_at": row.get::<_, String>("updated_at")?,
    }))
}

fn row_to_pr(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "project_id": row.get::<_, String>("project_id")?,
        "pr_id": row.get::<_, String>("pr_id")?,
        "ticket_id": row.get::<_, String>("ticket_id")?,
        "author_agent_id": row.get::<_, String>("author_agent_id")?,
        "branch": row.get::<_, String>("branch")?,
        "base_branch": row.get::<_, String>("base_branch")?,
        "title": row.get::<_, String>("title")?,
        "description": row.get::<_, String>("description")?,
        "head_sha": row.get::<_, String>("head_sha")?,
        "diff": row.get::<_, String>("diff_text")?,
        "status": row.get::<_, String>("status")?,
        "ci_status": row.get::<_, String>("ci_status")?,
        "merge_conflict": row.get::<_, i64>("merge_conflict")? != 0,
        "github_pr_number": row.get::<_, Option<i64>>("github_pr_number")?,
        "github_pr_url": row.get::<_, Option<String>>("github_pr_url")?,
        "created_at": row.get::<_, String>("created_at")?,
        "updated_at": row.get::<_, String>("updated_at")?,
    }))
}

fn row_to_review(row: &Row<'_>) -> rusqlite::Result<Value> {
    let comments_json: String = row.get("comments_json")?;
    Ok(json!({
        "project_id": row.get::<_, String>("project_id")?,
        "review_id": row.get::<_, i64>("review_id")?,
        "pr_id": row.get::<_, String>("pr_id")?,
        "reviewer_id": row.get::<_, String>("reviewer_id")?,
        "head_sha": row.get::<_, String>("head_sha")?,
        "decision": row.get::<_, String>("decision")?,
        "comments": loads(&comments_json, json!([])),
        "valid": row.get::<_, i64>("valid")? != 0,
        "created_at": row.get::<_, String>("created_at")?,
    }))
}

fn row_to_review_task(row: &Row<'_>) -> rusqlite::Result<Value> {
    let decision_json: String = row.get("model_decision_json")?;
    let result_json: String = row.get("result_json")?;
    Ok(json!({
        "project_id": row.get::<_, String>("project_id")?,
        "review_task_id": row.get::<_, String>("review_task_id")?,
        "pr_id": row.get::<_, String>("pr_id")?,
        "ticket_id": row.get::<_, String>("ticket_id")?,
        "head_sha": row.get::<_, String>("head_sha")?,
        "status": row.get::<_, String>("status")?,
        "attempt": row.get::<_, i64>("attempt")?,
        "claimed_by": row.get::<_, String>("claimed_by")?,
        "claimed_at": row.get::<_, Option<String>>("claimed_at")?,
        "lease_expires_at": row.get::<_, Option<String>>("lease_expires_at")?,
        "model_decision": loads(&decision_json, json!({})),
        "run_id": row.get::<_, String>("run_id")?,
        "completed_review_id": row.get::<_, Option<i64>>("completed_review_id")?,
        "result": loads(&result_json, json!({})),
        "created_at": row.get::<_, String>("created_at")?,
        "updated_at": row.get::<_, String>("updated_at")?,
    }))
}

fn row_to_merge_queue(row: &Row<'_>) -> rusqlite::Result<Value> {
    let result_json: String = row.get("result_json")?;
    Ok(json!({
        "project_id": row.get::<_, String>("project_id")?,
        "queue_id": row.get::<_, i64>("queue_id")?,
        "pr_id": row.get::<_, String>("pr_id")?,
        "ticket_id": row.get::<_, String>("ticket_id")?,
        "head_sha": row.get::<_, String>("head_sha")?,
        "status": row.get::<_, String>("status")?,
        "reason": row.get::<_, String>("reason")?,
        "result": loads(&result_json, json!({})),
        "enqueued_by": row.get::<_, String>("enqueued_by")?,
        "queued_at": row.get::<_, String>("queued_at")?,
        "started_at": row.get::<_, Option<String>>("started_at")?,
        "finished_at": row.get::<_, Option<String>>("finished_at")?,
    }))
}

fn bolt_generation(
    conn: &Connection,
    project: &str,
    ticket: &str,
) -> Result<Option<i64>, OrchestratorError> {
    conn.query_row(
        "SELECT attempt FROM bolt_generations WHERE project_id=?1 AND ticket_id=?2",
        params![project, ticket],
        |r| r.get(0),
    )
    .optional()
    .map_err(db_err)
}

fn reconcile_bolt() -> OrchestratorError {
    OrchestratorError::new(
        "reconciliation_required",
        "pending Bolt generation requires reconciliation",
        409,
    )
}

fn require_lease_fences<'a>(args: &'a Value, lease: &Value) -> Result<&'a str, OrchestratorError> {
    let attempt = args.get("expected_attempt").and_then(Value::as_i64);
    if attempt.is_none() || attempt != lease["attempt"].as_i64() {
        return Err(OrchestratorError::new(
            "checkpoint_mismatch",
            "attempt mismatch",
            409,
        ));
    }
    args.get("expected_run_id")
        .and_then(Value::as_str)
        .filter(|run_id| !run_id.is_empty())
        .ok_or_else(|| OrchestratorError::new("lease_expired", "lease run inactive", 409))
}

fn run_on_lease(
    conn: &Connection,
    project_id: &str,
    run_id: &str,
    ctx: &AuthContext,
    lease: &Value,
) -> Result<bool, OrchestratorError> {
    let worker = ctx.worker_id.as_deref().unwrap_or(&ctx.agent_id);
    let attempt = lease["attempt"].as_i64().unwrap_or(0);
    let durable = lease["durable_task_id"].as_str().unwrap_or("");
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_runs r JOIN leases l \
         USING(project_id, ticket_id, attempt, agent_id, worker_id, durable_task_id) \
         WHERE r.project_id=?1 AND r.run_id=?2 AND r.role='worker' \
         AND r.status='running' AND r.agent_id=?3 AND r.worker_id=?4 \
         AND r.attempt=?5 AND r.durable_task_id=?6 AND r.ticket_id=?7 AND l.expires_at>?8)",
        params![
            project_id,
            run_id,
            ctx.agent_id,
            worker,
            attempt,
            durable,
            s(lease, "ticket_id"),
            now_utc()
        ],
        |row| row.get(0),
    )
    .map_err(db_err)
}

fn validate_open_pr_fence(
    conn: &Connection,
    project_id: &str,
    ticket_id: &str,
    project: &Value,
    ctx: &AuthContext,
    attempt: Option<i64>,
    expected_run: Option<&str>,
    checkpoint: bool,
) -> Result<(), OrchestratorError> {
    let mismatch =
        || OrchestratorError::new("checkpoint_mismatch", "local checkpoint diverged", 409);
    if ctx.role == "worker" && (attempt.is_none() || expected_run.is_none()) {
        return Err(mismatch());
    }
    let Some(attempt) = attempt else {
        return Ok(());
    };
    let worker = ctx.worker_id.as_deref().unwrap_or(&ctx.agent_id);
    let owned: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM leases WHERE project_id=?1 AND ticket_id=?2 \
             AND worker_id=?3 AND agent_id=?4 AND attempt=?5 AND expires_at>?6)",
            params![
                project_id,
                ticket_id,
                worker,
                ctx.agent_id,
                attempt,
                now_utc()
            ],
            |row| row.get(0),
        )
        .map_err(db_err)?;
    if ctx.role != "worker" || !owned || (checkpoint && !s(project, "github_repo").is_empty()) {
        return Err(mismatch());
    }
    let lease = conn
        .query_row(
            "SELECT * FROM leases WHERE project_id = ?1 AND ticket_id = ?2",
            params![project_id, ticket_id],
            row_to_lease,
        )
        .map_err(db_err)?;
    if let Some(run_id) = expected_run {
        if !run_on_lease(conn, project_id, run_id, ctx, &lease)? {
            return Err(OrchestratorError::new(
                "lease_expired",
                "lease run inactive",
                409,
            ));
        }
    }
    Ok(())
}

fn record_effect_reconcile_error(
    summary: &mut Value,
    project_id: &str,
    effect_id: &str,
    message: &str,
) {
    if let Some(obj) = summary.as_object_mut() {
        obj["pending"] = json!(obj["pending"].as_i64().unwrap_or(0) + 1);
        if let Some(errors) = obj["errors"].as_array_mut() {
            errors.push(json!({
                "project_id": project_id,
                "effect_id": effect_id,
                "error": message,
            }));
        }
    }
}

fn row_to_external_effect(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "project_id": row.get::<_, String>("project_id")?,
        "effect_id": row.get::<_, String>("effect_id")?,
        "kind": row.get::<_, String>("kind")?,
        "ticket_id": row.get::<_, String>("ticket_id")?,
        "agent_id": row.get::<_, String>("agent_id")?,
        "worker_id": row.get::<_, String>("worker_id")?,
        "branch": row.get::<_, String>("branch")?,
        "base_branch": row.get::<_, String>("base_branch")?,
        "expected_attempt": row.get::<_, Option<i64>>("expected_attempt")?,
        "expected_run_id": row.get::<_, String>("expected_run_id")?,
        "status": row.get::<_, String>("status")?,
        "generation": row.get::<_, i64>("generation")?,
        "github_repo": row.get::<_, String>("github_repo")?,
        "head_sha": row.get::<_, String>("head_sha")?,
        "pr_number": row.get::<_, Option<i64>>("pr_number")?,
        "pr_url": row.get::<_, String>("pr_url")?,
        "last_error": row.get::<_, String>("last_error")?,
        "created_at": row.get::<_, String>("created_at")?,
        "updated_at": row.get::<_, String>("updated_at")?,
    }))
}

fn open_pr_effect_id(
    project_id: &str,
    ticket_id: &str,
    branch: &str,
    attempt: Option<i64>,
    run_id: Option<&str>,
    head_sha: &str,
) -> String {
    let fence = match (attempt, run_id) {
        (Some(attempt), Some(run)) if !run.is_empty() => format!("attempt:{attempt}:run:{run}"),
        _ => format!("head:{head_sha}"),
    };
    format!(
        "gh-open-pr:{}",
        sha256_hex(&format!("{project_id}\n{ticket_id}\n{branch}\n{fence}"))
    )
}

/// A pending external effect is still owned while its original lease/run is
/// active and the ticket is in a PR-opening state. Reconcilers keep such
/// intents pending so a retry can finalize instead of closing a live PR.
fn external_effect_fence_active(
    conn: &Connection,
    effect: &Value,
) -> Result<bool, OrchestratorError> {
    let project_id = s(effect, "project_id");
    let ticket_id = s(effect, "ticket_id");
    let agent_id = s(effect, "agent_id");
    let worker_id = s(effect, "worker_id");
    let run_id = s(effect, "expected_run_id");
    let Some(attempt) = effect.get("expected_attempt").and_then(Value::as_i64) else {
        return Ok(false);
    };
    if run_id.is_empty() || agent_id.is_empty() {
        return Ok(false);
    }
    let status: Option<String> = conn
        .query_row(
            "SELECT status FROM tickets WHERE project_id = ?1 AND ticket_id = ?2",
            params![project_id, ticket_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    if !matches!(
        status.as_deref(),
        Some("in_progress") | Some("changes_requested")
    ) {
        return Ok(false);
    }
    let ctx = AuthContext {
        project_id: Some(project_id.to_string()),
        agent_id: agent_id.to_string(),
        worker_id: if worker_id.is_empty() {
            None
        } else {
            Some(worker_id.to_string())
        },
        role: "worker".to_string(),
    };
    Ok(validate_open_pr_fence(
        conn,
        project_id,
        ticket_id,
        &json!({}),
        &ctx,
        Some(attempt),
        Some(run_id),
        false,
    )
    .is_ok())
}

/// True while any live lease exists for the ticket. A reconciler must not
/// close a remote PR while another attempt may be about to adopt/reuse it.
fn external_effect_any_active_lease(
    conn: &Connection,
    effect: &Value,
) -> Result<bool, OrchestratorError> {
    // Even an admin/no-attempt intent must not close a remote PR while a live
    // lease could still retry and adopt the branch; the per-branch lock and
    // generation checks protect the retry itself.
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM leases WHERE project_id = ?1 AND ticket_id = ?2 \
         AND expires_at > ?3)",
        params![s(effect, "project_id"), s(effect, "ticket_id"), now_utc()],
        |row| row.get(0),
    )
    .map_err(db_err)
}

/// Returns a newer/parallel pending or applied effect that owns the same
/// repository and branch, head, or remote PR number. Stale intents must never
/// close a PR owned by an active retry or a newer generation.
fn external_effect_other_owner(
    conn: &Connection,
    effect: &Value,
    pr_number: Option<i64>,
) -> Result<Option<(String, String)>, OrchestratorError> {
    let project_id = s(effect, "project_id");
    let effect_id = s(effect, "effect_id");
    let repo = s(effect, "github_repo");
    let branch = s(effect, "branch");
    let head_sha = s(effect, "head_sha");
    let number = pr_number.or_else(|| effect.get("pr_number").and_then(Value::as_i64));
    let mut stmt = conn
        .prepare(
            "SELECT * FROM external_effects \
             WHERE project_id = ?1 AND effect_id <> ?2 AND status IN ('pending', 'applied') \
             AND github_repo = ?3 \
             AND (branch = ?4 OR (?5 IS NOT NULL AND pr_number = ?5) \
                  OR (head_sha = ?6 AND head_sha <> '')) \
             ORDER BY created_at DESC, effect_id DESC",
        )
        .map_err(db_err)?;
    let candidates = stmt
        .query_map(
            params![project_id, effect_id, repo, branch, number, head_sha],
            row_to_external_effect,
        )
        .map_err(db_err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db_err)?;
    // An applied effect (or a pending one whose lease fence is still active)
    // owns its PR; a stale intent must never close or supersede it.
    if let Some(owner) = candidates.iter().find(|c| s(c, "status") == "applied") {
        return Ok(Some((
            s(owner, "effect_id").to_string(),
            s(owner, "status").to_string(),
        )));
    }
    for candidate in &candidates {
        if external_effect_fence_active(conn, candidate)? {
            return Ok(Some((
                s(candidate, "effect_id").to_string(),
                s(candidate, "status").to_string(),
            )));
        }
    }
    // Between unfenced pending intents, only a newer retry supersedes the
    // current one. An actively fenced intent is owned by its live attempt and
    // must not be superseded by an older stale row with the same timestamp.
    if external_effect_fence_active(conn, effect)? {
        return Ok(None);
    }
    let current_attempt = effect.get("expected_attempt").and_then(Value::as_i64);
    let current_created = s(effect, "created_at");
    for candidate in &candidates {
        let candidate_attempt = candidate.get("expected_attempt").and_then(Value::as_i64);
        let newer = match (candidate_attempt, current_attempt) {
            (Some(a), Some(b)) if a != b => a > b,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            _ => {
                let candidate_created = s(candidate, "created_at");
                candidate_created > current_created
                    || (candidate_created == current_created
                        && s(candidate, "effect_id") > effect_id)
            }
        };
        if newer {
            return Ok(Some((
                s(candidate, "effect_id").to_string(),
                s(candidate, "status").to_string(),
            )));
        }
    }
    Ok(None)
}

/// Re-reads the effect row and returns it only if it is still pending at the
/// same generation and identity snapshot (project/repo/branch/head/fence).
fn external_effect_fresh_pending(
    conn: &Connection,
    snapshot: &Value,
) -> Result<Option<Value>, OrchestratorError> {
    let fresh = conn
        .query_row(
            "SELECT * FROM external_effects WHERE project_id = ?1 AND effect_id = ?2",
            params![s(snapshot, "project_id"), s(snapshot, "effect_id")],
            row_to_external_effect,
        )
        .optional()
        .map_err(db_err)?;
    let Some(fresh) = fresh else {
        return Ok(None);
    };
    if s(&fresh, "status") != "pending"
        || fresh.get("generation").and_then(Value::as_i64)
            != snapshot.get("generation").and_then(Value::as_i64)
        || s(&fresh, "branch") != s(snapshot, "branch")
        || s(&fresh, "github_repo") != s(snapshot, "github_repo")
        || s(&fresh, "head_sha") != s(snapshot, "head_sha")
        || fresh.get("expected_attempt").and_then(Value::as_i64)
            != snapshot.get("expected_attempt").and_then(Value::as_i64)
        || s(&fresh, "expected_run_id") != s(snapshot, "expected_run_id")
    {
        return Ok(None);
    }
    Ok(Some(fresh))
}

struct ExternalEffectLocalState {
    by_number: Option<(String, Option<i64>, Option<String>)>,
    by_branch: Option<(String, Option<i64>, Option<String>)>,
    fence_active: bool,
    other_owner: Option<(String, String)>,
    any_lease: bool,
    open_conflict: Option<String>,
}

/// Snapshot of local ownership for an effect. `by_number` only adopts an open
/// local PR on the same branch (closed/merged/mismatched rows stay anomalies).
fn inspect_external_effect_local_state(
    conn: &Connection,
    effect: &Value,
    pr_number: Option<i64>,
) -> Result<ExternalEffectLocalState, OrchestratorError> {
    let project_id = s(effect, "project_id");
    let branch = s(effect, "branch");
    let by_number = if let Some(number) = pr_number {
        conn.query_row(
            "SELECT pr_id, github_pr_number, github_pr_url FROM prs \
             WHERE project_id = ?1 AND github_pr_number = ?2 AND branch = ?3 AND status = 'open' \
             ORDER BY pr_id LIMIT 1",
            params![project_id, number, branch],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(db_err)?
    } else {
        None
    };
    let by_branch = conn
        .query_row(
            "SELECT pr_id, github_pr_number, github_pr_url FROM prs \
             WHERE project_id = ?1 AND branch = ?2 AND status = 'open' \
             ORDER BY pr_id LIMIT 1",
            params![project_id, branch],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(db_err)?;
    let open_conflict = conn
        .query_row(
            "SELECT pr_id FROM prs WHERE project_id = ?1 AND status = 'open' \
             AND (branch = ?2 OR (?3 IS NOT NULL AND github_pr_number = ?3)) \
             ORDER BY pr_id LIMIT 1",
            params![project_id, branch, pr_number],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(db_err)?;
    let fence_active = external_effect_fence_active(conn, effect)?;
    let other_owner = external_effect_other_owner(conn, effect, pr_number)?;
    let any_lease = external_effect_any_active_lease(conn, effect)?;
    Ok(ExternalEffectLocalState {
        by_number,
        by_branch,
        fence_active,
        other_owner,
        any_lease,
        open_conflict,
    })
}

fn row_to_lease(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "project_id": row.get::<_, String>("project_id")?,
        "ticket_id": row.get::<_, String>("ticket_id")?,
        "worker_id": row.get::<_, String>("worker_id")?,
        "agent_id": row.get::<_, String>("agent_id")?,
        "attempt": row.get::<_, i64>("attempt")?,
        "durable_task_id": row.get::<_, String>("durable_task_id")?,
        "acquired_at": row.get::<_, String>("acquired_at")?,
        "renewed_at": row.get::<_, String>("renewed_at")?,
        "expires_at": row.get::<_, String>("expires_at")?,
    }))
}

fn row_to_run(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "project_id": row.get::<_, String>("project_id")?,
        "run_id": row.get::<_, String>("run_id")?,
        "ticket_id": row.get::<_, String>("ticket_id")?,
        "role": row.get::<_, String>("role")?,
        "agent_id": row.get::<_, String>("agent_id")?,
        "worker_id": row.get::<_, String>("worker_id")?,
        "attempt": row.get::<_, i64>("attempt")?,
        "durable_task_id": row.get::<_, String>("durable_task_id")?,
        "status": row.get::<_, String>("status")?,
        "started_at": row.get::<_, String>("started_at")?,
        "updated_at": row.get::<_, String>("updated_at")?,
        "finished_at": row.get::<_, Option<String>>("finished_at")?,
    }))
}

fn row_to_approval(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "project_id": row.get::<_, String>("project_id")?,
        "approval_id": row.get::<_, String>("approval_id")?,
        "ticket_id": row.get::<_, String>("ticket_id")?,
        "pr_id": row.get::<_, String>("pr_id")?,
        "head_sha": row.get::<_, String>("head_sha")?,
        "status": row.get::<_, String>("status")?,
        "requested_by": row.get::<_, String>("requested_by")?,
        "requested_at": row.get::<_, String>("requested_at")?,
        "decided_by": row.get::<_, Option<String>>("decided_by")?,
        "decided_at": row.get::<_, Option<String>>("decided_at")?,
        "decision_note": row.get::<_, String>("decision_note")?,
    }))
}

fn row_to_validation(row: &Row<'_>) -> rusqlite::Result<Value> {
    let phases_json: String = row.get("phases_json")?;
    Ok(json!({
        "project_id": row.get::<_, String>("project_id")?,
        "validation_id": row.get::<_, String>("validation_id")?,
        "ticket_id": row.get::<_, String>("ticket_id")?,
        "pr_id": row.get::<_, String>("pr_id")?,
        "head_sha": row.get::<_, String>("head_sha")?,
        "status": row.get::<_, String>("status")?,
        "phases": loads(&phases_json, json!([])),
        "summary": row.get::<_, String>("summary")?,
        "requested_at": row.get::<_, String>("requested_at")?,
        "started_at": row.get::<_, Option<String>>("started_at")?,
        "finished_at": row.get::<_, Option<String>>("finished_at")?,
        "claimed_by": row.get::<_, String>("claimed_by")?,
        "claimed_at": row.get::<_, Option<String>>("claimed_at")?,
    }))
}

fn row_to_artifact(row: &Row<'_>) -> rusqlite::Result<Value> {
    let metadata_json: String = row.get("metadata_json")?;
    Ok(json!({
        "project_id": row.get::<_, String>("project_id")?,
        "artifact_id": row.get::<_, String>("artifact_id")?,
        "ticket_id": row.get::<_, String>("ticket_id")?,
        "pr_id": row.get::<_, String>("pr_id")?,
        "validation_id": row.get::<_, String>("validation_id")?,
        "kind": row.get::<_, String>("kind")?,
        "path": row.get::<_, String>("path")?,
        "mime": row.get::<_, String>("mime")?,
        "metadata": loads(&metadata_json, json!({})),
        "created_at": row.get::<_, String>("created_at")?,
    }))
}

fn row_to_decision(row: &Row<'_>) -> rusqlite::Result<Value> {
    let details_json: String = row.get("details_json")?;
    Ok(json!({
        "project_id": row.get::<_, String>("project_id")?,
        "decision_id": row.get::<_, i64>("decision_id")?,
        "ticket_id": row.get::<_, String>("ticket_id")?,
        "agent_id": row.get::<_, String>("agent_id")?,
        "role": row.get::<_, String>("role")?,
        "stage": row.get::<_, String>("stage")?,
        "model_alias": row.get::<_, String>("model_alias")?,
        "effort": row.get::<_, String>("effort")?,
        "rule_applied": row.get::<_, String>("rule_applied")?,
        "context_policy": row.get::<_, String>("context_policy")?,
        "fallback_alias": row.get::<_, String>("fallback_alias")?,
        "details": loads(&details_json, json!({})),
        "created_at": row.get::<_, String>("created_at")?,
    }))
}

fn rule_error(err: rule_engine::RuleError) -> OrchestratorError {
    let status = if err.code == "model_unavailable" {
        503
    } else {
        400
    };
    OrchestratorError::new(&err.code, err.message, status)
}

fn project_model_override(
    project: &Value,
    role: &str,
) -> Result<Option<ManualOverride>, OrchestratorError> {
    let normalized = role.trim().to_ascii_lowercase();
    let policy_role = match normalized.as_str() {
        "planner" | "brainstormer" => "pm",
        other => other,
    };
    let Some(overrides) = project
        .get("model_policy")
        .and_then(|v| v.get("overrides"))
        .and_then(Value::as_object)
    else {
        return Ok(None);
    };
    let Some(override_value) = overrides.get(policy_role) else {
        return Ok(None);
    };
    if override_value.is_null() {
        return Ok(None);
    }
    let alias = override_value
        .get("alias")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if alias.is_empty() {
        return Ok(None);
    }
    let effort = override_value
        .get("effort")
        .and_then(Value::as_str)
        .map(|v| v.trim())
        .filter(|v| !v.is_empty());
    let spec = match effort {
        Some(effort) => format!("{alias}:{effort}"),
        None => alias.to_string(),
    };
    let ignore_budget = override_value
        .get("ignore_budget")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    rule_engine::parse_manual_override(&spec, "project_policy", ignore_budget)
        .map(Some)
        .map_err(rule_error)
}

fn diff_stats(diff: &str) -> (u64, u64) {
    let mut lines: u64 = 0;
    let mut files: u64 = 0;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            files += 1;
        } else if (line.starts_with('+') && !line.starts_with("+++"))
            || (line.starts_with('-') && !line.starts_with("---"))
        {
            lines += 1;
        }
    }
    if files == 0 {
        files = diff
            .lines()
            .filter(|line| line.starts_with("+++ ") && *line != "+++ /dev/null")
            .count() as u64;
    }
    (lines, files)
}

fn push_area(areas: &mut Vec<String>, area: &str) {
    if !area.is_empty() && !areas.iter().any(|existing| existing == area) {
        areas.push(area.to_string());
    }
}

fn derive_areas(target_files: &[String]) -> Vec<String> {
    let mut areas: Vec<String> = Vec::new();
    for raw in target_files {
        let path = raw.trim().trim_start_matches("./").to_ascii_lowercase();
        if path.is_empty() {
            continue;
        }
        let normalized = path.replace('.', "-");
        if let Some(first) = normalized.split('/').next() {
            if !first.is_empty() && first != ".." && !first.contains('\\') {
                push_area(&mut areas, first);
            }
        }
        if path.contains("protocol")
            || path.contains("packet")
            || path.contains("network")
            || path.contains("socket")
        {
            push_area(&mut areas, "protocol");
        }
        if path.contains("schema")
            || path.contains("database")
            || path.ends_with(".sql")
            || path.contains("/db")
        {
            push_area(&mut areas, "database");
        }
        if path.contains("auth") || path.contains("secret") || path.contains("token") {
            push_area(&mut areas, "auth");
        }
        if path.contains("client")
            || path.contains("sprite")
            || path.contains("render")
            || path.contains("interface")
            || path.contains("/ui")
        {
            push_area(&mut areas, "client");
        }
        if path.contains("server") || path.starts_with("src/") {
            push_area(&mut areas, "server");
        }
        if path.contains(".github")
            || path.contains("/ci")
            || path.ends_with(".yml")
            || path.ends_with(".yaml")
        {
            push_area(&mut areas, "ci");
        }
    }
    areas.sort();
    areas.dedup();
    areas.truncate(20);
    areas
}

fn ticket_text_visual(ticket: &Value) -> bool {
    let mut text = String::new();
    for key in ["title", "description", "type"] {
        if let Some(value) = ticket.get(key).and_then(Value::as_str) {
            text.push(' ');
            text.push_str(value);
        }
    }
    for key in ["acceptance_criteria", "target_files"] {
        if let Some(items) = ticket.get(key).and_then(Value::as_array) {
            for item in items {
                if let Some(value) = item.as_str() {
                    text.push(' ');
                    text.push_str(value);
                }
            }
        }
    }
    let lower = text.to_ascii_lowercase();
    [
        "visual",
        "screenshot",
        "scrot",
        "xvfb",
        "render",
        "sprite",
        "interface",
        "screen",
        "pixel",
        "print",
    ]
    .iter()
    .any(|keyword| lower.contains(keyword))
}

fn ticket_visual_signals(
    conn: &Connection,
    project_id: &str,
    ticket_id: &str,
    ticket: &Value,
) -> Result<bool, OrchestratorError> {
    if ticket_text_visual(ticket) {
        return Ok(true);
    }
    if ticket_id.is_empty() {
        return Ok(false);
    }
    let validation_visual: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM validations WHERE project_id = ?1 AND ticket_id = ?2 \
             AND (LOWER(phases_json) LIKE '%visual%' OR LOWER(summary) LIKE '%visual%')",
            params![project_id, ticket_id],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    if validation_visual > 0 {
        return Ok(true);
    }
    let artifact_visual: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM artifacts WHERE project_id = ?1 AND ticket_id = ?2 \
             AND (LOWER(kind) IN ('print','screenshot','visual') OR LOWER(mime) LIKE 'image/%')",
            params![project_id, ticket_id],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    Ok(artifact_visual > 0)
}

fn count_ticket_failures(
    conn: &Connection,
    project_id: &str,
    ticket_id: &str,
) -> Result<u32, OrchestratorError> {
    if ticket_id.is_empty() {
        return Ok(0);
    }
    let review_failures: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM reviews r JOIN prs p \
             ON p.project_id = r.project_id AND p.pr_id = r.pr_id \
             WHERE r.project_id = ?1 AND p.ticket_id = ?2 AND r.decision = 'request_changes'",
            params![project_id, ticket_id],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    let validation_failures: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM validations WHERE project_id = ?1 AND ticket_id = ?2 AND status = 'fail'",
            params![project_id, ticket_id],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    Ok(review_failures.saturating_add(validation_failures).max(0) as u32)
}

fn latest_pr_for_ticket(
    conn: &Connection,
    project_id: &str,
    ticket_id: &str,
) -> Result<Option<Value>, OrchestratorError> {
    if ticket_id.is_empty() {
        return Ok(None);
    }
    let latest: Option<String> = conn
        .query_row(
            "SELECT pr_id FROM prs WHERE project_id = ?1 AND ticket_id = ?2 \
             ORDER BY created_at DESC, pr_id DESC LIMIT 1",
            params![project_id, ticket_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    match latest {
        Some(pr_id) => conn
            .query_row(
                "SELECT * FROM prs WHERE project_id = ?1 AND pr_id = ?2",
                params![project_id, pr_id],
                row_to_pr,
            )
            .optional()
            .map_err(db_err),
        None => Ok(None),
    }
}

/// Control plane git command always with an isolated environment and
/// neutral global/system config: never reads HOME/config from worker-writable
/// directories; only the trusted repo local config (cache/fixture) is applied,
/// plus `safe.directory=*` via environment. Diffs use `--no-ext-diff
/// --no-textconv --no-color` in callers.
fn safe_git_command(repo_path: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_path).args(args);
    cmd.env_clear();
    cmd.env(
        "PATH",
        std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into()),
    );
    cmd.env("HOME", "/nonexistent");
    cmd.env("XDG_CONFIG_HOME", "/nonexistent");
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd.env("GIT_CONFIG_SYSTEM", "/dev/null");
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    cmd.env("GIT_CONFIG_COUNT", "1");
    cmd.env("GIT_CONFIG_KEY_0", "safe.directory");
    cmd.env("GIT_CONFIG_VALUE_0", "*");
    cmd
}

fn git_output(repo_path: &str, args: &[&str]) -> String {
    let mut cmd = safe_git_command(repo_path, args);
    match cmd.output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        _ => String::new(),
    }
}

fn git_diff(repo_path: &str, base: &str, head: &str) -> String {
    git_output(
        repo_path,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            &format!("{base}...{head}"),
        ],
    )
}

/// Detects a real merge conflict of the branch against the current base using
/// `git merge-tree --write-tree` in the trusted repo (cache/fixture).
fn detect_merge_conflict(repo_path: &str, base_branch: &str, head_sha: &str) -> bool {
    let base_ref = format!("refs/heads/{base_branch}");
    let mut cmd = safe_git_command(
        repo_path,
        &["merge-tree", "--write-tree", &base_ref, head_sha],
    );
    match cmd.output() {
        Ok(out) => out.status.code() != Some(0),
        Err(_) => true,
    }
}

fn git_run(repo_path: &str, args: &[&str]) -> (bool, String) {
    let mut cmd = safe_git_command(repo_path, args);
    match cmd.output() {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if !err.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&err);
            }
            (out.status.success(), text.chars().take(4000).collect())
        }
        Err(err) => (false, format!("failed to execute git: {err}")),
    }
}

fn github_api_err(err: GitHubAppError) -> OrchestratorError {
    OrchestratorError::new("github_error", err.to_string(), 502)
}

type GitHubAppError = github::GitHubError;

fn github_config_err(err: GitHubAppError) -> OrchestratorError {
    OrchestratorError::new("github_config", err.to_string(), 500)
}

fn normalized_project_repo(raw: &str) -> Result<String, OrchestratorError> {
    if raw.trim().is_empty() {
        return Ok(String::new());
    }
    github::validate_repo(raw).map_err(|_| {
        OrchestratorError::new(
            "validation_error",
            "invalid github_repo (use owner/repo)",
            400,
        )
    })
}

// Recheck inside the transaction that stores a link after GitHub I/O.
fn ensure_link_repo(project: &Value, expected: &str) -> Result<(), OrchestratorError> {
    if !normalized_project_repo(s(project, "github_repo"))?.eq_ignore_ascii_case(expected) {
        return Err(OrchestratorError::new(
            "invalid_state",
            "project repository changed during GitHub synchronization",
            409,
        ));
    }
    Ok(())
}

fn workspace_err(err: crate::workspace::WorkspaceError) -> OrchestratorError {
    OrchestratorError::new("workspace_error", format!("workspace git: {err}"), 500)
}

fn is_hex_sha(value: &str) -> bool {
    value.len() == 40 && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn truncate_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

fn github_pr_body(description: &str, ticket_id: &str, head_sha: &str) -> String {
    format!(
        "{description}\n\n---\nTicket: `{ticket_id}`\nHead: `{head_sha}`\nPR managed by the orchestrator (app-agentic-heaven-bot); approval and merge are controlled by the control plane."
    )
}

pub struct OrchestratorService {
    pub db: Database,
}

impl OrchestratorService {
    pub fn new(db_path: &str) -> Result<Self, OrchestratorError> {
        Ok(Self {
            db: Database::new(db_path)?,
        })
    }

    fn workspace_root(&self) -> Option<PathBuf> {
        std::env::var("ORCHESTRATOR_WORKSPACE_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    }

    fn github_app_optional(&self) -> Result<Option<GitHubApp>, OrchestratorError> {
        GitHubApp::from_env_optional().map_err(github_config_err)
    }

    /// The CLI may confirm the project's repository, but cannot override it.
    pub fn github_repo_for_sync(
        &self,
        project_id: &str,
        requested: &str,
    ) -> Result<String, OrchestratorError> {
        let project = self.db.with_conn(|conn| self.project(conn, project_id))?;
        if s(&project, "status") != "active" {
            return Err(OrchestratorError::new(
                "invalid_state",
                "project is not active",
                409,
            ));
        }
        let repo = normalized_project_repo(s(&project, "github_repo"))?;
        if repo.is_empty() || !repo.eq_ignore_ascii_case(&normalized_project_repo(requested)?) {
            return Err(OrchestratorError::new(
                "forbidden",
                "--github-repo must match the project's configured github_repo",
                403,
            ));
        }
        Ok(repo)
    }

    /// Resolves the project's GitHub context. A project without `github_repo` is
    /// local-only (`Ok(None)`); with `github_repo`, requires valid App
    /// credentials (fails closed instead of silently publishing local only).
    fn project_github_context(
        &self,
        project_id: &str,
    ) -> Result<Option<(String, GitHubApp)>, OrchestratorError> {
        let project = self.db.with_conn(|conn| self.project(conn, project_id))?;
        let repo = normalized_project_repo(s(&project, "github_repo"))?;
        if repo.is_empty() {
            return Ok(None);
        }
        let app = self.github_app_optional()?.ok_or_else(|| {
            OrchestratorError::new(
                "github_not_configured",
                "project has github_repo configured but the GitHub App is not configured (GITHUB_APP_ID/GITHUB_APP_INSTALLATION_ID/GITHUB_APP_PRIVATE_KEY[_B64])",
                503,
            )
        })?;
        Ok(Some((repo, app)))
    }

    // ------------------------------------------------- models / rule engine
    fn model_proxy_status_url() -> Option<String> {
        if let Ok(value) = std::env::var("MODEL_PROXY_ADMIN_URL") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        let base = std::env::var("MODEL_PROXY_URL")
            .ok()?
            .trim()
            .trim_end_matches('/')
            .to_string();
        if base.is_empty() {
            return None;
        }
        let base = base
            .strip_suffix("/v1")
            .unwrap_or(&base)
            .trim_end_matches('/');
        Some(format!("{base}/admin/status"))
    }

    /// Queries the model-proxy `/admin/status` (best-effort). `None` means
    /// the proxy is not configured or did not respond; the engine then proceeds
    /// with deterministic rules only. When the snapshot is obtained, the
    /// engine respects budget and alias availability (fails closed if
    /// no alias is available).
    fn model_proxy_availability(&self, project_id: &str) -> (Option<Availability>, Value) {
        let Some(url) = Self::model_proxy_status_url() else {
            return (None, json!({"configured": false, "checked": false}));
        };
        let token = std::env::var("MODEL_PROXY_ADMIN_TOKEN")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let timeout_ms = std::env::var("ORCHESTRATOR_MODEL_PROXY_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(1500);
        let client = match reqwest::blocking::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .build()
        {
            Ok(client) => client,
            Err(err) => {
                return (
                    None,
                    json!({"configured": true, "checked": false, "error": format!("client: {err}")}),
                );
            }
        };
        let mut request = client
            .get(&url)
            .header("accept", "application/json")
            .header("x-model-project", project_id);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = match request.send() {
            Ok(response) => response,
            Err(err) => {
                return (
                    None,
                    json!({"configured": true, "checked": false, "error": format!("request: {err}")}),
                );
            }
        };
        let status_code = response.status();
        if !status_code.is_success() {
            return (
                None,
                json!({"configured": true, "checked": false, "error": format!("HTTP {}", status_code.as_u16())}),
            );
        }
        let body: Value = match response.json() {
            Ok(body) => body,
            Err(err) => {
                return (
                    None,
                    json!({"configured": true, "checked": false, "error": format!("json: {err}")}),
                );
            }
        };
        let Some(aliases_obj) = body.get("aliases").and_then(Value::as_object) else {
            return (
                None,
                json!({"configured": true, "checked": false, "error": "response without aliases map"}),
            );
        };
        let mut aliases = BTreeMap::new();
        for (name, value) in aliases_obj {
            let available = value
                .get("available")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            aliases.insert(name.clone(), available);
        }
        let budget_exhausted = body
            .pointer("/budget/exhausted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let budget_alias = body
            .pointer("/budget/alias")
            .and_then(Value::as_str)
            .map(|v| v.to_string())
            .filter(|v| !v.is_empty());
        let unavailable: Vec<String> = aliases
            .iter()
            .filter(|(_, available)| !**available)
            .map(|(name, _)| name.clone())
            .collect();
        let meta = json!({
            "configured": true,
            "checked": true,
            "unavailable_aliases": unavailable,
            "budget_exhausted": budget_exhausted,
            "budget_alias": budget_alias,
        });
        (
            Some(Availability {
                aliases,
                budget_exhausted,
                budget_alias,
            }),
            meta,
        )
    }

    fn insert_model_decision(
        &self,
        conn: &Connection,
        project_id: &str,
        ticket_id: &str,
        agent_id: &str,
        role: &str,
        stage: &str,
        decision: &RuleDecision,
        availability_meta: &Value,
    ) -> Result<Value, OrchestratorError> {
        let decision_id = self.next_int(conn, "decisions", "decision_id", project_id)?;
        let now = now_utc();
        let mut details = decision.details.clone();
        if let Some(obj) = details.as_object_mut() {
            obj.insert("proxy".to_string(), availability_meta.clone());
        }
        conn.execute(
            "INSERT INTO decisions(project_id, decision_id, ticket_id, agent_id, role, stage, model_alias, effort, rule_applied, context_policy, fallback_alias, details_json, created_at) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                project_id,
                decision_id,
                ticket_id,
                agent_id,
                role,
                stage,
                decision.model_alias,
                decision.effort,
                decision.rule_applied,
                decision.context_policy,
                decision.fallback_alias,
                dumps(&details),
                now
            ],
        )
        .map_err(db_err)?;
        self.audit(
            conn,
            project_id,
            agent_id,
            "select_model",
            Some(&decision_id.to_string()),
            &json!({
                "ticket_id": ticket_id,
                "role": role,
                "stage": stage,
                "model_alias": decision.model_alias,
                "effort": decision.effort,
                "rule_applied": decision.rule_applied,
            }),
        )?;
        conn.query_row(
            "SELECT * FROM decisions WHERE project_id = ?1 AND decision_id = ?2",
            params![project_id, decision_id],
            row_to_decision,
        )
        .map_err(db_err)
    }

    fn workspace_manager(&self) -> Result<Option<WorkspaceManager>, OrchestratorError> {
        match self.workspace_root() {
            Some(root) => WorkspaceManager::new(&root.to_string_lossy())
                .map(Some)
                .map_err(workspace_err),
            None => Ok(None),
        }
    }

    fn agent_workspace(&self, agent: &str) -> Result<Option<WorkspaceManager>, OrchestratorError> {
        let wm = self.workspace_manager()?;
        match (wm, std::env::var_os("ORCHESTRATOR_INBOXES")) {
            (Some(wm), Some(base)) => wm
                .with_inbox(Path::new(&base), agent)
                .map(Some)
                .map_err(workspace_err),
            (wm, _) => Ok(wm),
        }
    }

    /// Builds an HTTPS URL + temporary installation token header. The token only
    /// lives in process memory and in the child git environment (via
    /// `http.<scope>.extraheader`), never in a URL/remote/persisted config.
    fn github_remote(
        &self,
        app: &GitHubApp,
        repo: &str,
    ) -> Result<(String, RemoteAuth), OrchestratorError> {
        let url = app.clone_url(repo).map_err(github_api_err)?;
        let token = app
            .installation_token_for_repo(repo)
            .map_err(github_api_err)?;
        let header = github::git_authorization_header(&token);
        let auth = RemoteAuth::for_url(&url, header).ok_or_else(|| {
            OrchestratorError::new("github_error", "invalid GitHub clone URL", 500)
        })?;
        Ok((url, auth))
    }

    /// Imports the branch from the worker checkout into the control plane cache
    /// (if needed) and publishes it to GitHub App via RemoteAuth.
    fn push_branch_to_github(
        &self,
        author: &str,
        app: &GitHubApp,
        repo: &str,
        project_id: &str,
        branch: &str,
        base_branch: &str,
        raw_repo_path: &str,
    ) -> Result<Value, OrchestratorError> {
        let (url, auth) = self.github_remote(app, repo)?;
        let wm = self.workspace_manager()?.ok_or_else(|| {
            OrchestratorError::new(
                "workspace_not_configured",
                "ORCHESTRATOR_WORKSPACE_ROOT missing; required for push to GitHub",
                500,
            )
        })?;
        let cache = wm.repo_cache_path(project_id).map_err(workspace_err)?;
        if !cache.join(".git").is_dir() {
            wm.sync_remote_pull(project_id, &url, base_branch, Some(&auth))
                .map_err(workspace_err)?;
        }
        match self.resolve_agent_branch(raw_repo_path, project_id, branch, author)? {
            Some((path, _sha)) => {
                if Path::new(&path) != cache.as_path() {
                    return Err(OrchestratorError::new(
                        "internal_error",
                        "branch resolved outside the trusted control plane cache",
                        500,
                    ));
                }
            }
            None => {
                return Err(OrchestratorError::new(
                    "branch_not_found",
                    format!("branch {branch} not found for push to GitHub"),
                    404,
                ))
            }
        }
        wm.push_branch_to_remote(project_id, branch, &url, Some(&auth))
            .map_err(workspace_err)
    }

    fn pull_base_from_github(
        &self,
        app: &GitHubApp,
        repo: &str,
        project_id: &str,
        base_branch: &str,
    ) -> Result<Value, OrchestratorError> {
        let (url, auth) = self.github_remote(app, repo)?;
        let wm = self.workspace_manager()?.ok_or_else(|| {
            OrchestratorError::new(
                "workspace_not_configured",
                "ORCHESTRATOR_WORKSPACE_ROOT missing; required for sync with GitHub",
                500,
            )
        })?;
        wm.sync_remote_pull(project_id, &url, base_branch, Some(&auth))
            .map_err(workspace_err)
    }

    fn fetch_branch_from_github(
        &self,
        app: &GitHubApp,
        repo: &str,
        project_id: &str,
        branch: &str,
        base_branch: &str,
    ) -> Result<String, OrchestratorError> {
        let (url, auth) = self.github_remote(app, repo)?;
        let wm = self.workspace_manager()?.ok_or_else(|| {
            OrchestratorError::new(
                "workspace_not_configured",
                "ORCHESTRATOR_WORKSPACE_ROOT missing; required for sync with GitHub",
                500,
            )
        })?;
        let cache = wm.repo_cache_path(project_id).map_err(workspace_err)?;
        if !cache.join(".git").is_dir() {
            wm.sync_remote_pull(project_id, &url, base_branch, Some(&auth))
                .map_err(workspace_err)?;
        }
        wm.fetch_remote_branch(project_id, branch, &url, Some(&auth))
            .map_err(workspace_err)
    }

    /// Branch diff and conflict in the control plane cache (used after
    /// importing/pulling the branch from GitHub or from the worker).
    fn cache_diff_state(&self, project_id: &str, base: &str, head: &str) -> (String, bool) {
        if let Ok(Some(wm)) = self.workspace_manager() {
            if let Ok(cache) = wm.repo_cache_path(project_id) {
                if cache.join(".git").is_dir() {
                    let cache_s = cache.to_string_lossy().to_string();
                    let diff = git_diff(&cache_s, base, head);
                    let conflict = detect_merge_conflict(&cache_s, base, head);
                    return (diff, conflict);
                }
            }
        }
        (String::new(), false)
    }

    /// Creates/updates the `orchestrator/ci` check run on GitHub. Best-effort: local
    /// CI remains the gate; write failures become audit entries.
    fn github_ci_check(
        &self,
        project_id: &str,
        ci_id: &str,
        finish: Option<(&str, &str)>,
        preloaded: Option<&(String, GitHubApp)>,
    ) -> Value {
        let prepared = self.db.with_conn(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let ci = conn
                .query_row(
                    "SELECT pr_id, head_sha, github_check_run_id FROM ci_runs                      WHERE project_id = ?1 AND ci_id = ?2",
                    params![project_id, ci_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<i64>>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(db_err)?;
            let Some((pr_id, head_sha, check_id)) = ci else {
                return Ok(None);
            };
            let pr = conn
                .query_row(
                    "SELECT github_pr_number FROM prs WHERE project_id = ?1 AND pr_id = ?2",
                    params![project_id, pr_id],
                    |r| r.get::<_, Option<i64>>(0),
                )
                .optional()
                .map_err(db_err)?
                .flatten();
            if pr.unwrap_or(0) <= 0 {
                return Ok(None);
            }
            let project = self.project(conn, project_id)?;
            let repo = project["github_repo"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_string();
            if repo.is_empty() {
                return Ok(None);
            }
            Ok(Some((repo, head_sha, check_id)))
        });
        let (repo_raw, head_sha, check_id) = match prepared {
            Ok(Some(value)) => value,
            Ok(None) => return json!({"status": "skipped", "reason": "pr_sem_github"}),
            Err(err) => return json!({"status": "failed", "error": err.message}),
        };
        if !is_hex_sha(&head_sha) {
            return json!({"status": "skipped", "reason": "head_sha_invalido"});
        }
        let repo = match github::validate_repo(&repo_raw) {
            Ok(repo) => repo,
            Err(err) => return json!({"status": "failed", "error": err.to_string()}),
        };
        let owned_app;
        let app: &GitHubApp = match preloaded {
            Some((preloaded_repo, app)) if preloaded_repo == &repo => app,
            _ => match self.github_app_optional() {
                Ok(Some(app)) => {
                    owned_app = app;
                    &owned_app
                }
                Ok(None) => {
                    return json!({"status": "skipped", "reason": "github_app_not_configured"})
                }
                Err(err) => return json!({"status": "failed", "error": err.message}),
            },
        };
        let outcome = match finish {
            None => app.create_check_run(
                &repo,
                "orchestrator/ci",
                &head_sha,
                "in_progress",
                None,
                None,
                Some("CI running"),
                Some("Local CI running in the orchestrator."),
            ),
            Some((status, logs)) => {
                let conclusion = if status == "pass" {
                    "success"
                } else {
                    "failure"
                };
                let title = if status == "pass" {
                    "CI passed"
                } else {
                    "CI failed"
                };
                let summary = truncate_chars(logs, 60000);
                if let Some(id) = check_id {
                    app.update_check_run(
                        &repo,
                        id as u64,
                        "completed",
                        Some(conclusion),
                        Some(title),
                        Some(&summary),
                    )
                } else {
                    app.create_check_run(
                        &repo,
                        "orchestrator/ci",
                        &head_sha,
                        "completed",
                        Some(conclusion),
                        None,
                        Some(title),
                        Some(&summary),
                    )
                }
            }
        };
        match outcome {
            Ok(value) => {
                let check_id = value.get("id").and_then(Value::as_i64);
                if let Some(id) = check_id {
                    let _ = self.db.with_tx(|conn| {
                        Self::ensure_project_active_conn(conn, project_id)?;
                        conn.execute(
                            "UPDATE ci_runs SET github_check_run_id = ?1 WHERE project_id = ?2 AND ci_id = ?3",
                            params![id, project_id, ci_id],
                        )
                        .map_err(db_err)?;
                        self.audit(
                            conn,
                            project_id,
                            "orchestrator",
                            if finish.is_some() {
                                "github_check_sync"
                            } else {
                                "github_check_start"
                            },
                            Some(ci_id),
                            &json!({"check_run_id": id, "head_sha": head_sha}),
                        )?;
                        Ok(())
                    });
                }
                json!({"status": "synced", "check_run_id": check_id, "head_sha": head_sha})
            }
            Err(err) => {
                let message = err.to_string();
                let _ = self.db.with_tx(|conn| {
                    Self::ensure_project_active_conn(conn, project_id)?;
                    self.audit(
                        conn,
                        project_id,
                        "orchestrator",
                        "github_check_sync_failed",
                        Some(ci_id),
                        &json!({"error": message}),
                    )?;
                    Ok(())
                });
                json!({"status": "failed", "error": message})
            }
        }
    }

    /// Mirrors the local review as a comment on the GitHub PR (best-effort;
    /// the local review is the gate and does not depend on GitHub being up).
    fn github_mirror_review(
        &self,
        project_id: &str,
        pr_id: &str,
        decision: &str,
        comments: &Value,
        reviewer_id: &str,
    ) -> Value {
        let prepared = self.db.with_conn(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let project = self.project(conn, project_id)?;
            let pr = self.pr(conn, project_id, pr_id)?;
            let repo = project["github_repo"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_string();
            let number = pr["github_pr_number"].as_i64().unwrap_or(0);
            let head_sha = pr["head_sha"].as_str().unwrap_or("").to_string();
            Ok((repo, number, head_sha))
        });
        let (repo_raw, number, head_sha) = match prepared {
            Ok(value) => value,
            Err(err) => return json!({"status": "failed", "error": err.message}),
        };
        if repo_raw.is_empty() || number <= 0 {
            return json!({"status": "skipped", "reason": "pr_sem_github"});
        }
        let repo = match github::validate_repo(&repo_raw) {
            Ok(repo) => repo,
            Err(err) => return json!({"status": "failed", "error": err.to_string()}),
        };
        let app = match self.github_app_optional() {
            Ok(Some(app)) => app,
            Ok(None) => return json!({"status": "skipped", "reason": "github_app_not_configured"}),
            Err(err) => return json!({"status": "failed", "error": err.message}),
        };
        let comments_text = truncate_chars(&dumps(comments), 30000);
        let body = format!(
            "Independent review (`{reviewer_id}`): **{decision}** for head `{head_sha}`.\n\nComments (JSON):\n```json\n{comments_text}\n```"
        );
        match app.post_comment(&repo, number as u64, &body) {
            Ok(value) => json!({
                "status": "synced",
                "comment_id": value.get("id").and_then(Value::as_i64),
                "github_pr_number": number,
            }),
            Err(err) => {
                let message = err.to_string();
                let _ = self.db.with_tx(|conn| {
                    Self::ensure_project_active_conn(conn, project_id)?;
                    self.audit(
                        conn,
                        project_id,
                        "orchestrator",
                        "github_review_sync_failed",
                        Some(pr_id),
                        &json!({"error": message}),
                    )?;
                    Ok(())
                });
                json!({"status": "failed", "error": message})
            }
        }
    }

    /// The long-running MCP service uses the `repos/<project>` git cache when
    /// it exists in the control plane volume (source of truth for
    /// git/PM/merge/CI). Without cache (tests/units), uses the informed repo_path.
    pub fn effective_repo_path(&self, project_id: &str, repo_path: &str) -> String {
        if let Some(root) = self.workspace_root() {
            let cache = root.join("repos").join(project_id);
            if cache.join(".git").is_dir() {
                return cache.to_string_lossy().to_string();
            }
        }
        repo_path.to_string()
    }

    /// Resolves the branch only in a trusted control plane repo: when the
    /// workspace is configured, imports the bundle exported by the worker
    /// (`incoming/<project>/<branch>.bundle`) into the root-owned cache and uses
    /// exclusively the cache; never runs git in agent-writable worktrees.
    /// Without workspace (tests/units), uses repo_path as a trusted fixture.
    /// Returns (path, head_sha), or Err if the bundle is invalid.
    pub fn resolve_branch(
        &self,
        repo_path: &str,
        project_id: &str,
        branch: &str,
    ) -> Result<Option<(String, String)>, OrchestratorError> {
        self.resolve_agent_branch(repo_path, project_id, branch, "")
    }

    fn resolve_agent_branch(
        &self,
        repo_path: &str,
        project_id: &str,
        branch: &str,
        author: &str,
    ) -> Result<Option<(String, String)>, OrchestratorError> {
        if branch.is_empty() || branch.contains("..") {
            return Ok(None);
        }
        let effective = if let Some(root) = self.workspace_root() {
            let cache = root.join("repos").join(project_id);
            if !cache.join(".git").is_dir() {
                return Ok(None);
            }
            // Administration and PRs from removed authors can use local refs.
            // If an inbox exists, always update before checking the approved SHA.
            let cache_only = match std::env::var_os("ORCHESTRATOR_INBOXES") {
                Some(base) => {
                    author.is_empty()
                        || !WorkspaceManager::has_inbox(Path::new(&base), author)
                            .map_err(workspace_err)?
                }
                None => false,
            };
            if cache_only {
                let sha = git_output(
                    &cache.to_string_lossy(),
                    &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
                );
                if sha.is_empty() {
                    return Err(OrchestratorError::new(
                        "branch_not_found",
                        "branch missing in cache and author without delivery volume",
                        404,
                    ));
                }
                return Ok(Some((cache.to_string_lossy().into_owned(), sha)));
            }
            if let Some(wm) = self.agent_workspace(author)? {
                wm.import_worker_bundle(project_id, branch)
                    .map_err(workspace_err)?;
            }
            cache.to_string_lossy().to_string()
        } else {
            repo_path.to_string()
        };
        if !Path::new(&effective).is_dir() {
            return Ok(None);
        }
        let sha = git_output(
            &effective,
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
        );
        let sha = if !sha.is_empty() {
            sha
        } else {
            git_output(&effective, &["rev-parse", "--verify", branch])
        };
        if sha.is_empty() {
            return Ok(None);
        }
        Ok(Some((effective, sha)))
    }

    fn check(&self, name: &str, args: &Value) -> Result<(), OrchestratorError> {
        match validate_tool(name, args) {
            Ok(true) => Ok(()),
            Ok(false) => Err(OrchestratorError::new(
                "unknown_tool",
                format!("tool not allowed for agents: {name}"),
                404,
            )),
            Err(ValidationError(msg)) => Err(OrchestratorError::new("validation_error", msg, 400)),
        }
    }

    // ------------------------------------------------------------------ auth
    pub fn issue_admin_token(&self) -> Result<String, OrchestratorError> {
        let token = format!("adm_{}", random_hex(32));
        let digest = token_hash(&token);
        self.db.with_tx(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO admins(token_hash, created_at) VALUES(?1, ?2)",
                params![digest, now_utc()],
            )
            .map_err(db_err)?;
            Ok(())
        })?;
        Ok(token)
    }

    /// Issues (or rotates) the workspace operator token. This credential is
    /// limited to project lifecycle and owner-scoped domain tools via the
    /// closed `workspace_operator` role surface; it is never an admin token.
    pub fn issue_workspace_operator_token(
        &self,
        operator_id: &str,
    ) -> Result<(String, Value), OrchestratorError> {
        if operator_id.is_empty()
            || operator_id.len() > 63
            || !operator_id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            || !(operator_id.as_bytes()[0].is_ascii_lowercase()
                || operator_id.as_bytes()[0].is_ascii_digit())
        {
            return Err(OrchestratorError::new(
                "validation_error",
                "invalid operator_id (use ^[a-z0-9][a-z0-9-]{0,62}$)",
                400,
            ));
        }
        let token = format!("wop_{}", random_hex(32));
        let digest = token_hash(&token);
        let now = now_utc();
        let rotated = self.db.with_tx(|conn| {
            let existing: Option<String> = conn
                .query_row(
                    "SELECT status FROM workspace_operators WHERE operator_id = ?1",
                    params![operator_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            let rotated = existing.is_some();
            if rotated {
                conn.execute(
                    "UPDATE workspace_operators SET token_hash = ?1, status = 'active', revoked_at = NULL WHERE operator_id = ?2",
                    params![digest, operator_id],
                )
                .map_err(db_err)?;
            } else {
                conn.execute(
                    "INSERT INTO workspace_operators(operator_id, token_hash, status, created_at, revoked_at) VALUES(?1, ?2, 'active', ?3, NULL)",
                    params![operator_id, digest, now],
                )
                .map_err(db_err)?;
            }
            self.workspace_audit(
                conn,
                operator_id,
                if rotated {
                    "rotate_workspace_operator_token"
                } else {
                    "issue_workspace_operator_token"
                },
                Some(operator_id),
                &json!({"rotated": rotated}),
            )?;
            Ok(rotated)
        })?;
        Ok((
            token,
            json!({
                "operator_id": operator_id,
                "status": "active",
                "rotated": rotated,
            }),
        ))
    }

    pub fn revoke_workspace_operator_token(
        &self,
        operator_id: &str,
    ) -> Result<Value, OrchestratorError> {
        let now = now_utc();
        self.db.with_tx(|conn| {
            let exists: Option<String> = conn
                .query_row(
                    "SELECT status FROM workspace_operators WHERE operator_id = ?1",
                    params![operator_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            let Some(status) = exists else {
                return Err(OrchestratorError::new(
                    "not_found",
                    format!("workspace operator not found: {operator_id}"),
                    404,
                ));
            };
            if status != "revoked" {
                conn.execute(
                    "UPDATE workspace_operators SET status = 'revoked', revoked_at = ?1 WHERE operator_id = ?2",
                    params![now, operator_id],
                )
                .map_err(db_err)?;
                self.workspace_audit(
                    conn,
                    operator_id,
                    "revoke_workspace_operator_token",
                    Some(operator_id),
                    &json!({}),
                )?;
            }
            Ok(json!({
                "operator_id": operator_id,
                "status": "revoked",
                "already_revoked": status == "revoked",
            }))
        })
    }

    fn workspace_audit(
        &self,
        conn: &Connection,
        operator_id: &str,
        action: &str,
        resource_id: Option<&str>,
        details: &Value,
    ) -> Result<(), OrchestratorError> {
        conn.execute(
            "INSERT INTO workspace_audit_log(operator_id, action, resource_id, details_json, created_at) VALUES(?1, ?2, ?3, ?4, ?5)",
            params![operator_id, action, resource_id, dumps(details), now_utc()],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn issue_worker_token(
        &self,
        project_id: &str,
        worker_id: &str,
        agent_id: &str,
        role: &str,
        worktree_path: &str,
    ) -> Result<String, OrchestratorError> {
        if !matches!(role, "worker" | "reviewer" | "pm" | "validator" | "owner") {
            return Err(OrchestratorError::new(
                "validation_error",
                "invalid role",
                400,
            ));
        }
        let token = format!("wrk_{project_id}_{}", random_hex(32));
        let digest = token_hash(&token);
        self.db.with_tx(|conn| {
            let project = self.project(conn, project_id)?;
            if project["status"].as_str() != Some("active") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "cannot issue tokens for an archived project",
                    409,
                ));
            }
            conn.execute(
                "INSERT INTO workers(project_id, worker_id, agent_id, token_hash, role, worktree_path, status, created_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, 'active', ?7) \
                 ON CONFLICT(project_id, worker_id) DO UPDATE SET \
                   agent_id = excluded.agent_id, \
                   token_hash = excluded.token_hash, \
                   role = excluded.role, \
                   worktree_path = excluded.worktree_path, \
                   status = 'active'",
                params![
                    project_id,
                    worker_id,
                    agent_id,
                    digest,
                    role,
                    worktree_path,
                    now_utc()
                ],
            )
            .map_err(db_err)?;
            Ok(())
        })?;
        Ok(token)
    }

    pub fn authenticate(&self, token: Option<&str>) -> Result<AuthContext, OrchestratorError> {
        let Some(token) = token.filter(|t| !t.is_empty()) else {
            return Err(OrchestratorError::new("unauthorized", "missing token", 401));
        };
        let digest = token_hash(token);
        self.db.with_conn(|conn| {
            let admin: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM admins WHERE token_hash = ?1",
                    params![digest],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if admin.is_some() {
                return Ok(AuthContext {
                    project_id: None,
                    agent_id: "admin".to_string(),
                    worker_id: None,
                    role: "admin".to_string(),
                });
            }
            let workspace_operator: Option<String> = conn
                .query_row(
                    "SELECT operator_id FROM workspace_operators \
                     WHERE token_hash = ?1 AND status = 'active'",
                    params![digest],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if let Some(operator_id) = workspace_operator {
                return Ok(AuthContext {
                    project_id: None,
                    agent_id: operator_id,
                    worker_id: None,
                    role: "workspace_operator".to_string(),
                });
            }
            let row = conn
                .query_row(
                    "SELECT project_id, agent_id, worker_id, role FROM workers \
                     WHERE token_hash = ?1 AND status = 'active'",
                    params![digest],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    },
                )
                .optional()
                .map_err(db_err)?;
            if let Some((project_id, agent_id, worker_id, role)) = row {
                return Ok(AuthContext {
                    project_id: Some(project_id),
                    agent_id,
                    worker_id: Some(worker_id),
                    role,
                });
            }
            Err(OrchestratorError::new("unauthorized", "invalid token", 401))
        })
    }

    // -------------------------------------------------------------- helpers
    fn mutation_args_hash(tool: &str, args: &Value) -> String {
        let mut clean = args.clone();
        if let Some(obj) = clean.as_object_mut() {
            obj.remove("request_id");
            if tool == "post_chat" {
                // Lease-fence fields are injected by the supervisor and change
                // when a lost-response call is replayed after lease recovery.
                obj.remove("expected_run_id");
            }
        }
        sha256_hex(&format!("{tool}\n{}", dumps(&clean)))
    }

    fn mutation_request(
        &self,
        conn: &Connection,
        project_id: &str,
        request_id: Option<&str>,
        tool: &str,
        args: &Value,
    ) -> Result<Option<Value>, OrchestratorError> {
        let Some(request_id) = request_id else {
            return Ok(None);
        };
        let stored: Option<(String, String, String)> = conn
            .query_row(
                "SELECT tool, args_hash, response_json FROM mutation_requests WHERE project_id = ?1 AND request_id = ?2",
                params![project_id, request_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(db_err)?;
        let Some((stored_tool, stored_hash, raw)) = stored else {
            return Ok(None);
        };
        let hash = Self::mutation_args_hash(tool, args);
        if stored_tool != tool || stored_hash != hash {
            return Err(OrchestratorError::new(
                "conflict",
                format!(
                    "request_id {request_id} already used by another call ({stored_tool} with different arguments)"
                ),
                409,
            ));
        }
        Ok(Some(loads(&raw, Value::Null)))
    }

    fn store_mutation_request(
        &self,
        conn: &Connection,
        project_id: &str,
        request_id: Option<&str>,
        tool: &str,
        args: &Value,
        response: &Value,
    ) -> Result<(), OrchestratorError> {
        let Some(request_id) = request_id else {
            return Ok(());
        };
        let hash = Self::mutation_args_hash(tool, args);
        conn.execute(
            "INSERT INTO mutation_requests(project_id, request_id, tool, args_hash, response_json, created_at) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                project_id,
                request_id,
                tool,
                hash,
                dumps(response),
                now_utc()
            ],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn audit(
        &self,
        conn: &Connection,
        project_id: &str,
        actor: &str,
        action: &str,
        resource_id: Option<&str>,
        details: &Value,
    ) -> Result<(), OrchestratorError> {
        let event_id: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(event_id), 0) + 1 FROM audit_log WHERE project_id = ?1",
                params![project_id],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        conn.execute(
            "INSERT INTO audit_log(project_id, event_id, actor, action, resource_id, details_json, created_at) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                project_id,
                event_id,
                actor,
                action,
                resource_id,
                dumps(details),
                now_utc()
            ],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn project(&self, conn: &Connection, project_id: &str) -> Result<Value, OrchestratorError> {
        let project = conn
            .query_row(
                "SELECT * FROM projects WHERE project_id = ?1",
                params![project_id],
                row_to_project,
            )
            .optional()
            .map_err(db_err)?
            .ok_or_else(|| {
                OrchestratorError::new("not_found", format!("project not found: {project_id}"), 404)
            })?;
        self.validate_project_profile(conn, &project)?;
        Ok(project)
    }

    /// Verifies that a selected project snapshot still matches its immutable
    /// approved stored profile row. This catches a tampered `profile_json`
    /// whose metadata and content hash were also rewritten.
    fn validate_project_profile(
        &self,
        conn: &Connection,
        project: &Value,
    ) -> Result<(), OrchestratorError> {
        let profile_id = project["profile_id"].as_str().unwrap_or("");
        if profile_id.is_empty() {
            return Ok(());
        }
        let project_id = project["project_id"].as_str().unwrap_or("");
        let version = project["profile_version"].as_i64().unwrap_or(0);
        let row = conn
            .query_row(
                "SELECT * FROM profiles WHERE project_id = ?1 AND profile_id = ?2 AND version = ?3",
                params![project_id, profile_id, version],
                row_to_profile,
            )
            .optional()
            .map_err(db_err)?
            .ok_or_else(|| {
                OrchestratorError::new(
                    "internal_error",
                    format!(
                        "selected profile {profile_id} v{version} is missing from the profiles table"
                    ),
                    500,
                )
            })?;
        validate_stored_profile(&row, profile_id, version)?;
        if row["status"].as_str() != Some("approved") {
            return Err(OrchestratorError::new(
                "internal_error",
                format!("selected profile {profile_id} v{version} is not approved"),
                500,
            ));
        }
        let snapshot_hash = project["effective_profile"]["content_hash"]
            .as_str()
            .unwrap_or("");
        if row["content_hash"].as_str() != Some(snapshot_hash) {
            return Err(OrchestratorError::new(
                "internal_error",
                format!(
                    "selected profile {profile_id} v{version} snapshot hash does not match stored profile"
                ),
                500,
            ));
        }
        Ok(())
    }

    fn require_admin(&self, ctx: &AuthContext) -> Result<(), OrchestratorError> {
        if ctx.is_admin() {
            Ok(())
        } else {
            Err(OrchestratorError::new(
                "forbidden",
                "operation exclusive to operator/admin",
                403,
            ))
        }
    }

    /// Human operator via OpenBot (role owner) or admin: approvals and manual
    /// ready gate. Always combined with require_project/require_pm.
    fn require_operator(&self, ctx: &AuthContext) -> Result<(), OrchestratorError> {
        if ctx.is_admin() || is_operator_role(&ctx.role) {
            Ok(())
        } else {
            Err(OrchestratorError::new(
                "forbidden",
                "operation exclusive to operator/admin, workspace operator or owner (OpenBot)",
                403,
            ))
        }
    }

    /// Role-exclusive tools enforced statically before profile permission
    /// evaluation so a wrong role receives the fatal `forbidden` auth error
    /// even when the project has a restricted profile snapshot.
    fn role_exclusive_tool_allows(role: &str, name: &str) -> bool {
        if role == "admin" {
            return true;
        }
        if matches!(
            name,
            "register_project" | "update_project" | "archive_project"
        ) {
            return role == "workspace_operator";
        }
        let role = if role == "workspace_operator" {
            "owner"
        } else {
            role
        };
        match name {
            "update_ticket" | "list_files" | "read_file" | "search_code" => {
                matches!(role, "pm")
            }
            "open_pr" | "claim_ticket" | "renew_lease" | "release_lease" => {
                matches!(role, "worker")
            }
            "review_pr" | "claim_review" | "release_review" => matches!(role, "reviewer"),
            "claim_validation" | "record_validation" | "register_artifact" => {
                matches!(role, "validator")
            }
            "read_artifact" => matches!(role, "pm" | "owner"),
            "decide_approval" => matches!(role, "owner"),
            _ => true,
        }
    }

    /// Closed list of tools per role for roles with their own surface.
    /// Other roles keep the specific checks for each tool.
    fn role_allows_tool(role: &str, name: &str) -> bool {
        match role {
            "pm" => matches!(
                name,
                "list_projects"
                    | "create_ticket"
                    | "get_tickets"
                    | "update_ticket"
                    | "update_ticket_status"
                    | "read_chat"
                    | "post_chat"
                    | "list_prs"
                    | "get_pr_diff"
                    | "wait_for_ci"
                    | "list_approvals"
                    | "list_validations"
                    | "list_review_tasks"
                    | "list_merge_queue"
                    | "list_artifacts"
                    | "read_artifact"
                    | "log_private_note"
                    | "list_decisions"
                    | "select_model"
                    | "list_files"
                    | "read_file"
                    | "search_code"
            ),
            "workspace_operator" => matches!(
                name,
                "list_projects"
                    | "get_project"
                    | "register_project"
                    | "update_project"
                    | "archive_project"
                    | "get_tickets"
                    | "update_ticket_status"
                    | "read_chat"
                    | "post_chat"
                    | "list_prs"
                    | "get_pr_diff"
                    | "wait_for_ci"
                    | "list_approvals"
                    | "decide_approval"
                    | "list_validations"
                    | "list_review_tasks"
                    | "list_merge_queue"
                    | "list_artifacts"
                    | "read_artifact"
                    | "list_decisions"
            ),
            "owner" => matches!(
                name,
                "list_projects"
                    | "get_project"
                    | "get_tickets"
                    | "update_ticket_status"
                    | "read_chat"
                    | "post_chat"
                    | "list_prs"
                    | "get_pr_diff"
                    | "wait_for_ci"
                    | "list_approvals"
                    | "decide_approval"
                    | "list_validations"
                    | "list_review_tasks"
                    | "list_merge_queue"
                    | "list_artifacts"
                    | "read_artifact"
                    | "list_decisions"
            ),
            _ => true,
        }
    }

    /// When a project has an operator-selected approved profile snapshot, its
    /// `permissions` object may restrict each non-admin role to the listed
    /// tool names. Absent role keys preserve the static role surface. For
    /// tools without a `project_id` argument (for example `list_projects`),
    /// the caller token's own project scope is used.
    fn enforce_profile_permissions(
        &self,
        ctx: &AuthContext,
        name: &str,
        args: &Value,
    ) -> Result<(), OrchestratorError> {
        if ctx.is_admin() {
            return Ok(());
        }
        if ctx.role == "workspace_operator"
            && matches!(
                name,
                "register_project" | "update_project" | "archive_project" | "get_project"
            )
        {
            // Project lifecycle remains possible even when an owner profile
            // restricts domain tools; selection/editing/archiving is the
            // workspace operator role itself.
            return Ok(());
        }
        let effective_role = if ctx.role == "workspace_operator" {
            "owner"
        } else {
            ctx.role.as_str()
        };
        let arg_project = args.get("project_id").and_then(Value::as_str);
        if let Some(project_id) = arg_project {
            if ctx.role != "workspace_operator" && ctx.project_id.as_deref() != Some(project_id) {
                return Ok(());
            }
        }
        let project_id = match arg_project {
            Some(project_id) if !project_id.is_empty() => project_id,
            _ => ctx.project_id.as_deref().unwrap_or(""),
        };
        if project_id.is_empty() {
            return Ok(());
        }
        self.db.with_conn(|conn| {
            let project = self.project(conn, project_id)?;
            if project["profile_id"].as_str().unwrap_or("").is_empty() {
                return Ok(());
            }
            let permitted = match project["effective_profile"].get("permissions") {
                None | Some(Value::Null) => None,
                Some(Value::Object(permissions)) => match permissions.get(effective_role) {
                    None => None,
                    Some(Value::Array(list)) => Some(list.clone()),
                    Some(_) => {
                        return Err(OrchestratorError::new(
                            "internal_error",
                            format!(
                                "approved profile permissions for role {} are malformed",
                                effective_role
                            ),
                            500,
                        ));
                    }
                },
                Some(_) => {
                    return Err(OrchestratorError::new(
                        "internal_error",
                        "approved profile permissions are malformed",
                        500,
                    ));
                }
            };
            if let Some(list) = permitted {
                if !list.iter().any(|item| item.as_str() == Some(name)) {
                    // Distinct from `forbidden`, which consumers treat as a
                    // fatal role/scope auth failure. A profile permission
                    // denial is a non-fatal tool error returned to the agent.
                    return Err(OrchestratorError::new(
                        "profile_forbidden",
                        format!(
                            "tool {name} not allowed by approved profile for role {}",
                            effective_role
                        ),
                        403,
                    ));
                }
            }
            Ok(())
        })
    }

    fn require_project(
        &self,
        ctx: &AuthContext,
        project_id: &str,
    ) -> Result<(), OrchestratorError> {
        if ctx.is_admin() || ctx.role == "workspace_operator" {
            return Ok(());
        }
        if ctx.project_id.as_deref() != Some(project_id) {
            return Err(OrchestratorError::new(
                "cross_project",
                "token not authorized for this project_id",
                403,
            ));
        }
        Ok(())
    }

    fn require_project_manager(&self, ctx: &AuthContext) -> Result<(), OrchestratorError> {
        if ctx.is_admin() || ctx.role == "workspace_operator" {
            Ok(())
        } else {
            Err(OrchestratorError::new(
                "forbidden",
                "project management requires admin or workspace operator",
                403,
            ))
        }
    }

    fn ensure_project_active_conn(
        conn: &Connection,
        project_id: &str,
    ) -> Result<(), OrchestratorError> {
        if project_id.is_empty() {
            return Ok(());
        }
        let status: Option<String> = conn
            .query_row(
                "SELECT status FROM projects WHERE project_id = ?1",
                params![project_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        match status.as_deref() {
            None => Err(OrchestratorError::new(
                "not_found",
                format!("project not found: {project_id}"),
                404,
            )),
            Some("active") => Ok(()),
            Some(status) => Err(OrchestratorError::new(
                "invalid_state",
                format!("project {project_id} is {status} and read-only"),
                409,
            )),
        }
    }

    fn ensure_project_active(&self, project_id: &str) -> Result<(), OrchestratorError> {
        if project_id.is_empty() {
            return Ok(());
        }
        self.db
            .with_conn(|conn| Self::ensure_project_active_conn(conn, project_id))
    }

    fn next_prefixed(
        &self,
        conn: &Connection,
        table: &str,
        column: &str,
        project_id: &str,
        prefix: &str,
    ) -> Result<String, OrchestratorError> {
        let sql = format!("SELECT {column} FROM {table} WHERE project_id = ?1");
        let mut stmt = conn.prepare(&sql).map_err(db_err)?;
        let rows = stmt
            .query_map(params![project_id], |r| r.get::<_, String>(0))
            .map_err(db_err)?;
        let mut max = 0i64;
        for row in rows {
            let id = row.map_err(db_err)?;
            if let Some(tail) = id.rsplit('-').next() {
                if let Ok(num) = tail.parse::<i64>() {
                    if num > max {
                        max = num;
                    }
                }
            }
        }
        Ok(format!("{prefix}-{:04}", max + 1))
    }

    fn next_int(
        &self,
        conn: &Connection,
        table: &str,
        column: &str,
        project_id: &str,
    ) -> Result<i64, OrchestratorError> {
        let sql =
            format!("SELECT COALESCE(MAX({column}), 0) + 1 FROM {table} WHERE project_id = ?1");
        conn.query_row(&sql, params![project_id], |r| r.get(0))
            .map_err(db_err)
    }

    fn ticket(
        &self,
        conn: &Connection,
        project_id: &str,
        ticket_id: &str,
    ) -> Result<Value, OrchestratorError> {
        conn.query_row(
            "SELECT * FROM tickets WHERE project_id = ?1 AND ticket_id = ?2",
            params![project_id, ticket_id],
            row_to_ticket,
        )
        .optional()
        .map_err(db_err)?
        .ok_or_else(|| {
            OrchestratorError::new("not_found", format!("ticket not found: {ticket_id}"), 404)
        })
    }

    fn pr(
        &self,
        conn: &Connection,
        project_id: &str,
        pr_id: &str,
    ) -> Result<Value, OrchestratorError> {
        conn.query_row(
            "SELECT * FROM prs WHERE project_id = ?1 AND pr_id = ?2",
            params![project_id, pr_id],
            row_to_pr,
        )
        .optional()
        .map_err(db_err)?
        .ok_or_else(|| OrchestratorError::new("not_found", format!("PR not found: {pr_id}"), 404))
    }

    // --------------------------------------------------------------- tools
    pub fn register_project(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("register_project", args)?;
        self.require_project_manager(ctx)?;
        let project_id = s(args, "project_id");
        let repo_path = s(args, "repo_path");
        let smoke_test_cmd = s(args, "smoke_test_cmd");
        let required_approvals = i(args, "required_approvals");
        let ci_config = args.get("ci_config").cloned().unwrap_or_else(|| json!({}));
        let ticket_ready_mode = args
            .get("ticket_ready_mode")
            .and_then(Value::as_str)
            .unwrap_or("manual")
            .to_string();
        let human_approval_required = args
            .get("human_approval_required")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let github_repo = normalized_project_repo(s(args, "github_repo"))?;
        let model_policy = args
            .get("model_policy")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let validation_config = args
            .get("validation_config")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let auto_merge = args
            .get("auto_merge")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let effective_repo = self.effective_repo_path(project_id, repo_path);
        let project_stack = stack::discover(Path::new(&effective_repo))?;
        let stack_json = dumps(&project_stack);
        let now = now_utc();
        self.db.with_tx(|conn| {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM projects WHERE project_id = ?1",
                    params![project_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if exists.is_some() {
                return Err(OrchestratorError::new(
                    "conflict",
                    "project_id already registered",
                    409,
                ));
            }
            conn.execute(
                "INSERT INTO projects(project_id, repo_path, ci_config_json, smoke_test_cmd, required_approvals, ticket_ready_mode, human_approval_required, github_repo, model_policy_json, validation_config_json, auto_merge, stack_json, round, status, created_at, updated_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, 'active', ?13, ?14)",
                params![
                    project_id,
                    repo_path,
                    dumps(&ci_config),
                    smoke_test_cmd,
                    required_approvals,
                    ticket_ready_mode,
                    if human_approval_required { 1i64 } else { 0i64 },
                    github_repo,
                    dumps(&model_policy),
                    dumps(&validation_config),
                    if auto_merge { 1i64 } else { 0i64 },
                    stack_json,
                    now,
                    now
                ],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "register_project",
                Some(project_id),
                &json!({
                    "repo_path": repo_path,
                    "ticket_ready_mode": ticket_ready_mode,
                    "human_approval_required": human_approval_required,
                    "stack_mode": project_stack["mode"],
                }),
            )?;
            self.project(conn, project_id)
        })
    }

    pub fn update_project(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("update_project", args)?;
        self.require_project_manager(ctx)?;
        let project_id = s(args, "project_id");
        let refresh_stack = args
            .get("refresh_stack")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut changed: Vec<&str> = Vec::new();
        for key in [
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
        ] {
            if args.get(key).is_some() {
                changed.push(key);
            }
        }
        if refresh_stack {
            changed.push("refresh_stack");
        }
        if changed.is_empty() {
            return Err(OrchestratorError::new(
                "validation_error",
                "provide at least one field to update",
                400,
            ));
        }
        self.db.with_tx(|conn| {
            let current = self.project(conn, project_id)?;
            if current["status"].as_str() != Some("active") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "archived project is read-only; restore or register a new project_id",
                    409,
                ));
            }
            let current_repo_path = current["repo_path"].as_str().unwrap_or("").to_string();
            let repo_path = match args.get("repo_path") {
                Some(value) => value
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| {
                        OrchestratorError::new(
                            "validation_error",
                            "repo_path must be a non-empty string",
                            400,
                        )
                    })?,
                None => current_repo_path.clone(),
            };
            let repo_path_changed = repo_path != current_repo_path;
            if repo_path_changed {
                let has_work: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM tickets WHERE project_id = ?1) \
                         OR EXISTS(SELECT 1 FROM prs WHERE project_id = ?1)",
                        [project_id],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                if has_work {
                    return Err(OrchestratorError::new(
                        "invalid_state",
                        "cannot change repo_path while tickets or PRs exist",
                        409,
                    ));
                }
                if let Some(root) = self.workspace_root() {
                    if root.join("repos").join(project_id).join(".git").is_dir() {
                        return Err(OrchestratorError::new(
                            "invalid_state",
                            "cannot change repo_path while a repository cache exists; register a new project_id",
                            409,
                        ));
                    }
                }
            }
            let ci_config = args
                .get("ci_config")
                .cloned()
                .unwrap_or_else(|| current["ci_config"].clone());
            let smoke_test_cmd = args
                .get("smoke_test_cmd")
                .and_then(Value::as_str)
                .map(|v| v.to_string())
                .unwrap_or_else(|| current["smoke_test_cmd"].as_str().unwrap_or("").to_string());
            let required_approvals = args
                .get("required_approvals")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| current["required_approvals"].as_i64().unwrap_or(1));
            let ticket_ready_mode = args
                .get("ticket_ready_mode")
                .and_then(Value::as_str)
                .map(|v| v.to_string())
                .unwrap_or_else(|| current["ticket_ready_mode"].as_str().unwrap_or("manual").to_string());
            let human_approval_required = args
                .get("human_approval_required")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| current["human_approval_required"].as_bool().unwrap_or(false));
            let mut github_repo = normalized_project_repo(
                args.get("github_repo")
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| s(&current, "github_repo")),
            )?;
            let previous = normalized_project_repo(s(&current, "github_repo")).ok();
            if let Some(same) = previous.filter(|repo| repo.eq_ignore_ascii_case(&github_repo)) {
                // Keep the exact URL used by the existing Git cache.
                github_repo = same;
            } else {
                let linked: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM prs WHERE project_id = ?1 AND github_pr_number IS NOT NULL)",
                    [project_id], |row| row.get(0),
                ).map_err(db_err)?;
                if linked {
                    return Err(OrchestratorError::new("invalid_state", "cannot change github_repo while GitHub PRs are linked", 409));
                }
            }
            let model_policy = args
                .get("model_policy")
                .cloned()
                .unwrap_or_else(|| current["model_policy"].clone());
            let validation_config = args
                .get("validation_config")
                .cloned()
                .unwrap_or_else(|| current["validation_config"].clone());
            let auto_merge = args
                .get("auto_merge")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| current["auto_merge"].as_bool().unwrap_or(false));
            let stack_json = if refresh_stack || repo_path_changed {
                let effective_repo = self.effective_repo_path(project_id, &repo_path);
                dumps(&stack::discover(Path::new(&effective_repo))?)
            } else {
                dumps(&current["stack"])
            };
            conn.execute(
                "UPDATE projects SET repo_path = ?1, ci_config_json = ?2, smoke_test_cmd = ?3, required_approvals = ?4, \
                 ticket_ready_mode = ?5, human_approval_required = ?6, github_repo = ?7, \
                 model_policy_json = ?8, validation_config_json = ?9, auto_merge = ?10, stack_json = ?11, \
                 updated_at = ?12 WHERE project_id = ?13",
                params![
                    repo_path,
                    dumps(&ci_config),
                    smoke_test_cmd,
                    required_approvals,
                    ticket_ready_mode,
                    if human_approval_required { 1i64 } else { 0i64 },
                    github_repo,
                    dumps(&model_policy),
                    dumps(&validation_config),
                    if auto_merge { 1i64 } else { 0i64 },
                    stack_json,
                    now_utc(),
                    project_id
                ],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "update_project",
                Some(project_id),
                &json!({"changed": changed}),
            )?;
            self.project(conn, project_id)
        })
    }

    fn profile_row(
        &self,
        conn: &Connection,
        project_id: &str,
        profile_id: &str,
        version: i64,
    ) -> Result<Value, OrchestratorError> {
        conn.query_row(
            "SELECT * FROM profiles WHERE project_id = ?1 AND profile_id = ?2 AND version = ?3",
            params![project_id, profile_id, version],
            row_to_profile,
        )
        .optional()
        .map_err(db_err)?
        .ok_or_else(|| {
            OrchestratorError::new(
                "not_found",
                format!("profile not found: {profile_id} v{version}"),
                404,
            )
        })
    }

    pub fn register_profile(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("register_profile", args)?;
        self.require_admin(ctx)?;
        let project_id = s(args, "project_id");
        let profile_id = s(args, "profile_id");
        let version = i(args, "version");
        let body = args.get("profile").cloned().unwrap_or_else(|| json!({}));
        validate_profile_body(&body)?;
        let display_name = body
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let content_hash = sha256_hex(&dumps(&body));
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            self.project(conn, project_id)?;
            let existing: Option<(String, String)> = conn
                .query_row(
                    "SELECT content_hash, status FROM profiles \
                     WHERE project_id = ?1 AND profile_id = ?2 AND version = ?3",
                    params![project_id, profile_id, version],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(db_err)?;
            if let Some((old_hash, status)) = existing {
                if old_hash == content_hash && status != "archived" {
                    let row = self.profile_row(conn, project_id, profile_id, version)?;
                    validate_stored_profile(&row, profile_id, version)?;
                    return Ok(row);
                }
                return Err(OrchestratorError::new(
                    "conflict",
                    "profile version already registered with different content or archived",
                    409,
                ));
            }
            let now = now_utc();
            conn.execute(
                "INSERT INTO profiles(project_id, profile_id, version, status, display_name, profile_json, content_hash, created_at, updated_at) \
                 VALUES(?1, ?2, ?3, 'pending', ?4, ?5, ?6, ?7, ?7)",
                params![
                    project_id,
                    profile_id,
                    version,
                    display_name,
                    dumps(&body),
                    content_hash,
                    now
                ],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "register_profile",
                Some(&format!("{profile_id}@{version}")),
                &json!({
                    "profile_id": profile_id,
                    "version": version,
                    "content_hash": content_hash
                }),
            )?;
            self.profile_row(conn, project_id, profile_id, version)
        })
    }

    pub fn list_profiles(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("list_profiles", args)?;
        self.require_admin(ctx)?;
        let project_id = s(args, "project_id");
        let profile_id = args.get("profile_id").and_then(Value::as_str).unwrap_or("");
        let status = args.get("status").and_then(Value::as_str).unwrap_or("");
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT * FROM profiles WHERE project_id = ?1 \
                     AND (?2 = '' OR profile_id = ?2) AND (?3 = '' OR status = ?3) \
                     ORDER BY profile_id, version",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![project_id, profile_id, status], row_to_profile)
                .map_err(db_err)?;
            let profiles = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            for row in &profiles {
                let row_profile_id = row["profile_id"].as_str().unwrap_or("");
                let row_version = row["version"].as_i64().unwrap_or(0);
                validate_stored_profile(row, row_profile_id, row_version)?;
            }
            Ok(Value::Array(profiles))
        })
    }

    pub fn get_profile(&self, args: &Value, ctx: &AuthContext) -> Result<Value, OrchestratorError> {
        self.check("get_profile", args)?;
        self.require_admin(ctx)?;
        let project_id = s(args, "project_id");
        let profile_id = s(args, "profile_id");
        let version = i(args, "version");
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let row = self.profile_row(conn, project_id, profile_id, version)?;
            validate_stored_profile(&row, profile_id, version)?;
            Ok(row)
        })
    }

    pub fn approve_profile(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("approve_profile", args)?;
        self.require_admin(ctx)?;
        let project_id = s(args, "project_id");
        let profile_id = s(args, "profile_id");
        let version = i(args, "version");
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let row = self.profile_row(conn, project_id, profile_id, version)?;
            validate_stored_profile(&row, profile_id, version)?;
            match row["status"].as_str().unwrap_or("") {
                "approved" => return Ok(row),
                "pending" => {}
                _ => {
                    return Err(OrchestratorError::new(
                        "invalid_state",
                        format!("profile {profile_id} v{version} is not pending approval"),
                        409,
                    ));
                }
            }
            let now = now_utc();
            conn.execute(
                "UPDATE profiles SET status = 'approved', approved_at = ?1, approved_by = ?2, updated_at = ?1 \
                 WHERE project_id = ?3 AND profile_id = ?4 AND version = ?5",
                params![now, ctx.agent_id, project_id, profile_id, version],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "approve_profile",
                Some(&format!("{profile_id}@{version}")),
                &json!({
                    "profile_id": profile_id,
                    "version": version,
                    "content_hash": row["content_hash"]
                }),
            )?;
            self.profile_row(conn, project_id, profile_id, version)
        })
    }

    pub fn archive_profile(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("archive_profile", args)?;
        self.require_admin(ctx)?;
        let project_id = s(args, "project_id");
        let profile_id = s(args, "profile_id");
        let version = i(args, "version");
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let project = self.project(conn, project_id)?;
            let row = self.profile_row(conn, project_id, profile_id, version)?;
            validate_stored_profile(&row, profile_id, version)?;
            if row["status"].as_str() == Some("archived") {
                return Ok(row);
            }
            if project["profile_id"].as_str() == Some(profile_id)
                && project["profile_version"].as_i64() == Some(version)
            {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    format!(
                        "profile {profile_id} v{version} is selected by the project; select another approved profile before archiving"
                    ),
                    409,
                ));
            }
            let now = now_utc();
            conn.execute(
                "UPDATE profiles SET status = 'archived', updated_at = ?1 \
                 WHERE project_id = ?2 AND profile_id = ?3 AND version = ?4",
                params![now, project_id, profile_id, version],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "archive_profile",
                Some(&format!("{profile_id}@{version}")),
                &json!({
                    "profile_id": profile_id,
                    "version": version,
                    "content_hash": row["content_hash"]
                }),
            )?;
            self.profile_row(conn, project_id, profile_id, version)
        })
    }

    pub fn select_project_profile(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("select_project_profile", args)?;
        self.require_admin(ctx)?;
        let project_id = s(args, "project_id");
        let profile_id = s(args, "profile_id");
        let version = i(args, "version");
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            self.project(conn, project_id)?;
            let row = self.profile_row(conn, project_id, profile_id, version)?;
            validate_stored_profile(&row, profile_id, version)?;
            if row["status"].as_str() != Some("approved") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    format!(
                        "profile {profile_id} v{version} must be approved before selection"
                    ),
                    409,
                ));
            }
            let body = row["profile"].as_object().cloned().unwrap_or_default();
            let mut snapshot = body;
            snapshot.insert("profile_id".into(), json!(profile_id));
            snapshot.insert("version".into(), json!(version));
            snapshot.insert("status".into(), json!("approved"));
            snapshot.insert("source".into(), json!("snapshot"));
            snapshot.insert("content_hash".into(), row["content_hash"].clone());
            let now = now_utc();
            conn.execute(
                "UPDATE projects SET profile_id = ?1, profile_version = ?2, profile_json = ?3, updated_at = ?4 \
                 WHERE project_id = ?5",
                params![
                    profile_id,
                    version,
                    dumps(&Value::Object(snapshot)),
                    now,
                    project_id
                ],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "select_project_profile",
                Some(project_id),
                &json!({
                    "profile_id": profile_id,
                    "version": version,
                    "content_hash": row["content_hash"]
                }),
            )?;
            self.project(conn, project_id)
        })
    }

    pub fn list_projects(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("list_projects", args)?;
        let status_filter = args.get("status").and_then(Value::as_str);
        self.db.with_conn(|conn| {
            let mut projects: Vec<Value> = if ctx.is_admin() || ctx.role == "workspace_operator" {
                let mut stmt = conn
                    .prepare("SELECT * FROM projects ORDER BY project_id")
                    .map_err(db_err)?;
                let rows = stmt.query_map([], row_to_project).map_err(db_err)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
            } else {
                let mut stmt = conn
                    .prepare("SELECT * FROM projects WHERE project_id = ?1")
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map(
                        params![ctx.project_id.as_deref().unwrap_or("")],
                        row_to_project,
                    )
                    .map_err(db_err)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
            };
            if let Some(status) = status_filter {
                projects.retain(|project| project["status"].as_str() == Some(status));
            }
            for project in &projects {
                self.validate_project_profile(conn, project)?;
            }
            Ok(Value::Array(projects))
        })
    }

    pub fn get_project(&self, args: &Value, ctx: &AuthContext) -> Result<Value, OrchestratorError> {
        self.check("get_project", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        self.db.with_conn(|conn| self.project(conn, project_id))
    }

    pub fn archive_project(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("archive_project", args)?;
        self.require_project_manager(ctx)?;
        let project_id = s(args, "project_id");
        let confirm = s(args, "confirm_project_id");
        if confirm != project_id {
            return Err(OrchestratorError::new(
                "validation_error",
                "confirm_project_id must exactly match project_id",
                400,
            ));
        }
        self.db.with_tx(|conn| {
            let project = self.project(conn, project_id)?;
            if project["status"].as_str() == Some("archived") {
                return Ok(project);
            }
            if project["status"].as_str() != Some("active") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    format!("project {project_id} is not active"),
                    409,
                ));
            }
            let now = now_utc();
            let count = |sql: &str| -> Result<i64, OrchestratorError> {
                conn.query_row(sql, params![project_id], |r| r.get(0))
                    .map_err(db_err)
            };
            let mut blocking: Vec<(&str, i64)> = Vec::new();
            let active_leases: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM leases WHERE project_id = ?1 AND expires_at > ?2",
                    params![project_id, now],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if active_leases > 0 {
                blocking.push(("active_leases", active_leases));
            }
            for (label, sql) in [
                (
                    "active_tickets",
                    "SELECT COUNT(*) FROM tickets WHERE project_id = ?1 AND status IN ('in_progress','in_review','changes_requested','blocked')",
                ),
                (
                    "open_prs",
                    "SELECT COUNT(*) FROM prs WHERE project_id = ?1 AND status = 'open'",
                ),
                (
                    "pending_merge_queue",
                    "SELECT COUNT(*) FROM merge_queue WHERE project_id = ?1 AND status IN ('queued','processing')",
                ),
                (
                    "pending_review_tasks",
                    "SELECT COUNT(*) FROM review_tasks WHERE project_id = ?1 AND status IN ('pending','claimed')",
                ),
                (
                    "pending_validations",
                    "SELECT COUNT(*) FROM validations WHERE project_id = ?1 AND status IN ('pending','running')",
                ),
                (
                    "running_agent_runs",
                    "SELECT COUNT(*) FROM agent_runs WHERE project_id = ?1 AND status = 'running'",
                ),
            ] {
                let value = count(sql)?;
                if value > 0 {
                    blocking.push((label, value));
                }
            }
            if !blocking.is_empty() {
                let summary = blocking
                    .iter()
                    .map(|(label, value)| format!("{label}={value}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(OrchestratorError::new(
                    "invalid_state",
                    format!("project has in-flight work and cannot be archived: {summary}"),
                    409,
                ));
            }
            conn.execute(
                "UPDATE projects SET status = 'archived', updated_at = ?1 WHERE project_id = ?2",
                params![now, project_id],
            )
            .map_err(db_err)?;
            let revoked_workers = conn
                .execute(
                    "UPDATE workers SET status = 'revoked' WHERE project_id = ?1 AND status = 'active'",
                    params![project_id],
                )
                .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "archive_project",
                Some(project_id),
                &json!({
                    "previous_status": "active",
                    "revoked_workers": revoked_workers,
                }),
            )?;
            self.project(conn, project_id)
        })
    }

    pub fn create_ticket(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("create_ticket", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let request_id = args.get("request_id").and_then(Value::as_str);
        let payload = args.get("payload").cloned().unwrap_or_else(|| json!({}));
        let depends_on = payload
            .get("depends_on")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let target_files = payload
            .get("target_files")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let contracts = payload
            .get("contracts")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let acceptance = payload
            .get("acceptance_criteria")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let requested_status = payload
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("backlog")
            .to_string();
        let difficulty = payload
            .get("difficulty")
            .and_then(Value::as_str)
            .unwrap_or("normal")
            .to_string();
        let priority = payload
            .get("priority")
            .and_then(Value::as_str)
            .unwrap_or("medium")
            .to_string();
        let now = now_utc();
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            if let Some(prev) = self.mutation_request(conn, project_id, request_id, "create_ticket", args)? {
                return Ok(prev);
            }
            let project = self.project(conn, project_id)?;
            if requested_status == "ready" {
                let auto_mode = project["ticket_ready_mode"].as_str() == Some("auto");
                let pm_auto = ctx.role == "pm" && auto_mode;
                if !ctx.is_admin() && !pm_auto {
                    return Err(OrchestratorError::new(
                        "invalid_state",
                        "ticket ready requires admin or PM in a project with ticket_ready_mode=auto",
                        409,
                    ));
                }
            }
            for dep in &depends_on {
                let dep = dep.as_str().unwrap_or("");
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM tickets WHERE project_id = ?1 AND ticket_id = ?2",
                        params![project_id, dep],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                if exists.is_none() {
                    return Err(OrchestratorError::new(
                        "validation_error",
                        format!("depends_on does not exist in project: {dep}"),
                        400,
                    ));
                }
            }
            let ticket_id = self.next_prefixed(conn, "tickets", "ticket_id", project_id, "T")?;
            conn.execute(
                "INSERT INTO tickets(project_id, ticket_id, type, title, description, target_files_json, contracts_json, acceptance_json, depends_on_json, difficulty, priority, attempts, assignee, status, created_at, updated_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0, NULL, ?12, ?13, ?14)",
                params![
                    project_id,
                    ticket_id,
                    s(&payload, "type"),
                    s(&payload, "title"),
                    s(&payload, "description"),
                    dumps(&target_files),
                    dumps(&contracts),
                    dumps(&acceptance),
                    dumps(&Value::Array(depends_on.clone())),
                    difficulty,
                    priority,
                    requested_status,
                    now,
                    now
                ],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "create_ticket",
                Some(&ticket_id),
                &json!({
                    "title": s(&payload, "title"),
                    "status": requested_status,
                    "difficulty": difficulty,
                    "priority": priority
                }),
            )?;
            let created = self.ticket(conn, project_id, &ticket_id)?;
            self.store_mutation_request(conn, project_id, request_id, "create_ticket", args, &created)?;
            Ok(created)
        })
    }

    pub fn get_tickets(&self, args: &Value, ctx: &AuthContext) -> Result<Value, OrchestratorError> {
        self.check("get_tickets", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let filter = args
            .get("filter")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let mut sql = String::from("SELECT * FROM tickets WHERE project_id = ?1");
            let mut values: Vec<String> = vec![project_id.to_string()];
            if let Some(status) = filter
                .get("status")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            {
                values.push(status.to_string());
                sql.push_str(&format!(" AND status = ?{}", values.len()));
            }
            if let Some(assignee) = filter
                .get("assignee")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            {
                values.push(assignee.to_string());
                sql.push_str(&format!(" AND assignee = ?{}", values.len()));
            }
            if let Some(id) = filter
                .get("id")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            {
                values.push(id.to_string());
                sql.push_str(&format!(" AND ticket_id = ?{}", values.len()));
            }
            sql.push_str(" ORDER BY ticket_id");
            let mut stmt = conn.prepare(&sql).map_err(db_err)?;
            let rows = stmt
                .query_map(params_from_iter(values.iter()), row_to_ticket)
                .map_err(db_err)?;
            let tickets = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            Ok(Value::Array(tickets))
        })
    }

    pub fn update_ticket(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("update_ticket", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        if !(ctx.is_admin() || ctx.role == "pm") {
            return Err(OrchestratorError::new(
                "forbidden",
                "update_ticket requires admin or PM",
                403,
            ));
        }
        let ticket_id = s(args, "ticket_id");
        let request_id = args.get("request_id").and_then(Value::as_str);
        let changes = args
            .get("changes")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if changes.is_empty() {
            return Err(OrchestratorError::new(
                "validation_error",
                "changes cannot be empty",
                400,
            ));
        }
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            if let Some(prev) = self.mutation_request(conn, project_id, request_id, "update_ticket", args)? {
                return Ok(prev);
            }
            self.project(conn, project_id)?;
            let ticket = self.ticket(conn, project_id, ticket_id)?;
            let status = ticket["status"].as_str().unwrap_or("").to_string();
            if !matches!(status.as_str(), "backlog" | "ready" | "blocked") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    format!("ticket in {status} cannot be edited"),
                    400,
                ));
            }
            if let Some(deps) = changes.get("depends_on").and_then(Value::as_array) {
                for dep in deps {
                    let dep = dep.as_str().unwrap_or("");
                    if dep == ticket_id {
                        return Err(OrchestratorError::new(
                            "validation_error",
                            "ticket cannot depend on itself",
                            400,
                        ));
                    }
                    let exists: Option<i64> = conn
                        .query_row(
                            "SELECT 1 FROM tickets WHERE project_id = ?1 AND ticket_id = ?2",
                            params![project_id, dep],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(db_err)?;
                    if exists.is_none() {
                        return Err(OrchestratorError::new(
                            "validation_error",
                            format!("depends_on does not exist in project: {dep}"),
                            400,
                        ));
                    }
                }
            }
            let pick = |key: &str| changes.get(key).cloned().unwrap_or_else(|| ticket[key].clone());
            let ticket_type = pick("type").as_str().unwrap_or("").to_string();
            let title = pick("title").as_str().unwrap_or("").to_string();
            let description = pick("description").as_str().unwrap_or("").to_string();
            let target_files = pick("target_files");
            let contracts = pick("contracts");
            let acceptance = pick("acceptance_criteria");
            let depends_on = pick("depends_on");
            let difficulty = pick("difficulty").as_str().unwrap_or("normal").to_string();
            let priority = pick("priority").as_str().unwrap_or("medium").to_string();
            conn.execute(
                "UPDATE tickets SET type = ?1, title = ?2, description = ?3, target_files_json = ?4, \
                 contracts_json = ?5, acceptance_json = ?6, depends_on_json = ?7, difficulty = ?8, \
                 priority = ?9, updated_at = ?10 WHERE project_id = ?11 AND ticket_id = ?12",
                params![
                    ticket_type,
                    title,
                    description,
                    dumps(&target_files),
                    dumps(&contracts),
                    dumps(&acceptance),
                    dumps(&depends_on),
                    difficulty,
                    priority,
                    now_utc(),
                    project_id,
                    ticket_id
                ],
            )
            .map_err(db_err)?;
            let mut changed: Vec<String> = changes.keys().cloned().collect();
            changed.sort();
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "update_ticket",
                Some(ticket_id),
                &json!({"fields": changed, "status": status}),
            )?;
            let updated = self.ticket(conn, project_id, ticket_id)?;
            self.store_mutation_request(conn, project_id, request_id, "update_ticket", args, &updated)?;
            Ok(updated)
        })
    }

    pub fn update_ticket_status(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("update_ticket_status", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let ticket_id = s(args, "ticket_id");
        let target = s(args, "status").to_string();
        let reason = s(args, "reason").to_string();
        let request_id = args.get("request_id").and_then(Value::as_str);
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            if let Some(prev) = self.mutation_request(conn, project_id, request_id, "update_ticket_status", args)? {
                return Ok(prev);
            }
            let ticket = self.ticket(conn, project_id, ticket_id)?;
            let current = ticket["status"].as_str().unwrap_or("").to_string();
            if target == current {
                self.store_mutation_request(
                    conn,
                    project_id,
                    request_id,
                    "update_ticket_status",
                    args,
                    &ticket,
                )?;
                return Ok(ticket);
            }
            let allowed: &[&str] = match current.as_str() {
                "backlog" => &["ready"],
                "ready" => &["in_progress", "blocked"],
                "in_progress" => &["in_review", "blocked"],
                "in_review" => &["changes_requested", "done", "blocked"],
                "changes_requested" => &["in_progress", "blocked"],
                "blocked" => &["in_progress", "ready"],
                _ => &[],
            };
            if !allowed.contains(&target.as_str()) {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    format!("invalid transition: {current} -> {target}"),
                    400,
                ));
            }
            if !ctx.is_admin()
                && (ctx.role == "pm" || is_operator_role(&ctx.role))
                && !(current == "backlog" && target == "ready")
            {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    format!(
                        "role {} can only promote ticket backlog -> ready",
                        ctx.role
                    ),
                    409,
                ));
            }
            if current == "backlog" && target == "ready" && !ctx.is_admin() {
                let project = self.project(conn, project_id)?;
                let pm_auto = ctx.role == "pm"
                    && project["ticket_ready_mode"].as_str() == Some("auto");
                let owner_operator = is_operator_role(&ctx.role);
                if !pm_auto && !owner_operator {
                    return Err(OrchestratorError::new(
                        "invalid_state",
                        "gate backlog -> ready requires operator/admin (or PM in ticket_ready_mode=auto)",
                        409,
                    ));
                }
            }
            if current == "ready" && target == "in_progress" {
                let deps: Vec<String> = ticket["depends_on"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                for dep in deps {
                    let dep_status: Option<String> = conn
                        .query_row(
                            "SELECT status FROM tickets WHERE project_id = ?1 AND ticket_id = ?2",
                            params![project_id, dep],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(db_err)?;
                    if dep_status.as_deref() != Some("done") {
                        return Err(OrchestratorError::new(
                            "dependency_pending",
                            format!("dependency {dep} is not done yet"),
                            409,
                        ));
                    }
                }
            }
            if target == "done" {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "completion (done) happens only through the merge gate",
                    409,
                ));
            }
            if target != "blocked" && bolt_generation(conn, project_id, ticket_id)?.is_some() {
                let active: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM leases WHERE project_id=?1 AND ticket_id=?2 AND expires_at>?3)",
                        params![project_id, ticket_id, now_utc()],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                if !ctx.is_admin() || current != "blocked" || target != "ready" || active {
                    return Err(reconcile_bolt());
                }
                conn.execute(
                    "DELETE FROM bolt_generations WHERE project_id=?1 AND ticket_id=?2",
                    params![project_id, ticket_id],
                )
                .map_err(db_err)?;
                self.audit(
                    conn,
                    project_id,
                    &ctx.agent_id,
                    "bolt_reconciled",
                    Some(ticket_id),
                    &json!({}),
                )?;
            }
            let mut assignee: Option<String> =
                ticket["assignee"].as_str().map(|value| value.to_string());
            if target == "in_progress" && !ctx.is_admin() {
                assignee = Some(ctx.agent_id.clone());
            }
            conn.execute(
                "UPDATE tickets SET status = ?1, assignee = ?2, updated_at = ?3 WHERE project_id = ?4 AND ticket_id = ?5",
                params![target, assignee, now_utc(), project_id, ticket_id],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "update_ticket_status",
                Some(ticket_id),
                &json!({"from": current, "to": target, "reason": reason}),
            )?;
            let updated = self.ticket(conn, project_id, ticket_id)?;
            self.store_mutation_request(
                conn,
                project_id,
                request_id,
                "update_ticket_status",
                args,
                &updated,
            )?;
            Ok(updated)
        })
    }

    pub fn read_chat(&self, args: &Value, ctx: &AuthContext) -> Result<Value, OrchestratorError> {
        self.check("read_chat", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let since = args.get("since_id").and_then(Value::as_i64).unwrap_or(0);
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT project_id, message_id, sender, message, created_at FROM chat_messages \
                     WHERE project_id = ?1 AND message_id > ?2 ORDER BY message_id",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![project_id, since], |r| {
                    Ok(json!({
                        "project_id": r.get::<_, String>("project_id")?,
                        "message_id": r.get::<_, i64>("message_id")?,
                        "sender": r.get::<_, String>("sender")?,
                        "message": r.get::<_, String>("message")?,
                        "created_at": r.get::<_, String>("created_at")?,
                    }))
                })
                .map_err(db_err)?;
            let messages = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            Ok(Value::Array(messages))
        })
    }

    pub fn post_chat(&self, args: &Value, ctx: &AuthContext) -> Result<Value, OrchestratorError> {
        self.check("post_chat", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let sender = s(args, "sender").to_string();
        let message = s(args, "message").to_string();
        if is_operator_role(&ctx.role) && sender != "owner" {
            return Err(OrchestratorError::new(
                "forbidden",
                "owner/workspace operator token (OpenBot) only posts as sender=owner",
                403,
            ));
        }
        if ctx.role == "pm" && sender != "pm" {
            return Err(OrchestratorError::new(
                "forbidden",
                "pm token only posts as sender=pm",
                403,
            ));
        }
        if !ctx.is_admin() && !is_operator_role(&ctx.role) && sender == "owner" {
            return Err(OrchestratorError::new(
                "forbidden",
                "sender=owner is reserved for the operator (owner/workspace operator/admin)",
                403,
            ));
        }
        let expected_run = args.get("expected_run_id").and_then(Value::as_str);
        if ctx.role == "worker" {
            if sender != ctx.agent_id {
                return Err(OrchestratorError::new(
                    "forbidden",
                    "invalid run sender",
                    403,
                ));
            }
            if expected_run.is_none_or(str::is_empty) {
                return Err(OrchestratorError::new(
                    "lease_expired",
                    "chat run inactive",
                    409,
                ));
            }
        } else if expected_run.is_some() {
            return Err(OrchestratorError::new(
                "forbidden",
                "invalid run sender",
                403,
            ));
        }
        let request_id = args.get("request_id").and_then(Value::as_str);
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            if let Some(prev) = self.mutation_request(conn, project_id, request_id, "post_chat", args)? {
                return Ok(prev);
            }
            self.project(conn, project_id)?;
            // Check the run in the same transaction as the insert. A renewal
            // made by the supervisor can race with reassignment.
            if let Some(run_id) = expected_run {
                let worker = ctx.worker_id.as_deref().unwrap_or(&ctx.agent_id);
                let active: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM agent_runs r JOIN leases l \
                         USING(project_id, ticket_id, attempt, agent_id, worker_id, durable_task_id) \
                         WHERE r.project_id=?1 AND r.run_id=?2 AND r.role='worker' \
                         AND r.status='running' AND r.agent_id=?3 AND r.worker_id=?4 AND l.expires_at>?5)",
                        params![project_id, run_id, ctx.agent_id, worker, now_utc()],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                if !active {
                    return Err(OrchestratorError::new(
                        "lease_expired",
                        "chat run inactive",
                        409,
                    ));
                }
            }
            let message_id = self.next_int(conn, "chat_messages", "message_id", project_id)?;
            let now = now_utc();
            conn.execute(
                "INSERT INTO chat_messages(project_id, message_id, sender, message, created_at) VALUES(?1, ?2, ?3, ?4, ?5)",
                params![project_id, message_id, sender, message, now],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "post_chat",
                Some(&message_id.to_string()),
                &json!({"sender": sender}),
            )?;
            let posted = json!({
                "project_id": project_id,
                "message_id": message_id,
                "sender": sender,
                "message": message,
                "created_at": now,
            });
            self.store_mutation_request(conn, project_id, request_id, "post_chat", args, &posted)?;
            Ok(posted)
        })
    }

    pub fn open_pr(&self, args: &Value, ctx: &AuthContext) -> Result<Value, OrchestratorError> {
        self.check("open_pr", args)?;
        let checkpoint = args.get("expected_local_head").and_then(Value::as_str);
        let attempt = args.get("expected_attempt").and_then(Value::as_i64);
        let expected_run = args.get("expected_run_id").and_then(Value::as_str);
        let mismatch =
            || OrchestratorError::new("checkpoint_mismatch", "local checkpoint diverged", 409);
        let bolt = args["bolt_checkpoint"] == true;
        if (ctx.role == "worker" && (attempt.is_none() || expected_run.is_none()))
            || (checkpoint.is_some() && attempt.is_none())
            || (expected_run.is_some() && attempt.is_none())
            || (bolt && (checkpoint.is_none() || expected_run.is_none()))
        {
            return Err(mismatch());
        }
        let expected_generation = if bolt { attempt } else { None };
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        self.ensure_project_active(project_id)?;
        let ticket_id = s(args, "ticket_id").to_string();
        let branch = s(args, "branch").to_string();
        let title = s(args, "title").to_string();
        let description = s(args, "description").to_string();
        let base = "main".to_string();

        // Pre-validation outside the transaction: network calls to GitHub App
        // must not hold the SQLite lock.
        let project = self.db.with_conn(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let project = self.project(conn, project_id)?;
            self.ticket(conn, project_id, &ticket_id)?;
            if bolt_generation(conn, project_id, &ticket_id)? != expected_generation {
                return Err(mismatch());
            }
            validate_open_pr_fence(
                conn,
                project_id,
                &ticket_id,
                &project,
                ctx,
                attempt,
                expected_run,
                checkpoint.is_some(),
            )?;
            let status: String = conn
                .query_row(
                    "SELECT status FROM tickets WHERE project_id = ?1 AND ticket_id = ?2",
                    params![project_id, ticket_id],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if status != "in_progress" && status != "changes_requested" {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "PR requires ticket in_progress or changes_requested",
                    400,
                ));
            }
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM prs WHERE project_id = ?1 AND branch = ?2 AND status = 'open'",
                    params![project_id, branch],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if exists.is_some() {
                return Err(OrchestratorError::new(
                    "conflict",
                    "an open PR already exists for this branch",
                    409,
                ));
            }
            Ok(project)
        })?;
        let raw_repo_path = project["repo_path"].as_str().unwrap_or("").to_string();
        let repo_path = self.effective_repo_path(project_id, &raw_repo_path);
        let staged = if let Some(expected) = checkpoint {
            if !s(&project, "github_repo").is_empty() {
                return Err(mismatch());
            }
            if let Some(wm) = self.agent_workspace(&ctx.agent_id)? {
                let cache = wm.repo_cache_path(project_id).map_err(workspace_err)?;
                if !wm
                    .fetch_bundle(project_id, &branch, Some(expected))
                    .map_err(workspace_err)?
                {
                    return Err(mismatch());
                }
                Some((cache.to_string_lossy().into_owned(), expected.to_owned()))
            } else {
                None
            }
        } else {
            None
        };
        let (head_sha, diff, conflict) = match if staged.is_some() {
            staged.clone()
        } else {
            self.resolve_agent_branch(&repo_path, project_id, &branch, &ctx.agent_id)?
        } {
            Some((path, sha)) => {
                let diff = git_diff(&path, &base, &sha);
                let conflict = detect_merge_conflict(&path, &base, &sha);
                (sha, diff, conflict)
            }
            None => ("pending".to_string(), String::new(), false),
        };
        if let Some(expected) = checkpoint {
            if expected != head_sha || !s(&project, "github_repo").is_empty() {
                return Err(mismatch());
            }
        }

        // Publish to GitHub App before saving the local PR. A durable,
        // fence-bound intent is committed before push/PR so a crash, lost lease
        // or ambiguous API response can be reconciled without orphan PRs or
        // duplicate effects.
        let github_context = self.project_github_context(project_id)?;
        let mut github_pr: Option<(i64, String)> = None;
        let mut effect_id: Option<String> = None;
        let mut effect_generation: Option<i64> = None;
        if checkpoint.is_some() && github_context.is_some() {
            return Err(mismatch());
        }
        // Serialize external-effect mutations (and reconciliation) per
        // branch from the pending intent through the final local PR commit.
        let effect_lock = if github_context.is_some() {
            Some(self.acquire_external_effect_lock(project_id, &branch)?)
        } else {
            None
        };
        if let Some((repo, app)) = github_context.as_ref() {
            if !is_hex_sha(&head_sha) {
                return Err(OrchestratorError::new(
                    "branch_not_found",
                    format!("branch {branch} has no resolvable commit to open PR on GitHub"),
                    404,
                ));
            }
            let id = open_pr_effect_id(
                project_id,
                &ticket_id,
                &branch,
                attempt,
                expected_run,
                &head_sha,
            );
            let worker_id = ctx
                .worker_id
                .clone()
                .unwrap_or_else(|| ctx.agent_id.clone());
            let generation = self.db.with_tx(|conn| {
                Self::ensure_project_active_conn(conn, project_id)?;
                let project = self.project(conn, project_id)?;
                ensure_link_repo(&project, repo)?;
                if bolt_generation(conn, project_id, &ticket_id)? != expected_generation {
                    return Err(mismatch());
                }
                validate_open_pr_fence(
                    conn,
                    project_id,
                    &ticket_id,
                    &project,
                    ctx,
                    attempt,
                    expected_run,
                    checkpoint.is_some(),
                )?;
                let ticket = self.ticket(conn, project_id, &ticket_id)?;
                let status = ticket["status"].as_str().unwrap_or("");
                if status != "in_progress" && status != "changes_requested" {
                    return Err(OrchestratorError::new(
                        "invalid_state",
                        "PR requires ticket in_progress or changes_requested",
                        400,
                    ));
                }
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM prs WHERE project_id = ?1 AND branch = ?2 AND status = 'open'",
                        params![project_id, branch],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                if exists.is_some() {
                    return Err(OrchestratorError::new(
                        "conflict",
                        "an open PR already exists for this branch",
                        409,
                    ));
                }
                let now = now_utc();
                let existing: Option<(String, i64)> = conn
                    .query_row(
                        "SELECT status, generation FROM external_effects WHERE project_id = ?1 AND effect_id = ?2",
                        params![project_id, id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(db_err)?;
                if matches!(
                    existing.as_ref().map(|(status, _)| status.as_str()),
                    Some("applied") | Some("reconciled")
                ) {
                    return Err(OrchestratorError::new(
                        "conflict",
                        "external effect already applied",
                        409,
                    ));
                }
                if existing.is_some() {
                    conn.execute(
                        "UPDATE external_effects SET status = 'pending', generation = generation + 1, \
                         agent_id = ?3, worker_id = ?4, branch = ?5, base_branch = ?6, \
                         expected_attempt = ?7, expected_run_id = ?8, github_repo = ?9, head_sha = ?10, \
                         pr_number = NULL, pr_url = '', last_error = '', updated_at = ?11 \
                         WHERE project_id = ?1 AND effect_id = ?2",
                        params![
                            project_id,
                            id,
                            ctx.agent_id,
                            worker_id,
                            branch,
                            base,
                            attempt,
                            expected_run.unwrap_or(""),
                            repo,
                            head_sha,
                            now
                        ],
                    )
                    .map_err(db_err)?;
                } else {
                    conn.execute(
                        "INSERT INTO external_effects(project_id, effect_id, kind, ticket_id, agent_id, worker_id, \
                         branch, base_branch, expected_attempt, expected_run_id, status, generation, github_repo, head_sha, \
                         created_at, updated_at) \
                         VALUES(?1, ?2, 'github_open_pr', ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending', 1, ?10, ?11, ?12, ?12)",
                        params![
                            project_id,
                            id,
                            ticket_id,
                            ctx.agent_id,
                            worker_id,
                            branch,
                            base,
                            attempt,
                            expected_run.unwrap_or(""),
                            repo,
                            head_sha,
                            now
                        ],
                    )
                    .map_err(db_err)?;
                }
                let generation: i64 = conn
                    .query_row(
                        "SELECT generation FROM external_effects WHERE project_id = ?1 AND effect_id = ?2",
                        params![project_id, id],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                self.audit(
                    conn,
                    project_id,
                    &ctx.agent_id,
                    "external_effect_intent",
                    Some(&id),
                    &json!({
                        "kind": "github_open_pr",
                        "ticket_id": ticket_id,
                        "branch": branch,
                        "expected_attempt": attempt,
                        "expected_run_id": expected_run,
                        "github_repo": repo,
                        "head_sha": head_sha,
                    }),
                )?;
                Ok(generation)
            })?;
            effect_id = Some(id.clone());
            effect_generation = Some(generation);
            let pushed = match self.push_branch_to_github(
                &ctx.agent_id,
                app,
                repo,
                project_id,
                &branch,
                &base,
                &raw_repo_path,
            ) {
                Ok(pushed) => pushed,
                Err(err) => {
                    self.note_external_effect_pending(project_id, &id, generation, &err.message);
                    return Err(err);
                }
            };
            let pushed_sha = pushed["head_sha"].as_str().unwrap_or("").to_string();
            let body = github_pr_body(&description, &ticket_id, &pushed_sha);
            let pr = match app.create_or_update_pr(repo, &branch, &base, &title, &body) {
                Ok(pr) => pr,
                Err(err) => {
                    let err = github_api_err(err);
                    self.note_external_effect_pending(project_id, &id, generation, &err.message);
                    return Err(err);
                }
            };
            let number = match pr.get("number").and_then(Value::as_i64).filter(|n| *n > 0) {
                Some(number) => number,
                None => {
                    let err = OrchestratorError::new(
                        "github_error",
                        "GitHub response without PR number",
                        502,
                    );
                    self.note_external_effect_pending(project_id, &id, generation, &err.message);
                    return Err(err);
                }
            };
            let url = pr
                .get("html_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Err(err) = self
                .record_external_effect_remote(project_id, &id, generation, number, &url, &head_sha)
            {
                self.note_external_effect_pending(project_id, &id, generation, &err.message);
                return Err(err);
            }
            github_pr = Some((number, url));
        }

        let final_result = self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let project = self.project(conn, project_id)?;
            if let Some((repo, _)) = github_context.as_ref() {
                ensure_link_repo(&project, repo)?;
            }
            if bolt_generation(conn, project_id, &ticket_id)? != expected_generation {
                return Err(mismatch());
            }
            if attempt.is_some() {
                validate_open_pr_fence(
                    conn,
                    project_id,
                    &ticket_id,
                    &project,
                    ctx,
                    attempt,
                    expected_run,
                    checkpoint.is_some(),
                )?;
                if bolt {
                    conn.execute(
                        "DELETE FROM bolt_generations WHERE project_id=?1 AND ticket_id=?2",
                        params![project_id, ticket_id],
                    )
                    .map_err(db_err)?;
                }
            }
            let ticket = self.ticket(conn, project_id, &ticket_id)?;
            let status = ticket["status"].as_str().unwrap_or("");
            if status != "in_progress" && status != "changes_requested" {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "PR requires ticket in_progress or changes_requested",
                    400,
                ));
            }
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM prs WHERE project_id = ?1 AND branch = ?2 AND status = 'open'",
                    params![project_id, branch],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if exists.is_some() {
                return Err(OrchestratorError::new(
                    "conflict",
                    "an open PR already exists for this branch",
                    409,
                ));
            }
            let pr_id = self.next_prefixed(conn, "prs", "pr_id", project_id, "PR")?;
            let now = now_utc();
            let (gh_number, gh_url) = match github_pr.as_ref() {
                Some((number, url)) => (Some(*number), Some(url.clone())),
                None => (None, None),
            };
            conn.execute(
                "INSERT INTO prs(project_id, pr_id, ticket_id, author_agent_id, branch, base_branch, title, description, head_sha, diff_text, status, ci_status, merge_conflict, github_pr_number, github_pr_url, created_at, updated_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'open', 'pending', ?11, ?12, ?13, ?14, ?14)",
                params![
                    project_id,
                    pr_id,
                    ticket_id,
                    ctx.agent_id,
                    branch,
                    base,
                    title,
                    description,
                    head_sha,
                    diff,
                    if conflict { 1i64 } else { 0i64 },
                    gh_number,
                    gh_url,
                    now
                ],
            )
            .map_err(db_err)?;
            let ci_id = self.next_prefixed(conn, "ci_runs", "ci_id", project_id, "CI")?;
            conn.execute(
                "INSERT INTO ci_runs(project_id, ci_id, pr_id, head_sha, status, logs_text, started_at) VALUES(?1, ?2, ?3, ?4, 'pending', '', ?5)",
                params![project_id, ci_id, pr_id, head_sha, now],
            )
            .map_err(db_err)?;
            conn.execute(
                "UPDATE tickets SET status = 'in_review', updated_at = ?1 WHERE project_id = ?2 AND ticket_id = ?3",
                params![now, project_id, ticket_id],
            )
            .map_err(db_err)?;
            if let (Some(id), Some(generation)) = (effect_id.as_deref(), effect_generation) {
                let changed = conn
                    .execute(
                        "UPDATE external_effects SET status = 'applied', pr_number = ?4, \
                         pr_url = ?5, head_sha = ?6, last_error = '', updated_at = ?7 \
                         WHERE project_id = ?1 AND effect_id = ?2 AND status = 'pending' \
                         AND generation = ?3",
                        params![
                            project_id,
                            id,
                            generation,
                            gh_number,
                            gh_url.as_deref().unwrap_or(""),
                            head_sha,
                            now
                        ],
                    )
                    .map_err(db_err)?;
                if changed != 1 {
                    return Err(OrchestratorError::new(
                        "internal_error",
                        "external effect intent was not pending at expected generation",
                        500,
                    ));
                }
            }
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "open_pr",
                Some(&pr_id),
                &json!({
                    "ticket_id": ticket_id,
                    "branch": branch,
                    "github_pr_number": gh_number,
                    "github_pr_url": gh_url,
                    "external_effect_id": effect_id,
                }),
            )?;
            let review_task = self.ensure_review_task(conn, project_id, &pr_id, &ctx.agent_id)?;
            let mut result = self.pr(conn, project_id, &pr_id)?;
            if let Some(map) = result.as_object_mut() {
                map.insert("ci_id".to_string(), json!(ci_id));
                map.insert("review_task".to_string(), review_task.unwrap_or(Value::Null));
            }
            if let Some((cache, sha)) = &staged {
                // BEGIN IMMEDIATE serializes promotion against lease changes.
                let status = safe_git_command(cache, &["update-ref", &format!("refs/heads/{branch}"), sha])
                    .status().map_err(|_| mismatch())?;
                if !status.success() { return Err(mismatch()); }
            }
            Ok((result, ci_id))
        });
        let (result, ci_id) = match final_result {
            Ok(value) => value,
            Err(err) => {
                if let (Some(id), Some((_, app)), Some(generation)) = (
                    effect_id.as_deref(),
                    github_context.as_ref(),
                    effect_generation,
                ) {
                    self.note_external_effect_pending(project_id, id, generation, &err.message);
                    // Release the branch lock before reconciliation acquires it.
                    drop(effect_lock);
                    let effect = self.db.with_conn(|conn| {
                        conn.query_row(
                            "SELECT * FROM external_effects WHERE project_id = ?1 AND effect_id = ?2",
                            params![project_id, id],
                            row_to_external_effect,
                        )
                        .optional()
                        .map_err(db_err)
                    });
                    match effect {
                        Ok(Some(effect)) if s(&effect, "status") == "pending" => {
                            if let Err(rec_err) =
                                self.reconcile_open_pr_effect_row(&effect, app, &ctx.agent_id)
                            {
                                self.note_external_effect_pending(
                                    project_id,
                                    id,
                                    generation,
                                    &format!("{} (reconcile: {})", err.message, rec_err.message),
                                );
                            }
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => {}
                        Err(rec_err) => {
                            self.note_external_effect_pending(
                                project_id,
                                id,
                                generation,
                                &format!("{} (reconcile: {})", err.message, rec_err.message),
                            );
                        }
                    }
                }
                return Err(err);
            }
        };
        let mut result = result;
        if let Some(map) = result.as_object_mut() {
            if github_pr.is_some() {
                map.insert("github_sync".to_string(), json!({"status": "synced"}));
                let check = self.github_ci_check(project_id, &ci_id, None, github_context.as_ref());
                map.insert("github_check".to_string(), check);
            } else {
                map.insert("github_sync".to_string(), json!({"status": "local_only"}));
            }
        }
        Ok(result)
    }

    fn note_external_effect_pending(
        &self,
        project_id: &str,
        effect_id: &str,
        generation: i64,
        message: &str,
    ) {
        let _ = self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE external_effects SET last_error = ?4, updated_at = ?5 \
                 WHERE project_id = ?1 AND effect_id = ?2 AND status = 'pending' AND generation = ?3",
                params![
                    project_id,
                    effect_id,
                    generation,
                    truncate_chars(message, 1000),
                    now_utc()
                ],
            )
            .map_err(db_err)?;
            Ok(())
        });
    }

    fn record_external_effect_remote(
        &self,
        project_id: &str,
        effect_id: &str,
        generation: i64,
        pr_number: i64,
        pr_url: &str,
        head_sha: &str,
    ) -> Result<(), OrchestratorError> {
        self.db.with_tx(|conn| {
            let changed = conn
                .execute(
                    "UPDATE external_effects SET pr_number = ?4, pr_url = ?5, head_sha = ?6, \
                     last_error = '', updated_at = ?7 \
                     WHERE project_id = ?1 AND effect_id = ?2 AND status = 'pending' AND generation = ?3",
                    params![
                        project_id,
                        effect_id,
                        generation,
                        pr_number,
                        pr_url,
                        head_sha,
                        now_utc()
                    ],
                )
                .map_err(db_err)?;
            if changed != 1 {
                return Err(OrchestratorError::new(
                    "internal_error",
                    "external effect intent could not record remote PR",
                    500,
                ));
            }
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_external_effect(
        &self,
        project_id: &str,
        effect_id: &str,
        expected_generation: i64,
        status: &str,
        pr_number: Option<i64>,
        pr_url: Option<&str>,
        last_error: &str,
        actor: &str,
        audit_action: Option<&str>,
    ) -> Result<bool, OrchestratorError> {
        let url = pr_url.unwrap_or("");
        let err_text = truncate_chars(last_error, 1000);
        self.db.with_tx(|conn| {
            let changed = conn
                .execute(
                    "UPDATE external_effects SET status = ?4, pr_number = COALESCE(?5, pr_number), \
                     pr_url = CASE WHEN ?6 = '' THEN pr_url ELSE ?6 END, last_error = ?7, \
                     updated_at = ?8 WHERE project_id = ?1 AND effect_id = ?2 AND status = 'pending' \
                     AND generation = ?3",
                    params![
                        project_id,
                        effect_id,
                        expected_generation,
                        status,
                        pr_number,
                        url,
                        err_text,
                        now_utc()
                    ],
                )
                .map_err(db_err)?;
            if changed == 1 {
                if let Some(action) = audit_action {
                    self.audit(
                        conn,
                        project_id,
                        actor,
                        action,
                        Some(effect_id),
                        &json!({
                            "status": status,
                            "pr_number": pr_number,
                            "pr_url": url,
                            "error": err_text,
                        }),
                    )?;
                }
            }
            Ok(changed == 1)
        })
    }

    /// Resolves local ownership/transitions for a pending effect under the
    /// per-branch lock. Returns `(Some(outcome), None)` when finished/deferred
    /// or `(None, Some(fresh_row))` when a remote action may still be needed.
    fn resolve_external_effect_local(
        &self,
        snapshot: &Value,
        actor: &str,
    ) -> Result<(Option<Value>, Option<Value>), OrchestratorError> {
        let project_id = s(snapshot, "project_id").to_string();
        let effect_id = s(snapshot, "effect_id").to_string();
        let outcome = |action: &str, detail: &str| json!({"action": action, "detail": detail, "effect_id": effect_id});
        self.db.with_conn(|conn| {
            let Some(fresh) = external_effect_fresh_pending(conn, snapshot)? else {
                return Ok((
                    Some(outcome(
                        "skipped",
                        "external effect changed during reconciliation",
                    )),
                    None,
                ));
            };
            let generation = fresh.get("generation").and_then(Value::as_i64).unwrap_or(1);
            let number = fresh.get("pr_number").and_then(Value::as_i64);
            let state = inspect_external_effect_local_state(conn, &fresh, number)?;
            if let Some((owner_id, owner_status)) = state.other_owner {
                let msg =
                    format!("superseded by concurrent external effect {owner_id} ({owner_status})");
                let changed = self.finish_external_effect(
                    &project_id,
                    &effect_id,
                    generation,
                    "superseded",
                    number,
                    None,
                    &msg,
                    actor,
                    Some("external_effect_superseded"),
                )?;
                return Ok((
                    Some(if changed {
                        outcome("superseded", &msg)
                    } else {
                        outcome("skipped", "external effect changed during reconciliation")
                    }),
                    None,
                ));
            }
            if let Some((_, _, local_url)) = state.by_number {
                let changed = self.finish_external_effect(
                    &project_id,
                    &effect_id,
                    generation,
                    "reconciled",
                    number,
                    local_url.as_deref(),
                    "",
                    actor,
                    Some("external_effect_reconciled"),
                )?;
                return Ok((
                    Some(if changed {
                        outcome("reconciled", "local PR already references remote PR")
                    } else {
                        outcome("skipped", "external effect changed during reconciliation")
                    }),
                    None,
                ));
            }
            if let Some((_, local_number, local_url)) = state.by_branch {
                let adopt = match (number, local_number) {
                    (None, Some(local_number)) => Some(local_number),
                    (Some(pr_number), Some(local_number)) if pr_number == local_number => {
                        Some(local_number)
                    }
                    _ => None,
                };
                if let Some(local_number) = adopt {
                    let changed = self.finish_external_effect(
                        &project_id,
                        &effect_id,
                        generation,
                        "reconciled",
                        Some(local_number),
                        local_url.as_deref(),
                        "",
                        actor,
                        Some("external_effect_reconciled"),
                    )?;
                    return Ok((
                        Some(if changed {
                            outcome("reconciled", "adopted local PR GitHub number")
                        } else {
                            outcome("skipped", "external effect changed during reconciliation")
                        }),
                        None,
                    ));
                }
                let msg = format!(
                    "local PR already exists for branch without matching GitHub PR ({number:?})"
                );
                let changed = self.finish_external_effect(
                    &project_id,
                    &effect_id,
                    generation,
                    "superseded",
                    number,
                    None,
                    &msg,
                    actor,
                    Some("external_effect_superseded"),
                )?;
                return Ok((
                    Some(if changed {
                        outcome("superseded", &msg)
                    } else {
                        outcome("skipped", "external effect changed during reconciliation")
                    }),
                    None,
                ));
            }
            if let Some(pr_id) = state.open_conflict {
                let msg = format!(
                    "local open PR {pr_id} already references branch or remote PR ({number:?})"
                );
                let changed = self.finish_external_effect(
                    &project_id,
                    &effect_id,
                    generation,
                    "superseded",
                    number,
                    None,
                    &msg,
                    actor,
                    Some("external_effect_superseded"),
                )?;
                return Ok((
                    Some(if changed {
                        outcome("superseded", &msg)
                    } else {
                        outcome("skipped", "external effect changed during reconciliation")
                    }),
                    None,
                ));
            }
            Ok((None, Some(fresh)))
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_remote_pr_locked(
        &self,
        effect: &Value,
        app: &GitHubApp,
        actor: &str,
        repo: &str,
        number: i64,
        remote_pr: &Value,
        existing_error: &str,
    ) -> Result<Value, OrchestratorError> {
        let project_id = s(effect, "project_id").to_string();
        let effect_id = s(effect, "effect_id").to_string();
        let branch = s(effect, "branch");
        let head_sha = s(effect, "head_sha");
        let generation = effect
            .get("generation")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let outcome = |action: &str, detail: &str| json!({"action": action, "detail": detail, "effect_id": effect_id});
        let remote_url = remote_pr
            .get("html_url")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let state = remote_pr.get("state").and_then(Value::as_str).unwrap_or("");
        let merged = remote_pr
            .get("merged_at")
            .map(|v| !v.is_null())
            .unwrap_or(false)
            || remote_pr.get("merged").and_then(Value::as_bool) == Some(true);
        if state != "open" {
            let (status, msg, audit) = if merged {
                (
                    "failed",
                    format!("remote PR #{number} was already merged without a local PR"),
                    "external_effect_failed",
                )
            } else {
                (
                    "compensated",
                    format!("remote PR #{number} was already closed"),
                    "external_effect_compensated",
                )
            };
            let changed = self.finish_external_effect(
                &project_id,
                &effect_id,
                generation,
                status,
                Some(number),
                remote_url,
                &msg,
                actor,
                Some(audit),
            )?;
            return Ok(if changed {
                outcome(status, &msg)
            } else {
                outcome("skipped", "external effect changed during reconciliation")
            });
        }
        let remote_sha = remote_pr
            .get("head")
            .and_then(|v| v.get("sha"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if head_sha.is_empty() || remote_sha.is_empty() {
            let msg = format!("remote PR #{number} missing head sha; refusing to close blindly");
            self.note_external_effect_pending(&project_id, &effect_id, generation, &msg);
            return Ok(outcome("deferred", &msg));
        }
        if remote_sha != head_sha {
            let msg = format!("remote PR #{number} head advanced to {remote_sha}");
            let changed = self.finish_external_effect(
                &project_id,
                &effect_id,
                generation,
                "superseded",
                Some(number),
                remote_url,
                &msg,
                actor,
                Some("external_effect_superseded"),
            )?;
            return Ok(if changed {
                outcome("superseded", &msg)
            } else {
                outcome("skipped", "external effect changed during reconciliation")
            });
        }
        let remote_branch = remote_pr
            .get("head")
            .and_then(|v| v.get("ref"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !remote_branch.is_empty() && remote_branch != branch {
            let msg =
                format!("remote PR #{number} branch changed to {remote_branch}; refusing to close");
            let changed = self.finish_external_effect(
                &project_id,
                &effect_id,
                generation,
                "superseded",
                Some(number),
                remote_url,
                &msg,
                actor,
                Some("external_effect_superseded"),
            )?;
            return Ok(if changed {
                outcome("superseded", &msg)
            } else {
                outcome("skipped", "external effect changed during reconciliation")
            });
        }
        // Final local revalidation under the same lock immediately before the
        // only remote mutation (close_pr).
        let fresh = match self.resolve_external_effect_local(effect, actor)? {
            (Some(done), _) => return Ok(done),
            (None, Some(fresh)) => fresh,
            (None, None) => {
                return Ok(outcome(
                    "skipped",
                    "external effect changed during reconciliation",
                ))
            }
        };
        let fresh_number = fresh.get("pr_number").and_then(Value::as_i64);
        if fresh_number.is_some() && fresh_number != Some(number) {
            let msg = format!(
                "external effect now references PR #{:?} instead of #{number}",
                fresh_number
            );
            let fresh_generation = fresh
                .get("generation")
                .and_then(Value::as_i64)
                .unwrap_or(generation);
            self.note_external_effect_pending(&project_id, &effect_id, fresh_generation, &msg);
            return Ok(outcome("deferred", &msg));
        }
        let fresh_generation = fresh
            .get("generation")
            .and_then(Value::as_i64)
            .unwrap_or(generation);
        let blocked = self.db.with_conn(|conn| {
            let state = inspect_external_effect_local_state(conn, &fresh, Some(number))?;
            Ok::<_, OrchestratorError>(if state.fence_active || state.any_lease {
                Some(format!(
                    "active fence still owns {effect_id}; awaiting open_pr retry"
                ))
            } else {
                None
            })
        })?;
        if let Some(msg) = blocked {
            self.note_external_effect_pending(&project_id, &effect_id, fresh_generation, &msg);
            return Ok(outcome("deferred", &msg));
        }
        match app.close_pr(repo, number as u64) {
            Ok(_) => {
                let suffix = if existing_error.is_empty() {
                    String::new()
                } else {
                    format!(": {existing_error}")
                };
                let msg = format!("closed orphaned remote PR #{number}{suffix}");
                let changed = self.finish_external_effect(
                    &project_id,
                    &effect_id,
                    fresh_generation,
                    "compensated",
                    Some(number),
                    remote_url,
                    &msg,
                    actor,
                    Some("external_effect_compensated"),
                )?;
                Ok(if changed {
                    outcome("compensated", &msg)
                } else {
                    outcome("skipped", "external effect changed during reconciliation")
                })
            }
            Err(err) => {
                let msg = format!("close orphaned remote PR #{number}: {err}");
                self.note_external_effect_pending(&project_id, &effect_id, fresh_generation, &msg);
                Ok(outcome("deferred", &msg))
            }
        }
    }

    fn reconcile_open_pr_effect_row(
        &self,
        effect: &Value,
        app: &GitHubApp,
        actor: &str,
    ) -> Result<Value, OrchestratorError> {
        let project_id = s(effect, "project_id").to_string();
        let effect_id = s(effect, "effect_id").to_string();
        let branch = s(effect, "branch").to_string();
        let base = s(effect, "base_branch").to_string();
        let repo_raw = s(effect, "github_repo").to_string();
        let existing_error = s(effect, "last_error").to_string();
        let outcome = |action: &str, detail: &str| json!({"action": action, "detail": detail, "effect_id": effect_id});

        let repo = match github::validate_repo(&repo_raw) {
            Ok(repo) => repo,
            Err(err) => {
                let msg = format!("invalid stored github_repo: {err}");
                let generation = effect
                    .get("generation")
                    .and_then(Value::as_i64)
                    .unwrap_or(1);
                self.note_external_effect_pending(&project_id, &effect_id, generation, &msg);
                return Ok(outcome("deferred", &msg));
            }
        };

        // Local ownership/adoption transitions run under the per-branch lock.
        let fresh = {
            let _lock = self.acquire_external_effect_lock(&project_id, &branch)?;
            match self.resolve_external_effect_local(effect, actor)? {
                (Some(done), _) => return Ok(done),
                (None, Some(fresh)) => fresh,
                (None, None) => {
                    return Ok(outcome(
                        "skipped",
                        "external effect changed during reconciliation",
                    ))
                }
            }
        };

        if let Some(number) = fresh.get("pr_number").and_then(Value::as_i64) {
            // Read-only remote snapshot without the lock (allows open_pr to
            // make progress); every decision/mutation below revalidates under
            // the lock with a fresh remote read.
            if let Err(err) = app.get_pr(&repo, number as u64) {
                let msg = format!("get remote PR #{number}: {err}");
                let generation = fresh.get("generation").and_then(Value::as_i64).unwrap_or(1);
                self.note_external_effect_pending(&project_id, &effect_id, generation, &msg);
                return Ok(outcome("deferred", &msg));
            }
            let _lock = self.acquire_external_effect_lock(&project_id, &branch)?;
            let fresh = match self.resolve_external_effect_local(&fresh, actor)? {
                (Some(done), _) => return Ok(done),
                (None, Some(fresh)) => fresh,
                (None, None) => {
                    return Ok(outcome(
                        "skipped",
                        "external effect changed during reconciliation",
                    ))
                }
            };
            let number = fresh
                .get("pr_number")
                .and_then(Value::as_i64)
                .unwrap_or(number);
            let remote_pr = match app.get_pr(&repo, number as u64) {
                Ok(pr) => pr,
                Err(err) => {
                    let msg = format!("get remote PR #{number}: {err}");
                    let generation = fresh.get("generation").and_then(Value::as_i64).unwrap_or(1);
                    self.note_external_effect_pending(&project_id, &effect_id, generation, &msg);
                    return Ok(outcome("deferred", &msg));
                }
            };
            return self.finalize_remote_pr_locked(
                &fresh,
                app,
                actor,
                &repo,
                number,
                &remote_pr,
                &existing_error,
            );
        }

        // No recorded PR number: hold the lock across find_open_pr and any
        // follow-up close so an open_pr retry cannot interleave.
        let _lock = self.acquire_external_effect_lock(&project_id, &branch)?;
        let fresh = match self.resolve_external_effect_local(&fresh, actor)? {
            (Some(done), _) => return Ok(done),
            (None, Some(fresh)) => fresh,
            (None, None) => {
                return Ok(outcome(
                    "skipped",
                    "external effect changed during reconciliation",
                ))
            }
        };
        if let Some(number) = fresh.get("pr_number").and_then(Value::as_i64) {
            let remote_pr = match app.get_pr(&repo, number as u64) {
                Ok(pr) => pr,
                Err(err) => {
                    let msg = format!("get remote PR #{number}: {err}");
                    let generation = fresh.get("generation").and_then(Value::as_i64).unwrap_or(1);
                    self.note_external_effect_pending(&project_id, &effect_id, generation, &msg);
                    return Ok(outcome("deferred", &msg));
                }
            };
            return self.finalize_remote_pr_locked(
                &fresh,
                app,
                actor,
                &repo,
                number,
                &remote_pr,
                &existing_error,
            );
        }
        match app.find_open_pr(&repo, &branch, &base) {
            Ok(Some(pr)) => {
                let Some(number) = pr.get("number").and_then(Value::as_i64).filter(|n| *n > 0)
                else {
                    let msg = "remote PR response without number";
                    let generation = fresh.get("generation").and_then(Value::as_i64).unwrap_or(1);
                    self.note_external_effect_pending(&project_id, &effect_id, generation, msg);
                    return Ok(outcome("deferred", msg));
                };
                self.finalize_remote_pr_locked(
                    &fresh,
                    app,
                    actor,
                    &repo,
                    number,
                    &pr,
                    &existing_error,
                )
            }
            Ok(None) => {
                let msg = format!("no remote PR found for {branch} ({existing_error})");
                let generation = fresh.get("generation").and_then(Value::as_i64).unwrap_or(1);
                let changed = self.finish_external_effect(
                    &project_id,
                    &effect_id,
                    generation,
                    "failed",
                    None,
                    None,
                    &msg,
                    actor,
                    Some("external_effect_failed"),
                )?;
                Ok(if changed {
                    outcome("failed", &msg)
                } else {
                    outcome("skipped", "external effect changed during reconciliation")
                })
            }
            Err(err) => {
                let msg = format!("find remote PR for {branch}: {err}");
                let generation = fresh.get("generation").and_then(Value::as_i64).unwrap_or(1);
                self.note_external_effect_pending(&project_id, &effect_id, generation, &msg);
                Ok(outcome("deferred", &msg))
            }
        }
    }

    /// Reconciles pending external effects. Active fences stay pending for a
    /// retry; abandoned intents adopt an existing local PR, close an orphaned
    /// remote PR whose head still matches the intent, or report an anomaly.
    pub fn reconcile_external_effects(
        &self,
        project_id: Option<&str>,
    ) -> Result<Value, OrchestratorError> {
        let rows = self.db.with_conn(|conn| {
            if let Some(pid) = project_id {
                let mut stmt = conn
                    .prepare(
                        "SELECT * FROM external_effects WHERE status = 'pending' \
                         AND project_id = ?1 ORDER BY created_at, effect_id",
                    )
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map(params![pid], row_to_external_effect)
                    .map_err(db_err)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(db_err)?;
                Ok(rows)
            } else {
                let mut stmt = conn
                    .prepare(
                        "SELECT * FROM external_effects WHERE status = 'pending' \
                         ORDER BY created_at, effect_id",
                    )
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map([], row_to_external_effect)
                    .map_err(db_err)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(db_err)?;
                Ok(rows)
            }
        })?;
        let mut summary = json!({
            "examined": rows.len(),
            "reconciled": 0,
            "compensated": 0,
            "superseded": 0,
            "skipped": 0,
            "failed": 0,
            "pending": 0,
            "errors": [],
        });
        for effect in rows {
            let project_id = s(&effect, "project_id").to_string();
            let effect_id = s(&effect, "effect_id").to_string();
            let generation = effect
                .get("generation")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            let app = match self.github_app_optional() {
                Ok(Some(app)) => app,
                Ok(None) => {
                    let msg = "GitHub App is not configured";
                    self.note_external_effect_pending(&project_id, &effect_id, generation, msg);
                    record_effect_reconcile_error(&mut summary, &project_id, &effect_id, msg);
                    continue;
                }
                Err(err) => {
                    let msg = format!("GitHub App configuration: {err}");
                    self.note_external_effect_pending(&project_id, &effect_id, generation, &msg);
                    record_effect_reconcile_error(&mut summary, &project_id, &effect_id, &msg);
                    continue;
                }
            };
            match self.reconcile_open_pr_effect_row(&effect, &app, "reconciler") {
                Ok(outcome) => {
                    if let Some(obj) = summary.as_object_mut() {
                        let action = outcome["action"].as_str().unwrap_or("");
                        match action {
                            "skipped" => {
                                obj["skipped"] = json!(obj["skipped"].as_i64().unwrap_or(0) + 1)
                            }
                            "reconciled" => {
                                obj["reconciled"] =
                                    json!(obj["reconciled"].as_i64().unwrap_or(0) + 1)
                            }
                            "compensated" => {
                                obj["compensated"] =
                                    json!(obj["compensated"].as_i64().unwrap_or(0) + 1)
                            }
                            "superseded" => {
                                obj["superseded"] =
                                    json!(obj["superseded"].as_i64().unwrap_or(0) + 1)
                            }
                            "failed" => {
                                obj["failed"] = json!(obj["failed"].as_i64().unwrap_or(0) + 1)
                            }
                            _ => {
                                obj["pending"] = json!(obj["pending"].as_i64().unwrap_or(0) + 1);
                                if let Some(errors) = obj["errors"].as_array_mut() {
                                    errors.push(json!({
                                        "project_id": project_id,
                                        "effect_id": effect_id,
                                        "error": outcome["detail"],
                                    }));
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    self.note_external_effect_pending(
                        &project_id,
                        &effect_id,
                        generation,
                        &err.message,
                    );
                    record_effect_reconcile_error(
                        &mut summary,
                        &project_id,
                        &effect_id,
                        &err.message,
                    );
                }
            }
        }
        Ok(summary)
    }

    pub fn list_prs(&self, args: &Value, ctx: &AuthContext) -> Result<Value, OrchestratorError> {
        self.check("list_prs", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let status = args
            .get("status")
            .and_then(Value::as_str)
            .map(|v| v.to_string());
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let (sql, values): (&str, Vec<String>) = match status {
                Some(st) => (
                    "SELECT * FROM prs WHERE project_id = ?1 AND status = ?2 ORDER BY pr_id",
                    vec![project_id.to_string(), st],
                ),
                None => (
                    "SELECT * FROM prs WHERE project_id = ?1 ORDER BY pr_id",
                    vec![project_id.to_string()],
                ),
            };
            let mut stmt = conn.prepare(sql).map_err(db_err)?;
            let rows = stmt
                .query_map(params_from_iter(values.iter()), row_to_pr)
                .map_err(db_err)?;
            let prs = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            Ok(Value::Array(prs))
        })
    }

    pub fn get_pr_diff(&self, args: &Value, ctx: &AuthContext) -> Result<Value, OrchestratorError> {
        self.check("get_pr_diff", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let pr_id = s(args, "pr_id");
        self.db.with_conn(|conn| {
            let row = self.pr(conn, project_id, pr_id)?;
            Ok(json!({
                "project_id": project_id,
                "pr_id": row["pr_id"],
                "head_sha": row["head_sha"],
                "diff": row["diff"],
            }))
        })
    }

    pub fn wait_for_ci(&self, args: &Value, ctx: &AuthContext) -> Result<Value, OrchestratorError> {
        self.check("wait_for_ci", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let pr_id = s(args, "pr_id");
        self.db.with_conn(|conn| {
            let pr = self.pr(conn, project_id, pr_id)?;
            let head_sha = pr["head_sha"].as_str().unwrap_or("").to_string();
            let ci = conn
                .query_row(
                    "SELECT * FROM ci_runs WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 \
                     ORDER BY started_at DESC, ci_id DESC LIMIT 1",
                    params![project_id, pr_id, head_sha],
                    |r| {
                        Ok(json!({
                            "ci_id": r.get::<_, String>("ci_id")?,
                            "head_sha": r.get::<_, String>("head_sha")?,
                            "status": r.get::<_, String>("status")?,
                            "logs": r.get::<_, String>("logs_text")?,
                            "logs_path": r.get::<_, Option<String>>("logs_path")?,
                        }))
                    },
                )
                .optional()
                .map_err(db_err)?;
            match ci {
                None => Ok(json!({
                    "project_id": project_id,
                    "pr_id": pr_id,
                    "head_sha": head_sha,
                    "status": "pending",
                    "logs": "",
                })),
                Some(ci) => Ok(json!({
                    "project_id": project_id,
                    "pr_id": pr_id,
                    "ci_id": ci["ci_id"],
                    "head_sha": ci["head_sha"],
                    "status": ci["status"],
                    "logs": ci["logs"],
                    "logs_path": ci["logs_path"],
                })),
            }
        })
    }

    pub fn review_pr(&self, args: &Value, ctx: &AuthContext) -> Result<Value, OrchestratorError> {
        self.check("review_pr", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        self.ensure_project_active(project_id)?;
        let pr_id = s(args, "pr_id");
        let reviewer_id = s(args, "reviewer_id").to_string();
        let decision = s(args, "decision").to_string();
        let comments = args.get("comments").cloned().unwrap_or_else(|| json!([]));
        let review_task_id = args
            .get("review_task_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let reviewer_db = reviewer_id.clone();
        let decision_db = decision.clone();
        let comments_db = comments.clone();
        let review_task_db = review_task_id.clone();
        // request_changes cancels merge queue entries; serialize with an
        // active merge so we do not alter the ownership of a live processing entry.
        let _queue_lock = if decision_db == "request_changes" {
            Some(MergeQueueFileLock::acquire(
                &self.merge_queue_lock_path(project_id),
            )?)
        } else {
            None
        };
        let (review, auto_merge_entry) = self.db.with_tx(move |conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let pr = self.pr(conn, project_id, pr_id)?;
            if pr["status"].as_str() != Some("open") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "PR is not open",
                    400,
                ));
            }
            if reviewer_db == pr["author_agent_id"].as_str().unwrap_or("") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "author cannot review their own PR",
                    409,
                ));
            }
            if !ctx.is_admin() && reviewer_db != ctx.agent_id {
                return Err(OrchestratorError::new(
                    "forbidden",
                    "reviewer_id must be the authenticated agent",
                    403,
                ));
            }
            let head_sha = pr["head_sha"].as_str().unwrap_or("").to_string();
            if !review_task_db.is_empty() {
                let task = conn
                    .query_row(
                        "SELECT * FROM review_tasks WHERE project_id = ?1 AND review_task_id = ?2",
                        params![project_id, review_task_db],
                        row_to_review_task,
                    )
                    .optional()
                    .map_err(db_err)?
                    .ok_or_else(|| {
                        OrchestratorError::new(
                            "not_found",
                            format!("review task not found: {review_task_db}"),
                            404,
                        )
                    })?;
                if task["pr_id"].as_str() != Some(pr_id) {
                    return Err(OrchestratorError::new(
                        "validation_error",
                        "review_task_id does not belong to the informed PR",
                        400,
                    ));
                }
                if task["status"].as_str() == Some("stale") {
                    return Err(OrchestratorError::new(
                        "stale",
                        "review task is stale (PR head_sha changed)",
                        409,
                    ));
                }
                if task["status"].as_str() != Some("claimed") {
                    return Err(OrchestratorError::new(
                        "invalid_state",
                        format!(
                            "review task must be claimed (status={})",
                            task["status"].as_str().unwrap_or("")
                        ),
                        409,
                    ));
                }
                if task["claimed_by"].as_str() != Some(reviewer_db.as_str()) {
                    return Err(OrchestratorError::new(
                        "forbidden",
                        "review task claimed by another reviewer",
                        403,
                    ));
                }
                if task["head_sha"].as_str().unwrap_or("") != head_sha {
                    return Err(OrchestratorError::new(
                        "stale",
                        "PR head_sha changed after the review claim",
                        409,
                    ));
                }
            }
            let review_id = self.next_int(conn, "reviews", "review_id", project_id)?;
            let now = now_utc();
            conn.execute(
                "INSERT INTO reviews(project_id, review_id, pr_id, reviewer_id, head_sha, decision, comments_json, valid, created_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8)",
                params![
                    project_id,
                    review_id,
                    pr_id,
                    reviewer_db,
                    head_sha,
                    decision_db,
                    dumps(&comments_db),
                    now
                ],
            )
            .map_err(db_err)?;
            if !review_task_db.is_empty() {
                let task = conn
                    .query_row(
                        "SELECT * FROM review_tasks WHERE project_id = ?1 AND review_task_id = ?2",
                        params![project_id, review_task_db],
                        row_to_review_task,
                    )
                    .map_err(db_err)?;
                conn.execute(
                    "UPDATE review_tasks SET status = 'completed', completed_review_id = ?1, result_json = ?2, \
                     lease_expires_at = NULL, updated_at = ?3 WHERE project_id = ?4 AND review_task_id = ?5",
                    params![
                        review_id,
                        dumps(&json!({
                            "decision": decision_db,
                            "review_id": review_id,
                            "comments": comments_db.as_array().map(|v| v.len()).unwrap_or(0),
                        })),
                        now,
                        project_id,
                        review_task_db
                    ],
                )
                .map_err(db_err)?;
                let run_id = task["run_id"].as_str().unwrap_or("");
                if !run_id.is_empty() {
                    conn.execute(
                        "UPDATE agent_runs SET status = 'completed', updated_at = ?1, finished_at = ?1 \
                         WHERE project_id = ?2 AND run_id = ?3 AND status = 'running'",
                        params![now, project_id, run_id],
                    )
                    .map_err(db_err)?;
                }
            }
            // Any other pending/claimed task for the same PR/head
            // becomes obsolete: the review has already been recorded.
            conn.execute(
                "UPDATE review_tasks SET status = 'stale', claimed_by = '', lease_expires_at = NULL, updated_at = ?1 \
                 WHERE project_id = ?2 AND pr_id = ?3 AND head_sha = ?4 AND status IN ('pending','claimed') AND review_task_id <> ?5",
                params![now, project_id, pr_id, head_sha, review_task_db],
            )
            .map_err(db_err)?;
            if decision_db == "request_changes" {
                conn.execute(
                    "UPDATE tickets SET status = 'changes_requested', updated_at = ?1 WHERE project_id = ?2 AND ticket_id = ?3",
                    params![now, project_id, pr["ticket_id"].as_str().unwrap_or("")],
                )
                .map_err(db_err)?;
                conn.execute(
                    "UPDATE merge_queue SET status = 'cancelled', reason = 'request_changes', finished_at = ?1 \
                     WHERE project_id = ?2 AND pr_id = ?3 AND status IN ('queued','processing')",
                    params![now, project_id, pr_id],
                )
                .map_err(db_err)?;
            }
            let auto_entry = if decision_db == "approve" {
                self.maybe_enqueue_merge(conn, project_id, pr_id, &ctx.agent_id)?
            } else {
                None
            };
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "review_pr",
                Some(pr_id),
                &json!({
                    "review_id": review_id,
                    "decision": decision_db,
                    "head_sha": head_sha,
                    "review_task_id": review_task_db,
                }),
            )?;
            let review = conn
                .query_row(
                    "SELECT * FROM reviews WHERE project_id = ?1 AND review_id = ?2",
                    params![project_id, review_id],
                    row_to_review,
                )
                .map_err(db_err)?;
            Ok((review, auto_entry))
        })?;
        let mut review = review;
        let sync = self.github_mirror_review(project_id, pr_id, &decision, &comments, &reviewer_id);
        if let Some(map) = review.as_object_mut() {
            map.insert("github_sync".to_string(), sync);
            if let Some(entry) = auto_merge_entry {
                map.insert("merge_queue".to_string(), entry);
            }
        }
        Ok(review)
    }

    // ---------------------------------------------- review queue (Phase F)
    fn ensure_review_task(
        &self,
        conn: &Connection,
        project_id: &str,
        pr_id: &str,
        actor: &str,
    ) -> Result<Option<Value>, OrchestratorError> {
        let pr = self.pr(conn, project_id, pr_id)?;
        if pr["status"].as_str() != Some("open") {
            return Ok(None);
        }
        let head_sha = pr["head_sha"].as_str().unwrap_or("").trim().to_string();
        if head_sha.is_empty() || head_sha == "pending" {
            return Ok(None);
        }
        let existing_task: Option<String> = conn
            .query_row(
                "SELECT review_task_id FROM review_tasks WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 \
                 AND status IN ('pending','claimed','completed','failed') LIMIT 1",
                params![project_id, pr_id, head_sha],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if existing_task.is_some() {
            return Ok(None);
        }
        let reviewed: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM reviews WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 AND valid = 1 LIMIT 1",
                params![project_id, pr_id, head_sha],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if reviewed.is_some() {
            return Ok(None);
        }
        let review_task_id =
            self.next_prefixed(conn, "review_tasks", "review_task_id", project_id, "RT")?;
        let now = now_utc();
        conn.execute(
            "INSERT INTO review_tasks(project_id, review_task_id, pr_id, ticket_id, head_sha, status, attempt, created_at, updated_at) \
             VALUES(?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, ?6)",
            params![
                project_id,
                review_task_id,
                pr_id,
                pr["ticket_id"].as_str().unwrap_or(""),
                head_sha,
                now
            ],
        )
        .map_err(db_err)?;
        self.audit(
            conn,
            project_id,
            actor,
            "enqueue_review",
            Some(&review_task_id),
            &json!({"pr_id": pr_id, "head_sha": head_sha}),
        )?;
        let task = conn
            .query_row(
                "SELECT * FROM review_tasks WHERE project_id = ?1 AND review_task_id = ?2",
                params![project_id, review_task_id],
                row_to_review_task,
            )
            .map_err(db_err)?;
        Ok(Some(task))
    }

    pub fn request_review(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("request_review", args)?;
        self.require_admin(ctx)?;
        let project_id = s(args, "project_id");
        let pr_id = s(args, "pr_id");
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            self.project(conn, project_id)?;
            let pr = self.pr(conn, project_id, pr_id)?;
            if pr["status"].as_str() != Some("open") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "review queue requires an open PR",
                    400,
                ));
            }
            let head_sha = pr["head_sha"].as_str().unwrap_or("").trim().to_string();
            if head_sha.is_empty() || head_sha == "pending" {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "PR has no observed head_sha yet",
                    400,
                ));
            }
            let existing = conn
                .query_row(
                    "SELECT * FROM review_tasks WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 \
                     AND status IN ('pending','claimed') ORDER BY review_task_id LIMIT 1",
                    params![project_id, pr_id, head_sha],
                    row_to_review_task,
                )
                .optional()
                .map_err(db_err)?;
            if let Some(task) = existing {
                return Ok(json!({
                    "project_id": project_id,
                    "created": false,
                    "existing": true,
                    "task": task,
                }));
            }
            let review_task_id =
                self.next_prefixed(conn, "review_tasks", "review_task_id", project_id, "RT")?;
            let now = now_utc();
            conn.execute(
                "INSERT INTO review_tasks(project_id, review_task_id, pr_id, ticket_id, head_sha, status, attempt, created_at, updated_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, ?6)",
                params![
                    project_id,
                    review_task_id,
                    pr_id,
                    pr["ticket_id"].as_str().unwrap_or(""),
                    head_sha,
                    now
                ],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "request_review",
                Some(&review_task_id),
                &json!({"pr_id": pr_id, "head_sha": head_sha}),
            )?;
            let task = conn
                .query_row(
                    "SELECT * FROM review_tasks WHERE project_id = ?1 AND review_task_id = ?2",
                    params![project_id, review_task_id],
                    row_to_review_task,
                )
                .map_err(db_err)?;
            Ok(json!({
                "project_id": project_id,
                "created": true,
                "existing": false,
                "task": task,
            }))
        })
    }

    fn hydrate_review_claim(
        &self,
        conn: &Connection,
        project_id: &str,
        task: Value,
        resumed: bool,
    ) -> Result<Value, OrchestratorError> {
        let pr_id = task["pr_id"].as_str().unwrap_or("").to_string();
        let ticket_id = task["ticket_id"].as_str().unwrap_or("").to_string();
        let head_sha = task["head_sha"].as_str().unwrap_or("").to_string();
        let pr = self.pr(conn, project_id, &pr_id)?;
        let ticket = self.ticket(conn, project_id, &ticket_id)?;
        let ci = conn
            .query_row(
                "SELECT ci_id, pr_id, head_sha, status, logs_text, started_at, finished_at FROM ci_runs \
                 WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 ORDER BY started_at DESC, ci_id DESC LIMIT 1",
                params![project_id, pr_id, head_sha],
                |r| {
                    let logs: String = r.get(4)?;
                    Ok(json!({
                        "ci_id": r.get::<_, String>(0)?,
                        "pr_id": r.get::<_, String>(1)?,
                        "head_sha": r.get::<_, String>(2)?,
                        "status": r.get::<_, String>(3)?,
                        "logs_text": truncate_chars(&logs, 8000),
                        "started_at": r.get::<_, String>(5)?,
                        "finished_at": r.get::<_, Option<String>>(6)?,
                    }))
                },
            )
            .optional()
            .map_err(db_err)?
            .unwrap_or(Value::Null);
        let validations = {
            let mut stmt = conn
                .prepare(
                    "SELECT * FROM validations WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 ORDER BY validation_id",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![project_id, pr_id, head_sha], row_to_validation)
                .map_err(db_err)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
        };
        let artifacts = {
            let mut stmt = conn
                .prepare(
                    "SELECT * FROM artifacts WHERE project_id = ?1 AND ticket_id = ?2 ORDER BY artifact_id",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![project_id, ticket_id], row_to_artifact)
                .map_err(db_err)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
        };
        let model_decision = task["model_decision"].clone();
        let project = self.project(conn, project_id)?;
        Ok(json!({
            "project_id": project_id,
            "claimed": true,
            "resumed": resumed,
            "task": task,
            "pr": pr,
            "ticket": ticket,
            "head_sha": head_sha,
            "pr_head_sha": pr["head_sha"],
            "diff": pr["diff"],
            "ci": ci,
            "validations": validations,
            "artifacts": artifacts,
            "model_decision": model_decision,
            "effective_profile": project["effective_profile"],
            "stack": project["stack"],
        }))
    }

    pub fn claim_review(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("claim_review", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        if !(ctx.is_admin() || ctx.role == "reviewer") {
            return Err(OrchestratorError::new(
                "forbidden",
                "claim_review requires admin or reviewer",
                403,
            ));
        }
        let requested_id = args
            .get("review_task_id")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(|v| v.to_string());
        let lease_seconds = args
            .get("lease_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(600);
        // Avoid querying the model-proxy /admin/status on idle polls: only
        // query when there is an indication of a new task to claim.
        let needs_decision = self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let now = now_utc();
            if let Some(task_id) = requested_id.as_deref() {
                let row: Option<(String, String, Option<String>)> = conn
                    .query_row(
                        "SELECT status, claimed_by, lease_expires_at FROM review_tasks \
                         WHERE project_id = ?1 AND review_task_id = ?2",
                        params![project_id, task_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(db_err)?;
                return Ok(match row {
                    Some((status, claimed_by, lease)) => !(status == "claimed"
                        && claimed_by == ctx.agent_id
                        && lease.as_deref().map(|v| v > now.as_str()).unwrap_or(false)),
                    None => false,
                });
            }
            let own: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM review_tasks t JOIN prs p ON p.project_id = t.project_id AND p.pr_id = t.pr_id \
                     WHERE t.project_id = ?1 AND t.status = 'claimed' AND t.claimed_by = ?2 \
                     AND t.lease_expires_at IS NOT NULL AND t.lease_expires_at > ?3 \
                     AND p.status = 'open' AND p.author_agent_id <> ?2 AND p.head_sha = t.head_sha LIMIT 1",
                    params![project_id, ctx.agent_id, now],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if own.is_some() {
                return Ok(false);
            }
            let pending: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM review_tasks t JOIN prs p ON p.project_id = t.project_id AND p.pr_id = t.pr_id \
                     WHERE t.project_id = ?1 AND t.status = 'pending' AND p.status = 'open' \
                     AND p.author_agent_id <> ?2 AND p.head_sha = t.head_sha AND t.head_sha <> 'pending' LIMIT 1",
                    params![project_id, ctx.agent_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            Ok(pending.is_some())
        })?;
        let (availability, availability_meta) = if needs_decision {
            let (availability, meta) = self.model_proxy_availability(project_id);
            (availability, Some(meta))
        } else {
            (None, None)
        };
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let project = self.project(conn, project_id)?;
            let now = now_utc();
            // Expires overdue claims (back to pending; run becomes abandoned).
            let expired: Vec<(String, String)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT review_task_id, run_id FROM review_tasks \
                         WHERE project_id = ?1 AND status = 'claimed' \
                         AND (lease_expires_at IS NULL OR lease_expires_at <= ?2)",
                    )
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map(params![project_id, now], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(db_err)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
            };
            for (task_id, run_id) in expired {
                conn.execute(
                    "UPDATE review_tasks SET status = 'pending', claimed_by = '', claimed_at = NULL, \
                     lease_expires_at = NULL, updated_at = ?1 WHERE project_id = ?2 AND review_task_id = ?3",
                    params![now, project_id, task_id],
                )
                .map_err(db_err)?;
                if !run_id.is_empty() {
                    conn.execute(
                        "UPDATE agent_runs SET status = 'abandoned', updated_at = ?1, finished_at = ?1 \
                         WHERE project_id = ?2 AND run_id = ?3 AND status = 'running'",
                        params![now, project_id, run_id],
                    )
                    .map_err(db_err)?;
                }
                self.audit(
                    conn,
                    project_id,
                    &ctx.agent_id,
                    "review_lease_expired",
                    Some(&task_id),
                    &json!({"run_id": run_id}),
                )?;
            }
            // Tasks whose PR closed or whose head_sha changed become stale.
            let stale: Vec<(String, String)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT t.review_task_id, t.run_id FROM review_tasks t \
                         JOIN prs p ON p.project_id = t.project_id AND p.pr_id = t.pr_id \
                         WHERE t.project_id = ?1 AND t.status IN ('pending','claimed') \
                         AND (p.status <> 'open' OR p.head_sha <> t.head_sha OR t.head_sha = 'pending')",
                    )
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map(params![project_id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(db_err)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
            };
            for (task_id, run_id) in stale {
                conn.execute(
                    "UPDATE review_tasks SET status = 'stale', claimed_by = '', claimed_at = NULL, \
                     lease_expires_at = NULL, updated_at = ?1 WHERE project_id = ?2 AND review_task_id = ?3",
                    params![now, project_id, task_id],
                )
                .map_err(db_err)?;
                if !run_id.is_empty() {
                    conn.execute(
                        "UPDATE agent_runs SET status = 'abandoned', updated_at = ?1, finished_at = ?1 \
                         WHERE project_id = ?2 AND run_id = ?3 AND status = 'running'",
                        params![now, project_id, run_id],
                    )
                    .map_err(db_err)?;
                }
                self.audit(
                    conn,
                    project_id,
                    &ctx.agent_id,
                    "review_task_stale",
                    Some(&task_id),
                    &json!({"run_id": run_id}),
                )?;
            }
            let mut resumed = false;
            let selected: Option<Value> = if let Some(task_id) = requested_id.as_deref() {
                let row = conn
                    .query_row(
                        "SELECT * FROM review_tasks WHERE project_id = ?1 AND review_task_id = ?2",
                        params![project_id, task_id],
                        row_to_review_task,
                    )
                    .optional()
                    .map_err(db_err)?
                    .ok_or_else(|| {
                        OrchestratorError::new(
                            "not_found",
                            format!("review task not found: {task_id}"),
                            404,
                        )
                    })?;
                match row["status"].as_str().unwrap_or("") {
                    "pending" => Some(row),
                    "claimed" if row["claimed_by"].as_str() == Some(ctx.agent_id.as_str()) => {
                        resumed = true;
                        Some(row)
                    }
                    "stale" => {
                        return Err(OrchestratorError::new(
                            "stale",
                            format!("review task {task_id} is stale"),
                            409,
                        ));
                    }
                    other => {
                        return Err(OrchestratorError::new(
                            "invalid_state",
                            format!("review task {task_id} is not claimable ({other})"),
                            409,
                        ));
                    }
                }
            } else {
                let own = conn
                    .query_row(
                        "SELECT t.* FROM review_tasks t JOIN prs p ON p.project_id = t.project_id AND p.pr_id = t.pr_id \
                         WHERE t.project_id = ?1 AND t.status = 'claimed' AND t.claimed_by = ?2 \
                         AND p.status = 'open' AND p.author_agent_id <> ?2 AND p.head_sha = t.head_sha \
                         ORDER BY t.review_task_id LIMIT 1",
                        params![project_id, ctx.agent_id],
                        row_to_review_task,
                    )
                    .optional()
                    .map_err(db_err)?;
                if own.is_some() {
                    resumed = true;
                    own
                } else {
                    conn.query_row(
                        "SELECT t.* FROM review_tasks t JOIN prs p ON p.project_id = t.project_id AND p.pr_id = t.pr_id \
                         WHERE t.project_id = ?1 AND t.status = 'pending' AND p.status = 'open' \
                         AND p.author_agent_id <> ?2 AND p.head_sha = t.head_sha AND t.head_sha <> 'pending' \
                         ORDER BY t.review_task_id LIMIT 1",
                        params![project_id, ctx.agent_id],
                        row_to_review_task,
                    )
                    .optional()
                    .map_err(db_err)?
                }
            };
            let Some(task) = selected else {
                return Ok(json!({
                    "project_id": project_id,
                    "claimed": false,
                    "task": Value::Null,
                    "effective_profile": project["effective_profile"],
                    "stack": project["stack"],
                }));
            };
            // Never allow the author to review their own PR, including when
            // the task is explicitly requested by review_task_id.
            {
                let pr_id_check = task["pr_id"].as_str().unwrap_or("");
                let pr_check = self.pr(conn, project_id, pr_id_check)?;
                if pr_check["author_agent_id"].as_str() == Some(ctx.agent_id.as_str()) {
                    return Err(OrchestratorError::new(
                        "invalid_state",
                        "author cannot claim review of their own PR",
                        409,
                    ));
                }
                if pr_check["status"].as_str() != Some("open")
                    || pr_check["head_sha"].as_str() != task["head_sha"].as_str()
                {
                    return Err(OrchestratorError::new(
                        "stale",
                        "review task does not match the PR's current head_sha",
                        409,
                    ));
                }
            }
            let task_id = task["review_task_id"].as_str().unwrap_or("").to_string();
            if resumed {
                self.audit(
                    conn,
                    project_id,
                    &ctx.agent_id,
                    "claim_review",
                    Some(&task_id),
                    &json!({"pr_id": task["pr_id"], "head_sha": task["head_sha"], "resumed": true}),
                )?;
                return self.hydrate_review_claim(conn, project_id, task, true);
            }
            let pr_id = task["pr_id"].as_str().unwrap_or("").to_string();
            let ticket_id = task["ticket_id"].as_str().unwrap_or("").to_string();
            let pr = self.pr(conn, project_id, &pr_id)?;
            let ticket = self.ticket(conn, project_id, &ticket_id)?;
            let attempt = task["attempt"].as_i64().unwrap_or(0) + 1;
            let failures = count_ticket_failures(conn, project_id, &ticket_id)?;
            let diff = pr["diff"].as_str().unwrap_or("");
            let (diff_lines, diff_files) = diff_stats(diff);
            let mut target_files: Vec<String> = ticket["target_files"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            for line in diff.lines() {
                if let Some(rest) = line.strip_prefix("diff --git ") {
                    if let Some(b_idx) = rest.find(" b/") {
                        target_files.push(rest[b_idx + 3..].trim().to_string());
                    }
                }
            }
            let mut areas = derive_areas(&target_files);
            areas.sort();
            areas.dedup();
            let visual_validation = ticket_visual_signals(conn, project_id, &ticket_id, &ticket)?;
            let manual_override = project_model_override(&project, "reviewer")?;
            let rule_input = RuleInput {
                role: "reviewer".to_string(),
                stage: "review".to_string(),
                difficulty: ticket["difficulty"]
                    .as_str()
                    .unwrap_or("normal")
                    .to_string(),
                ticket_type: ticket["type"].as_str().unwrap_or("feature").to_string(),
                priority: ticket["priority"].as_str().unwrap_or("medium").to_string(),
                attempts: attempt.max(0) as u32,
                failures,
                diff_lines,
                diff_files,
                areas,
                visual_validation,
                manual_override,
                availability: availability.clone(),
            };
            let decision = rule_engine::select(&rule_input).map_err(rule_error)?;
            let stage = decision.details["inputs"]["stage"]
                .as_str()
                .unwrap_or("review")
                .to_string();
            let meta = availability_meta
                .clone()
                .unwrap_or_else(|| json!({"configured": false, "checked": false}));
            let model_decision = self.insert_model_decision(
                conn,
                project_id,
                &ticket_id,
                &ctx.agent_id,
                "reviewer",
                &stage,
                &decision,
                &meta,
            )?;
            let run_id =
                self.next_prefixed(conn, "agent_runs", "run_id", project_id, "RUN")?;
            let durable_task_id =
                format!("review:{project_id}/{task_id}/attempt-{attempt}");
            let worker_id = ctx.worker_id.clone().unwrap_or_default();
            conn.execute(
                "INSERT INTO agent_runs(project_id, run_id, ticket_id, role, agent_id, worker_id, attempt, durable_task_id, status, started_at, updated_at) \
                 VALUES(?1, ?2, ?3, 'reviewer', ?4, ?5, ?6, ?7, 'running', ?8, ?8)",
                params![
                    project_id,
                    run_id,
                    ticket_id,
                    ctx.agent_id,
                    worker_id,
                    attempt,
                    durable_task_id,
                    now
                ],
            )
            .map_err(db_err)?;
            let expires_at = now_plus_secs(lease_seconds);
            let updated = conn
                .execute(
                    "UPDATE review_tasks SET status = 'claimed', attempt = ?1, claimed_by = ?2, \
                     claimed_at = ?3, lease_expires_at = ?4, model_decision_json = ?5, run_id = ?6, \
                     result_json = '{}', updated_at = ?3 \
                     WHERE project_id = ?7 AND review_task_id = ?8 AND status = 'pending'",
                    params![
                        attempt,
                        ctx.agent_id,
                        now,
                        expires_at,
                        dumps(&model_decision),
                        run_id,
                        project_id,
                        task_id
                    ],
                )
                .map_err(db_err)?;
            if updated != 1 {
                return Err(OrchestratorError::new(
                    "conflict",
                    "review task was changed concurrently",
                    409,
                ));
            }
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "claim_review",
                Some(&task_id),
                &json!({
                    "pr_id": pr_id,
                    "head_sha": task["head_sha"],
                    "resumed": false,
                    "attempt": attempt,
                    "run_id": run_id,
                    "model_decision_id": model_decision["decision_id"],
                    "model_alias": model_decision["model_alias"],
                    "effort": model_decision["effort"],
                }),
            )?;
            let task = conn
                .query_row(
                    "SELECT * FROM review_tasks WHERE project_id = ?1 AND review_task_id = ?2",
                    params![project_id, task_id],
                    row_to_review_task,
                )
                .map_err(db_err)?;
            self.hydrate_review_claim(conn, project_id, task, false)
        })
    }

    pub fn release_review(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("release_review", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        if !(ctx.is_admin() || ctx.role == "reviewer") {
            return Err(OrchestratorError::new(
                "forbidden",
                "release_review requires admin or reviewer",
                403,
            ));
        }
        let task_id = s(args, "review_task_id").to_string();
        let status = s(args, "status").to_string();
        let reason = s(args, "reason").to_string();
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            self.project(conn, project_id)?;
            let task = conn
                .query_row(
                    "SELECT * FROM review_tasks WHERE project_id = ?1 AND review_task_id = ?2",
                    params![project_id, task_id],
                    row_to_review_task,
                )
                .optional()
                .map_err(db_err)?
                .ok_or_else(|| {
                    OrchestratorError::new(
                        "not_found",
                        format!("review task not found: {task_id}"),
                        404,
                    )
                })?;
            if !ctx.is_admin() && task["claimed_by"].as_str() != Some(ctx.agent_id.as_str()) {
                return Err(OrchestratorError::new(
                    "forbidden",
                    "reviewer can only release a review task claimed by them",
                    403,
                ));
            }
            if task["status"].as_str() != Some("claimed") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    format!(
                        "review task must be claimed (status={})",
                        task["status"].as_str().unwrap_or("")
                    ),
                    409,
                ));
            }
            let now = now_utc();
            if status == "pending" {
                conn.execute(
                    "UPDATE review_tasks SET status = 'pending', claimed_by = '', claimed_at = NULL, \
                     lease_expires_at = NULL, result_json = ?1, updated_at = ?2 \
                     WHERE project_id = ?3 AND review_task_id = ?4",
                    params![dumps(&json!({"reason": reason})), now, project_id, task_id],
                )
                .map_err(db_err)?;
            } else {
                conn.execute(
                    "UPDATE review_tasks SET status = 'failed', lease_expires_at = NULL, result_json = ?1, \
                     updated_at = ?2 WHERE project_id = ?3 AND review_task_id = ?4",
                    params![dumps(&json!({"reason": reason})), now, project_id, task_id],
                )
                .map_err(db_err)?;
            }
            let run_id = task["run_id"].as_str().unwrap_or("");
            if !run_id.is_empty() {
                let run_status = if status == "pending" {
                    "abandoned"
                } else {
                    "failed"
                };
                conn.execute(
                    "UPDATE agent_runs SET status = ?1, updated_at = ?2, finished_at = ?2 \
                     WHERE project_id = ?3 AND run_id = ?4 AND status = 'running'",
                    params![run_status, now, project_id, run_id],
                )
                .map_err(db_err)?;
            }
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "release_review",
                Some(&task_id),
                &json!({"status": status, "reason": reason, "run_id": run_id}),
            )?;
            conn.query_row(
                "SELECT * FROM review_tasks WHERE project_id = ?1 AND review_task_id = ?2",
                params![project_id, task_id],
                row_to_review_task,
            )
            .map_err(db_err)
        })
    }

    pub fn list_review_tasks(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("list_review_tasks", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let pr_id = args
            .get("pr_id")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let status = args
            .get("status")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let mut sql = String::from("SELECT * FROM review_tasks WHERE project_id = ?1");
            let mut values: Vec<String> = vec![project_id.to_string()];
            if let Some(pr) = pr_id {
                values.push(pr.to_string());
                sql.push_str(&format!(" AND pr_id = ?{}", values.len()));
            }
            if let Some(st) = status {
                values.push(st.to_string());
                sql.push_str(&format!(" AND status = ?{}", values.len()));
            }
            sql.push_str(" ORDER BY review_task_id");
            let mut stmt = conn.prepare(&sql).map_err(db_err)?;
            let rows = stmt
                .query_map(params_from_iter(values.iter()), row_to_review_task)
                .map_err(db_err)?;
            let tasks = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            Ok(Value::Array(tasks))
        })
    }

    pub fn log_private_note(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("log_private_note", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let agent_id = s(args, "agent_id").to_string();
        let turn_phase = s(args, "turn_phase").to_string();
        let note = s(args, "note").to_string();
        if !ctx.is_admin() && agent_id != ctx.agent_id {
            return Err(OrchestratorError::new(
                "forbidden",
                "agent_id must be the authenticated agent",
                403,
            ));
        }
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            self.project(conn, project_id)?;
            let note_id = self.next_int(conn, "private_notes", "note_id", project_id)?;
            let now = now_utc();
            conn.execute(
                "INSERT INTO private_notes(project_id, note_id, agent_id, turn_phase, note, created_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![project_id, note_id, agent_id, turn_phase, note, now],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "log_private_note",
                Some(&note_id.to_string()),
                &json!({"turn_phase": turn_phase}),
            )?;
            Ok(json!({
                "project_id": project_id,
                "note_id": note_id,
                "agent_id": agent_id,
                "turn_phase": turn_phase,
                "created_at": now,
            }))
        })
    }

    // ------------------------------------------------- workers / leases / runs
    pub fn claim_ticket(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("claim_ticket", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        if ctx.role != "worker" {
            return Err(OrchestratorError::new(
                "forbidden",
                "claim_ticket requires a worker token",
                403,
            ));
        }
        let worker_id = ctx
            .worker_id
            .clone()
            .unwrap_or_else(|| ctx.agent_id.clone());
        let lease_seconds = args
            .get("lease_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(300);
        let requested_ticket = args
            .get("ticket_id")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let explicit_durable = args
            .get("durable_task_id")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let claim_key = args
            .get("claim_key")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let previous = args.get("expected_previous_attempt");
        let fingerprint = previous.map(|_| Self::mutation_args_hash("claim_ticket", args));
        let mismatch =
            || OrchestratorError::new("checkpoint_mismatch", "claim checkpoint diverged", 409);
        // Ensures the only worker-writable directories for the project
        // (worktrees/<project> and incoming/<project>, root:infra 2770) before
        // granting the lease that will lead the agent to prepare checkout/export.
        if let Some(wm) = self.agent_workspace(&ctx.agent_id)? {
            wm.ensure_worker_dirs(project_id).map_err(workspace_err)?;
        }
        let (model_availability, model_meta) = self.model_proxy_availability(project_id);

        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let project = self.project(conn, project_id)?;
            let now = now_utc();

            // Idempotent claim replay: if the original response was lost,
            // retrying with the same claim_key returns the same ticket/lease/run
            // while the original lease is still active. If the lease already
            // left (expired/ended), the old key is discarded and the
            // claim proceeds as a new operation.
            if let Some(key) = claim_key {
                let existing: Option<(String, String, String, String, String)> = conn
                    .query_row(
                        "SELECT worker_id, agent_id, ticket_id, run_id, model_decision_json \
                         FROM claim_requests WHERE project_id = ?1 AND claim_key = ?2",
                        params![project_id, key],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, String>(4)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(db_err)?;
                if let Some((owner_worker, owner_agent, ticket_id, run_id, decision_json)) =
                    existing
                {
                    if owner_worker != worker_id || owner_agent != ctx.agent_id {
                        return Err(OrchestratorError::new(
                            "conflict",
                            "claim_key already used by another worker/agent",
                            409,
                        ));
                    }
                    let lease = conn
                        .query_row(
                            "SELECT * FROM leases WHERE project_id = ?1 AND ticket_id = ?2 AND expires_at > ?3",
                            params![project_id, ticket_id, now],
                            row_to_lease,
                        )
                        .optional()
                        .map_err(db_err)?;
                    let run = conn
                        .query_row(
                            "SELECT * FROM agent_runs WHERE project_id = ?1 AND run_id = ?2",
                            params![project_id, run_id],
                            row_to_run,
                        )
                        .optional()
                        .map_err(db_err)?;
                    let ticket = conn
                        .query_row(
                            "SELECT * FROM tickets WHERE project_id = ?1 AND ticket_id = ?2",
                            params![project_id, ticket_id],
                            row_to_ticket,
                        )
                        .optional()
                        .map_err(db_err)?;
                    if let (Some(lease), Some(run), Some(ticket)) = (lease, run, ticket) {
                        let lease_matches = lease["worker_id"].as_str() == Some(worker_id.as_str())
                            && lease["agent_id"].as_str() == Some(ctx.agent_id.as_str())
                            && lease["attempt"] == run["attempt"]
                            && lease["attempt"] == ticket["attempts"]
                            && lease["ticket_id"].as_str() == run["ticket_id"].as_str()
                            && lease["durable_task_id"].as_str()
                                == run["durable_task_id"].as_str();
                        if lease_matches && run["status"].as_str() == Some("running") {
                            let mut model_decision = loads(&decision_json, Value::Null);
                            let fields = model_decision.as_object_mut().ok_or_else(|| {
                                OrchestratorError::new(
                                    "internal_error",
                                    "invalid model_decision_json in claim_requests",
                                    500,
                                )
                            })?;
                            // Legacy claims have no fingerprint and retain their key-only replay.
                            if fields.remove("_reclaim_hash") != fingerprint.clone().map(Value::String) {
                                return Err(mismatch());
                            }
                            return Ok(json!({
                                "ticket": ticket,
                                "lease": lease,
                                "run": run,
                                "model_decision": model_decision,
                                "effective_profile": project["effective_profile"],
                                "stack": project["stack"],
                            }));
                        }
                    }
                    // The upsert below replaces an inactive receipt on success.
                }
            }

            // A successful replay already advanced the counter. Check new claims
            // under BEGIN IMMEDIATE before even sweeping expired leases.
            let requested = requested_ticket.map(|id| self.ticket(conn, project_id, id)).transpose()?;
            if let Some(expected) = previous {
                if requested.as_ref().and_then(|ticket| ticket.get("attempts")) != Some(expected) {
                    return Err(mismatch());
                }
            }

            // Expired leases are abandoned and released before choosing the next ticket.
            let expired = {
                let mut stmt = conn
                    .prepare(
                        "SELECT ticket_id, durable_task_id FROM leases \
                         WHERE project_id = ?1 AND expires_at <= ?2 ORDER BY expires_at, length(ticket_id), ticket_id",
                    )
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map(params![project_id, now], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(db_err)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
            };
            for (ticket_id, durable_task_id) in expired {
                conn.execute(
                    "UPDATE agent_runs SET status = 'abandoned', updated_at = ?1, finished_at = ?1 \
                     WHERE project_id = ?2 AND ticket_id = ?3 AND durable_task_id = ?4 AND status = 'running'",
                    params![now, project_id, ticket_id, durable_task_id],
                )
                .map_err(db_err)?;
                conn.execute(
                    "DELETE FROM leases WHERE project_id = ?1 AND ticket_id = ?2",
                    params![project_id, ticket_id],
                )
                .map_err(db_err)?;
                self.audit(
                    conn,
                    project_id,
                    &ctx.agent_id,
                    "lease_expired",
                    Some(&ticket_id),
                    &json!({"durable_task_id": durable_task_id}),
                )?;
            }

            // BEGIN IMMEDIATE serializes this check with the grant. A replay above
            // returns an existing lease and never consumes another worker slot.
            let busy: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM leases \
                     WHERE project_id = ?1 AND worker_id = ?2 AND expires_at > ?3)",
                    params![project_id, worker_id, now],
                    |row| row.get(0),
                )
                .map_err(db_err)?;
            if busy {
                return Err(OrchestratorError::new(
                    "lease_active",
                    "worker already has an active lease in this project",
                    409,
                ));
            }

            let deps_done = |ticket: &Value| -> Result<bool, OrchestratorError> {
                let deps: Vec<String> = ticket["depends_on"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                for dep in deps {
                    let status: Option<String> = conn
                        .query_row(
                            "SELECT status FROM tickets WHERE project_id = ?1 AND ticket_id = ?2",
                            params![project_id, dep],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(db_err)?;
                    if status.as_deref() != Some("done") {
                        return Ok(false);
                    }
                }
                Ok(true)
            };

            let selected = if let Some((ticket_id, ticket)) = requested_ticket.zip(requested) {
                if bolt_generation(conn, project_id, ticket_id)?.is_some() {
                    return Err(reconcile_bolt());
                }
                let status = ticket["status"].as_str().unwrap_or("");
                if !matches!(status, "ready" | "in_progress" | "changes_requested") {
                    return Err(OrchestratorError::new(
                        "invalid_state",
                        format!("ticket {ticket_id} cannot be claimed in state {status}"),
                        400,
                    ));
                }
                let active: Option<String> = conn
                    .query_row(
                        "SELECT worker_id FROM leases WHERE project_id = ?1 AND ticket_id = ?2",
                        params![project_id, ticket_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                if active.is_some() {
                    return Err(OrchestratorError::new(
                        "lease_active",
                        format!("ticket {ticket_id} already has an active lease"),
                        409,
                    ));
                }
                if status == "ready" && !deps_done(&ticket)? {
                    return Err(OrchestratorError::new(
                        "dependency_pending",
                        format!("ticket {ticket_id} has a pending dependency"),
                        409,
                    ));
                }
                Some(ticket)
            } else {
                let candidates = {
                    let mut stmt = conn
                        .prepare(
                            "SELECT tickets.* FROM tickets JOIN queue_entries q USING (project_id, ticket_id) \
                             LEFT JOIN queue_clock c USING (project_id) \
                             WHERE tickets.project_id = ?1 AND status IN ('ready','in_progress') \
                             AND NOT EXISTS (SELECT 1 FROM leases l WHERE l.project_id = tickets.project_id AND l.ticket_id = tickets.ticket_id) \
                             AND NOT EXISTS (SELECT 1 FROM bolt_generations b WHERE b.project_id = tickets.project_id AND b.ticket_id = tickets.ticket_id) \
                             ORDER BY CASE WHEN COALESCE(c.dispatches, 0) - q.entered_at_dispatch >= 8 THEN -1 \
                               WHEN priority='urgent' THEN 0 WHEN priority='high' THEN 1 WHEN priority='medium' THEN 2 ELSE 3 END, q.seq",
                        )
                        .map_err(db_err)?;
                    let rows = stmt
                        .query_map(params![project_id], row_to_ticket)
                        .map_err(db_err)?;
                    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
                };
                let mut found = None;
                for ticket in candidates {
                    if deps_done(&ticket)? {
                        found = Some(ticket);
                        break;
                    }
                }
                found
            };

            let Some(ticket) = selected else {
                return Err(OrchestratorError::new(
                    "no_ready_ticket",
                    "no eligible ticket to claim",
                    404,
                ));
            };
            let ticket_id = ticket["ticket_id"].as_str().unwrap_or("").to_string();
            if requested_ticket.is_none() {
                conn.execute(
                    "INSERT INTO queue_clock(project_id, dispatches) VALUES(?1, 1) \
                     ON CONFLICT(project_id) DO UPDATE SET dispatches = dispatches + 1",
                    params![project_id],
                )
                .map_err(db_err)?;
            }
            let attempt = ticket["attempts"].as_i64().unwrap_or(0) + 1;
            let durable_task_id = explicit_durable
                .map(|v| v.to_string())
                .unwrap_or_else(|| format!("{project_id}/{ticket_id}/attempt-{attempt}"));
            let expires_at = now_plus_secs(lease_seconds);

            // Deterministic model/effort selection recorded in `decisions`
            // in the same claim transaction (if it fails, the ticket is not claimed).
            let failures = count_ticket_failures(conn, project_id, &ticket_id)?;
            let latest_diff = latest_pr_for_ticket(conn, project_id, &ticket_id)?
                .and_then(|pr| pr["diff"].as_str().map(|v| v.to_string()))
                .unwrap_or_default();
            let (diff_lines, diff_files) = diff_stats(&latest_diff);
            let target_files: Vec<String> = ticket["target_files"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let areas = derive_areas(&target_files);
            let visual_validation = ticket_visual_signals(conn, project_id, &ticket_id, &ticket)?;
            let manual_override = project_model_override(&project, "worker")?;
            let rule_input = RuleInput {
                role: "worker".to_string(),
                stage: "implement".to_string(),
                difficulty: ticket["difficulty"].as_str().unwrap_or("normal").to_string(),
                ticket_type: ticket["type"].as_str().unwrap_or("feature").to_string(),
                priority: ticket["priority"].as_str().unwrap_or("medium").to_string(),
                attempts: attempt.max(0) as u32,
                failures,
                diff_lines,
                diff_files,
                areas,
                visual_validation,
                manual_override,
                availability: model_availability.clone(),
            };
            let decision = rule_engine::select(&rule_input).map_err(rule_error)?;

            conn.execute(
                "UPDATE agent_runs SET status = 'abandoned', updated_at = ?1, finished_at = ?1 \
                 WHERE project_id = ?2 AND ticket_id = ?3 AND status = 'running'",
                params![now, project_id, ticket_id],
            )
            .map_err(db_err)?;
            conn.execute(
                "INSERT INTO leases(project_id, ticket_id, worker_id, agent_id, attempt, durable_task_id, acquired_at, renewed_at, expires_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8) \
                 ON CONFLICT(project_id, ticket_id) DO UPDATE SET \
                   worker_id = excluded.worker_id, agent_id = excluded.agent_id, attempt = excluded.attempt, \
                   durable_task_id = excluded.durable_task_id, acquired_at = excluded.acquired_at, \
                   renewed_at = excluded.renewed_at, expires_at = excluded.expires_at",
                params![
                    project_id,
                    ticket_id,
                    worker_id,
                    ctx.agent_id,
                    attempt,
                    durable_task_id,
                    now,
                    expires_at
                ],
            )
            .map_err(db_err)?;
            let run_id = self.next_prefixed(conn, "agent_runs", "run_id", project_id, "RUN")?;
            conn.execute(
                "INSERT INTO agent_runs(project_id, run_id, ticket_id, role, agent_id, worker_id, attempt, durable_task_id, status, started_at, updated_at) \
                 VALUES(?1, ?2, ?3, 'worker', ?4, ?5, ?6, ?7, 'running', ?8, ?8)",
                params![
                    project_id,
                    run_id,
                    ticket_id,
                    ctx.agent_id,
                    worker_id,
                    attempt,
                    durable_task_id,
                    now
                ],
            )
            .map_err(db_err)?;
            conn.execute(
                "UPDATE tickets SET status = 'in_progress', assignee = ?1, attempts = ?2, updated_at = ?3 \
                 WHERE project_id = ?4 AND ticket_id = ?5",
                params![ctx.agent_id, attempt, now, project_id, ticket_id],
            )
            .map_err(db_err)?;
            let model_decision = self.insert_model_decision(
                conn,
                project_id,
                &ticket_id,
                &ctx.agent_id,
                "worker",
                "implement",
                &decision,
                &model_meta,
            )?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "claim_ticket",
                Some(&ticket_id),
                &json!({
                    "run_id": run_id,
                    "attempt": attempt,
                    "durable_task_id": durable_task_id,
                    "expires_at": expires_at,
                    "model_decision_id": model_decision["decision_id"],
                    "model_alias": model_decision["model_alias"],
                    "effort": model_decision["effort"],
                }),
            )?;
            if let Some(key) = claim_key {
                // Keep private replay metadata in the cached copy only. The
                // decision table and the public response retain their shape.
                let mut cached = model_decision.clone();
                if let Some(hash) = fingerprint {
                    cached["_reclaim_hash"] = Value::String(hash);
                }
                conn.execute(
                    "DELETE FROM claim_requests WHERE project_id = ?1 AND ticket_id = ?2 AND claim_key <> ?3",
                    params![project_id, ticket_id, key],
                )
                .map_err(db_err)?;
                conn.execute(
                    "INSERT INTO claim_requests(project_id, claim_key, worker_id, agent_id, ticket_id, run_id, model_decision_json, created_at) \
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                     ON CONFLICT(project_id, claim_key) DO UPDATE SET \
                       worker_id = excluded.worker_id, agent_id = excluded.agent_id, \
                       ticket_id = excluded.ticket_id, run_id = excluded.run_id, \
                       model_decision_json = excluded.model_decision_json, created_at = excluded.created_at",
                    params![
                        project_id,
                        key,
                        worker_id,
                        ctx.agent_id,
                        ticket_id,
                        run_id,
                        dumps(&cached),
                        now
                    ],
                )
                .map_err(db_err)?;
            }
            let ticket = self.ticket(conn, project_id, &ticket_id)?;
            let lease = conn
                .query_row(
                    "SELECT * FROM leases WHERE project_id = ?1 AND ticket_id = ?2",
                    params![project_id, ticket_id],
                    row_to_lease,
                )
                .map_err(db_err)?;
            let run = conn
                .query_row(
                    "SELECT * FROM agent_runs WHERE project_id = ?1 AND run_id = ?2",
                    params![project_id, run_id],
                    row_to_run,
                )
                .map_err(db_err)?;
            Ok(json!({
                "ticket": ticket,
                "lease": lease,
                "run": run,
                "model_decision": model_decision,
                "effective_profile": project["effective_profile"],
                "stack": project["stack"],
            }))
        })
    }

    pub fn renew_lease(&self, args: &Value, ctx: &AuthContext) -> Result<Value, OrchestratorError> {
        self.check("renew_lease", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        if ctx.role != "worker" {
            return Err(OrchestratorError::new(
                "forbidden",
                "renew_lease requires a worker token",
                403,
            ));
        }
        let ticket_id = s(args, "ticket_id");
        let lease_seconds = args
            .get("lease_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(300);
        let worker_id = ctx
            .worker_id
            .clone()
            .unwrap_or_else(|| ctx.agent_id.clone());
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            self.project(conn, project_id)?;
            let lease = conn
                .query_row(
                    "SELECT * FROM leases WHERE project_id = ?1 AND ticket_id = ?2",
                    params![project_id, ticket_id],
                    row_to_lease,
                )
                .optional()
                .map_err(db_err)?
                .ok_or_else(|| {
                    OrchestratorError::new("not_found", format!("lease does not exist for {ticket_id}"), 404)
                })?;
            if lease["worker_id"].as_str() != Some(worker_id.as_str())
                || lease["agent_id"].as_str() != Some(ctx.agent_id.as_str())
            {
                return Err(OrchestratorError::new(
                    "forbidden",
                    "lease belongs to another worker/agent",
                    403,
                ));
            }
            let now = now_utc();
            if lease["expires_at"].as_str().unwrap_or("") <= now.as_str() {
                return Err(OrchestratorError::new(
                    "lease_expired",
                    "lease expired; claim again",
                    409,
                ));
            }
            let run_id = require_lease_fences(args, &lease)?;
            if !run_on_lease(conn, project_id, run_id, ctx, &lease)? {
                return Err(OrchestratorError::new(
                    "lease_expired",
                    "lease run inactive",
                    409,
                ));
            }
            if args["begin_bolt"] == true {
                let project = self.project(conn, project_id)?;
                if args.get("expected_run_id").is_none() || args.get("expected_attempt") != Some(&json!(1))
                    || !s(&project, "github_repo").is_empty()
                    || self.ticket(conn, project_id, ticket_id)?["status"] != "in_progress"
                {
                    return Err(reconcile_bolt());
                }
                let inserted = conn
                    .execute(
                        "INSERT OR IGNORE INTO bolt_generations(project_id,ticket_id,attempt) VALUES(?1,?2,1)",
                        params![project_id, ticket_id],
                    )
                    .map_err(db_err)?;
                if inserted != 1 {
                    return Err(reconcile_bolt());
                }
                self.audit(
                    conn,
                    project_id,
                    &ctx.agent_id,
                    "bolt_started",
                    Some(ticket_id),
                    &json!({"attempt": 1}),
                )?;
            }
            let expires_at = now_plus_secs(lease_seconds);
            conn.execute(
                "UPDATE leases SET renewed_at = ?1, expires_at = ?2 WHERE project_id = ?3 AND ticket_id = ?4",
                params![now, expires_at, project_id, ticket_id],
            )
            .map_err(db_err)?;
            conn.execute(
                "UPDATE agent_runs SET updated_at = ?1 \
                 WHERE project_id = ?2 AND ticket_id = ?3 AND durable_task_id = ?4 AND status = 'running'",
                params![now, project_id, ticket_id, lease["durable_task_id"].as_str().unwrap_or("")],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "renew_lease",
                Some(ticket_id),
                &json!({"expires_at": expires_at}),
            )?;
            conn.query_row(
                "SELECT * FROM leases WHERE project_id = ?1 AND ticket_id = ?2",
                params![project_id, ticket_id],
                row_to_lease,
            )
            .map_err(db_err)
        })
    }

    pub fn release_lease(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("release_lease", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        if ctx.role != "worker" {
            return Err(OrchestratorError::new(
                "forbidden",
                "release_lease requires a worker token",
                403,
            ));
        }
        let ticket_id = s(args, "ticket_id");
        let final_status = args
            .get("final_status")
            .and_then(Value::as_str)
            .unwrap_or("completed");
        let note = s(args, "note");
        let request_id = args.get("request_id").and_then(Value::as_str);
        let worker_id = ctx
            .worker_id
            .clone()
            .unwrap_or_else(|| ctx.agent_id.clone());
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            if let Some(prev) =
                self.mutation_request(conn, project_id, request_id, "release_lease", args)?
            {
                return Ok(prev);
            }
            self.project(conn, project_id)?;
            let lease = conn
                .query_row(
                    "SELECT * FROM leases WHERE project_id = ?1 AND ticket_id = ?2",
                    params![project_id, ticket_id],
                    row_to_lease,
                )
                .optional()
                .map_err(db_err)?
                .ok_or_else(|| {
                    OrchestratorError::new("not_found", format!("lease does not exist for {ticket_id}"), 404)
                })?;
            if lease["worker_id"].as_str() != Some(worker_id.as_str())
                || lease["agent_id"].as_str() != Some(ctx.agent_id.as_str())
            {
                return Err(OrchestratorError::new(
                    "forbidden",
                    "lease belongs to another worker/agent",
                    403,
                ));
            }
            let now = now_utc();
            let run_id = require_lease_fences(args, &lease)?;
            if !run_on_lease(conn, project_id, run_id, ctx, &lease)? {
                return Err(OrchestratorError::new(
                    "lease_expired",
                    "lease run inactive",
                    409,
                ));
            }
            if bolt_generation(conn, project_id, ticket_id)?.is_some() {
                return Err(reconcile_bolt());
            }
            if final_status == "failed" {
                conn.execute(
                    "UPDATE tickets SET status = 'ready', assignee = NULL, updated_at = ?1 \
                     WHERE project_id = ?2 AND ticket_id = ?3 AND status = 'in_progress'",
                    params![now, project_id, ticket_id],
                )
                .map_err(db_err)?;
            }
            let updated_runs = conn
                .execute(
                    "UPDATE agent_runs SET status = ?1, updated_at = ?2, finished_at = ?2 \
                     WHERE project_id = ?3 AND ticket_id = ?4 AND durable_task_id = ?5 AND status = 'running'",
                    params![
                        final_status,
                        now,
                        project_id,
                        ticket_id,
                        lease["durable_task_id"].as_str().unwrap_or("")
                    ],
                )
                .map_err(db_err)?;
            conn.execute(
                "DELETE FROM leases WHERE project_id = ?1 AND ticket_id = ?2",
                params![project_id, ticket_id],
            )
            .map_err(db_err)?;
            // Claim keys are only useful for replay while the lease exists.
            conn.execute(
                "DELETE FROM claim_requests WHERE project_id = ?1 AND ticket_id = ?2",
                params![project_id, ticket_id],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "release_lease",
                Some(ticket_id),
                &json!({"final_status": final_status, "note": note, "runs_updated": updated_runs}),
            )?;
            let ticket = self.ticket(conn, project_id, ticket_id)?;
            let released = json!({
                "project_id": project_id,
                "ticket_id": ticket_id,
                "released": true,
                "run_id": args["expected_run_id"],
                "attempt": lease["attempt"],
                "final_status": final_status,
                "ticket_status": ticket["status"],
                "runs_updated": updated_runs,
            });
            self.store_mutation_request(
                conn,
                project_id,
                request_id,
                "release_lease",
                args,
                &released,
            )?;
            Ok(released)
        })
    }

    pub fn list_agent_runs(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("list_agent_runs", args)?;
        self.require_admin(ctx)?;
        let project_id = s(args, "project_id");
        let ticket_id = args
            .get("ticket_id")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let status = args
            .get("status")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let mut sql = String::from("SELECT * FROM agent_runs WHERE project_id = ?1");
            let mut values: Vec<String> = vec![project_id.to_string()];
            if let Some(tid) = ticket_id {
                values.push(tid.to_string());
                sql.push_str(&format!(" AND ticket_id = ?{}", values.len()));
            }
            if let Some(st) = status {
                values.push(st.to_string());
                sql.push_str(&format!(" AND status = ?{}", values.len()));
            }
            sql.push_str(" ORDER BY run_id");
            let mut stmt = conn.prepare(&sql).map_err(db_err)?;
            let rows = stmt
                .query_map(params_from_iter(values.iter()), row_to_run)
                .map_err(db_err)?;
            let runs = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            Ok(Value::Array(runs))
        })
    }

    // ------------------------------------------------------ approvals (queue)
    pub fn request_approval(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("request_approval", args)?;
        self.require_admin(ctx)?;
        let project_id = s(args, "project_id");
        let pr_id = s(args, "pr_id");
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            self.project(conn, project_id)?;
            let pr = self.pr(conn, project_id, pr_id)?;
            if pr["status"].as_str() != Some("open") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "approval requires an open PR",
                    400,
                ));
            }
            let head_sha = pr["head_sha"].as_str().unwrap_or("").to_string();
            if head_sha.is_empty() || head_sha == "pending" {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "PR has no observed head_sha yet",
                    400,
                ));
            }
            let existing: Option<String> = conn
                .query_row(
                    "SELECT approval_id FROM approval_requests \
                     WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 AND status IN ('pending','approved') LIMIT 1",
                    params![project_id, pr_id, head_sha],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if existing.is_some() {
                return Err(OrchestratorError::new(
                    "conflict",
                    "an approval request already exists pending/approved for this head_sha",
                    409,
                ));
            }
            let approval_id =
                self.next_prefixed(conn, "approval_requests", "approval_id", project_id, "AP")?;
            let now = now_utc();
            conn.execute(
                "INSERT INTO approval_requests(project_id, approval_id, ticket_id, pr_id, head_sha, status, requested_by, requested_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?7)",
                params![
                    project_id,
                    approval_id,
                    pr["ticket_id"].as_str().unwrap_or(""),
                    pr_id,
                    head_sha,
                    ctx.agent_id,
                    now
                ],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "request_approval",
                Some(&approval_id),
                &json!({"pr_id": pr_id, "head_sha": head_sha}),
            )?;
            conn.query_row(
                "SELECT * FROM approval_requests WHERE project_id = ?1 AND approval_id = ?2",
                params![project_id, approval_id],
                row_to_approval,
            )
            .map_err(db_err)
        })
    }

    pub fn list_approvals(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("list_approvals", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let status = args
            .get("status")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let pr_id = args
            .get("pr_id")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let mut sql = String::from("SELECT * FROM approval_requests WHERE project_id = ?1");
            let mut values: Vec<String> = vec![project_id.to_string()];
            if let Some(st) = status {
                values.push(st.to_string());
                sql.push_str(&format!(" AND status = ?{}", values.len()));
            }
            if let Some(pr) = pr_id {
                values.push(pr.to_string());
                sql.push_str(&format!(" AND pr_id = ?{}", values.len()));
            }
            sql.push_str(" ORDER BY requested_at, approval_id");
            let mut stmt = conn.prepare(&sql).map_err(db_err)?;
            let rows = stmt
                .query_map(params_from_iter(values.iter()), row_to_approval)
                .map_err(db_err)?;
            let approvals = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            Ok(Value::Array(approvals))
        })
    }

    pub fn decide_approval(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("decide_approval", args)?;
        self.require_operator(ctx)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let decision = s(args, "decision");
        let new_status = if decision == "approve" {
            "approved"
        } else {
            "rejected"
        };
        let note = s(args, "note");
        let ids: Vec<String> = args
            .get("approval_ids")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            self.project(conn, project_id)?;
            let now = now_utc();
            let mut results: Vec<Value> = Vec::new();
            for approval_id in ids {
                let row = conn
                    .query_row(
                        "SELECT * FROM approval_requests WHERE project_id = ?1 AND approval_id = ?2",
                        params![project_id, approval_id],
                        row_to_approval,
                    )
                    .optional()
                    .map_err(db_err)?;
                let Some(approval) = row else {
                    results.push(json!({
                        "approval_id": approval_id,
                        "ok": false,
                        "error": "not_found"
                    }));
                    continue;
                };
                if approval["status"].as_str() != Some("pending") {
                    results.push(json!({
                        "approval_id": approval_id,
                        "ok": false,
                        "error": "not_pending",
                        "status": approval["status"]
                    }));
                    continue;
                }
                let pr_id = approval["pr_id"].as_str().unwrap_or("").to_string();
                let pr = self.pr(conn, project_id, &pr_id)?;
                let still_current = pr["status"].as_str() == Some("open")
                    && pr["head_sha"].as_str() == approval["head_sha"].as_str();
                if !still_current {
                    conn.execute(
                        "UPDATE approval_requests SET status = 'stale', decided_at = ?1, decision_note = ?2 \
                         WHERE project_id = ?3 AND approval_id = ?4",
                        params![now, "stale: PR closed or head_sha changed", project_id, approval_id],
                    )
                    .map_err(db_err)?;
                    self.audit(
                        conn,
                        project_id,
                        &ctx.agent_id,
                        "approval_stale",
                        Some(&approval_id),
                        &json!({"pr_id": pr_id, "approved_head": approval["head_sha"], "current_head": pr["head_sha"]}),
                    )?;
                    results.push(json!({
                        "approval_id": approval_id,
                        "ok": false,
                        "error": "stale",
                        "status": "stale"
                    }));
                    continue;
                }
                conn.execute(
                    "UPDATE approval_requests SET status = ?1, decided_by = ?2, decided_at = ?3, decision_note = ?4 \
                     WHERE project_id = ?5 AND approval_id = ?6",
                    params![new_status, ctx.agent_id, now, note, project_id, approval_id],
                )
                .map_err(db_err)?;
                self.audit(
                    conn,
                    project_id,
                    &ctx.agent_id,
                    "decide_approval",
                    Some(&approval_id),
                    &json!({"decision": new_status, "note": note, "pr_id": pr_id, "head_sha": approval["head_sha"]}),
                )?;
                let auto_entry = if new_status == "approved" {
                    self.maybe_enqueue_merge(conn, project_id, &pr_id, &ctx.agent_id)?
                } else {
                    None
                };
                let mut item = json!({
                    "approval_id": approval_id,
                    "ok": true,
                    "status": new_status,
                    "pr_id": pr_id,
                    "head_sha": approval["head_sha"]
                });
                if let Some(entry) = auto_entry {
                    item["merge_queue"] = entry;
                }
                results.push(item);
            }
            Ok(json!({
                "project_id": project_id,
                "decision": new_status,
                "results": results
            }))
        })
    }

    // ------------------------------------------------ validations / evidence
    pub fn request_validation(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("request_validation", args)?;
        self.require_admin(ctx)?;
        let project_id = s(args, "project_id");
        let pr_id = s(args, "pr_id");
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let project = self.project(conn, project_id)?;
            let selected = !project["profile_id"].as_str().unwrap_or("").is_empty();
            let validation_config = effective_validation_config(&project);
            let phases = validation_config["phases"]
                .as_array()
                .map(|items| items.len())
                .unwrap_or(0);
            if selected && phases == 0 {
                return Err(OrchestratorError::new(
                    "validation_error",
                    "effective validation configuration has no phases",
                    400,
                ));
            }
            let pr = self.pr(conn, project_id, pr_id)?;
            if pr["status"].as_str() != Some("open") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "validation requires an open PR",
                    400,
                ));
            }
            let head_sha = pr["head_sha"].as_str().unwrap_or("").to_string();
            if head_sha.is_empty() || head_sha == "pending" {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "PR has no observed head_sha yet",
                    400,
                ));
            }
            let validation_id =
                self.next_prefixed(conn, "validations", "validation_id", project_id, "VAL")?;
            let now = now_utc();
            conn.execute(
                "INSERT INTO validations(project_id, validation_id, ticket_id, pr_id, head_sha, status, phases_json, summary, requested_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, 'pending', '[]', '', ?6)",
                params![
                    project_id,
                    validation_id,
                    pr["ticket_id"].as_str().unwrap_or(""),
                    pr_id,
                    head_sha,
                    now
                ],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "request_validation",
                Some(&validation_id),
                &json!({"pr_id": pr_id, "head_sha": head_sha}),
            )?;
            conn.query_row(
                "SELECT * FROM validations WHERE project_id = ?1 AND validation_id = ?2",
                params![project_id, validation_id],
                row_to_validation,
            )
            .map_err(db_err)
        })
    }

    pub fn claim_validation(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("claim_validation", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        if !(ctx.is_admin() || ctx.role == "validator") {
            return Err(OrchestratorError::new(
                "forbidden",
                "claim_validation requires admin or validator",
                403,
            ));
        }
        let requested_id = args
            .get("validation_id")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(|v| v.to_string());
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let project = self.project(conn, project_id)?;
            let selected = !project["profile_id"].as_str().unwrap_or("").is_empty();
            if selected {
                let phases = effective_validation_config(&project)["phases"]
                    .as_array()
                    .map(|items| items.len())
                    .unwrap_or(0);
                if phases == 0 {
                    return Err(OrchestratorError::new(
                        "validation_error",
                        "effective validation configuration has no phases",
                        400,
                    ));
                }
            }
            let now = now_utc();
            let mut resumed = false;
            let existing: Option<Value> = if let Some(validation_id) = requested_id.as_deref() {
                let row = conn
                    .query_row(
                        "SELECT * FROM validations WHERE project_id = ?1 AND validation_id = ?2",
                        params![project_id, validation_id],
                        row_to_validation,
                    )
                    .optional()
                    .map_err(db_err)?
                    .ok_or_else(|| {
                        OrchestratorError::new(
                            "not_found",
                            format!("validation not found: {validation_id}"),
                            404,
                        )
                    })?;
                match row["status"].as_str().unwrap_or("") {
                    "pending" => Some(row),
                    "running" if row["claimed_by"].as_str() == Some(ctx.agent_id.as_str()) => {
                        resumed = true;
                        Some(row)
                    }
                    _ => {
                        return Err(OrchestratorError::new(
                            "invalid_state",
                            format!("validation {validation_id} is not pending"),
                            409,
                        ));
                    }
                }
            } else {
                // A restarting validator resumes its own running validation
                // first before taking a new pending one; the others take
                // the next pending one in order.
                let own_running = conn
                    .query_row(
                        "SELECT * FROM validations WHERE project_id = ?1 AND status = 'running' \
                         AND claimed_by = ?2 ORDER BY validation_id LIMIT 1",
                        params![project_id, ctx.agent_id],
                        row_to_validation,
                    )
                    .optional()
                    .map_err(db_err)?;
                if own_running.is_some() {
                    resumed = true;
                    own_running
                } else {
                    conn.query_row(
                        "SELECT * FROM validations WHERE project_id = ?1 AND status = 'pending' \
                         ORDER BY validation_id LIMIT 1",
                        params![project_id],
                        row_to_validation,
                    )
                    .optional()
                    .map_err(db_err)?
                }
            };
            let Some(existing) = existing else {
                return Ok(json!({
                    "project_id": project_id,
                    "claimed": false,
                    "validation": Value::Null,
                    "effective_profile": project["effective_profile"],
                    "stack": project["stack"],
                }));
            };
            let validation_id = existing["validation_id"]
                .as_str()
                .unwrap_or("")
                .to_string();
            if !resumed {
                let started_at = existing["started_at"]
                    .as_str()
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| now.clone());
                conn.execute(
                    "UPDATE validations SET status = 'running', started_at = ?1, claimed_by = ?2, claimed_at = ?3 \
                     WHERE project_id = ?4 AND validation_id = ?5",
                    params![started_at, ctx.agent_id, now, project_id, validation_id],
                )
                .map_err(db_err)?;
                self.audit(
                    conn,
                    project_id,
                    &ctx.agent_id,
                    "claim_validation",
                    Some(&validation_id),
                    &json!({
                        "pr_id": existing["pr_id"],
                        "head_sha": existing["head_sha"],
                        "resumed": false,
                    }),
                )?;
            } else {
                self.audit(
                    conn,
                    project_id,
                    &ctx.agent_id,
                    "claim_validation",
                    Some(&validation_id),
                    &json!({
                        "pr_id": existing["pr_id"],
                        "head_sha": existing["head_sha"],
                        "resumed": true,
                    }),
                )?;
            }
            let validation = conn
                .query_row(
                    "SELECT * FROM validations WHERE project_id = ?1 AND validation_id = ?2",
                    params![project_id, validation_id],
                    row_to_validation,
                )
                .map_err(db_err)?;
            let pr = self.pr(conn, project_id, validation["pr_id"].as_str().unwrap_or(""))?;
            let raw_repo_path = project["repo_path"].as_str().unwrap_or("");
            // Validation always runs on a trusted copy from the control plane
            // cache, never in the worker-writable worktree. When the
            // workspace is configured, returns the path relative to the workspace
            // root (the validator mounts the volume at source_root read-only
            // and clones into its own /work); without workspace (tests/units)
            // uses the trusted repo_path.
            let (repo_path, checkout_source, checkout_source_relative) =
                if let Some(root) = self.workspace_root() {
                    let cache = root.join("repos").join(project_id);
                    if !cache.join(".git").is_dir() {
                        return Err(OrchestratorError::new(
                            "workspace_not_configured",
                            format!("trusted git cache for project {project_id} missing in /workspace/repos"),
                            409,
                        ));
                    }
                    (
                        cache.to_string_lossy().to_string(),
                        format!("repos/{project_id}"),
                        true,
                    )
                } else {
                    let path = self.effective_repo_path(project_id, raw_repo_path);
                    (path.clone(), path, false)
                };
            Ok(json!({
                "project_id": project_id,
                "claimed": true,
                "resumed": resumed,
                "validation": validation,
                "repo_path": repo_path,
                "checkout_source": checkout_source,
                "checkout_source_relative": checkout_source_relative,
                "branch": pr["branch"],
                "base_branch": pr["base_branch"],
                "head_sha": validation["head_sha"],
                "pr_head_sha": pr["head_sha"],
                "validation_config": effective_validation_config(&project),
                "effective_profile": project["effective_profile"],
                "stack": project["stack"],
            }))
        })
    }

    pub fn record_validation(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("record_validation", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        if !(ctx.is_admin() || ctx.role == "validator") {
            return Err(OrchestratorError::new(
                "forbidden",
                "record_validation requires admin or validator",
                403,
            ));
        }
        let validation_id = s(args, "validation_id");
        let status = s(args, "status");
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            self.project(conn, project_id)?;
            let existing = conn
                .query_row(
                    "SELECT * FROM validations WHERE project_id = ?1 AND validation_id = ?2",
                    params![project_id, validation_id],
                    row_to_validation,
                )
                .optional()
                .map_err(db_err)?
                .ok_or_else(|| {
                    OrchestratorError::new("not_found", format!("validation not found: {validation_id}"), 404)
                })?;
            let existing_status = existing["status"].as_str().unwrap_or("");
            if !ctx.is_admin() {
                // Validator token only updates a validation it claimed itself,
                // and does not reopen/rewrite a terminal result.
                let claimed_by = existing["claimed_by"].as_str().unwrap_or("");
                if claimed_by != ctx.agent_id {
                    return Err(OrchestratorError::new(
                        "forbidden",
                        "validator can only record a validation claimed by them",
                        403,
                    ));
                }
                if existing_status == "pass" || existing_status == "fail" {
                    return Err(OrchestratorError::new(
                        "invalid_state",
                        format!("validation {validation_id} was already finalized ({existing_status})"),
                        409,
                    ));
                }
                if existing_status != "running" {
                    return Err(OrchestratorError::new(
                        "invalid_state",
                        format!("validation {validation_id} must be running (claim_validation)"),
                        409,
                    ));
                }
            }
            let phases = args
                .get("phases")
                .cloned()
                .unwrap_or_else(|| existing["phases"].clone());
            let summary = args
                .get("summary")
                .and_then(Value::as_str)
                .map(|v| v.to_string())
                .unwrap_or_else(|| existing["summary"].as_str().unwrap_or("").to_string());
            let now = now_utc();
            let started_at: Option<String> = if status != "pending" {
                existing["started_at"]
                    .as_str()
                    .map(|v| v.to_string())
                    .or_else(|| Some(now.clone()))
            } else {
                existing["started_at"].as_str().map(|v| v.to_string())
            };
            let finished_at: Option<String> = if status == "pass" || status == "fail" {
                Some(now.clone())
            } else {
                existing["finished_at"].as_str().map(|v| v.to_string())
            };
            conn.execute(
                "UPDATE validations SET status = ?1, phases_json = ?2, summary = ?3, started_at = ?4, finished_at = ?5 \
                 WHERE project_id = ?6 AND validation_id = ?7",
                params![
                    status,
                    dumps(&phases),
                    summary,
                    started_at,
                    finished_at,
                    project_id,
                    validation_id
                ],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "record_validation",
                Some(validation_id),
                &json!({"status": status}),
            )?;
            let mut result = conn
                .query_row(
                    "SELECT * FROM validations WHERE project_id = ?1 AND validation_id = ?2",
                    params![project_id, validation_id],
                    row_to_validation,
                )
                .map_err(db_err)?;
            if status == "pass" {
                let pr_id = result["pr_id"].as_str().unwrap_or("").to_string();
                let head_sha = result["head_sha"].as_str().unwrap_or("");
                let pr = self.pr(conn, project_id, &pr_id).ok();
                let head_current = pr
                    .as_ref()
                    .and_then(|p| p["head_sha"].as_str())
                    .map(|h| h == head_sha)
                    .unwrap_or(false);
                if head_current {
                    if let Some(entry) =
                        self.maybe_enqueue_merge(conn, project_id, &pr_id, &ctx.agent_id)?
                    {
                        if let Some(map) = result.as_object_mut() {
                            map.insert("merge_queue".to_string(), entry);
                        }
                    }
                }
            }
            Ok(result)
        })
    }

    pub fn list_validations(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("list_validations", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let pr_id = args
            .get("pr_id")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let status = args
            .get("status")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let mut sql = String::from("SELECT * FROM validations WHERE project_id = ?1");
            let mut values: Vec<String> = vec![project_id.to_string()];
            if let Some(pr) = pr_id {
                values.push(pr.to_string());
                sql.push_str(&format!(" AND pr_id = ?{}", values.len()));
            }
            if let Some(st) = status {
                values.push(st.to_string());
                sql.push_str(&format!(" AND status = ?{}", values.len()));
            }
            sql.push_str(" ORDER BY validation_id");
            let mut stmt = conn.prepare(&sql).map_err(db_err)?;
            let rows = stmt
                .query_map(params_from_iter(values.iter()), row_to_validation)
                .map_err(db_err)?;
            let validations = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            Ok(Value::Array(validations))
        })
    }

    pub fn register_artifact(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("register_artifact", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        if !(ctx.is_admin() || ctx.role == "validator") {
            return Err(OrchestratorError::new(
                "forbidden",
                "register_artifact requires admin or validator",
                403,
            ));
        }
        let ticket_id = s(args, "ticket_id");
        let pr_id = s(args, "pr_id");
        let validation_id = s(args, "validation_id");
        let kind = s(args, "kind");
        let path = s(args, "path");
        let mime = s(args, "mime");
        let metadata = args.get("metadata").cloned().unwrap_or_else(|| json!({}));
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            self.project(conn, project_id)?;
            self.ticket(conn, project_id, ticket_id)?;
            if !pr_id.is_empty() {
                let pr = self.pr(conn, project_id, pr_id)?;
                if pr["ticket_id"].as_str() != Some(ticket_id) {
                    return Err(OrchestratorError::new(
                        "validation_error",
                        "pr_id does not belong to the informed ticket",
                        400,
                    ));
                }
            }
            if !validation_id.is_empty() {
                let vinfo: Option<(String, String)> = conn
                    .query_row(
                        "SELECT ticket_id, claimed_by FROM validations WHERE project_id = ?1 AND validation_id = ?2",
                        params![project_id, validation_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(db_err)?;
                match vinfo {
                    None => {
                        return Err(OrchestratorError::new(
                            "not_found",
                            format!("validation not found: {validation_id}"),
                            404,
                        ));
                    }
                    Some((vt, _)) if vt != ticket_id => {
                        return Err(OrchestratorError::new(
                            "validation_error",
                            "validation_id does not belong to the informed ticket",
                            400,
                        ));
                    }
                    Some((_, claimed_by)) if !ctx.is_admin() && claimed_by != ctx.agent_id => {
                        return Err(OrchestratorError::new(
                            "forbidden",
                            "validator only registers artifacts of a validation claimed by them",
                            403,
                        ));
                    }
                    _ => {}
                }
            }
            let artifact_id =
                self.next_prefixed(conn, "artifacts", "artifact_id", project_id, "ART")?;
            let now = now_utc();
            conn.execute(
                "INSERT INTO artifacts(project_id, artifact_id, ticket_id, pr_id, validation_id, kind, path, mime, metadata_json, created_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    project_id,
                    artifact_id,
                    ticket_id,
                    pr_id,
                    validation_id,
                    kind,
                    path,
                    mime,
                    dumps(&metadata),
                    now
                ],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "register_artifact",
                Some(&artifact_id),
                &json!({"ticket_id": ticket_id, "kind": kind, "path": path}),
            )?;
            conn.query_row(
                "SELECT * FROM artifacts WHERE project_id = ?1 AND artifact_id = ?2",
                params![project_id, artifact_id],
                row_to_artifact,
            )
            .map_err(db_err)
        })
    }

    pub fn list_artifacts(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("list_artifacts", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let mut sql = String::from("SELECT * FROM artifacts WHERE project_id = ?1");
        let mut values: Vec<String> = vec![project_id.to_string()];
        for key in ["ticket_id", "pr_id", "validation_id", "kind"] {
            if let Some(v) = args
                .get(key)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            {
                values.push(v.to_string());
                sql.push_str(&format!(" AND {key} = ?{}", values.len()));
            }
        }
        sql.push_str(" ORDER BY artifact_id");
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let mut stmt = conn.prepare(&sql).map_err(db_err)?;
            let rows = stmt
                .query_map(params_from_iter(values.iter()), row_to_artifact)
                .map_err(db_err)?;
            let artifacts = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            Ok(Value::Array(artifacts))
        })
    }

    pub fn read_artifact(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("read_artifact", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        if !(ctx.is_admin() || ctx.role == "pm" || is_operator_role(&ctx.role)) {
            return Err(OrchestratorError::new(
                "forbidden",
                "read_artifact requires admin, PM or operator (owner/workspace operator)",
                403,
            ));
        }
        let artifact_id = s(args, "artifact_id");
        let artifact = self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            conn.query_row(
                "SELECT * FROM artifacts WHERE project_id = ?1 AND artifact_id = ?2",
                params![project_id, artifact_id],
                row_to_artifact,
            )
            .optional()
            .map_err(db_err)?
            .ok_or_else(|| {
                OrchestratorError::new(
                    "not_found",
                    format!("artifact not found: {artifact_id}"),
                    404,
                )
            })
        })?;
        let raw_root = std::env::var("ORCHESTRATOR_ARTIFACTS_ROOT").unwrap_or_default();
        let root_raw = raw_root.trim();
        if root_raw.is_empty() {
            return Err(OrchestratorError::new(
                "artifacts_not_configured",
                "ORCHESTRATOR_ARTIFACTS_ROOT not configured",
                503,
            ));
        }
        let root = fs::canonicalize(root_raw).map_err(|_| {
            OrchestratorError::new(
                "artifacts_not_configured",
                "ORCHESTRATOR_ARTIFACTS_ROOT does not exist",
                503,
            )
        })?;
        if !root.is_dir() {
            return Err(OrchestratorError::new(
                "artifacts_not_configured",
                "ORCHESTRATOR_ARTIFACTS_ROOT is not a directory",
                503,
            ));
        }
        // Artifacts are shared as one volume across projects, so the project_id
        // prefix is a security boundary, not just layout. Reject a symlinked
        // project directory before resolving the candidate file.
        let project_root = root.join(project_id);
        let project_meta = fs::symlink_metadata(&project_root).map_err(|_| {
            OrchestratorError::new("not_found", "project artifacts directory not found", 404)
        })?;
        if project_meta.file_type().is_symlink() || !project_meta.is_dir() {
            return Err(OrchestratorError::new(
                "validation_error",
                "project artifacts directory must be a real directory",
                400,
            ));
        }
        let project_root = fs::canonicalize(&project_root).map_err(|_| {
            OrchestratorError::new("not_found", "project artifacts directory not found", 404)
        })?;
        let raw_path = artifact["path"].as_str().unwrap_or("");
        if raw_path.trim().is_empty() {
            return Err(OrchestratorError::new(
                "validation_error",
                "artifact without path",
                400,
            ));
        }
        let path_obj = Path::new(raw_path);
        if path_obj.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            ) && !path_obj.is_absolute()
        }) {
            return Err(OrchestratorError::new(
                "validation_error",
                "invalid artifact path",
                400,
            ));
        }
        if path_obj
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
        {
            return Err(OrchestratorError::new(
                "validation_error",
                "invalid artifact path",
                400,
            ));
        }
        let candidate = if path_obj.is_absolute() {
            path_obj.to_path_buf()
        } else {
            root.join(path_obj)
        };
        let meta = fs::symlink_metadata(&candidate).map_err(|_| {
            OrchestratorError::new(
                "not_found",
                format!("artifact file not found: {raw_path}"),
                404,
            )
        })?;
        if meta.file_type().is_symlink() {
            return Err(OrchestratorError::new(
                "validation_error",
                "artifact cannot be a symlink",
                400,
            ));
        }
        if !meta.is_file() {
            return Err(OrchestratorError::new(
                "validation_error",
                "artifact is not a regular file",
                400,
            ));
        }
        let resolved = fs::canonicalize(&candidate).map_err(|_| {
            OrchestratorError::new(
                "not_found",
                format!("artifact file not found: {raw_path}"),
                404,
            )
        })?;
        if !resolved.starts_with(&project_root) {
            return Err(OrchestratorError::new(
                "validation_error",
                "artifact outside the project artifacts directory",
                400,
            ));
        }
        let byte_len = meta.len();
        let max_bytes: u64 = 8 * 1024 * 1024;
        if byte_len > max_bytes {
            return Err(OrchestratorError::new(
                "too_large",
                format!("artifact exceeds {max_bytes} bytes: {byte_len}"),
                413,
            ));
        }
        let bytes = fs::read(&resolved).map_err(|err| {
            OrchestratorError::new(
                "internal_error",
                format!("failed to read artifact: {err}"),
                500,
            )
        })?;
        let mime = artifact["mime"].as_str().unwrap_or("").to_string();
        let kind = artifact["kind"].as_str().unwrap_or("").to_string();
        let is_text = mime.starts_with("text/")
            || mime == "application/json"
            || mime.ends_with("+json")
            || mime == "application/javascript"
            || (mime.is_empty() && matches!(kind.as_str(), "log" | "report" | "text"));
        let text_limit: usize = 2 * 1024 * 1024;
        let (encoding, content) = if is_text && bytes.len() <= text_limit {
            match String::from_utf8(bytes.clone()) {
                Ok(text) => ("utf8".to_string(), Value::String(text)),
                Err(_) => (
                    "base64".to_string(),
                    Value::String(base64::engine::general_purpose::STANDARD.encode(&bytes)),
                ),
            }
        } else {
            (
                "base64".to_string(),
                Value::String(base64::engine::general_purpose::STANDARD.encode(&bytes)),
            )
        };
        Ok(json!({
            "project_id": project_id,
            "artifact_id": artifact["artifact_id"],
            "ticket_id": artifact["ticket_id"],
            "pr_id": artifact["pr_id"],
            "validation_id": artifact["validation_id"],
            "kind": kind,
            "mime": mime,
            "bytes": bytes.len(),
            "encoding": encoding,
            "content": content,
            "metadata": artifact["metadata"],
            "created_at": artifact["created_at"],
        }))
    }

    // ---------------------------------------------------- model decision log
    pub fn select_model(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("select_model", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let role = s(args, "role").trim().to_ascii_lowercase();
        if !ctx.is_admin() {
            let own_role = match ctx.role.as_str() {
                "worker" => "worker",
                "reviewer" => "reviewer",
                "validator" => "validator",
                "pm" => "pm",
                _ => "",
            };
            if own_role.is_empty() || own_role != role {
                return Err(OrchestratorError::new(
                    "forbidden",
                    format!(
                        "token {} can only select a model for its own role ({})",
                        ctx.role,
                        if own_role.is_empty() {
                            "no role"
                        } else {
                            own_role
                        }
                    ),
                    403,
                ));
            }
            if args
                .get("manual_override")
                .and_then(Value::as_str)
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false)
            {
                return Err(OrchestratorError::new(
                    "forbidden",
                    "manual_override requires an admin token",
                    403,
                ));
            }
        }
        let explicit_override = args
            .get("manual_override")
            .and_then(Value::as_str)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(|spec| rule_engine::parse_manual_override(spec, "request", false))
            .transpose()
            .map_err(rule_error)?;

        let (mut input, ticket_id, _pr_id) = self.db.with_conn(|conn| {
            let project = self.project(conn, project_id)?;
            let mut ticket_id = s(args, "ticket_id").to_string();
            let mut pr_id = s(args, "pr_id").to_string();
            let mut pr_value: Option<Value> = None;
            if !pr_id.is_empty() {
                let pr = self.pr(conn, project_id, &pr_id)?;
                if ticket_id.is_empty() {
                    ticket_id = pr["ticket_id"].as_str().unwrap_or("").to_string();
                }
                pr_value = Some(pr);
            }
            let ticket = if !ticket_id.is_empty() {
                Some(self.ticket(conn, project_id, &ticket_id)?)
            } else {
                None
            };
            if pr_value.is_none() && !ticket_id.is_empty() {
                pr_value = latest_pr_for_ticket(conn, project_id, &ticket_id)?;
                if let Some(pr) = &pr_value {
                    pr_id = pr["pr_id"].as_str().unwrap_or("").to_string();
                }
            }
            let ticket_attempts = ticket
                .as_ref()
                .and_then(|t| t["attempts"].as_i64())
                .unwrap_or(0)
                .max(0) as u32;
            let default_attempts = if role == "worker" && ticket.is_some() {
                ticket_attempts + 1
            } else {
                ticket_attempts
            };
            let attempts = args
                .get("attempts")
                .and_then(Value::as_u64)
                .map(|v| v.min(1000) as u32)
                .unwrap_or(default_attempts);
            let derived_failures = if ticket_id.is_empty() {
                0
            } else {
                count_ticket_failures(conn, project_id, &ticket_id)?
            };
            let failures = args
                .get("failures")
                .and_then(Value::as_u64)
                .map(|v| v.min(1000) as u32)
                .unwrap_or(derived_failures);
            let diff = pr_value
                .as_ref()
                .and_then(|pr| pr["diff"].as_str())
                .unwrap_or("");
            let (derived_lines, derived_files) = diff_stats(diff);
            let diff_lines = args
                .get("diff_lines")
                .and_then(Value::as_u64)
                .unwrap_or(derived_lines);
            let diff_files = args
                .get("diff_files")
                .and_then(Value::as_u64)
                .unwrap_or(derived_files);
            let mut areas: Vec<String> = args
                .get("areas")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| {
                            v.as_str()
                                .map(|s| s.trim().to_ascii_lowercase())
                                .filter(|s| !s.is_empty())
                        })
                        .collect()
                })
                .unwrap_or_default();
            if areas.is_empty() {
                let target_files: Vec<String> = ticket
                    .as_ref()
                    .and_then(|t| t["target_files"].as_array())
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                areas = derive_areas(&target_files);
            }
            areas.sort();
            areas.dedup();
            areas.truncate(50);
            let visual_validation = match args.get("visual_validation").and_then(Value::as_bool) {
                Some(value) => value,
                None => match ticket.as_ref() {
                    Some(ticket) => ticket_visual_signals(conn, project_id, &ticket_id, ticket)?,
                    None => false,
                },
            };
            let manual_override = if explicit_override.is_some() {
                explicit_override.clone()
            } else {
                project_model_override(&project, &role)?
            };
            let input = RuleInput {
                role: role.clone(),
                stage: args
                    .get("stage")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                difficulty: args
                    .get("difficulty")
                    .and_then(Value::as_str)
                    .map(|v| v.to_string())
                    .or_else(|| {
                        ticket
                            .as_ref()
                            .and_then(|t| t["difficulty"].as_str().map(|v| v.to_string()))
                    })
                    .unwrap_or_else(|| "normal".to_string()),
                ticket_type: ticket
                    .as_ref()
                    .and_then(|t| t["type"].as_str())
                    .unwrap_or("feature")
                    .to_string(),
                priority: ticket
                    .as_ref()
                    .and_then(|t| t["priority"].as_str())
                    .unwrap_or("medium")
                    .to_string(),
                attempts,
                failures,
                diff_lines,
                diff_files,
                areas,
                visual_validation,
                manual_override,
                availability: None,
            };
            Ok((input, ticket_id, pr_id))
        })?;
        let (availability, availability_meta) = self.model_proxy_availability(project_id);
        input.availability = availability;
        let decision = rule_engine::select(&input).map_err(rule_error)?;
        let stage = decision.details["inputs"]["stage"]
            .as_str()
            .unwrap_or("default")
            .to_string();
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            self.project(conn, project_id)?;
            self.insert_model_decision(
                conn,
                project_id,
                &ticket_id,
                &ctx.agent_id,
                &role,
                &stage,
                &decision,
                &availability_meta,
            )
        })
    }

    pub fn record_decision(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("record_decision", args)?;
        self.require_admin(ctx)?;
        let project_id = s(args, "project_id");
        let ticket_id = s(args, "ticket_id");
        let agent_id = args
            .get("agent_id")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .unwrap_or(&ctx.agent_id)
            .to_string();
        let context_policy = args
            .get("context_policy")
            .and_then(Value::as_str)
            .unwrap_or("clean");
        let fallback_alias = args
            .get("fallback_alias")
            .and_then(Value::as_str)
            .unwrap_or("");
        let details = args.get("details").cloned().unwrap_or_else(|| json!({}));
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            self.project(conn, project_id)?;
            if !ticket_id.is_empty() {
                self.ticket(conn, project_id, ticket_id)?;
            }
            let decision_id = self.next_int(conn, "decisions", "decision_id", project_id)?;
            let now = now_utc();
            conn.execute(
                "INSERT INTO decisions(project_id, decision_id, ticket_id, agent_id, role, stage, model_alias, effort, rule_applied, context_policy, fallback_alias, details_json, created_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    project_id,
                    decision_id,
                    ticket_id,
                    agent_id,
                    s(args, "role"),
                    s(args, "stage"),
                    s(args, "model_alias"),
                    s(args, "effort"),
                    s(args, "rule_applied"),
                    context_policy,
                    fallback_alias,
                    dumps(&details),
                    now
                ],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "record_decision",
                Some(&decision_id.to_string()),
                &json!({"ticket_id": ticket_id, "model_alias": s(args, "model_alias"), "effort": s(args, "effort")}),
            )?;
            conn.query_row(
                "SELECT * FROM decisions WHERE project_id = ?1 AND decision_id = ?2",
                params![project_id, decision_id],
                row_to_decision,
            )
            .map_err(db_err)
        })
    }

    pub fn list_decisions(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("list_decisions", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let mut sql = String::from("SELECT * FROM decisions WHERE project_id = ?1");
        let mut values: Vec<String> = vec![project_id.to_string()];
        for key in ["ticket_id", "role", "stage"] {
            if let Some(v) = args
                .get(key)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            {
                values.push(v.to_string());
                sql.push_str(&format!(" AND {key} = ?{}", values.len()));
            }
        }
        sql.push_str(" ORDER BY decision_id");
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let mut stmt = conn.prepare(&sql).map_err(db_err)?;
            let rows = stmt
                .query_map(params_from_iter(values.iter()), row_to_decision)
                .map_err(db_err)?;
            let decisions = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            Ok(Value::Array(decisions))
        })
    }

    // ----------------------------------------------------- internal/admin ops
    pub fn push_observed(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        pr_id: &str,
        head_sha: &str,
        diff: &str,
        conflict: bool,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.ensure_project_active(project_id)?;
        if head_sha.is_empty() || head_sha.len() > 128 {
            return Err(OrchestratorError::new(
                "validation_error",
                "invalid head_sha",
                400,
            ));
        }
        // Serializes with the merge queue: invalidation for a new head cannot
        // change the ownership of a live processing entry.
        let _queue_lock = MergeQueueFileLock::acquire(&self.merge_queue_lock_path(project_id))?;
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let pr = self.pr(conn, project_id, pr_id)?;
            if pr["status"].as_str() != Some("open") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "PR is not open",
                    400,
                ));
            }
            let invalidated: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM reviews WHERE project_id = ?1 AND pr_id = ?2 AND valid = 1",
                    params![project_id, pr_id],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            conn.execute(
                "UPDATE reviews SET valid = 0 WHERE project_id = ?1 AND pr_id = ?2 AND valid = 1",
                params![project_id, pr_id],
            )
            .map_err(db_err)?;
            let invalidated_approvals = conn
                .execute(
                    "UPDATE approval_requests SET status = 'stale', decided_at = ?1 \
                     WHERE project_id = ?2 AND pr_id = ?3 AND status IN ('pending','approved')",
                    params![now_utc(), project_id, pr_id],
                )
                .map_err(db_err)? as i64;
            let now = now_utc();
            // Review tasks for previous heads become obsolete and
            // merge queue entries are invalidated (push invalidates reviews and
            // approvals).
            let old_tasks: Vec<(String, String, String)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT review_task_id, head_sha, run_id FROM review_tasks \
                         WHERE project_id = ?1 AND pr_id = ?2 AND status IN ('pending','claimed')",
                    )
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map(params![project_id, pr_id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                    })
                    .map_err(db_err)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
            };
            for (task_id, task_head, run_id) in old_tasks {
                if task_head == head_sha {
                    // Same head re-observed (e.g. manual re-review): keeps
                    // the task if still pending; otherwise stale.
                    continue;
                }
                conn.execute(
                    "UPDATE review_tasks SET status = 'stale', claimed_by = '', claimed_at = NULL, \
                     lease_expires_at = NULL, updated_at = ?1 WHERE project_id = ?2 AND review_task_id = ?3",
                    params![now, project_id, task_id],
                )
                .map_err(db_err)?;
                if !run_id.is_empty() {
                    conn.execute(
                        "UPDATE agent_runs SET status = 'abandoned', updated_at = ?1, finished_at = ?1 \
                         WHERE project_id = ?2 AND run_id = ?3 AND status = 'running'",
                        params![now, project_id, run_id],
                    )
                    .map_err(db_err)?;
                }
            }
            let stale_queue = conn
                .execute(
                    "UPDATE merge_queue SET status = 'stale', reason = 'head_changed', finished_at = ?1 \
                     WHERE project_id = ?2 AND pr_id = ?3 AND status IN ('queued','processing')",
                    params![now, project_id, pr_id],
                )
                .map_err(db_err)? as i64;
            conn.execute(
                "UPDATE prs SET head_sha = ?1, diff_text = ?2, ci_status = 'pending', merge_conflict = ?3, updated_at = ?4 \
                 WHERE project_id = ?5 AND pr_id = ?6",
                params![
                    head_sha,
                    diff,
                    if conflict { 1i64 } else { 0i64 },
                    now,
                    project_id,
                    pr_id
                ],
            )
            .map_err(db_err)?;
            let ci_id = self.next_prefixed(conn, "ci_runs", "ci_id", project_id, "CI")?;
            conn.execute(
                "INSERT INTO ci_runs(project_id, ci_id, pr_id, head_sha, status, logs_text, started_at) \
                 VALUES(?1, ?2, ?3, ?4, 'pending', '', ?5)",
                params![project_id, ci_id, pr_id, head_sha, now],
            )
            .map_err(db_err)?;
            let review_task = self.ensure_review_task(conn, project_id, pr_id, &ctx.agent_id)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "push_observed",
                Some(pr_id),
                &json!({
                    "head_sha": head_sha,
                    "invalidated": invalidated,
                    "invalidated_approvals": invalidated_approvals,
                    "stale_merge_queue": stale_queue,
                }),
            )?;
            Ok(json!({
                "project_id": project_id,
                "pr_id": pr_id,
                "head_sha": head_sha,
                "invalidated_reviews": invalidated,
                "invalidated_approvals": invalidated_approvals,
                "stale_merge_queue": stale_queue,
                "ci_id": ci_id,
                "review_task": review_task,
            }))
        })
    }

    pub fn complete_ci(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        ci_id: &str,
        status: &str,
        logs: &str,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.ensure_project_active(project_id)?;
        if status != "pass" && status != "fail" {
            return Err(OrchestratorError::new(
                "validation_error",
                "CI status must be pass or fail",
                400,
            ));
        }
        let mut result = self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let row = conn
                .query_row(
                    "SELECT * FROM ci_runs WHERE project_id = ?1 AND ci_id = ?2",
                    params![project_id, ci_id],
                    |r| {
                        Ok((
                            r.get::<_, String>("pr_id")?,
                            r.get::<_, String>("head_sha")?,
                        ))
                    },
                )
                .optional()
                .map_err(db_err)?
                .ok_or_else(|| {
                    OrchestratorError::new("not_found", "CI not found", 404)
                })?;
            let (pr_id, head_sha) = row;
            let now = now_utc();
            conn.execute(
                "UPDATE ci_runs SET status = ?1, logs_text = ?2, finished_at = ?3 WHERE project_id = ?4 AND ci_id = ?5",
                params![status, logs, now, project_id, ci_id],
            )
            .map_err(db_err)?;
            let pr = self.pr(conn, project_id, &pr_id)?;
            if pr["head_sha"].as_str() == Some(head_sha.as_str()) {
                conn.execute(
                    "UPDATE prs SET ci_status = ?1, updated_at = ?2 WHERE project_id = ?3 AND pr_id = ?4",
                    params![status, now, project_id, pr_id],
                )
                .map_err(db_err)?;
            }
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "complete_ci",
                Some(ci_id),
                &json!({"status": status, "head_sha": head_sha, "pr_id": pr_id}),
            )?;
            let mut result = json!({
                "project_id": project_id,
                "pr_id": pr_id,
                "ci_id": ci_id,
                "status": status,
                "head_sha": head_sha,
            });
            if status == "pass" {
                let pr_now = self.pr(conn, project_id, &pr_id)?;
                if pr_now["head_sha"].as_str() == Some(head_sha.as_str()) {
                    if let Some(entry) =
                        self.maybe_enqueue_merge(conn, project_id, &pr_id, &ctx.agent_id)?
                    {
                        if let Some(map) = result.as_object_mut() {
                            map.insert("merge_queue".to_string(), entry);
                        }
                    }
                }
            }
            Ok(result)
        })?;
        let sync = self.github_ci_check(project_id, ci_id, Some((status, logs)), None);
        if let Some(map) = result.as_object_mut() {
            map.insert("github_check".to_string(), sync);
        }
        Ok(result)
    }

    fn check_merge_gate(
        &self,
        conn: &rusqlite::Connection,
        project_id: &str,
        pr_id: &str,
    ) -> Result<(Value, i64), OrchestratorError> {
        let pr = self.pr(conn, project_id, pr_id)?;
        if pr["status"].as_str() != Some("open") {
            return Err(OrchestratorError::new(
                "invalid_state",
                "PR is not open",
                400,
            ));
        }
        if pr["merge_conflict"].as_bool() == Some(true) {
            return Err(OrchestratorError::new(
                "merge_conflict",
                "PR has a conflict with main; rebase/re-review required",
                409,
            ));
        }
        let head_sha = pr["head_sha"].as_str().unwrap_or("").to_string();
        let ci = conn
            .query_row(
                "SELECT * FROM ci_runs WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 \
                 ORDER BY started_at DESC, ci_id DESC LIMIT 1",
                params![project_id, pr_id, head_sha],
                |r| r.get::<_, String>("status"),
            )
            .optional()
            .map_err(db_err)?;
        if ci.as_deref() != Some("pass") || pr["ci_status"].as_str() != Some("pass") {
            return Err(OrchestratorError::new(
                "ci_pending",
                "merge requires CI pass for the current head_sha",
                409,
            ));
        }
        // Validations are optional by default, but when requested (or
        // when validation_config.required=true) the latest validation for the
        // current head_sha must have passed; pending/running block.
        let validation_rows: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT validation_id, status FROM validations \
                     WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 \
                     ORDER BY validation_id",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![project_id, pr_id, head_sha], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(db_err)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
        };
        let project = self.project(conn, project_id)?;
        let validation_required = effective_validation_config(&project)["required"]
            .as_bool()
            .unwrap_or(false);
        if let Some((validation_id, status)) = validation_rows
            .iter()
            .find(|(_, status)| status == "pending" || status == "running")
        {
            return Err(OrchestratorError::new(
                "validation_pending",
                format!(
                    "merge requires a completed validation for the current head_sha (pending: {validation_id}, status={status})"
                ),
                409,
            ));
        }
        match validation_rows.last() {
            Some((validation_id, status)) if status == "fail" => {
                return Err(OrchestratorError::new(
                    "validation_failed",
                    format!("last validation failed for the current head_sha ({validation_id})"),
                    409,
                ));
            }
            Some(_) => {}
            None if validation_required => {
                return Err(OrchestratorError::new(
                    "validation_required",
                    "merge requires validation pass for the current head_sha",
                    409,
                ));
            }
            None => {}
        }
        let approvals: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT reviewer_id) FROM reviews \
                 WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 AND decision = 'approve' AND valid = 1",
                params![project_id, pr_id, head_sha],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        let changes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM reviews \
                 WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 AND decision = 'request_changes' AND valid = 1",
                params![project_id, pr_id, head_sha],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        let required = project["required_approvals"].as_i64().unwrap_or(0);
        if approvals < required {
            return Err(OrchestratorError::new(
                "approval_required",
                format!("merge requires {required} valid approval(s); current={approvals}"),
                409,
            ));
        }
        if changes > 0 {
            return Err(OrchestratorError::new(
                "changes_requested",
                "there is a valid request_changes review for the current head_sha",
                409,
            ));
        }
        if project["human_approval_required"].as_bool() == Some(true) {
            let approval: Option<String> = conn
                .query_row(
                    "SELECT status FROM approval_requests \
                     WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 \
                     ORDER BY requested_at DESC, approval_id DESC LIMIT 1",
                    params![project_id, pr_id, head_sha],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            match approval.as_deref() {
                Some("approved") => {}
                Some("pending") => {
                    return Err(OrchestratorError::new(
                        "approval_pending",
                        "PR awaiting human approval for the current head_sha",
                        409,
                    ));
                }
                Some("rejected") => {
                    return Err(OrchestratorError::new(
                        "approval_rejected",
                        "human approval rejected for the current head_sha",
                        403,
                    ));
                }
                _ => {
                    return Err(OrchestratorError::new(
                        "human_approval_required",
                        "merge requires valid human approval for the current head_sha",
                        409,
                    ));
                }
            }
        }
        Ok((pr, approvals))
    }

    fn external_effect_lock_path(&self, project_id: &str, branch: &str) -> PathBuf {
        let safe_project: String = project_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let digest = sha256_hex(branch);
        let base = crate::backup::service_lock_path(&self.db.path);
        PathBuf::from(format!(
            "{}.external-effect-{}-{}.lock",
            base.display(),
            safe_project,
            &digest[..16]
        ))
    }

    fn acquire_external_effect_lock(
        &self,
        project_id: &str,
        branch: &str,
    ) -> Result<ExternalEffectLock, OrchestratorError> {
        ExternalEffectLock::acquire(&self.external_effect_lock_path(project_id, branch))
    }

    fn merge_queue_lock_path(&self, project_id: &str) -> PathBuf {
        let safe_project: String = project_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        PathBuf::from(format!(
            "{}.merge-queue-{}.lock",
            self.db.path, safe_project
        ))
    }

    /// Recovers `processing` entries whose processing lease expired
    /// (e.g. process crash after marking `processing` and before
    /// finalizing the merge). May only be called with the per-project merge
    /// queue lock held (process_merge_queue_actions); returns to `queued`
    /// preserving FIFO order so the next execution revalidates
    /// PR/head/gate before attempting the merge.
    fn recover_expired_merge_processing(
        &self,
        conn: &Connection,
        project_id: &str,
        actor: &str,
    ) -> Result<usize, OrchestratorError> {
        let cutoff = now_minus_secs(MERGE_PROCESSING_LEASE_SECS);
        let expired: Vec<i64> = {
            let mut stmt = conn
                .prepare(
                    "SELECT queue_id FROM merge_queue \
                     WHERE project_id = ?1 AND status = 'processing' \
                     AND (started_at IS NULL OR started_at <= ?2) ORDER BY queue_id",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![project_id, cutoff], |r| r.get::<_, i64>(0))
                .map_err(db_err)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
        };
        let mut recovered = 0usize;
        for queue_id in expired {
            let updated = conn
                .execute(
                    "UPDATE merge_queue SET status = 'queued', started_at = NULL, claim_token = '', result_json = '{}' \
                     WHERE project_id = ?1 AND queue_id = ?2 AND status = 'processing' \
                     AND (started_at IS NULL OR started_at <= ?3)",
                    params![project_id, queue_id, cutoff],
                )
                .map_err(db_err)?;
            if updated == 1 {
                recovered += 1;
                self.audit(
                    conn,
                    project_id,
                    actor,
                    "merge_queue_recovered",
                    Some(&queue_id.to_string()),
                    &json!({"reason": "processing_lease_expired", "lease_seconds": MERGE_PROCESSING_LEASE_SECS}),
                )?;
            }
        }
        Ok(recovered)
    }

    /// Automatically enqueues the PR in the merge queue when the project has
    /// `auto_merge` enabled and the current merge gate passes. Idempotent for the
    /// same (pr_id, head_sha) while there is an active entry.
    fn maybe_enqueue_merge(
        &self,
        conn: &Connection,
        project_id: &str,
        pr_id: &str,
        actor: &str,
    ) -> Result<Option<Value>, OrchestratorError> {
        let project = self.project(conn, project_id)?;
        if !project["auto_merge"].as_bool().unwrap_or(false) {
            return Ok(None);
        }
        let pr = self.pr(conn, project_id, pr_id)?;
        if pr["status"].as_str() != Some("open") {
            return Ok(None);
        }
        let head_sha = pr["head_sha"].as_str().unwrap_or("").trim().to_string();
        if head_sha.is_empty() || !is_hex_sha(&head_sha) {
            return Ok(None);
        }
        let existing: Option<Value> = conn
            .query_row(
                "SELECT * FROM merge_queue WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 AND status IN ('queued','processing') ORDER BY queue_id LIMIT 1",
                params![project_id, pr_id, head_sha],
                row_to_merge_queue,
            )
            .optional()
            .map_err(db_err)?;
        if existing.is_some() {
            return Ok(None);
        }
        if self.check_merge_gate(conn, project_id, pr_id).is_err() {
            return Ok(None);
        }
        let queue_id = self.next_int(conn, "merge_queue", "queue_id", project_id)?;
        let now = now_utc();
        conn.execute(
            "INSERT INTO merge_queue(project_id, queue_id, pr_id, ticket_id, head_sha, status, reason, result_json, enqueued_by, queued_at) \
             VALUES(?1, ?2, ?3, ?4, ?5, 'queued', '', '{}', ?6, ?7)",
            params![
                project_id,
                queue_id,
                pr_id,
                pr["ticket_id"].as_str().unwrap_or(""),
                head_sha,
                actor,
                now
            ],
        )
        .map_err(db_err)?;
        self.audit(
            conn,
            project_id,
            actor,
            "enqueue_merge",
            Some(&queue_id.to_string()),
            &json!({"pr_id": pr_id, "head_sha": head_sha, "source": "auto_merge"}),
        )?;
        let entry = conn
            .query_row(
                "SELECT * FROM merge_queue WHERE project_id = ?1 AND queue_id = ?2",
                params![project_id, queue_id],
                row_to_merge_queue,
            )
            .map_err(db_err)?;
        Ok(Some(entry))
    }

    pub fn enqueue_merge(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("enqueue_merge", args)?;
        self.require_admin(ctx)?;
        let project_id = s(args, "project_id");
        self.ensure_project_active(project_id)?;
        let pr_id = s(args, "pr_id");
        // Serialize with active processing: enqueue_merge can mark
        // old entries as stale and must never alter a processing entry
        // owned by another execution.
        let _queue_lock = MergeQueueFileLock::acquire(&self.merge_queue_lock_path(project_id))?;
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            self.project(conn, project_id)?;
            let pr = self.pr(conn, project_id, pr_id)?;
            if pr["status"].as_str() != Some("open") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "merge queue requires an open PR",
                    400,
                ));
            }
            let head_sha = pr["head_sha"].as_str().unwrap_or("").trim().to_string();
            if head_sha.is_empty() || !is_hex_sha(&head_sha) {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "PR has no observed head_sha yet",
                    400,
                ));
            }
            let existing: Option<Value> = conn
                .query_row(
                    "SELECT * FROM merge_queue WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 AND status IN ('queued','processing') ORDER BY queue_id LIMIT 1",
                    params![project_id, pr_id, head_sha],
                    row_to_merge_queue,
                )
                .optional()
                .map_err(db_err)?;
            if let Some(entry) = existing {
                return Ok(json!({
                    "project_id": project_id,
                    "created": false,
                    "existing": true,
                    "entry": entry,
                }));
            }
            let gate = self.check_merge_gate(conn, project_id, pr_id)?;
            let _ = gate;
            let now = now_utc();
            // Entries from a previous head become obsolete.
            conn.execute(
                "UPDATE merge_queue SET status = 'stale', reason = 'head_changed', finished_at = ?1 \
                 WHERE project_id = ?2 AND pr_id = ?3 AND head_sha <> ?4 AND status IN ('queued','processing')",
                params![now, project_id, pr_id, head_sha],
            )
            .map_err(db_err)?;
            let queue_id = self.next_int(conn, "merge_queue", "queue_id", project_id)?;
            conn.execute(
                "INSERT INTO merge_queue(project_id, queue_id, pr_id, ticket_id, head_sha, status, reason, result_json, enqueued_by, queued_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, 'queued', '', '{}', ?6, ?7)",
                params![
                    project_id,
                    queue_id,
                    pr_id,
                    pr["ticket_id"].as_str().unwrap_or(""),
                    head_sha,
                    ctx.agent_id,
                    now
                ],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "enqueue_merge",
                Some(&queue_id.to_string()),
                &json!({"pr_id": pr_id, "head_sha": head_sha, "source": "manual"}),
            )?;
            let entry = conn
                .query_row(
                    "SELECT * FROM merge_queue WHERE project_id = ?1 AND queue_id = ?2",
                    params![project_id, queue_id],
                    row_to_merge_queue,
                )
                .map_err(db_err)?;
            Ok(json!({
                "project_id": project_id,
                "created": true,
                "existing": false,
                "entry": entry,
            }))
        })
    }

    pub fn list_merge_queue(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("list_merge_queue", args)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let pr_id = args
            .get("pr_id")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let status = args
            .get("status")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let mut sql = String::from("SELECT * FROM merge_queue WHERE project_id = ?1");
            let mut values: Vec<String> = vec![project_id.to_string()];
            if let Some(pr) = pr_id {
                values.push(pr.to_string());
                sql.push_str(&format!(" AND pr_id = ?{}", values.len()));
            }
            if let Some(st) = status {
                values.push(st.to_string());
                sql.push_str(&format!(" AND status = ?{}", values.len()));
            }
            sql.push_str(" ORDER BY queue_id");
            let mut stmt = conn.prepare(&sql).map_err(db_err)?;
            let rows = stmt
                .query_map(params_from_iter(values.iter()), row_to_merge_queue)
                .map_err(db_err)?;
            let entries = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            Ok(Value::Array(entries))
        })
    }

    fn finalize_merge_queue_entry(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        queue_id: i64,
        claim_token: &str,
        pr_id: &str,
        status: &str,
        reason: &str,
        result: &Value,
    ) -> Result<Value, OrchestratorError> {
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let now = now_utc();
            // Only the execution that still owns the claim can finalize; if the
            // lease expired and another execution recovered the entry, do not
            // overwrite its state.
            let updated = conn
                .execute(
                    "UPDATE merge_queue SET status = ?1, reason = ?2, result_json = ?3, finished_at = ?4, \
                     started_at = NULL, claim_token = '' \
                     WHERE project_id = ?5 AND queue_id = ?6 AND status = 'processing' AND claim_token = ?7",
                    params![
                        status,
                        reason,
                        dumps(result),
                        now,
                        project_id,
                        queue_id,
                        claim_token
                    ],
                )
                .map_err(db_err)?;
            if updated != 1 {
                return Err(OrchestratorError::new(
                    "claim_lost",
                    "merge queue entry lost processing ownership; finalization ignored",
                    409,
                ));
            }
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "merge_queue_result",
                Some(&queue_id.to_string()),
                &json!({"pr_id": pr_id, "status": status, "reason": reason}),
            )?;
            conn.query_row(
                "SELECT * FROM merge_queue WHERE project_id = ?1 AND queue_id = ?2",
                params![project_id, queue_id],
                row_to_merge_queue,
            )
            .map_err(db_err)
        })
    }

    /// Processes the merge queue FIFO: each entry is revalidated against gate,
    /// head_sha and current PR status; invalid entries become stale/blocked and
    /// processing continues to the next. The merge is always sequential.
    fn process_merge_queue_actions(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        limit: usize,
    ) -> Result<Vec<Value>, OrchestratorError> {
        self.require_admin(ctx)?;
        self.ensure_project_active(project_id)?;
        let lock_path = self.merge_queue_lock_path(project_id);
        let Some(_queue_lock) = MergeQueueFileLock::try_acquire(&lock_path)? else {
            return Ok(Vec::new());
        };
        let mut actions: Vec<Value> = Vec::new();
        for _ in 0..limit.max(1) {
            let next: Option<(Value, String)> = self.db.with_tx(|conn| {
                Self::ensure_project_active_conn(conn, project_id)?;
                self.project(conn, project_id)?;
                self.recover_expired_merge_processing(conn, project_id, &ctx.agent_id)?;
                // Strictly sequential queue: while there is an entry in
                // processing (valid lease), the following ones wait.
                let busy: Option<i64> = conn
                    .query_row(
                        "SELECT queue_id FROM merge_queue WHERE project_id = ?1 AND status = 'processing' ORDER BY queue_id LIMIT 1",
                        params![project_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                if busy.is_some() {
                    return Ok(None);
                }
                let entry = conn
                    .query_row(
                        "SELECT * FROM merge_queue WHERE project_id = ?1 AND status = 'queued' ORDER BY queue_id LIMIT 1",
                        params![project_id],
                        row_to_merge_queue,
                    )
                    .optional()
                    .map_err(db_err)?;
                let Some(entry) = entry else {
                    return Ok(None);
                };
                let queue_id = entry["queue_id"].as_i64().unwrap_or(0);
                let now = now_utc();
                let claim_token = random_hex(16);
                let updated = conn
                    .execute(
                        "UPDATE merge_queue SET status = 'processing', started_at = ?1, claim_token = ?2 \
                         WHERE project_id = ?3 AND queue_id = ?4 AND status = 'queued'",
                        params![now, claim_token, project_id, queue_id],
                    )
                    .map_err(db_err)?;
                if updated != 1 {
                    return Ok(None);
                }
                let claimed = conn
                    .query_row(
                        "SELECT * FROM merge_queue WHERE project_id = ?1 AND queue_id = ?2",
                        params![project_id, queue_id],
                        row_to_merge_queue,
                    )
                    .map_err(db_err)?;
                Ok(Some((claimed, claim_token)))
            })?;
            let Some((entry, claim_token)) = next else {
                break;
            };
            let queue_id = entry["queue_id"].as_i64().unwrap_or(0);
            let _lease_guard = MergeLeaseGuard::start(
                self.db.path.clone(),
                project_id.to_string(),
                queue_id,
                claim_token.clone(),
            );
            let pr_id = entry["pr_id"].as_str().unwrap_or("").to_string();
            let entry_head = entry["head_sha"].as_str().unwrap_or("").to_string();

            // Revalidates PR state and gate before touching git.
            // Code in the "<status>|<code>" format to preserve the
            // OrchestratorError type required by with_conn.
            let precheck: Result<(), OrchestratorError> = self.db.with_conn(|conn| {
                let pr = self.pr(conn, project_id, &pr_id).map_err(|err| {
                    OrchestratorError::new(&format!("stale|{}", err.code), err.message.clone(), 409)
                })?;
                if pr["status"].as_str() != Some("open") {
                    return Err(OrchestratorError::new(
                        "stale|pr_not_open",
                        "PR is no longer open",
                        409,
                    ));
                }
                if pr["head_sha"].as_str().unwrap_or("") != entry_head {
                    return Err(OrchestratorError::new(
                        "stale|head_mismatch",
                        "PR head_sha changed since enqueueing",
                        409,
                    ));
                }
                if let Err(err) = self.check_merge_gate(conn, project_id, &pr_id) {
                    let status = match err.code.as_str() {
                        "changes_requested" | "merge_conflict" | "validation_failed" => "blocked",
                        _ => "blocked",
                    };
                    return Err(OrchestratorError::new(
                        &format!("{status}|{}", err.code),
                        err.message.clone(),
                        409,
                    ));
                }
                Ok(())
            });
            if let Err(err) = precheck {
                let (status, code) = err
                    .code
                    .split_once('|')
                    .map(|(st, cd)| (st.to_string(), cd.to_string()))
                    .unwrap_or_else(|| ("blocked".to_string(), err.code.clone()));
                let message = err.message.clone();
                let result = json!({"ok": false, "error": {"code": code, "message": message}});
                let finalized = self.finalize_merge_queue_entry(
                    ctx,
                    project_id,
                    queue_id,
                    &claim_token,
                    &pr_id,
                    &status,
                    &code,
                    &result,
                )?;
                actions.push(json!({
                    "action": "merge_queue",
                    "pr_id": pr_id,
                    "queue_id": queue_id,
                    "status": status,
                    "reason": code,
                    "entry": finalized,
                }));
                continue;
            }

            // Fencing: before the external effect (merge), confirms we still
            // own the claim; if not, does not touch git/API.
            let still_owner = self.db.with_conn(|conn| {
                let found: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM merge_queue WHERE project_id = ?1 AND queue_id = ?2 \
                         AND status = 'processing' AND claim_token = ?3",
                        params![project_id, queue_id, claim_token],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                Ok(found.is_some())
            })?;
            if !still_owner {
                actions.push(json!({
                    "action": "merge_queue",
                    "pr_id": pr_id,
                    "queue_id": queue_id,
                    "status": "claim_lost",
                    "skipped": true,
                }));
                continue;
            }

            match self.merge_pr_git_locked(ctx, project_id, &pr_id) {
                Ok(merged) => {
                    let finalized = self.finalize_merge_queue_entry(
                        ctx,
                        project_id,
                        queue_id,
                        &claim_token,
                        &pr_id,
                        "merged",
                        "",
                        &json!({"ok": true, "merge": merged}),
                    )?;
                    actions.push(json!({
                        "action": "merge_queue",
                        "pr_id": pr_id,
                        "queue_id": queue_id,
                        "status": "merged",
                        "entry": finalized,
                    }));
                }
                Err(err) => {
                    let (status, reason) = match err.code.as_str() {
                        "head_mismatch" | "github_head_mismatch" | "branch_not_found" => {
                            ("stale", err.code.clone())
                        }
                        _ => ("blocked", err.code.clone()),
                    };
                    let result = json!({
                        "ok": false,
                        "error": {"code": err.code, "message": err.message},
                    });
                    let finalized = self.finalize_merge_queue_entry(
                        ctx,
                        project_id,
                        queue_id,
                        &claim_token,
                        &pr_id,
                        status,
                        &reason,
                        &result,
                    )?;
                    actions.push(json!({
                        "action": "merge_queue",
                        "pr_id": pr_id,
                        "queue_id": queue_id,
                        "status": status,
                        "reason": reason,
                        "error": {"code": err.code, "message": err.message},
                        "entry": finalized,
                    }));
                }
            }
        }
        Ok(actions)
    }

    pub fn process_merge_queue(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("process_merge_queue", args)?;
        self.require_admin(ctx)?;
        let project_id = s(args, "project_id");
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
        self.ensure_project_active(project_id)?;
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            Self::ensure_project_active_conn(conn, project_id)
        })?;
        let actions = self.process_merge_queue_actions(ctx, project_id, limit)?;
        Ok(json!({
            "project_id": project_id,
            "processed": actions.len(),
            "actions": actions,
        }))
    }

    pub fn merge_pr(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        pr_id: &str,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.ensure_project_active(project_id)?;
        self.db
            .with_conn(|conn| self.project(conn, project_id).map(|_| ()))?;
        let _queue_lock = MergeQueueFileLock::acquire(&self.merge_queue_lock_path(project_id))?;
        self.merge_pr_locked(ctx, project_id, pr_id)
    }

    fn merge_pr_locked(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        pr_id: &str,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let (pr, approvals) = self.check_merge_gate(conn, project_id, pr_id)?;
            let head_sha = pr["head_sha"].as_str().unwrap_or("").to_string();
            let now = now_utc();
            conn.execute(
                "UPDATE prs SET status = 'merged', updated_at = ?1 WHERE project_id = ?2 AND pr_id = ?3",
                params![now, project_id, pr_id],
            )
            .map_err(db_err)?;
            conn.execute(
                "UPDATE tickets SET status = 'done', updated_at = ?1 WHERE project_id = ?2 AND ticket_id = ?3",
                params![now, project_id, pr["ticket_id"].as_str().unwrap_or("")],
            )
            .map_err(db_err)?;
            conn.execute(
                "UPDATE projects SET round = round + 1, updated_at = ?1 WHERE project_id = ?2",
                params![now, project_id],
            )
            .map_err(db_err)?;
            conn.execute(
                "UPDATE review_tasks SET status = 'stale', claimed_by = '', lease_expires_at = NULL, updated_at = ?1 \
                 WHERE project_id = ?2 AND pr_id = ?3 AND status IN ('pending','claimed')",
                params![now, project_id, pr_id],
            )
            .map_err(db_err)?;
            conn.execute(
                "UPDATE merge_queue SET status = 'stale', reason = 'pr_merged', finished_at = ?1 \
                 WHERE project_id = ?2 AND pr_id = ?3 AND status = 'queued'",
                params![now, project_id, pr_id],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "merge_pr",
                Some(pr_id),
                &json!({"approvals": approvals, "head_sha": head_sha}),
            )?;
            Ok(json!({
                "project_id": project_id,
                "pr_id": pr_id,
                "status": "merged",
                "ticket_id": pr["ticket_id"],
                "approvals": approvals,
            }))
        })
    }

    pub fn run_smoke_test(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        status: &str,
        logs: &str,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.ensure_project_active(project_id)?;
        if status != "pass" && status != "fail" {
            return Err(OrchestratorError::new(
                "validation_error",
                "smoke status must be pass or fail",
                400,
            ));
        }
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let project = self.project(conn, project_id)?;
            let run_id = self.next_int(conn, "smoke_runs", "run_id", project_id)?;
            let now = now_utc();
            conn.execute(
                "INSERT INTO smoke_runs(project_id, run_id, status, logs_text, created_at) VALUES(?1, ?2, ?3, ?4, ?5)",
                params![project_id, run_id, status, logs, now],
            )
            .map_err(db_err)?;
            let mut created_ticket: Option<String> = None;
            if status == "fail" {
                let ticket_id = self.next_prefixed(conn, "tickets", "ticket_id", project_id, "T")?;
                let round = project["round"].as_i64().unwrap_or(0);
                let title = format!("Hotfix: smoke test failure (round {round})");
                let description: String = logs.chars().take(19000).collect();
                let acceptance = json!([
                    "Smoke test passes after the hotfix",
                    "Same PR+CI+review+merge flow"
                ]);
                conn.execute(
                    "INSERT INTO tickets(project_id, ticket_id, type, title, description, target_files_json, contracts_json, acceptance_json, depends_on_json, assignee, status, created_at, updated_at) \
                     VALUES(?1, ?2, 'bugfix', ?3, ?4, '[]', '{}', ?5, '[]', NULL, 'backlog', ?6, ?7)",
                    params![
                        project_id,
                        ticket_id,
                        title,
                        description,
                        dumps(&acceptance),
                        now,
                        now
                    ],
                )
                .map_err(db_err)?;
                let excerpt: String = logs.chars().take(4000).collect();
                let msg = format!(
                    "EMERGENCY MEETING: smoke test failed (run {run_id}); ticket {ticket_id} created for RCA/hotfix. Logs:\n{excerpt}"
                );
                let message_id =
                    self.next_int(conn, "chat_messages", "message_id", project_id)?;
                conn.execute(
                    "INSERT INTO chat_messages(project_id, message_id, sender, message, created_at) \
                     VALUES(?1, ?2, 'orchestrator', ?3, ?4)",
                    params![project_id, message_id, msg, now],
                )
                .map_err(db_err)?;
                created_ticket = Some(ticket_id);
            }
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "run_smoke_test",
                Some(&run_id.to_string()),
                &json!({"status": status, "created_ticket": created_ticket}),
            )?;
            Ok(json!({
                "project_id": project_id,
                "run_id": run_id,
                "status": status,
                "created_ticket": created_ticket,
            }))
        })
    }

    pub fn read_private_notes(
        &self,
        ctx: &AuthContext,
        project_id: Option<&str>,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.db.with_conn(|conn| {
            let mut notes: Vec<Value> = Vec::new();
            let map_row = |r: &Row<'_>| -> rusqlite::Result<Value> {
                Ok(json!({
                    "project_id": r.get::<_, String>("project_id")?,
                    "note_id": r.get::<_, i64>("note_id")?,
                    "agent_id": r.get::<_, String>("agent_id")?,
                    "turn_phase": r.get::<_, String>("turn_phase")?,
                    "note": r.get::<_, String>("note")?,
                    "created_at": r.get::<_, String>("created_at")?,
                }))
            };
            if let Some(project_id) = project_id {
                self.project(conn, project_id)?;
                let mut stmt = conn
                    .prepare("SELECT * FROM private_notes WHERE project_id = ?1 ORDER BY note_id")
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map(params![project_id], map_row)
                    .map_err(db_err)?;
                for row in rows {
                    notes.push(row.map_err(db_err)?);
                }
            } else {
                let mut stmt = conn
                    .prepare("SELECT * FROM private_notes ORDER BY project_id, note_id")
                    .map_err(db_err)?;
                let rows = stmt.query_map([], map_row).map_err(db_err)?;
                for row in rows {
                    notes.push(row.map_err(db_err)?);
                }
            }
            Ok(Value::Array(notes))
        })
    }

    pub fn list_reviews(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        pr_id: &str,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.db.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT * FROM reviews WHERE project_id = ?1 AND pr_id = ?2 ORDER BY review_id",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![project_id, pr_id], |r| {
                    let comments_json: String = r.get("comments_json")?;
                    Ok(json!({
                        "review_id": r.get::<_, i64>("review_id")?,
                        "reviewer_id": r.get::<_, String>("reviewer_id")?,
                        "head_sha": r.get::<_, String>("head_sha")?,
                        "decision": r.get::<_, String>("decision")?,
                        "valid": r.get::<_, i64>("valid")? != 0,
                        "comments": loads(&comments_json, json!([])),
                    }))
                })
                .map_err(db_err)?;
            let reviews = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            Ok(Value::Array(reviews))
        })
    }

    pub fn list_audit(
        &self,
        ctx: &AuthContext,
        project_id: Option<&str>,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.db.with_conn(|conn| {
            let mut out: Vec<Value> = Vec::new();
            let map_row = |r: &Row<'_>| -> rusqlite::Result<Value> {
                let details_json: String = r.get("details_json")?;
                Ok(json!({
                    "project_id": r.get::<_, String>("project_id")?,
                    "event_id": r.get::<_, i64>("event_id")?,
                    "actor": r.get::<_, String>("actor")?,
                    "action": r.get::<_, String>("action")?,
                    "resource_id": r.get::<_, Option<String>>("resource_id")?,
                    "details": loads(&details_json, json!({})),
                    "created_at": r.get::<_, String>("created_at")?,
                }))
            };
            if let Some(project_id) = project_id {
                let mut stmt = conn
                    .prepare("SELECT * FROM audit_log WHERE project_id = ?1 ORDER BY event_id")
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map(params![project_id], map_row)
                    .map_err(db_err)?;
                for row in rows {
                    out.push(row.map_err(db_err)?);
                }
            } else {
                let mut stmt = conn
                    .prepare("SELECT * FROM audit_log ORDER BY project_id, event_id")
                    .map_err(db_err)?;
                let rows = stmt.query_map([], map_row).map_err(db_err)?;
                for row in rows {
                    out.push(row.map_err(db_err)?);
                }
            }
            Ok(Value::Array(out))
        })
    }

    // ------------------------------------------------------------ PM (read-only)
    fn pm_root(&self, conn: &Connection, project_id: &str) -> Result<PathBuf, OrchestratorError> {
        let project = self.project(conn, project_id)?;
        let raw = project["repo_path"].as_str().unwrap_or("");
        let effective = self.effective_repo_path(project_id, raw);
        let root = PathBuf::from(&effective);
        let root = fs::canonicalize(&root).map_err(|_| {
            OrchestratorError::new(
                "not_found",
                format!("project repo_path does not exist: {raw}"),
                404,
            )
        })?;
        Ok(root)
    }

    fn safe_join(root: &Path, rel: &str) -> Result<PathBuf, OrchestratorError> {
        let rel_path = Path::new(rel);
        if rel_path.is_absolute()
            || rel_path.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err(OrchestratorError::new(
                "validation_error",
                "path outside the project repository",
                400,
            ));
        }
        let candidate = root.join(rel_path);
        let resolved = fs::canonicalize(&candidate).map_err(|_| {
            OrchestratorError::new("not_found", format!("file not found: {rel}"), 404)
        })?;
        if !resolved.starts_with(root) {
            return Err(OrchestratorError::new(
                "validation_error",
                "path outside the project repository",
                400,
            ));
        }
        Ok(resolved)
    }

    fn require_pm(&self, ctx: &AuthContext) -> Result<(), OrchestratorError> {
        if ctx.is_admin() || ctx.role == "pm" {
            Ok(())
        } else {
            Err(OrchestratorError::new(
                "forbidden",
                "tool exclusive to PM agent (role pm) or operator",
                403,
            ))
        }
    }

    fn walk_files(
        root: &Path,
        dir: &Path,
        out: &mut Vec<String>,
        limit: usize,
    ) -> Result<(), OrchestratorError> {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .map_err(|e| OrchestratorError::new("internal_error", format!("read_dir: {e}"), 500))?
            .filter_map(Result::ok)
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if out.len() >= limit {
                break;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name == ".git" || name == "node_modules" || name == "target" {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                Self::walk_files(root, &path, out, limit)?;
            } else if meta.is_file() {
                if let Ok(rel) = path.strip_prefix(root) {
                    out.push(rel.to_string_lossy().to_string());
                }
            }
        }
        Ok(())
    }

    pub fn pm_list_files(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("list_files", args)?;
        self.require_pm(ctx)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let rel = s(args, "path").trim_start_matches("./").to_string();
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(500) as usize;
        self.db.with_conn(|conn| {
            let root = self.pm_root(conn, project_id)?;
            let base = if rel.is_empty() {
                root.clone()
            } else {
                Self::safe_join(&root, &rel)?
            };
            if !base.is_dir() {
                return Err(OrchestratorError::new(
                    "validation_error",
                    "path is not a directory",
                    400,
                ));
            }
            let mut files = Vec::new();
            Self::walk_files(&root, &base, &mut files, limit)?;
            Ok(json!({"project_id": project_id, "files": files}))
        })
    }

    pub fn pm_read_file(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("read_file", args)?;
        self.require_pm(ctx)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let rel = s(args, "path");
        self.db.with_conn(|conn| {
            let root = self.pm_root(conn, project_id)?;
            let path = Self::safe_join(&root, rel)?;
            let meta = fs::metadata(&path)
                .map_err(|e| OrchestratorError::new("not_found", format!("stat: {e}"), 404))?;
            if !meta.is_file() {
                return Err(OrchestratorError::new(
                    "validation_error",
                    "path is not a file",
                    400,
                ));
            }
            if meta.len() > 256 * 1024 {
                return Err(OrchestratorError::new(
                    "validation_error",
                    "file too large (>256KiB)",
                    400,
                ));
            }
            let content = fs::read_to_string(&path).map_err(|e| {
                OrchestratorError::new("validation_error", format!("non-text file: {e}"), 400)
            })?;
            Ok(json!({"project_id": project_id, "path": rel, "content": content}))
        })
    }

    pub fn pm_search_code(
        &self,
        args: &Value,
        ctx: &AuthContext,
    ) -> Result<Value, OrchestratorError> {
        self.check("search_code", args)?;
        self.require_pm(ctx)?;
        let project_id = s(args, "project_id");
        self.require_project(ctx, project_id)?;
        let query = s(args, "query").to_string();
        let needle = query.to_lowercase();
        let rel = s(args, "path").trim_start_matches("./").to_string();
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
        self.db.with_conn(|conn| {
            let root = self.pm_root(conn, project_id)?;
            let base = if rel.is_empty() {
                root.clone()
            } else {
                Self::safe_join(&root, &rel)?
            };
            let mut files = Vec::new();
            Self::walk_files(&root, &base, &mut files, 5000)?;
            let mut matches = Vec::new();
            'outer: for file in files {
                if matches.len() >= limit {
                    break;
                }
                let Ok(content) = fs::read_to_string(root.join(&file)) else {
                    continue;
                };
                for (idx, line) in content.lines().enumerate() {
                    if line.to_lowercase().contains(&needle) {
                        matches.push(json!({
                            "file": file,
                            "line": idx + 1,
                            "text": line.chars().take(400).collect::<String>(),
                        }));
                        if matches.len() >= limit {
                            break 'outer;
                        }
                    }
                }
            }
            Ok(json!({"project_id": project_id, "query": query, "matches": matches}))
        })
    }

    // ----------------------------------------------------- loop / standup ops
    pub fn next_ready(
        &self,
        ctx: &AuthContext,
        project_id: &str,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let mut stmt = conn
                .prepare("SELECT * FROM tickets WHERE project_id = ?1 AND status = 'ready' ORDER BY ticket_id")
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![project_id], row_to_ticket)
                .map_err(db_err)?;
            let ready = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            let mut available = Vec::new();
            for ticket in ready {
                let deps: Vec<String> = ticket["depends_on"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                let mut ok = true;
                for dep in deps {
                    let status: Option<String> = conn
                        .query_row(
                            "SELECT status FROM tickets WHERE project_id = ?1 AND ticket_id = ?2",
                            params![project_id, dep],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(db_err)?;
                    if status.as_deref() != Some("done") {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    available.push(ticket);
                }
            }
            Ok(Value::Array(available))
        })
    }

    pub fn standup(&self, ctx: &AuthContext, project_id: &str) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.ensure_project_active(project_id)?;
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            let project = self.project(conn, project_id)?;
            let round = project["round"].as_i64().unwrap_or(0);
            let count = |sql: &str| -> Result<i64, OrchestratorError> {
                conn.query_row(sql, params![project_id], |r| r.get(0))
                    .map_err(db_err)
            };
            let done = count("SELECT COUNT(*) FROM tickets WHERE project_id = ?1 AND status = 'done'")?;
            let ready = count("SELECT COUNT(*) FROM tickets WHERE project_id = ?1 AND status = 'ready'")?;
            let in_progress = count("SELECT COUNT(*) FROM tickets WHERE project_id = ?1 AND status = 'in_progress'")?;
            let in_review = count("SELECT COUNT(*) FROM tickets WHERE project_id = ?1 AND status = 'in_review'")?;
            let blocked = count("SELECT COUNT(*) FROM tickets WHERE project_id = ?1 AND status = 'blocked'")?;
            let backlog = count("SELECT COUNT(*) FROM tickets WHERE project_id = ?1 AND status = 'backlog'")?;
            let merged = count("SELECT COUNT(*) FROM prs WHERE project_id = ?1 AND status = 'merged'")?;
            let open_prs = count("SELECT COUNT(*) FROM prs WHERE project_id = ?1 AND status = 'open'")?;
            let summary = format!(
                "STANDUP round {round}: done={done} merged_prs={merged} ready={ready} in_progress={in_progress} in_review={in_review} open_prs={open_prs} blocked={blocked} backlog={backlog}"
            );
            let message_id = self.next_int(conn, "chat_messages", "message_id", project_id)?;
            let now = now_utc();
            conn.execute(
                "INSERT INTO chat_messages(project_id, message_id, sender, message, created_at) VALUES(?1, ?2, 'orchestrator', ?3, ?4)",
                params![project_id, message_id, summary, now],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "standup",
                Some(&message_id.to_string()),
                &json!({"round": round, "ready": ready, "merged": merged}),
            )?;
            Ok(json!({
                "project_id": project_id,
                "round": round,
                "message_id": message_id,
                "summary": summary,
                "done": done,
                "merged_prs": merged,
                "ready": ready,
                "in_progress": in_progress,
                "in_review": in_review,
                "open_prs": open_prs,
                "blocked": blocked,
                "backlog": backlog,
            }))
        })
    }

    pub fn list_workers(
        &self,
        ctx: &AuthContext,
        project_id: &str,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.db.with_conn(|conn| {
            self.project(conn, project_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT project_id, worker_id, agent_id, role, worktree_path, status, created_at \
                     FROM workers WHERE project_id = ?1 ORDER BY worker_id",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![project_id], |r| {
                    Ok(json!({
                        "project_id": r.get::<_, String>("project_id")?,
                        "worker_id": r.get::<_, String>("worker_id")?,
                        "agent_id": r.get::<_, String>("agent_id")?,
                        "role": r.get::<_, String>("role")?,
                        "worktree_path": r.get::<_, String>("worktree_path")?,
                        "status": r.get::<_, String>("status")?,
                        "created_at": r.get::<_, String>("created_at")?,
                    }))
                })
                .map_err(db_err)?;
            let workers = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            Ok(Value::Array(workers))
        })
    }

    // ----------------------------------------------------- loop / CI sync
    /// Advances the project loop: observes new SHAs from worker branches
    /// (invalidating old reviews) and runs/records pending CI.
    pub fn tick(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        timeout_secs: Option<u64>,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.ensure_project_active(project_id)?;
        let project = self.db.with_conn(|conn| self.project(conn, project_id))?;
        let raw_repo_path = project["repo_path"].as_str().unwrap_or("").to_string();
        let repo_path = self.effective_repo_path(project_id, &raw_repo_path);
        let ci_config = effective_ci_config(&project);
        let prs = self.db.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT * FROM prs WHERE project_id = ?1 AND status = 'open' ORDER BY pr_id",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![project_id], row_to_pr)
                .map_err(db_err)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)
        })?;
        let mut actions: Vec<Value> = Vec::new();
        let github_context = if project["github_repo"]
            .as_str()
            .unwrap_or("")
            .trim()
            .is_empty()
        {
            None
        } else {
            match self.project_github_context(project_id) {
                Ok(ctx) => ctx,
                Err(err) => {
                    actions.push(json!({
                        "action": "github_unavailable",
                        "error": err.message,
                    }));
                    None
                }
            }
        };
        for pr in prs {
            let pr_id = pr["pr_id"].as_str().unwrap_or("").to_string();
            let branch = pr["branch"].as_str().unwrap_or("").to_string();
            let base = pr["base_branch"].as_str().unwrap_or("main").to_string();
            let current_head = pr["head_sha"].as_str().unwrap_or("").to_string();
            let author = s(&pr, "author_agent_id");
            let resolved = match self.resolve_agent_branch(&repo_path, project_id, &branch, author)
            {
                Ok(value) => value,
                Err(err) => {
                    // Invalid/symlink/oversize bundle cannot crash the tick
                    // for other PRs; the PR stays without push/CI until a valid
                    // bundle is exported by the worker.
                    actions.push(json!({
                        "action": "bundle_invalid",
                        "pr_id": pr_id,
                        "error": err.message,
                    }));
                    continue;
                }
            };
            let mut checkout_path: Option<String> = None;
            let known_conflict = pr["merge_conflict"].as_bool().unwrap_or(false);
            if let Some((path, sha)) = resolved {
                checkout_path = Some(path.clone());
                let conflict = detect_merge_conflict(&path, &base, &sha);
                if sha != current_head || current_head == "pending" {
                    if pr["github_pr_number"].as_i64().unwrap_or(0) > 0 {
                        if let Some((repo, app)) = github_context.as_ref() {
                            match self.push_branch_to_github(
                                author,
                                app,
                                repo,
                                project_id,
                                &branch,
                                &base,
                                &raw_repo_path,
                            ) {
                                Ok(pushed) => actions.push(json!({
                                    "action": "github_push",
                                    "pr_id": pr_id,
                                    "head_sha": pushed["head_sha"],
                                })),
                                Err(err) => actions.push(json!({
                                    "action": "github_push_failed",
                                    "pr_id": pr_id,
                                    "error": err.message,
                                })),
                            }
                        }
                    }
                    let diff = git_diff(&path, &base, &sha);
                    let push =
                        self.push_observed(ctx, project_id, &pr_id, &sha, &diff, conflict)?;
                    actions.push(json!({
                        "action": "push_observed",
                        "pr_id": pr_id,
                        "head_sha": sha,
                        "invalidated_reviews": push["invalidated_reviews"],
                        "merge_conflict": conflict,
                    }));
                } else if conflict != known_conflict {
                    self.db.with_tx(|conn| {
                        Self::ensure_project_active_conn(conn, project_id)?;
                        conn.execute(
                            "UPDATE prs SET merge_conflict = ?1, updated_at = ?2 WHERE project_id = ?3 AND pr_id = ?4",
                            params![if conflict { 1i64 } else { 0i64 }, now_utc(), project_id, pr_id],
                        )
                        .map_err(db_err)?;
                        self.audit(
                            conn,
                            project_id,
                            &ctx.agent_id,
                            "merge_conflict_update",
                            Some(&pr_id),
                            &json!({"merge_conflict": conflict, "head_sha": sha}),
                        )?;
                        Ok(())
                    })?;
                    actions.push(json!({
                        "action": "merge_conflict_update",
                        "pr_id": pr_id,
                        "merge_conflict": conflict,
                        "head_sha": sha,
                    }));
                }
            }
            // Locates the most recent CI for the PR's current head_sha.
            let pr_now = self
                .db
                .with_conn(|conn| self.pr(conn, project_id, &pr_id))?;
            let head_sha = pr_now["head_sha"].as_str().unwrap_or("").to_string();
            let ci: Option<(String, String, String)> = self.db.with_conn(|conn| {
                conn.query_row(
                    "SELECT ci_id, status, head_sha FROM ci_runs WHERE project_id = ?1 AND pr_id = ?2 AND head_sha = ?3 ORDER BY started_at DESC, ci_id DESC LIMIT 1",
                    params![project_id, pr_id, head_sha],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(db_err)
            })?;
            if let Some((ci_id, status, ci_sha)) = ci {
                if status == "pending" {
                    // CI runs on a root-owned copy of the branch/head exported
                    // from the trusted cache; never in the agent worktree nor in
                    // the cache working tree (which may be on main).
                    let checkout_guard = match self.workspace_manager()? {
                        Some(wm) => match wm.export_branch_checkout(project_id, &branch, &ci_sha) {
                            Ok(path) => Some(CiCheckoutGuard::new(path)),
                            Err(err) => {
                                actions.push(json!({
                                    "action": "ci_checkout_failed",
                                    "pr_id": pr_id,
                                    "ci_id": ci_id,
                                    "error": err.0,
                                }));
                                continue;
                            }
                        },
                        None => None,
                    };
                    let path = match checkout_guard.as_ref() {
                        Some(guard) => guard.path_str(),
                        None => match checkout_path.clone() {
                            Some(path) => path,
                            None => {
                                actions.push(json!({
                                    "action": "ci_checkout_missing",
                                    "pr_id": pr_id,
                                    "ci_id": ci_id,
                                }));
                                continue;
                            }
                        },
                    };
                    let result = run_ci(&path, &ci_config, timeout_secs, None).map_err(|e| {
                        OrchestratorError::new("ci_error", format!("CI failure: {e}"), 500)
                    })?;
                    drop(checkout_guard);
                    let ci_status = result["status"].as_str().unwrap_or("fail").to_string();
                    let logs = result["logs"].as_str().unwrap_or("").to_string();
                    self.complete_ci(ctx, project_id, &ci_id, &ci_status, &logs)?;
                    actions.push(json!({
                        "action": "ci",
                        "pr_id": pr_id,
                        "ci_id": ci_id,
                        "status": ci_status,
                        "exit_code": result["exit_code"],
                        "timed_out": result["timed_out"],
                    }));
                }
            }
        }
        if project["auto_merge"].as_bool().unwrap_or(false) {
            match self.process_merge_queue_actions(ctx, project_id, 100) {
                Ok(queue_actions) => {
                    actions.extend(queue_actions);
                }
                Err(err) => {
                    actions.push(json!({
                        "action": "merge_queue_error",
                        "error": err.message,
                    }));
                }
            }
        }
        Ok(json!({
            "project_id": project_id,
            "open_prs": actions.iter().filter(|a| a["action"] == "ci" || a["action"] == "push_observed").count(),
            "actions": actions,
        }))
    }

    /// Merge gate + mandatory git integration in the canonical repo: state is only
    /// marked as merged/done after a successful git merge; on finalization
    /// failure the git merge is reverted.
    pub fn merge_pr_git(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        pr_id: &str,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.ensure_project_active(project_id)?;
        self.db
            .with_conn(|conn| self.project(conn, project_id).map(|_| ()))?;
        // Every path that executes a real merge (including the manual
        // merge-pr command) serializes on the same per-project merge queue lock.
        let _queue_lock = MergeQueueFileLock::acquire(&self.merge_queue_lock_path(project_id))?;
        self.merge_pr_git_locked(ctx, project_id, pr_id)
    }

    fn merge_pr_git_locked(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        pr_id: &str,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.ensure_project_active(project_id)?;
        let project = self.db.with_conn(|conn| self.project(conn, project_id))?;
        let raw_repo_path = project["repo_path"].as_str().unwrap_or("").to_string();
        let repo_path = self.effective_repo_path(project_id, &raw_repo_path);
        let pr = self.db.with_conn(|conn| self.pr(conn, project_id, pr_id))?;
        let branch = pr["branch"].as_str().unwrap_or("").to_string();
        let base = pr["base_branch"].as_str().unwrap_or("main").to_string();

        // Validates the gate without mutating state before touching git.
        self.db
            .with_conn(|conn| self.check_merge_gate(conn, project_id, pr_id).map(|_| ()))?;

        let (source, sha) = self
            .resolve_agent_branch(&repo_path, project_id, &branch, s(&pr, "author_agent_id"))?
            .ok_or_else(|| {
                OrchestratorError::new(
                    "branch_not_found",
                    format!("branch {branch} not found for merge"),
                    404,
                )
            })?;
        if sha != pr["head_sha"].as_str().unwrap_or("") {
            return Err(OrchestratorError::new(
                "head_mismatch",
                format!(
                    "branch {branch} advanced after the last observed push; run tick and wait for CI/review of the new head"
                ),
                409,
            ));
        }
        if detect_merge_conflict(&source, &base, &sha) {
            // Updates the flag so the merge gate reports the conflict.
            let _ = self.db.with_tx(|conn| {
                Self::ensure_project_active_conn(conn, project_id)?;
                conn.execute(
                    "UPDATE prs SET merge_conflict = 1, updated_at = ?1 WHERE project_id = ?2 AND pr_id = ?3",
                    params![now_utc(), project_id, pr_id],
                )
                .map_err(db_err)?;
                Ok(())
            });
            return Err(OrchestratorError::new(
                "merge_conflict",
                "PR has a conflict with main; rebase/re-review required",
                409,
            ));
        }
        // A project with github_repo merges via the GitHub API (with
        // expected_head_sha) and syncs the cache with the remote base afterwards.
        if let Some((repo, app)) = self.project_github_context(project_id)? {
            let number = pr["github_pr_number"]
                .as_i64()
                .filter(|n| *n > 0)
                .ok_or_else(|| {
                    OrchestratorError::new(
                        "github_pr_not_linked",
                        "local PR without github_pr_number; run github-sync-pr before merge",
                        409,
                    )
                })?;
            // Publishes the current branch before merging (idempotent) and checks
            // that the remote head is exactly the reviewed head.
            self.push_branch_to_github(
                s(&pr, "author_agent_id"),
                &app,
                &repo,
                project_id,
                &branch,
                &base,
                &raw_repo_path,
            )?;
            let remote = app.get_pr(&repo, number as u64).map_err(github_api_err)?;
            let remote_head = remote
                .get("head")
                .and_then(|h| h.get("sha"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if remote_head != sha {
                return Err(OrchestratorError::new(
                    "github_head_mismatch",
                    format!(
                        "remote head of PR #{number} ({remote_head}) differs from reviewed head ({sha}); run github-sync-pr"
                    ),
                    409,
                ));
            }
            // Post-crash recovery: if the remote merge was already applied on the
            // same head, do not call the merge API again; just sync
            // the local state.
            let already_merged = remote.get("merged").and_then(Value::as_bool) == Some(true);
            let merge_res = if already_merged {
                json!({
                    "sha": remote
                        .get("merge_commit_sha")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    "already_merged": true,
                })
            } else {
                let commit_title = format!(
                    "Merge PR #{number}: {}",
                    pr["title"].as_str().unwrap_or(&branch)
                );
                app.merge_pr(&repo, number as u64, &sha, Some(&commit_title))
                    .map_err(github_api_err)?
            };
            let mut result = self.merge_pr_locked(ctx, project_id, pr_id)?;
            let base_sync = match self.pull_base_from_github(&app, &repo, project_id, &base) {
                Ok(value) => value,
                Err(err) => {
                    let _ = self.db.with_tx(|conn| {
                        Self::ensure_project_active_conn(conn, project_id)?;
                        self.audit(
                            conn,
                            project_id,
                            &ctx.agent_id,
                            "github_base_sync_failed",
                            Some(pr_id),
                            &json!({"error": err.message, "base": base}),
                        )?;
                        Ok(())
                    });
                    json!({"status": "failed", "error": err.message})
                }
            };
            if let Some(map) = result.as_object_mut() {
                map.insert("git_merged".into(), json!(false));
                map.insert("github_merged".into(), json!(true));
                map.insert(
                    "merge_commit".into(),
                    merge_res.get("sha").cloned().unwrap_or(Value::Null),
                );
                map.insert("github_pr_number".into(), json!(number));
                map.insert("base_sync".into(), base_sync);
            }
            return Ok(result);
        }

        // The local merge only happens in the resolved trusted repo (cache or
        // fixture without workspace); the branch was already imported via bundle.
        let repo_path = source;
        if !(Path::new(&repo_path).join(".git").exists()
            || Path::new(&repo_path).join("HEAD").exists())
        {
            return Err(OrchestratorError::new(
                "git_unavailable",
                "merge requires a canonical git repo; use --no-git only to simulate state",
                409,
            ));
        }

        let mut git_detail = String::new();
        let before_merge = git_output(&repo_path, &["rev-parse", "HEAD"]);
        if before_merge.is_empty() {
            return Err(OrchestratorError::new(
                "git_merge_failed",
                "canonical repository without HEAD for merge",
                409,
            ));
        }
        let (ok, out) = git_run(
            &repo_path,
            &[
                "-c",
                "user.name=OpenCode Orchestrator",
                "-c",
                "user.email=orchestrator@localhost",
                "merge",
                "--no-ff",
                "--no-edit",
                &branch,
            ],
        );
        git_detail.push_str(&out);
        if !ok {
            let _ = git_run(&repo_path, &["merge", "--abort"]);
            return Err(OrchestratorError::new(
                "git_merge_failed",
                format!("git merge failed for {branch}: {out}"),
                409,
            ));
        }
        let merge_sha = git_output(&repo_path, &["rev-parse", "HEAD"]);
        let mut result = match self.merge_pr_locked(ctx, project_id, pr_id) {
            Ok(result) => result,
            Err(err) => {
                // Database state was not marked as merged; undoes the git
                // merge to keep repo and database consistent.
                let (reset_ok, reset_out) =
                    git_run(&repo_path, &["reset", "--hard", &before_merge]);
                if !reset_ok {
                    return Err(OrchestratorError::new(
                        "internal_error",
                        format!("{}; git rollback also failed: {reset_out}", err.message),
                        500,
                    ));
                }
                return Err(err);
            }
        };
        if let Some(map) = result.as_object_mut() {
            map.insert("git_merged".into(), json!(true));
            map.insert("merge_commit".into(), json!(merge_sha));
            map.insert(
                "git_detail".into(),
                json!(git_detail.chars().take(4000).collect::<String>()),
            );
        }
        Ok(result)
    }

    // ------------------------------------------------------ GitHub App sync
    /// Syncs an open local PR with GitHub: ensures the branch in cache,
    /// publishes to the remote, opens/updates the PR and updates local head_sha (with
    /// invalidation of reviews/approvals) if the branch has advanced.
    pub fn github_sync_pr(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        pr_id: &str,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.ensure_project_active(project_id)?;
        let (pr, ticket) = self.db.with_conn(|conn| {
            let pr = self.pr(conn, project_id, pr_id)?;
            if pr["status"].as_str() != Some("open") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "PR is not open",
                    400,
                ));
            }
            let ticket = self.ticket(conn, project_id, pr["ticket_id"].as_str().unwrap_or(""))?;
            Ok((pr, ticket))
        })?;
        let github = self.project_github_context(project_id)?.ok_or_else(|| {
            OrchestratorError::new(
                "validation_error",
                "project without github_repo configured",
                400,
            )
        })?;
        let (repo, app) = (&github.0, &github.1);
        let project = self.db.with_conn(|conn| self.project(conn, project_id))?;
        let raw_repo_path = project["repo_path"].as_str().unwrap_or("").to_string();
        let branch = pr["branch"].as_str().unwrap_or("").to_string();
        let base = pr["base_branch"].as_str().unwrap_or("main").to_string();
        let ticket_id = pr["ticket_id"].as_str().unwrap_or("").to_string();
        let title = {
            let own = pr["title"].as_str().unwrap_or("").trim().to_string();
            if own.is_empty() {
                ticket["title"].as_str().unwrap_or(&branch).to_string()
            } else {
                own
            }
        };
        let description = pr["description"].as_str().unwrap_or("").to_string();
        let previous_head = pr["head_sha"].as_str().unwrap_or("").to_string();

        let pushed = self.push_branch_to_github(
            s(&pr, "author_agent_id"),
            app,
            repo,
            project_id,
            &branch,
            &base,
            &raw_repo_path,
        )?;
        let head_sha = pushed["head_sha"].as_str().unwrap_or("").to_string();
        let (diff, conflict) = self.cache_diff_state(project_id, &base, &head_sha);
        let mut state_sync = Value::Null;
        let mut ci_id: Option<String> = None;
        if head_sha != previous_head || previous_head == "pending" {
            let observed =
                self.push_observed(ctx, project_id, pr_id, &head_sha, &diff, conflict)?;
            ci_id = observed["ci_id"].as_str().map(|v| v.to_string());
            state_sync = observed;
        }
        let body = github_pr_body(&description, &ticket_id, &head_sha);
        let gh_pr = app
            .create_or_update_pr(repo, &branch, &base, &title, &body)
            .map_err(github_api_err)?;
        let number = gh_pr
            .get("number")
            .and_then(Value::as_i64)
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                OrchestratorError::new("github_error", "GitHub response without PR number", 502)
            })?;
        let url = gh_pr
            .get("html_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let now = now_utc();
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            ensure_link_repo(&self.project(conn, project_id)?, repo)?;
            conn.execute(
                "UPDATE prs SET github_pr_number = ?1, github_pr_url = ?2, updated_at = ?3 \
                 WHERE project_id = ?4 AND pr_id = ?5",
                params![number, url, now, project_id, pr_id],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "github_sync_pr",
                Some(pr_id),
                &json!({
                    "head_sha": head_sha,
                    "previous_head_sha": previous_head,
                    "github_pr_number": number,
                    "github_pr_url": url,
                }),
            )?;
            Ok(())
        })?;
        let mut github_check = Value::Null;
        if let Some(ci_id) = ci_id.as_deref() {
            github_check = self.github_ci_check(project_id, ci_id, None, Some(&github));
        }
        Ok(json!({
            "project_id": project_id,
            "pr_id": pr_id,
            "branch": branch,
            "head_sha": head_sha,
            "github_pr_number": number,
            "github_pr_url": url,
            "pushed": pushed,
            "state_sync": state_sync,
            "github_check": github_check,
        }))
    }

    /// Pulls the PR state from GitHub (remote head) into the control plane. If the
    /// remote head changed, updates the branch in cache and applies `push_observed`
    /// (invalidates reviews/approvals and schedules CI for the new head).
    pub fn github_pull_pr_state(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        pr_id: &str,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        self.ensure_project_active(project_id)?;
        let pr = self.db.with_conn(|conn| {
            let pr = self.pr(conn, project_id, pr_id)?;
            if pr["status"].as_str() != Some("open") {
                return Err(OrchestratorError::new(
                    "invalid_state",
                    "PR is not open",
                    400,
                ));
            }
            Ok(pr)
        })?;
        let github = self.project_github_context(project_id)?.ok_or_else(|| {
            OrchestratorError::new(
                "validation_error",
                "project without github_repo configured",
                400,
            )
        })?;
        let (repo, app) = (&github.0, &github.1);
        let branch = pr["branch"].as_str().unwrap_or("").to_string();
        let base = pr["base_branch"].as_str().unwrap_or("main").to_string();
        let local_head = pr["head_sha"].as_str().unwrap_or("").to_string();
        let number = match pr["github_pr_number"].as_i64().filter(|n| *n > 0) {
            Some(n) => n,
            None => app
                .find_open_pr(repo, &branch, &base)
                .map_err(github_api_err)?
                .and_then(|item| item.get("number").and_then(Value::as_i64))
                .ok_or_else(|| {
                    OrchestratorError::new(
                        "github_pr_not_linked",
                        "local PR without github_pr_number and without a corresponding open PR on GitHub; run github-sync-pr",
                        409,
                    )
                })?,
        };
        let remote = app.get_pr(repo, number as u64).map_err(github_api_err)?;
        let remote_head = remote
            .get("head")
            .and_then(|h| h.get("sha"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if remote_head.is_empty() {
            return Err(OrchestratorError::new(
                "github_error",
                "remote PR without head.sha",
                502,
            ));
        }
        let url = remote
            .get("html_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let now = now_utc();
        if remote_head == local_head {
            self.db.with_tx(|conn| {
                Self::ensure_project_active_conn(conn, project_id)?;
                ensure_link_repo(&self.project(conn, project_id)?, repo)?;
                conn.execute(
                    "UPDATE prs SET github_pr_number = ?1, github_pr_url = ?2, updated_at = ?3 \
                     WHERE project_id = ?4 AND pr_id = ?5",
                    params![number, url, now, project_id, pr_id],
                )
                .map_err(db_err)?;
                Ok(())
            })?;
            return Ok(json!({
                "project_id": project_id,
                "pr_id": pr_id,
                "action": "unchanged",
                "head_sha": local_head,
                "github_pr_number": number,
                "github_pr_url": url,
            }));
        }
        let fetched_sha = self.fetch_branch_from_github(app, repo, project_id, &branch, &base)?;
        let (diff, conflict) = self.cache_diff_state(project_id, &base, &remote_head);
        let observed = self.push_observed(ctx, project_id, pr_id, &remote_head, &diff, conflict)?;
        self.db.with_tx(|conn| {
            Self::ensure_project_active_conn(conn, project_id)?;
            ensure_link_repo(&self.project(conn, project_id)?, repo)?;
            conn.execute(
                "UPDATE prs SET github_pr_number = ?1, github_pr_url = ?2, updated_at = ?3 \
                 WHERE project_id = ?4 AND pr_id = ?5",
                params![number, url, now, project_id, pr_id],
            )
            .map_err(db_err)?;
            self.audit(
                conn,
                project_id,
                &ctx.agent_id,
                "github_pull_pr_state",
                Some(pr_id),
                &json!({
                    "github_pr_number": number,
                    "local_head_sha": local_head,
                    "remote_head_sha": remote_head,
                    "fetched_sha": fetched_sha,
                }),
            )?;
            Ok(())
        })?;
        Ok(json!({
            "project_id": project_id,
            "pr_id": pr_id,
            "action": "push_observed",
            "head_sha": remote_head,
            "fetched_sha": fetched_sha,
            "invalidated_reviews": observed["invalidated_reviews"],
            "invalidated_approvals": observed["invalidated_approvals"],
            "ci_id": observed["ci_id"],
            "github_pr_number": number,
            "github_pr_url": url,
        }))
    }

    /// Reads the PR remote state (data, reviews and check-runs) via GitHub App.
    pub fn github_pr_status(
        &self,
        ctx: &AuthContext,
        project_id: &str,
        pr_id: &str,
    ) -> Result<Value, OrchestratorError> {
        self.require_admin(ctx)?;
        let pr = self.db.with_conn(|conn| self.pr(conn, project_id, pr_id))?;
        let github = self.project_github_context(project_id)?.ok_or_else(|| {
            OrchestratorError::new(
                "validation_error",
                "project without github_repo configured",
                400,
            )
        })?;
        let (repo, app) = (&github.0, &github.1);
        let number = pr["github_pr_number"]
            .as_i64()
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                OrchestratorError::new(
                    "github_pr_not_linked",
                    "local PR without github_pr_number; run github-sync-pr",
                    409,
                )
            })?;
        let remote = app.get_pr(repo, number as u64).map_err(github_api_err)?;
        let head_sha = remote
            .get("head")
            .and_then(|h| h.get("sha"))
            .and_then(Value::as_str)
            .map(|v| v.to_string())
            .filter(|v| is_hex_sha(v))
            .or_else(|| {
                pr["head_sha"]
                    .as_str()
                    .filter(|v| is_hex_sha(v))
                    .map(|v| v.to_string())
            });
        let reviews = app
            .list_reviews(repo, number as u64)
            .map_err(github_api_err)?;
        let check_runs = match head_sha.as_deref() {
            Some(sha) => app.list_check_runs(repo, sha).map_err(github_api_err)?,
            None => json!({"total_count": 0, "check_runs": []}),
        };
        Ok(json!({
            "project_id": project_id,
            "pr_id": pr_id,
            "github_pr_number": number,
            "pr": remote,
            "reviews": reviews,
            "check_runs": check_runs,
        }))
    }

    /// Tools whose handlers require the operator/admin role. The static role
    /// check must run before profile permission evaluation so restricted
    /// profiles still report the fatal `forbidden` auth error rather than the
    /// non-fatal `profile_forbidden` tool error.
    fn tool_requires_admin(name: &str) -> bool {
        matches!(
            name,
            "register_profile"
                | "list_profiles"
                | "get_profile"
                | "approve_profile"
                | "select_project_profile"
                | "archive_profile"
                | "request_review"
                | "list_agent_runs"
                | "request_approval"
                | "request_validation"
                | "record_decision"
                | "enqueue_merge"
                | "process_merge_queue"
        )
    }

    /// Tools that only read project data and remain available on archived
    /// projects. Every other project-scoped tool requires the project to be
    /// active (checked before dispatch).
    fn tool_is_read_only(name: &str) -> bool {
        matches!(
            name,
            "list_projects"
                | "get_project"
                | "get_tickets"
                | "read_chat"
                | "get_pr_diff"
                | "wait_for_ci"
                | "list_prs"
                | "list_approvals"
                | "list_validations"
                | "list_review_tasks"
                | "list_merge_queue"
                | "list_artifacts"
                | "read_artifact"
                | "list_decisions"
                | "list_profiles"
                | "get_profile"
                | "list_agent_runs"
                | "list_files"
                | "read_file"
                | "search_code"
        )
    }

    // ------------------------------------------------------------ MCP entry
    pub fn call_tool(
        &self,
        ctx: &AuthContext,
        name: &str,
        arguments: &Value,
    ) -> Result<Value, OrchestratorError> {
        if !Self::role_allows_tool(&ctx.role, name) {
            return Err(OrchestratorError::new(
                "forbidden",
                format!("tool {name} not allowed for role {}", ctx.role),
                403,
            ));
        }
        if Self::tool_requires_admin(name) && !ctx.is_admin() {
            return Err(OrchestratorError::new(
                "forbidden",
                format!("tool {name} is exclusive to operator/admin"),
                403,
            ));
        }
        if !Self::role_exclusive_tool_allows(&ctx.role, name) {
            return Err(OrchestratorError::new(
                "forbidden",
                format!("tool {name} not allowed for role {}", ctx.role),
                403,
            ));
        }
        self.enforce_profile_permissions(ctx, name, arguments)?;
        self.check(name, arguments)?;
        if !Self::tool_is_read_only(name)
            && !matches!(
                name,
                "register_project" | "update_project" | "archive_project"
            )
        {
            if let Some(project_id) = arguments.get("project_id").and_then(Value::as_str) {
                if !project_id.is_empty() {
                    self.require_project(ctx, project_id)?;
                    self.ensure_project_active(project_id)?;
                }
            }
        }
        match name {
            "register_project" => self.register_project(arguments, ctx),
            "list_projects" => self.list_projects(arguments, ctx),
            "get_project" => self.get_project(arguments, ctx),
            "update_project" => self.update_project(arguments, ctx),
            "archive_project" => self.archive_project(arguments, ctx),
            "register_profile" => self.register_profile(arguments, ctx),
            "list_profiles" => self.list_profiles(arguments, ctx),
            "get_profile" => self.get_profile(arguments, ctx),
            "approve_profile" => self.approve_profile(arguments, ctx),
            "select_project_profile" => self.select_project_profile(arguments, ctx),
            "archive_profile" => self.archive_profile(arguments, ctx),
            "create_ticket" => self.create_ticket(arguments, ctx),
            "get_tickets" => self.get_tickets(arguments, ctx),
            "update_ticket" => self.update_ticket(arguments, ctx),
            "update_ticket_status" => self.update_ticket_status(arguments, ctx),
            "read_chat" => self.read_chat(arguments, ctx),
            "post_chat" => self.post_chat(arguments, ctx),
            "open_pr" => self.open_pr(arguments, ctx),
            "list_prs" => self.list_prs(arguments, ctx),
            "get_pr_diff" => self.get_pr_diff(arguments, ctx),
            "wait_for_ci" => self.wait_for_ci(arguments, ctx),
            "review_pr" => self.review_pr(arguments, ctx),
            "log_private_note" => self.log_private_note(arguments, ctx),
            "claim_ticket" => self.claim_ticket(arguments, ctx),
            "renew_lease" => self.renew_lease(arguments, ctx),
            "release_lease" => self.release_lease(arguments, ctx),
            "list_agent_runs" => self.list_agent_runs(arguments, ctx),
            "request_approval" => self.request_approval(arguments, ctx),
            "list_approvals" => self.list_approvals(arguments, ctx),
            "decide_approval" => self.decide_approval(arguments, ctx),
            "request_validation" => self.request_validation(arguments, ctx),
            "claim_validation" => self.claim_validation(arguments, ctx),
            "record_validation" => self.record_validation(arguments, ctx),
            "list_validations" => self.list_validations(arguments, ctx),
            "register_artifact" => self.register_artifact(arguments, ctx),
            "list_artifacts" => self.list_artifacts(arguments, ctx),
            "read_artifact" => self.read_artifact(arguments, ctx),
            "record_decision" => self.record_decision(arguments, ctx),
            "list_decisions" => self.list_decisions(arguments, ctx),
            "select_model" => self.select_model(arguments, ctx),
            "request_review" => self.request_review(arguments, ctx),
            "claim_review" => self.claim_review(arguments, ctx),
            "release_review" => self.release_review(arguments, ctx),
            "list_review_tasks" => self.list_review_tasks(arguments, ctx),
            "enqueue_merge" => self.enqueue_merge(arguments, ctx),
            "list_merge_queue" => self.list_merge_queue(arguments, ctx),
            "process_merge_queue" => self.process_merge_queue(arguments, ctx),
            "list_files" => self.pm_list_files(arguments, ctx),
            "read_file" => self.pm_read_file(arguments, ctx),
            "search_code" => self.pm_search_code(arguments, ctx),
            _ => Err(OrchestratorError::new(
                "unknown_tool",
                format!("tool not allowed for agents: {name}"),
                404,
            )),
        }
    }
}

#[cfg(test)]
mod profile_helper_tests {
    use super::*;

    #[test]
    fn effective_ci_config_uses_legacy_only_without_selected_profile() {
        let legacy = json!({
            "ci_config": {"cmd": "legacy-ci"},
            "profile_id": "core",
            "effective_profile": {"commands": {}},
        });
        assert_eq!(effective_ci_config(&legacy), json!({}));

        let selected = json!({
            "ci_config": {"cmd": "legacy-ci"},
            "profile_id": "custom",
            "effective_profile": {"commands": {"ci": ["profile-ci", "--flag"]}},
        });
        assert_eq!(
            effective_ci_config(&selected),
            json!({"cmd": ["profile-ci", "--flag"]})
        );

        let no_profile = json!({
            "ci_config": {"cmd": "legacy-ci"},
            "profile_id": "",
            "effective_profile": builtin_core_profile(),
        });
        assert_eq!(
            effective_ci_config(&no_profile),
            json!({"cmd": "legacy-ci"})
        );
    }

    #[test]
    fn effective_validation_config_prefers_selected_snapshot() {
        let legacy = json!({
            "validation_config": {"phases": [{"name": "legacy", "kind": "build", "cmd": "true"}]},
            "profile_id": "custom",
            "effective_profile": {"validation": {"required": false, "phases": []}},
        });
        assert_eq!(
            effective_validation_config(&legacy),
            json!({"required": false, "phases": []})
        );

        let no_profile = json!({
            "validation_config": {"phases": [{"name": "legacy", "kind": "build", "cmd": "true"}]},
            "profile_id": "",
            "effective_profile": builtin_core_profile(),
        });
        assert_eq!(
            effective_validation_config(&no_profile)["phases"][0]["name"],
            "legacy"
        );
    }

    #[test]
    fn effective_smoke_config_is_authoritative_when_profile_selected() {
        let selected_with_smoke = json!({
            "smoke_test_cmd": "legacy-smoke",
            "profile_id": "custom",
            "effective_profile": {"commands": {"smoke": ["smoke", "--fast"]}},
        });
        assert_eq!(
            effective_smoke_config(&selected_with_smoke),
            json!({"cmd": ["smoke", "--fast"]})
        );

        let selected_without_smoke = json!({
            "smoke_test_cmd": "legacy-smoke",
            "profile_id": "custom",
            "effective_profile": {"commands": {}},
        });
        assert_eq!(effective_smoke_config(&selected_without_smoke), json!({}));

        let legacy = json!({
            "smoke_test_cmd": "legacy-smoke",
            "profile_id": "",
            "effective_profile": builtin_core_profile(),
        });
        assert_eq!(
            effective_smoke_config(&legacy),
            json!({"cmd": "legacy-smoke"})
        );

        let empty_legacy = json!({
            "smoke_test_cmd": "",
            "profile_id": "",
            "effective_profile": builtin_core_profile(),
        });
        assert_eq!(effective_smoke_config(&empty_legacy), json!({}));
    }
}

#[cfg(test)]
mod merge_lease_tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn merge_lease_guard_renews_only_owner_entry() {
        let tmp = std::env::temp_dir().join(format!(
            "orch-merge-lease-{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("lease.db");
        let path_str = path.to_string_lossy().to_string();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE merge_queue (project_id TEXT NOT NULL, queue_id INTEGER NOT NULL,                  started_at TEXT, status TEXT NOT NULL, claim_token TEXT NOT NULL DEFAULT '',                  PRIMARY KEY(project_id, queue_id));                 INSERT INTO merge_queue(project_id, queue_id, started_at, status, claim_token)                  VALUES('p', 1, '2000-01-01T00:00:00Z', 'processing', 'owner');                 INSERT INTO merge_queue(project_id, queue_id, started_at, status, claim_token)                  VALUES('p', 2, '2000-01-01T00:00:00Z', 'processing', 'other');",
            )
            .unwrap();
        }
        {
            let _guard = MergeLeaseGuard::start_with_interval(
                path_str.clone(),
                "p".to_string(),
                1,
                "owner".to_string(),
                Duration::from_millis(20),
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let conn = Connection::open(&path).unwrap();
                let started: String = conn
                    .query_row(
                        "SELECT started_at FROM merge_queue WHERE project_id = 'p' AND queue_id = 1",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                if started != "2000-01-01T00:00:00Z" {
                    break;
                }
                assert!(Instant::now() < deadline, "lease not renewed");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let conn = Connection::open(&path).unwrap();
        let other: String = conn
            .query_row(
                "SELECT started_at FROM merge_queue WHERE project_id = 'p' AND queue_id = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(other, "2000-01-01T00:00:00Z");
        drop(conn);
        let _ = fs::remove_dir_all(&tmp);
    }
}
