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
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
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

fn write_manifest_atomic(path: &Path, content: &str) -> Result<(), OrchestratorError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "manifest.json".to_string());
    let temp = parent.join(format!(".{name}.tmp-{}", random_hex(8)));
    let result = (|| -> Result<(), OrchestratorError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| backup_err(format!("could not create temporary backup manifest: {e}")))?;
        file.write_all(content.as_bytes())
            .map_err(|e| backup_err(format!("could not write backup manifest: {e}")))?;
        file.sync_all()
            .map_err(|e| backup_err(format!("could not fsync backup manifest: {e}")))?;
        drop(file);
        fs::rename(&temp, path)
            .map_err(|e| backup_err(format!("could not publish backup manifest: {e}")))?;
        if let Ok(dir) = File::open(&parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push(component.as_os_str());
                }
            }
            _ => out.push(component.as_os_str()),
        }
    }
    out
}

/// Resolves symlinks in the existing prefix of `path` and keeps the remaining
/// (not yet created) components stable. This maps a database path and a
/// symlink alias to the same canonical target without creating anything.
fn canonicalize_target_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => return normalize_lexical(path),
        }
    };
    if let Ok(canon) = fs::canonicalize(&abs) {
        return canon;
    }
    let mut prefix = abs.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(mut canon) = fs::canonicalize(&prefix) {
            for part in tail.iter().rev() {
                canon.push(part);
            }
            return normalize_lexical(&canon);
        }
        let mut components: Vec<Component<'_>> = prefix.components().collect();
        let Some(last) = components.pop() else {
            return normalize_lexical(&abs);
        };
        match last {
            Component::RootDir | Component::Prefix(_) => return normalize_lexical(&abs),
            Component::CurDir => {}
            Component::ParentDir => tail.push(std::ffi::OsString::from("..")),
            Component::Normal(name) => tail.push(name.to_os_string()),
        }
        let mut parent = PathBuf::new();
        for component in components {
            parent.push(component.as_os_str());
        }
        prefix = parent;
    }
}

/// Path of the exclusive service/restore lock file for `db_path`.
///
/// The target path is canonicalized first (resolving symlinks in its existing
/// prefix and keeping missing trailing components) so `serve`, CLI commands and
/// `restore-backup` share one lock when addressed through aliases or relative
/// paths. Canonicalization does not create the target or its parent directories.
pub fn service_lock_path(db_path: &str) -> PathBuf {
    let target = canonicalize_target_path(Path::new(db_path));
    let mut lock = target.into_os_string();
    lock.push(".lock");
    PathBuf::from(lock)
}

/// Guard holding an exclusive advisory lock on `<db>.lock`. Long-running
/// `serve` processes hold this lock for their whole lifetime and restore
/// operations acquire it before touching the target database, so a restore
/// can never race a running service.
#[derive(Debug)]
pub struct ServiceLock {
    _file: File,
}

/// Acquires the exclusive service/restore lock for `db_path` without waiting.
pub fn acquire_service_lock(db_path: &str) -> Result<ServiceLock, OrchestratorError> {
    let lock_path = service_lock_path(db_path);
    if let Some(parent) = lock_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| backup_err(format!("could not create lock directory: {e}")))?;
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|e| {
            backup_err(format!(
                "could not open service lock {}: {e}",
                lock_path.display()
            ))
        })?;
    match file.try_lock() {
        Ok(()) => Ok(ServiceLock { _file: file }),
        Err(fs::TryLockError::WouldBlock) => Err(invalid_state_err(
            "database is in use by a running orchestrator service or restore; \
             stop the orchestrator service first \
             (for example: docker compose stop orchestrator) and retry",
        )),
        Err(fs::TryLockError::Error(e)) => Err(backup_err(format!(
            "could not acquire service lock {}: {e}",
            lock_path.display()
        ))),
    }
}

/// Creates an online-safe SQLite backup with an adjacent manifest.
pub fn create_sqlite_backup(db_path: &str, out_dir: &str) -> Result<Value, OrchestratorError> {
    create_sqlite_backup_with_manifest_writer(db_path, out_dir, write_manifest_atomic)
}

