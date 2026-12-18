use rusqlite::Connection;
use std::path::Path;

use crate::errors::OrchestratorError;

const SCHEMA: &str = include_str!("schema.sql");

pub fn db_err(err: rusqlite::Error) -> OrchestratorError {
    OrchestratorError::new("internal_error", format!("erro de banco: {err}"), 500)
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
                        format!("nao consegui criar diretorio do banco: {e}"),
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
        Ok(())
    }

    /// Executa `f` com uma conexao de leitura/escrita e devolve o resultado.
    pub fn with_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, OrchestratorError>,
    ) -> Result<T, OrchestratorError> {
        let conn = self.connect()?;
        f(&conn)
    }

    /// Transacao serializada (`BEGIN IMMEDIATE`), com rollback em erro.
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
