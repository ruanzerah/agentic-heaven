use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::db::db_err;
use crate::errors::OrchestratorError;
use crate::util::{dumps, now_utc, random_hex, token_hash};

use super::OrchestratorService;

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

/// Roles that act as the human operator surface (Console): the legacy fixed
/// project `owner` and the workspace-level `workspace_operator`. Both share
/// operator semantics across chat, ticket promotion and artifact reads.
pub(super) fn is_operator_role(role: &str) -> bool {
    matches!(role, "owner" | "workspace_operator")
}

impl OrchestratorService {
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
}
