use rusqlite::Connection;
use std::path::Path;

use crate::errors::OrchestratorError;

const SCHEMA: &str = include_str!("schema.sql");

pub fn db_err(err: rusqlite::Error) -> OrchestratorError {
    OrchestratorError::new("internal_error", format!("database error: {err}"), 500)
}

fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    column: &str,
    ddl: &str,
) -> Result<(), OrchestratorError> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(db_err)?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(db_err)?;
    let mut exists = false;
    for name in rows {
        if name.map_err(db_err)? == column {
            exists = true;
            break;
        }
    }
    drop(stmt);
    if !exists {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {ddl}"))
            .map_err(db_err)?;
    }
    Ok(())
}

pub struct Database {
    pub path: String,
}

impl Database {
    pub fn new(path: &str) -> Result<Self, OrchestratorError> {
        if let Some(parent) = Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    OrchestratorError::new(
                        "internal_error",
                        format!("could not create database directory: {e}"),
                        500,
                    )
                })?;
            }
        }
        let db = Self {
            path: path.to_string(),
        };
        db.migrate()?;
        Ok(db)
    }

    pub fn connect(&self) -> Result<Connection, OrchestratorError> {
        let conn = Connection::open(&self.path).map_err(db_err)?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL; PRAGMA busy_timeout = 30000;",
        )
        .map_err(db_err)?;
        Ok(conn)
    }

    pub fn migrate(&self) -> Result<(), OrchestratorError> {
        let conn = self.connect()?;
        conn.execute_batch(SCHEMA).map_err(db_err)?;
        // Databases created in earlier phases receive the new GitHub state
        // columns without losing data (CREATE TABLE IF NOT EXISTS does not
        // alter existing tables).
        add_column_if_missing(&conn, "prs", "title", "TEXT NOT NULL DEFAULT ''")?;
        add_column_if_missing(&conn, "prs", "description", "TEXT NOT NULL DEFAULT ''")?;
        add_column_if_missing(&conn, "prs", "github_pr_number", "INTEGER")?;
        add_column_if_missing(&conn, "prs", "github_pr_url", "TEXT")?;
        add_column_if_missing(&conn, "ci_runs", "github_check_run_id", "INTEGER")?;
        add_column_if_missing(
            &conn,
            "projects",
            "model_policy_json",
            "TEXT NOT NULL DEFAULT '{}'",
        )?;
        add_column_if_missing(
            &conn,
            "projects",
            "validation_config_json",
            "TEXT NOT NULL DEFAULT '{}'",
        )?;
        add_column_if_missing(
            &conn,
            "projects",
            "auto_merge",
            "INTEGER NOT NULL DEFAULT 0 CHECK (auto_merge IN (0,1))",
        )?;
        add_column_if_missing(&conn, "projects", "profile_id", "TEXT NOT NULL DEFAULT ''")?;
        add_column_if_missing(
            &conn,
            "projects",
            "profile_version",
            "INTEGER NOT NULL DEFAULT 0 CHECK (profile_version >= 0)",
        )?;
        add_column_if_missing(
            &conn,
            "projects",
            "profile_json",
            "TEXT NOT NULL DEFAULT ''",
        )?;
        add_column_if_missing(&conn, "projects", "stack_json", "TEXT NOT NULL DEFAULT ''")?;
        add_column_if_missing(
            &conn,
            "validations",
            "claimed_by",
            "TEXT NOT NULL DEFAULT ''",
        )?;
        add_column_if_missing(&conn, "validations", "claimed_at", "TEXT")?;
        add_column_if_missing(
            &conn,
            "merge_queue",
            "claim_token",
            "TEXT NOT NULL DEFAULT ''",
        )?;
        add_column_if_missing(
            &conn,
            "mutation_requests",
            "args_hash",
            "TEXT NOT NULL DEFAULT ''",
        )?;
        add_column_if_missing(
            &conn,
            "external_effects",
            "generation",
            "INTEGER NOT NULL DEFAULT 1 CHECK (generation >= 1)",
        )?;
        Ok(())
    }

    /// Runs `f` with a read/write connection and returns the result.
    pub fn with_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, OrchestratorError>,
    ) -> Result<T, OrchestratorError> {
        let conn = self.connect()?;
        f(&conn)
    }

    /// Serialized transaction (`BEGIN IMMEDIATE`), with rollback on error.
    pub fn with_tx<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, OrchestratorError>,
    ) -> Result<T, OrchestratorError> {
        let conn = self.connect()?;
        conn.execute_batch("BEGIN IMMEDIATE").map_err(db_err)?;
        match f(&conn) {
            Ok(value) => {
                conn.execute_batch("COMMIT").map_err(db_err)?;
                Ok(value)
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }
}