fn create_sqlite_backup_with_manifest_writer<F>(
    db_path: &str,
    out_dir: &str,
    write_manifest: F,
) -> Result<Value, OrchestratorError>
where
    F: FnOnce(&Path, &str) -> Result<(), OrchestratorError>,
{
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
    if let Err(err) = write_manifest(&manifest_file, &dumps(&manifest)) {
        let _ = fs::remove_file(&target_abs);
        let _ = fs::remove_file(&manifest_file);
        return Err(err);
    }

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

fn open_exclusive_target(path: &Path) -> Result<Connection, OrchestratorError> {
    let conn = Connection::open(path).map_err(|e| {
        invalid_state_err(format!(
            "could not open target database to lock it for restore: {e}"
        ))
    })?;
    conn.busy_timeout(Duration::from_millis(LOCK_TIMEOUT_MS))
        .map_err(|e| backup_err(format!("could not set busy timeout: {e}")))?;
    match conn.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; ROLLBACK;") {
        Ok(()) => {}
        Err(e) => {
            return Err(invalid_state_err(format!(
                "target database is locked ({e}); stop the orchestrator service first \
                 (for example: docker compose stop orchestrator) and retry"
            )))
        }
    }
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
    Ok(conn)
}

/// Restores a verified backup over `target_db`.
///
/// Dry-run only reads the backup and its manifest: it never opens, locks,
/// checkpoints or creates anything at the target path. Applying a restore
/// acquires `<target>.lock` (the same lock held by `serve` processes) and
/// keeps an exclusive SQLite connection on an existing target open through
/// the checkpoint, pre-restore copy, atomic rename and sidecar cleanup.
pub fn restore_backup(
    file: &str,
    target_db: &str,
    replace: bool,
    dry_run: bool,
) -> Result<Value, OrchestratorError> {
    let verified = verify_backup(file)?;
    let sha256 = verified["sha256"].as_str().unwrap_or_default().to_string();
    let backup = Path::new(file);
    let requested_target = Path::new(target_db);
    // Resolve an existing file-symlink alias (and symlinked parent directories)
    // to the real database path so rename and sidecar cleanup act on the
    // database itself instead of replacing the symlink entry.
    if fs::symlink_metadata(requested_target)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
        && fs::canonicalize(requested_target).is_err()
    {
        return Err(validation_err(format!(
            "target path is a symlink that cannot be resolved: {target_db}"
        )));
    }
    let target_path = canonicalize_target_path(requested_target);
    let target = target_path.as_path();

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

    let ts = now_utc().replace([':', '-'], "");
    let target_canonical = target.to_string_lossy().to_string();
    let pre_restore_backup = if target_exists {
        let base = format!("{target_canonical}.pre-restore-{ts}.bak");
        if Path::new(&base).exists() {
            Some(format!(
                "{target_canonical}.pre-restore-{ts}-{}.bak",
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

    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    fs::create_dir_all(&parent)
        .map_err(|e| backup_err(format!("could not create target database directory: {e}")))?;

    let _service_lock = acquire_service_lock(&target_canonical)?;
    let target_lock_conn = if target_exists {
        Some(open_exclusive_target(target)?)
    } else {
        None
    };

    let pre_created = if target_exists {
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
        fs::rename(&temp_path, target).map_err(|e| {
            backup_err(format!("could not atomically replace target database: {e}"))
        })?;
        if let Ok(dir) = File::open(&parent) {
            let _ = dir.sync_all();
        }
        let mut cleaned = Vec::new();
        for suffix in ["-wal", "-shm"] {
            let sidecar = PathBuf::from(format!("{target_canonical}{suffix}"));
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
        Ok(cleaned)
    })();
    // Release the target connection only after the rename and sidecar cleanup
    // complete so no other process can observe or write the old inode.
    drop(target_lock_conn);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn manifest_failure_cleans_up_orphan_backup_and_atomic_write_leaves_no_temp() {
        let tmp = std::env::temp_dir().join(format!(
            "orch-backup-unit-{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        fs::create_dir_all(&tmp).unwrap();
        let src = tmp.join("source.db");
        let conn = Connection::open(&src).unwrap();
        conn.execute_batch("CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1);")
            .unwrap();
        drop(conn);
        let out = tmp.join("out");
        let seen = Rc::new(RefCell::new(None));
        let seen_ref = Rc::clone(&seen);
        let err = create_sqlite_backup_with_manifest_writer(
            &src.to_string_lossy(),
            &out.to_string_lossy(),
            move |path, _content| {
                *seen_ref.borrow_mut() = Some(path.to_path_buf());
                Err(backup_err("simulated manifest write failure"))
            },
        )
        .unwrap_err();
        assert!(err.message.contains("simulated manifest write failure"));
        assert!(seen.borrow().is_some());
        assert_eq!(
            fs::read_dir(&out).unwrap().count(),
            0,
            "failed backup must not leave an orphan database or manifest"
        );

        let created = create_sqlite_backup(&src.to_string_lossy(), &out.to_string_lossy()).unwrap();
        let file = created["file"].as_str().unwrap();
        assert!(Path::new(file).is_file());
        assert!(manifest_path(file).is_file());
        let leftovers: Vec<String> = fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with('.'))
            .collect();
        assert!(
            leftovers.is_empty(),
            "atomic manifest write left temporary files: {leftovers:?}"
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}
