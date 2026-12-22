//! Backup and restore helpers for the orchestrator SQLite database.
//!
//! Backups are created with SQLite's online-safe `VACUUM INTO`, which produces
//! a standalone, consistent database file without stopping the service. Each
//! backup has an adjacent `<backup>.manifest.json` containing sizes, hashes,
//! schema hash and table row counts so operators can verify the file before a
//! restore.

use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::db::Database;
use crate::errors::OrchestratorError;
use crate::util::{dumps, now_utc, random_hex, sha256_hex};

const BUSY_TIMEOUT_MS: u64 = 30_000;
const LOCK_TIMEOUT_MS: u64 = 250;

fn backup_err(message: impl Into<String>) -> OrchestratorError {
    OrchestratorError::new("internal_error", message, 500)
}

fn validation_err(message: impl Into<String>) -> OrchestratorError {
    OrchestratorError::new("validation_error", message, 400)
}

fn conflict_err(message: impl Into<String>) -> OrchestratorError {
    OrchestratorError::new("conflict", message, 409)
}

fn invalid_state_err(message: impl Into<String>) -> OrchestratorError {
    OrchestratorError::new("invalid_state", message, 409)
}

fn manifest_path(file: &str) -> PathBuf {
    PathBuf::from(format!("{file}.manifest.json"))
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn is_internal_table(name: &str) -> bool {
    name.starts_with("sqlite_")
        || name.starts_with('_')
        || name == "schema_migrations"
        || name == "migrations"
}

fn list_user_tables(conn: &Connection) -> Result<Vec<String>, OrchestratorError> {
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .map_err(|e| backup_err(format!("could not inspect schema: {e}")))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| backup_err(format!("could not list tables: {e}")))?;
    let mut tables = Vec::new();
    for row in rows {
        let name = row.map_err(|e| backup_err(format!("could not read table name: {e}")))?;
        if !is_internal_table(&name) {
            tables.push(name);
        }
    }
    Ok(tables)
}

fn table_counts(conn: &Connection) -> Result<BTreeMap<String, i64>, OrchestratorError> {
    let tables = list_user_tables(conn)?;
    let mut counts = BTreeMap::new();
    for table in tables {
        let sql = format!("SELECT COUNT(*) FROM {}", quote_ident(&table));
        let count: i64 = conn
            .query_row(&sql, [], |row| row.get(0))
            .map_err(|e| backup_err(format!("could not count rows in {table}: {e}")))?;
        counts.insert(table, count);
    }
    Ok(counts)
}

fn schema_hash(conn: &Connection) -> Result<String, OrchestratorError> {
    let mut stmt = conn
        .prepare("SELECT sql FROM sqlite_master WHERE sql IS NOT NULL")
        .map_err(|e| backup_err(format!("could not read schema: {e}")))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| backup_err(format!("could not read schema sql: {e}")))?;
    let mut statements = Vec::new();
    for row in rows {
        statements.push(row.map_err(|e| backup_err(format!("could not read schema row: {e}")))?);
    }
    statements.sort();
    Ok(sha256_hex(&statements.join("\n")))
}

fn integrity_check(conn: &Connection) -> Result<String, OrchestratorError> {
    let mut stmt = conn
        .prepare("PRAGMA integrity_check")
        .map_err(|e| backup_err(format!("could not run integrity_check: {e}")))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| backup_err(format!("could not read integrity_check: {e}")))?;
    let mut messages = Vec::new();
    for row in rows {
        messages.push(row.map_err(|e| backup_err(format!("could not read integrity row: {e}")))?);
    }
    if messages.is_empty() {
        Ok("ok".to_string())
    } else {
        Ok(messages.join("; "))
    }
}

fn open_inspect(file: &Path) -> Result<Connection, OrchestratorError> {
    let conn = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| backup_err(format!("could not open database for inspection: {e}")))?;
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
        .map_err(|e| backup_err(format!("could not set busy timeout: {e}")))?;
    Ok(conn)
}

fn file_sha256(path: &Path) -> Result<String, OrchestratorError> {
    let mut file = File::open(path)
        .map_err(|e| backup_err(format!("could not open file for hashing: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|e| backup_err(format!("could not read file for hashing: {e}")))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        out.push_str(&format!("{:02x}", byte));
    }
    Ok(out)
}

fn counts_to_value(counts: &BTreeMap<String, i64>) -> Value {
    let mut map = Map::new();
    for (name, count) in counts {
        map.insert(name.clone(), json!(count));
    }
    Value::Object(map)
}

fn parse_manifest_counts(value: &Value) -> Result<BTreeMap<String, i64>, OrchestratorError> {
    let object = value
        .as_object()
        .ok_or_else(|| validation_err("manifest tables must be an object"))?;
    let mut counts = BTreeMap::new();
    for (name, count) in object {
        let count = count
            .as_i64()
            .filter(|c| *c >= 0)
            .ok_or_else(|| validation_err(format!("manifest row count for {name} is invalid")))?;
        counts.insert(name.clone(), count);
    }
    Ok(counts)
}

fn unique_backup_path(out_dir: &Path) -> PathBuf {
    let ts = now_utc().replace([':', '-'], "");
    for _ in 0..32 {
        let candidate = out_dir.join(format!("orchestrator-{ts}-{}.db", random_hex(4)));
        if !candidate.exists() {
            return candidate;
        }
    }
    out_dir.join(format!("orchestrator-{ts}-{}.db", random_hex(16)))
}

fn copy_file_synced(src: &Path, dst: &Path) -> Result<(), OrchestratorError> {
    fs::copy(src, dst).map_err(|e| {
        backup_err(format!(
            "could not copy {} to {}: {e}",
            src.display(),
            dst.display()
        ))
    })?;
    let file = File::open(dst)
        .map_err(|e| backup_err(format!("could not open {} for sync: {e}", dst.display())))?;
    file.sync_all()
        .map_err(|e| backup_err(format!("could not fsync {}: {e}", dst.display())))?;
    Ok(())
}

fn same_path(a: &Path, b: &Path) -> bool {
    let ca = fs::canonicalize(a).ok();
    let cb = fs::canonicalize(b).ok();
    match (ca, cb) {
        (Some(x), Some(y)) => x == y,
        _ => {
            let abs = |p: &Path| {
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    std::env::current_dir()
                        .map(|cwd| cwd.join(p))
                        .unwrap_or_else(|_| p.to_path_buf())
                }
            };
            abs(a) == abs(b)
        }
    }
}

/// Creates an online-safe SQLite backup with an adjacent manifest.
pub fn create_sqlite_backup(db_path: &str, out_dir: &str) -> Result<Value, OrchestratorError> {
    let source = Path::new(db_path);
    if !source.is_file() {
        return Err(validation_err(format!(
            "source database does not exist: {db_path}"
        )));
    }
    let out = Path::new(out_dir);
    fs::create_dir_all(out)
        .map_err(|e| backup_err(format!("could not create backup directory: {e}")))?;

    let target = unique_backup_path(out);
    if target.exists() {
        return Err(conflict_err(format!(
            "backup target already exists: {}",
            target.display()
        )));
    }
    let target_abs = fs::canonicalize(out)
        .map_err(|e| backup_err(format!("could not resolve backup directory: {e}")))?
        .join(
            target
                .file_name()
                .ok_or_else(|| validation_err("invalid backup target path"))?,
        );

    {
        let conn = Connection::open(source)
            .map_err(|e| backup_err(format!("could not open source database: {e}")))?;
        conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
            .map_err(|e| backup_err(format!("could not set busy timeout: {e}")))?;
        let target_sql = target_abs.to_string_lossy().to_string();
        conn.execute("VACUUM INTO ?1", params![target_sql])
            .map_err(|e| {
                let _ = fs::remove_file(&target_abs);
                backup_err(format!("SQLite VACUUM INTO failed: {e}"))
            })?;
    }

    let size_bytes = fs::metadata(&target_abs)
        .map_err(|e| backup_err(format!("could not stat backup: {e}")))?
        .len();
    let sha256 = file_sha256(&target_abs)?;

    let (integrity, schema, counts) = {
        let conn = open_inspect(&target_abs).map_err(|e| {
            let _ = fs::remove_file(&target_abs);
            e
        })?;
        let integrity = integrity_check(&conn).map_err(|e| {
            let _ = fs::remove_file(&target_abs);
            e
        })?;
        let schema = schema_hash(&conn).map_err(|e| {
            let _ = fs::remove_file(&target_abs);
            e
        })?;
        let counts = table_counts(&conn).map_err(|e| {
            let _ = fs::remove_file(&target_abs);
            e
        })?;
        (integrity, schema, counts)
    };
    if integrity != "ok" {
        let _ = fs::remove_file(&target_abs);
        return Err(conflict_err(format!(
            "backup failed integrity_check: {integrity}"
        )));
    }

    let created_at = now_utc();
    let source_basename = source
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| db_path.to_string());
    let backup_basename = target_abs
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let manifest = json!({
        "format_version": 1,
        "created_at": created_at,
        "source_db": source_basename,
        "backup_file": backup_basename,
        "size_bytes": size_bytes,
        "sha256": sha256,
        "integrity_check": "ok",
        "schema_hash": schema,
        "tables": counts_to_value(&counts),
    });
    let manifest_file = manifest_path(&target_abs.to_string_lossy());
    fs::write(&manifest_file, dumps(&manifest))
        .map_err(|e| backup_err(format!("could not write backup manifest: {e}")))?;

    Ok(json!({
        "ok": true,
        "backup_file": target_abs.to_string_lossy(),
        "file": target_abs.to_string_lossy(),
        "manifest": manifest_file.to_string_lossy(),
        "manifest_file": manifest_file.to_string_lossy(),
        "created_at": created_at,
        "source_db": source_basename,
        "size_bytes": size_bytes,
        "sha256": sha256,
        "integrity_check": "ok",
        "schema_hash": schema,
        "tables": counts_to_value(&counts),
    }))
}

/// Verifies a backup against its adjacent manifest.
pub fn verify_backup(file: &str) -> Result<Value, OrchestratorError> {
    let backup = Path::new(file);
    if !backup.is_file() {
        return Err(validation_err(format!(
            "backup file does not exist: {file}"
        )));
    }
    let manifest_file = manifest_path(file);
    if !manifest_file.is_file() {
        return Err(validation_err(format!(
            "backup manifest is missing: {}",
            manifest_file.display()
        )));
    }
    let raw = fs::read_to_string(&manifest_file)
        .map_err(|e| validation_err(format!("could not read backup manifest: {e}")))?;
    let manifest: Value = serde_json::from_str(&raw)
        .map_err(|e| validation_err(format!("backup manifest is not valid JSON: {e}")))?;
    let object = manifest
        .as_object()
        .ok_or_else(|| validation_err("backup manifest must be a JSON object"))?;

    let format_version = object
        .get("format_version")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| validation_err("manifest missing format_version"))?;
    if format_version != 1 {
        return Err(validation_err(format!(
            "unsupported manifest format_version: {format_version}"
        )));
    }
    let created_at = object
        .get("created_at")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| validation_err("manifest missing created_at"))?;
    let source_db = object
        .get("source_db")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| validation_err("manifest missing source_db"))?;
    let backup_file = object
        .get("backup_file")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| validation_err("manifest missing backup_file"))?;
    let expected_size = object
        .get("size_bytes")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| validation_err("manifest missing size_bytes"))?;
    let expected_sha = object
        .get("sha256")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| validation_err("manifest missing sha256"))?;
    let expected_integrity = object
        .get("integrity_check")
        .and_then(|v| v.as_str())
        .ok_or_else(|| validation_err("manifest missing integrity_check"))?;
    if expected_integrity != "ok" {
        return Err(conflict_err(format!(
            "manifest records a failed integrity_check: {expected_integrity}"
        )));
    }
    let expected_schema = object
        .get("schema_hash")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| validation_err("manifest missing schema_hash"))?;
    let expected_tables = parse_manifest_counts(
        object
            .get("tables")
            .ok_or_else(|| validation_err("manifest missing tables"))?,
    )?;

    let actual_basename = backup
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if backup_file != actual_basename {
        return Err(conflict_err(format!(
            "manifest backup_file {backup_file} does not match file {}",
            actual_basename
        )));
    }

    let size_bytes = fs::metadata(backup)
        .map_err(|e| validation_err(format!("could not stat backup: {e}")))?
        .len();
    if size_bytes != expected_size {
        return Err(conflict_err(format!(
            "backup size mismatch: expected {expected_size}, found {size_bytes}"
        )));
    }
    let actual_sha = file_sha256(backup)?;
    if actual_sha != expected_sha {
        return Err(conflict_err(format!(
            "backup sha256 mismatch: expected {expected_sha}, found {actual_sha}"
        )));
    }

    let conn = Connection::open_with_flags(backup, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| conflict_err(format!("backup database is unreadable: {e}")))?;
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
        .map_err(|e| backup_err(format!("could not set busy timeout: {e}")))?;
    let actual_integrity = integrity_check(&conn)
        .map_err(|e| conflict_err(format!("backup integrity_check failed: {}", e.message)))?;
    if actual_integrity != "ok" || actual_integrity != expected_integrity {
        return Err(conflict_err(format!(
            "backup integrity_check mismatch: {actual_integrity}"
        )));
    }
    let actual_schema = schema_hash(&conn).map_err(|e| {
        conflict_err(format!(
            "could not compute backup schema hash: {}",
            e.message
        ))
    })?;
    if actual_schema != expected_schema {
        return Err(conflict_err(format!(
            "backup schema_hash mismatch: expected {expected_schema}, found {actual_schema}"
        )));
    }
    let actual_tables = table_counts(&conn)
        .map_err(|e| conflict_err(format!("could not count backup rows: {}", e.message)))?;
    for (name, expected) in &expected_tables {
        match actual_tables.get(name) {
            Some(actual) if actual == expected => {}
            Some(actual) => {
                return Err(conflict_err(format!(
                    "backup row count mismatch for {name}: expected {expected}, found {actual}"
                )))
            }
            None => {
                return Err(conflict_err(format!(
                    "backup is missing table listed in manifest: {name}"
                )))
            }
        }
    }
    for name in actual_tables.keys() {
        if !expected_tables.contains_key(name) {
            return Err(conflict_err(format!(
                "backup contains table not listed in manifest: {name}"
            )));
        }
    }

    Ok(json!({
        "ok": true,
        "file": file,
        "sha256": actual_sha,
        "size_bytes": size_bytes,
        "created_at": created_at,
        "source_db": source_db,
        "integrity_check": "ok",
        "schema_hash": actual_schema,
        "tables": counts_to_value(&actual_tables),
    }))
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Verifies a backup and runs the current migrations on a disposable copy.
pub fn simulate_restore(file: &str, work_dir: Option<&str>) -> Result<Value, OrchestratorError> {
    let verified = verify_backup(file)?;
    let base = match work_dir {
        Some(dir) if !dir.trim().is_empty() => PathBuf::from(dir),
        _ => std::env::temp_dir(),
    };
    fs::create_dir_all(&base)
        .map_err(|e| backup_err(format!("could not create simulation work directory: {e}")))?;
    let mut temp = None;
    for _ in 0..32 {
        let candidate = base.join(format!("u4b-simulate-{}", random_hex(8)));
        match fs::create_dir(&candidate) {
            Ok(()) => {
                temp = Some(candidate);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(backup_err(format!("could not create temp directory: {e}"))),
        }
    }
    let temp = temp.ok_or_else(|| backup_err("could not allocate a unique temp directory"))?;
    let _guard = TempDirGuard(temp.clone());
    let copy = temp.join("restore.db");
    fs::copy(file, &copy)
        .map_err(|e| backup_err(format!("could not copy backup for simulation: {e}")))?;

    let (pre_integrity, pre_schema, pre_tables) = {
        let conn = open_inspect(&copy)
            .map_err(|e| conflict_err(format!("could not inspect backup copy: {}", e.message)))?;
        let integrity = integrity_check(&conn)
            .map_err(|e| conflict_err(format!("could not check backup copy: {}", e.message)))?;
        if integrity != "ok" {
            return Err(conflict_err(format!(
                "simulated backup copy failed integrity_check: {integrity}"
            )));
        }
        let schema = schema_hash(&conn)?;
        let tables = table_counts(&conn)?;
        (integrity, schema, tables)
    };

    let copy_str = copy.to_string_lossy().to_string();
    Database::new(&copy_str)?;

    let (post_integrity, post_schema, post_tables) = {
        let conn = Connection::open(&copy)
            .map_err(|e| backup_err(format!("could not reopen simulated database: {e}")))?;
        conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
            .map_err(|e| backup_err(format!("could not set busy timeout: {e}")))?;
        let integrity = integrity_check(&conn)?;
        let schema = schema_hash(&conn)?;
        let tables = table_counts(&conn)?;
        (integrity, schema, tables)
    };
    if post_integrity != "ok" {
        return Err(conflict_err(format!(
            "simulated restore failed integrity_check: {post_integrity}"
        )));
    }
    for (name, expected) in &pre_tables {
        match post_tables.get(name) {
            Some(actual) if actual == expected => {}
            Some(actual) => {
                return Err(conflict_err(format!(
                    "simulated restore changed row count for {name}: {expected} -> {actual}"
                )))
            }
            None => return Err(conflict_err(format!("simulated restore lost table {name}"))),
        }
    }
    let migrations_applied = pre_schema != post_schema;
    let mut added_tables = Vec::new();
    for name in post_tables.keys() {
        if !pre_tables.contains_key(name) {
            added_tables.push(name.clone());
        }
    }
    let _ = fs::remove_dir_all(&temp);

    Ok(json!({
        "ok": true,
        "file": file,
        "sha256": verified["sha256"],
        "migrations_applied": migrations_applied,
        "added_tables": added_tables,
        "pre_integrity_check": pre_integrity,
        "post_integrity_check": post_integrity,
        "pre_schema_hash": pre_schema,
        "post_schema_hash": post_schema,
        "pre_tables": counts_to_value(&pre_tables),
        "post_tables": counts_to_value(&post_tables),
    }))
}

fn ensure_exclusive_lock(path: &Path) -> Result<(), OrchestratorError> {
    let conn = Connection::open(path).map_err(|e| {
        invalid_state_err(format!(
            "could not open target database to check for a running service: {e}"
        ))
    })?;
    conn.busy_timeout(Duration::from_millis(LOCK_TIMEOUT_MS))
        .map_err(|e| backup_err(format!("could not set busy timeout: {e}")))?;
    match conn.execute_batch("BEGIN EXCLUSIVE; ROLLBACK;") {
        Ok(()) => Ok(()),
        Err(e) => Err(invalid_state_err(format!(
            "target database is locked ({e}); stop the orchestrator service first \
             (for example: docker compose stop orchestrator) and retry"
        ))),
    }
}

fn checkpoint_target(path: &Path) -> Result<(), OrchestratorError> {
    let conn = Connection::open(path)
        .map_err(|e| backup_err(format!("could not open target for checkpoint: {e}")))?;
    conn.busy_timeout(Duration::from_millis(LOCK_TIMEOUT_MS))
        .map_err(|e| backup_err(format!("could not set busy timeout: {e}")))?;
    let (busy, _log, _checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|e| backup_err(format!("could not checkpoint target database: {e}")))?;
    if busy != 0 {
        return Err(invalid_state_err(
            "target database is busy during checkpoint; stop the orchestrator service first",
        ));
    }
    Ok(())
}

/// Restores a verified backup over `target_db`.
pub fn restore_backup(
    file: &str,
    target_db: &str,
    replace: bool,
    dry_run: bool,
) -> Result<Value, OrchestratorError> {
    let verified = verify_backup(file)?;
    let sha256 = verified["sha256"].as_str().unwrap_or_default().to_string();
    let backup = Path::new(file);
    let target = Path::new(target_db);

    if same_path(backup, target) {
        return Err(validation_err(
            "target database must not be the backup file itself",
        ));
    }
    if target.exists() && !target.is_file() {
        return Err(validation_err(format!(
            "target path exists but is not a regular file: {target_db}"
        )));
    }
    let target_exists = target.is_file();
    if target_exists && !replace {
        return Err(conflict_err(format!(
            "target database already exists: {target_db}; pass --replace to overwrite it"
        )));
    }
    if target_exists && replace {
        ensure_exclusive_lock(target)?;
    }

    let ts = now_utc().replace([':', '-'], "");
    let pre_restore_backup = if target_exists {
        let base = format!("{target_db}.pre-restore-{ts}.bak");
        if Path::new(&base).exists() {
            Some(format!(
                "{target_db}.pre-restore-{ts}-{}.bak",
                random_hex(3)
            ))
        } else {
            Some(base)
        }
    } else {
        None
    };

    if dry_run {
        return Ok(json!({
            "ok": true,
            "restored": false,
            "dry_run": true,
            "target_db": target_db,
            "file": file,
            "sha256": sha256,
            "replace": replace,
            "target_existed": target_exists,
            "would_replace": target_exists && replace,
            "pre_restore_backup": pre_restore_backup,
            "pre_restore_backup_created": false,
        }));
    }

    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                backup_err(format!("could not create target database directory: {e}"))
            })?;
        }
    }
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let pre_created = if target_exists {
        checkpoint_target(target)?;
        if let Some(pre_path) = &pre_restore_backup {
            copy_file_synced(target, Path::new(pre_path))?;
            true
        } else {
            false
        }
    } else {
        false
    };

    let temp_path = parent.join(format!(".u4b-restore-{}.tmp", random_hex(8)));
    let result = (|| -> Result<Vec<String>, OrchestratorError> {
        copy_file_synced(backup, &temp_path)?;

        let mut cleaned = Vec::new();
        for suffix in ["-wal", "-shm"] {
            let sidecar = PathBuf::from(format!("{target_db}{suffix}"));
            if sidecar.exists() {
                fs::remove_file(&sidecar).map_err(|e| {
                    backup_err(format!(
                        "could not remove stale sidecar {}: {e}",
                        sidecar.display()
                    ))
                })?;
                cleaned.push(sidecar.to_string_lossy().to_string());
            }
        }
        fs::rename(&temp_path, target).map_err(|e| {
            backup_err(format!("could not atomically replace target database: {e}"))
        })?;
        if let Ok(dir) = File::open(&parent) {
            let _ = dir.sync_all();
        }
        for suffix in ["-wal", "-shm"] {
            let sidecar = PathBuf::from(format!("{target_db}{suffix}"));
            if sidecar.exists() {
                let _ = fs::remove_file(&sidecar);
            }
        }
        Ok(cleaned)
    })();
    let cleaned = match result {
        Ok(cleaned) => cleaned,
        Err(err) => {
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }
    };

    Ok(json!({
        "ok": true,
        "restored": true,
        "dry_run": false,
        "target_db": target_db,
        "file": file,
        "sha256": sha256,
        "replace": replace,
        "target_existed": target_exists,
        "pre_restore_backup": pre_restore_backup,
        "pre_restore_backup_created": pre_created,
        "removed_sidecars": cleaned,
    }))
}
