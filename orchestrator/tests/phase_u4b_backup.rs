use orchestrator::backup::{create_sqlite_backup, restore_backup, simulate_restore, verify_backup};
use orchestrator::db::Database;
use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::util::random_hex;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    service: OrchestratorService,
    tmp: PathBuf,
    db_path: String,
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
            "orch-u4b-backup-{}-{}",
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
            db_path,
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

    fn create_ticket(&self, project_id: &str, title: &str) -> Value {
        let payload = json!({
            "type": "feature",
            "title": title,
            "description": "desc",
            "acceptance_criteria": ["works"],
            "depends_on": [],
            "status": "backlog"
        });
        self.service
            .call_tool(
                &self.admin,
                "create_ticket",
                &json!({"project_id": project_id, "payload": payload}),
            )
            .expect("create_ticket")
    }
}

fn project_ids(db_path: &str) -> Vec<String> {
    let conn =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut stmt = conn
        .prepare("SELECT project_id FROM projects ORDER BY project_id")
        .unwrap();
    stmt.query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test]
fn backup_verify_and_simulate_restore_report() {
    let f = Fixture::new();
    f.register_project("alpha");
    f.create_ticket("alpha", "first ticket");
    let out_dir = f.tmp.join("backups");
    assert!(!out_dir.exists());

    let created = create_sqlite_backup(&f.db_path, &out_dir.to_string_lossy()).unwrap();
    assert_eq!(created["ok"], true);
    let file = created["file"].as_str().unwrap().to_string();
    let backup_path = Path::new(&file);
    assert!(backup_path.is_file());
    assert_eq!(created["backup_file"], file);
    assert_eq!(created["sha256"].as_str().unwrap().len(), 64);
    assert_eq!(created["integrity_check"], "ok");
    assert!(created["tables"]["projects"].as_i64().unwrap() >= 1);
    assert!(created["tables"]["tickets"].as_i64().unwrap() >= 1);

    let manifest_path = PathBuf::from(format!("{file}.manifest.json"));
    assert!(manifest_path.is_file());
    assert_eq!(
        created["manifest"].as_str().unwrap(),
        manifest_path.to_string_lossy()
    );
    let manifest: Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    assert_eq!(manifest["format_version"], 1);
    assert!(manifest["created_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(manifest["source_db"], "orchestrator.db");
    assert_eq!(
        manifest["backup_file"],
        backup_path.file_name().unwrap().to_string_lossy().as_ref()
    );
    assert_eq!(
        manifest["size_bytes"].as_u64().unwrap(),
        fs::metadata(backup_path).unwrap().len()
    );
    assert_eq!(manifest["sha256"], created["sha256"]);
    assert_eq!(manifest["integrity_check"], "ok");
    assert_eq!(manifest["schema_hash"], created["schema_hash"]);
    assert_eq!(manifest["schema_hash"].as_str().unwrap().len(), 64);
    assert_eq!(manifest["tables"], created["tables"]);

    let verified = verify_backup(&file).unwrap();
    assert_eq!(verified["ok"], true);
    assert_eq!(verified["file"], file);
    assert_eq!(verified["sha256"], created["sha256"]);
    assert_eq!(verified["schema_hash"], created["schema_hash"]);
    assert_eq!(verified["tables"], manifest["tables"]);

    let sim_work = f.tmp.join("simulate");
    let simulated = simulate_restore(&file, Some(&sim_work.to_string_lossy())).unwrap();
    assert_eq!(simulated["ok"], true);
    assert_eq!(simulated["migrations_applied"], false);
    assert_eq!(simulated["pre_tables"], manifest["tables"]);
    assert_eq!(simulated["post_tables"], manifest["tables"]);
    assert_eq!(simulated["pre_integrity_check"], "ok");
    assert_eq!(simulated["post_integrity_check"], "ok");
    assert_eq!(
        fs::read_dir(&sim_work).unwrap().count(),
        0,
        "simulation temp directory must be cleaned"
    );
}

#[test]
fn restore_dry_run_apply_and_preserve_pre_restore_copy() {
    let f = Fixture::new();
    f.register_project("alpha");
    f.create_ticket("alpha", "ticket one");
    let out_dir = f.tmp.join("backups");
    let created = create_sqlite_backup(&f.db_path, &out_dir.to_string_lossy()).unwrap();
    let file = created["file"].as_str().unwrap().to_string();

    f.register_project("beta");
    assert_eq!(project_ids(&f.db_path), vec!["alpha", "beta"]);

    // Target exists without --replace is a conflict, including in dry-run mode.
    for dry_run in [false, true] {
        let err = restore_backup(&file, &f.db_path, false, dry_run).unwrap_err();
        assert_eq!(err.status, 409);
        assert_eq!(err.code, "conflict");
    }

    // Dry-run does not modify the target and does not write the pre-restore copy.
    let dry = restore_backup(&file, &f.db_path, true, true).unwrap();
    assert_eq!(dry["ok"], true);
    assert_eq!(dry["restored"], false);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["sha256"], created["sha256"]);
    assert_eq!(dry["would_replace"], true);
    let planned_pre = dry["pre_restore_backup"].as_str().unwrap().to_string();
    assert!(planned_pre.contains(".pre-restore-"));
    assert!(planned_pre.ends_with(".bak"));
    assert!(!Path::new(&planned_pre).exists());
    assert_eq!(project_ids(&f.db_path), vec!["alpha", "beta"]);

    // Dry-run never opens or locks the target and succeeds even while the
    // target is exclusively locked by another writer or a service lock is held.
    let locked = rusqlite::Connection::open(&f.db_path).unwrap();
    locked.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let service_guard = orchestrator::backup::acquire_service_lock(&f.db_path).unwrap();
    let dry_while_locked = restore_backup(&file, &f.db_path, true, true).unwrap();
    assert_eq!(dry_while_locked["dry_run"], true);
    assert_eq!(dry_while_locked["restored"], false);

    // Apply refuses while a service lock is held.
    let service_err = restore_backup(&file, &f.db_path, true, false).unwrap_err();
    assert_eq!(service_err.status, 409);
    assert_eq!(service_err.code, "invalid_state");
    assert!(service_err.message.contains("stop"));
    drop(service_guard);

    // Apply refuses while another SQLite connection holds an exclusive lock.
    let lock_err = restore_backup(&file, &f.db_path, true, false).unwrap_err();
    assert_eq!(lock_err.status, 409);
    assert_eq!(lock_err.code, "invalid_state");
    assert!(lock_err.message.contains("stop"));
    locked.execute_batch("ROLLBACK").unwrap();
    drop(locked);

    // Apply restore: target returns to the older state and pre-restore copy remains.
    let restored = restore_backup(&file, &f.db_path, true, false).unwrap();
    assert_eq!(restored["ok"], true);
    assert_eq!(restored["restored"], true);
    assert_eq!(restored["dry_run"], false);
    assert_eq!(restored["sha256"], created["sha256"]);
    assert_eq!(restored["pre_restore_backup_created"], true);
    let pre_path = restored["pre_restore_backup"].as_str().unwrap().to_string();
    assert!(Path::new(&pre_path).is_file());
    assert_eq!(project_ids(&f.db_path), vec!["alpha"]);
    assert_eq!(project_ids(&pre_path), vec!["alpha", "beta"]);
    assert!(!Path::new(&format!("{}-wal", f.db_path)).exists());

    // Refuse restoring the backup over itself.
    let self_err = restore_backup(&file, &file, true, true).unwrap_err();
    assert_eq!(self_err.status, 400);

    // Restoring to a fresh target is allowed without --replace.
    let fresh = f.tmp.join("fresh.db").to_string_lossy().to_string();
    let fresh_result = restore_backup(&file, &fresh, false, false).unwrap();
    assert_eq!(fresh_result["restored"], true);
    assert!(fresh_result["pre_restore_backup"].is_null());
    assert_eq!(project_ids(&fresh), vec!["alpha"]);
}

#[test]
fn verify_rejects_missing_manifest_tampering_and_bad_targets() {
    let f = Fixture::new();
    f.register_project("alpha");
    let missing_src = f.tmp.join("does-not-exist.db");
    let err = create_sqlite_backup(
        &missing_src.to_string_lossy(),
        &f.tmp.join("empty-out").to_string_lossy(),
    )
    .unwrap_err();
    assert_eq!(err.status, 400);
    assert_eq!(err.code, "validation_error");
    assert!(!missing_src.exists());

    let out_dir = f.tmp.join("backups");
    let created = create_sqlite_backup(&f.db_path, &out_dir.to_string_lossy()).unwrap();
    let file = created["file"].as_str().unwrap().to_string();
    let manifest = PathBuf::from(format!("{file}.manifest.json"));
    let original_manifest = fs::read(&manifest).unwrap();

    // Missing manifest.
    fs::remove_file(&manifest).unwrap();
    let err = verify_backup(&file).unwrap_err();
    assert_eq!(err.status, 400);
    assert_eq!(err.code, "validation_error");
    fs::write(&manifest, &original_manifest).unwrap();

    // Tampered backup with the same size: hash mismatch.
    let original_backup = fs::read(&file).unwrap();
    let mut tampered = original_backup.clone();
    tampered[0] ^= 0xff;
    fs::write(&file, &tampered).unwrap();
    let err = verify_backup(&file).unwrap_err();
    assert_eq!(err.status, 409);
    assert_eq!(err.code, "conflict");
    fs::write(&file, &original_backup).unwrap();

    // Tampered manifest table count.
    let mut manifest_json: Value = serde_json::from_slice(&original_manifest).unwrap();
    manifest_json["tables"]["projects"] = json!(9999);
    fs::write(&manifest, serde_json::to_vec(&manifest_json).unwrap()).unwrap();
    let err = verify_backup(&file).unwrap_err();
    assert_eq!(err.status, 409);
    assert_eq!(err.code, "conflict");
    fs::write(&manifest, &original_manifest).unwrap();

    // Sanity: restored manifest verifies again.
    assert_eq!(verify_backup(&file).unwrap()["ok"], true);
}

#[test]
fn dry_run_does_not_create_target_paths_or_service_lock() {
    let f = Fixture::new();
    f.register_project("alpha");
    let out_dir = f.tmp.join("backups");
    let created = create_sqlite_backup(&f.db_path, &out_dir.to_string_lossy()).unwrap();
    let file = created["file"].as_str().unwrap().to_string();
    let target = f.tmp.join("nested").join("dir").join("target.db");
    let target_str = target.to_string_lossy().to_string();
    let dry = restore_backup(&file, &target_str, false, true).unwrap();
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["target_existed"], false);
    assert!(!target.exists());
    assert!(!target.parent().unwrap().exists());
    assert!(!orchestrator::backup::service_lock_path(&target_str).exists());

    let restored = restore_backup(&file, &target_str, false, false).unwrap();
    assert_eq!(restored["restored"], true);
    assert!(target.is_file());
    assert!(orchestrator::backup::service_lock_path(&target_str).is_file());
}

#[test]
fn service_lock_is_exclusive_and_blocks_cli_restore() {
    let f = Fixture::new();
    f.register_project("alpha");
    let out_dir = f.tmp.join("backups");
    let created = create_sqlite_backup(&f.db_path, &out_dir.to_string_lossy()).unwrap();
    let file = created["file"].as_str().unwrap().to_string();
    f.register_project("beta");

    let guard = orchestrator::backup::acquire_service_lock(&f.db_path).unwrap();
    let second = orchestrator::backup::acquire_service_lock(&f.db_path).unwrap_err();
    assert_eq!(second.status, 409);
    assert_eq!(second.code, "invalid_state");
    assert!(second.message.contains("stop"));

    // `serve` must acquire the same lock and refuse to start while it is held.
    let serve = Command::new(bin())
        .args(["--db", &f.db_path, "serve", "--port", "0"])
        .output()
        .expect("orchestrator serve");
    assert!(!serve.status.success());
    let serve_err = String::from_utf8_lossy(&serve.stderr);
    assert!(
        serve_err.contains("invalid_state"),
        "unexpected serve error: {serve_err}"
    );

    // A separate process (the CLI) must also observe the held lock file.
    let (ok, _, err) = run_cli(&[
        "--db",
        &f.db_path,
        "restore-backup",
        "--file",
        &file,
        "--target",
        &f.db_path,
        "--replace",
    ]);
    assert!(!ok, "restore apply must fail while service lock is held");
    assert!(err.contains("invalid_state"), "unexpected error: {err}");
    assert_eq!(project_ids(&f.db_path), vec!["alpha", "beta"]);

    drop(guard);
    let restored = restore_backup(&file, &f.db_path, true, false).unwrap();
    assert_eq!(restored["restored"], true);
    assert_eq!(project_ids(&f.db_path), vec!["alpha"]);
}

#[test]
fn service_lock_path_shares_lock_across_symlink_aliases() {
    let f = Fixture::new();
    f.register_project("alpha");
    let out_dir = f.tmp.join("backups");
    let created = create_sqlite_backup(&f.db_path, &out_dir.to_string_lossy()).unwrap();
    let file = created["file"].as_str().unwrap().to_string();
    f.register_project("beta");

    let real = Path::new(&f.db_path).to_path_buf();
    let file_alias = f.tmp.join("alias.db");
    std::os::unix::fs::symlink(&real, &file_alias).unwrap();
    let dir_alias = f.tmp.join("alias-dir");
    std::os::unix::fs::symlink(&f.tmp, &dir_alias).unwrap();
    let via_dir = dir_alias.join("orchestrator.db");
    let odd = dir_alias.join("missing").join("..").join("orchestrator.db");

    let expected_lock = orchestrator::backup::service_lock_path(&f.db_path);
    assert!(expected_lock.is_absolute());
    for alias in [&file_alias, &via_dir, &odd] {
        assert_eq!(
            orchestrator::backup::service_lock_path(&alias.to_string_lossy()),
            expected_lock,
            "alias {} did not resolve to the same lock",
            alias.display()
        );
    }

    let guard = orchestrator::backup::acquire_service_lock(&f.db_path).unwrap();
    for alias in [&file_alias, &via_dir, &odd] {
        let alias_str = alias.to_string_lossy().to_string();
        let err = orchestrator::backup::acquire_service_lock(&alias_str).unwrap_err();
        assert_eq!(err.status, 409, "alias {}", alias.display());
        assert_eq!(err.code, "invalid_state", "alias {}", alias.display());
        assert!(err.message.contains("stop"), "{}", err.message);
    }

    // A restore attempted through an alias must observe the lock held by the
    // real service path.
    let alias_str = via_dir.to_string_lossy().to_string();
    let err = restore_backup(&file, &alias_str, true, false).unwrap_err();
    assert_eq!(err.status, 409);
    assert_eq!(err.code, "invalid_state");
    assert!(err.message.contains("stop"));
    assert_eq!(project_ids(&f.db_path), vec!["alpha", "beta"]);

    // Dry-run through the alias remains read-only even while the service lock
    // is held and must not create or touch the lock target.
    let dry = restore_backup(&file, &alias_str, true, true).unwrap();
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["restored"], false);
    assert_eq!(project_ids(&f.db_path), vec!["alpha", "beta"]);

    drop(guard);
    assert_eq!(
        project_ids(&f.db_path),
        vec!["alpha", "beta"],
        "dry-run or failed restore must not modify the database"
    );
}

#[test]
fn restore_through_file_symlink_alias_updates_canonical_database() {
    let f = Fixture::new();
    f.register_project("alpha");
    let out_dir = f.tmp.join("backups");
    let created = create_sqlite_backup(&f.db_path, &out_dir.to_string_lossy()).unwrap();
    let file = created["file"].as_str().unwrap().to_string();
    f.register_project("beta");
    assert_eq!(project_ids(&f.db_path), vec!["alpha", "beta"]);

    let real = Path::new(&f.db_path).to_path_buf();
    let alias = f.tmp.join("alias.db");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let stale_wal = format!("{}-wal", f.db_path);
    let stale_shm = format!("{}-shm", f.db_path);
    fs::write(&stale_wal, b"stale-wal").unwrap();
    fs::write(&stale_shm, b"stale-shm").unwrap();

    let alias_str = alias.to_string_lossy().to_string();
    let restored = restore_backup(&file, &alias_str, true, false).unwrap();
    assert_eq!(restored["restored"], true);
    assert_eq!(restored["target_db"], alias_str);
    assert_eq!(
        project_ids(&f.db_path),
        vec!["alpha"],
        "restore through a file-symlink alias must replace the canonical database"
    );
    assert!(
        fs::symlink_metadata(&alias)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the alias symlink must be preserved"
    );
    assert_eq!(
        fs::canonicalize(&alias).unwrap(),
        fs::canonicalize(&real).unwrap()
    );

    let pre_path = restored["pre_restore_backup"].as_str().unwrap();
    assert!(
        pre_path.starts_with(&format!("{}.pre-restore-", f.db_path)),
        "pre-restore copy must use the canonical path, got {pre_path}"
    );
    assert_eq!(project_ids(pre_path), vec!["alpha", "beta"]);
    assert!(
        !Path::new(&stale_wal).exists(),
        "canonical WAL must be removed"
    );
    assert!(
        !Path::new(&stale_shm).exists(),
        "canonical SHM must be removed"
    );
}

#[test]
fn service_lock_path_resolves_nonexistent_targets_under_symlinked_parents() {
    let tmp = std::env::temp_dir().join(format!(
        "orch-u4b-lock-{}-{}",
        std::process::id(),
        random_hex(6)
    ));
    let real_parent = tmp.join("real-parent");
    let nested = real_parent.join("nested").join("deep");
    fs::create_dir_all(&real_parent).unwrap();
    let alias_parent = tmp.join("alias-parent");
    std::os::unix::fs::symlink(&real_parent, &alias_parent).unwrap();

    let real_target = nested.join("new.db");
    let alias_target = alias_parent.join("nested").join("deep").join("new.db");
    let odd_target = alias_parent
        .join("missing")
        .join("..")
        .join("nested")
        .join("deep")
        .join("new.db");

    let real_lock = orchestrator::backup::service_lock_path(&real_target.to_string_lossy());
    assert_eq!(
        real_lock,
        PathBuf::from(format!("{}.lock", real_target.to_string_lossy()))
    );
    for alias in [&alias_target, &odd_target] {
        assert_eq!(
            orchestrator::backup::service_lock_path(&alias.to_string_lossy()),
            real_lock,
            "alias {} did not resolve stably",
            alias.display()
        );
    }
    // Resolving the lock path never creates the target, parents or lock file.
    assert!(!real_parent.join("nested").exists());
    assert!(!real_lock.exists());

    // Dry-run through the alias has the same no-create guarantee.
    let f = Fixture::new();
    f.register_project("alpha");
    let created = create_sqlite_backup(&f.db_path, &tmp.join("backups").to_string_lossy()).unwrap();
    let file = created["file"].as_str().unwrap().to_string();
    let dry = restore_backup(&file, &alias_target.to_string_lossy(), false, true).unwrap();
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["target_existed"], false);
    assert!(!nested.exists());
    assert!(!real_lock.exists());
    assert!(!alias_target.exists());

    // Acquiring the lock through the alias and through the real path contend
    // on the same lock file without creating the database target itself.
    let guard =
        orchestrator::backup::acquire_service_lock(&alias_target.to_string_lossy()).unwrap();
    assert!(real_lock.is_file());
    assert!(!real_target.exists());
    let err =
        orchestrator::backup::acquire_service_lock(&real_target.to_string_lossy()).unwrap_err();
    assert_eq!(err.status, 409);
    assert_eq!(err.code, "invalid_state");
    assert!(err.message.contains("stop"));
    drop(guard);
    let _ = fs::remove_dir_all(&tmp);
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_orchestrator")
}

fn run_cli(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(bin())
        .args(args)
        .output()
        .expect("orchestrator");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn cli_backup_commands_do_not_create_database() {
    let f = Fixture::new();
    f.register_project("alpha");
    let out_dir = f.tmp.join("cli-backups").to_string_lossy().to_string();
    let absent_db = f
        .tmp
        .join("must-not-exist.db")
        .to_string_lossy()
        .to_string();

    let (ok, out, err) = run_cli(&["--db", &f.db_path, "backup-db", "--out-dir", &out_dir]);
    assert!(ok, "backup-db failed: {err}");
    let backed: Value = serde_json::from_str(&out).unwrap();
    let file = backed["file"].as_str().unwrap().to_string();

    let (ok, out, err) = run_cli(&["--db", &absent_db, "verify-backup", "--file", &file]);
    assert!(ok, "verify-backup failed: {err}");
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["ok"], true);
    assert!(!Path::new(&absent_db).exists());

    let sim_dir = f.tmp.join("cli-sim").to_string_lossy().to_string();
    let (ok, out, err) = run_cli(&[
        "--db",
        &absent_db,
        "simulate-restore",
        "--file",
        &file,
        "--work-dir",
        &sim_dir,
    ]);
    assert!(ok, "simulate-restore failed: {err}");
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["ok"], true);

    let target = f.tmp.join("cli-target.db").to_string_lossy().to_string();
    let (ok, out, err) = run_cli(&[
        "--db",
        &absent_db,
        "restore-backup",
        "--file",
        &file,
        "--target",
        &target,
        "--replace",
        "--dry-run",
    ]);
    assert!(ok, "restore dry-run failed: {err}");
    let dry: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["restored"], false);
    assert!(!Path::new(&target).exists());
    assert!(!Path::new(&absent_db).exists());

    let (ok, out, err) = run_cli(&[
        "--db",
        &absent_db,
        "restore-backup",
        "--file",
        &file,
        "--target",
        &target,
        "--replace",
    ]);
    assert!(ok, "restore apply failed: {err}");
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap()["restored"],
        true
    );
    assert!(Path::new(&target).is_file());

    let (ok, _, err) = run_cli(&[
        "--db",
        &absent_db,
        "restore-backup",
        "--file",
        &file,
        "--target",
        &target,
        "--dry-run",
    ]);
    assert!(!ok);
    assert!(err.contains("conflict"));
    assert!(!Path::new(&absent_db).exists());
}

#[test]
fn database_new_and_simulate_keep_existing_rows() {
    let tmp = std::env::temp_dir().join(format!(
        "orch-u4b-db-{}-{}",
        std::process::id(),
        random_hex(6)
    ));
    fs::create_dir_all(&tmp).unwrap();
    let db_path = tmp.join("plain.db").to_string_lossy().to_string();
    Database::new(&db_path).unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT INTO projects (project_id, repo_path, ci_config_json, smoke_test_cmd, required_approvals, created_at, status, updated_at) \
         VALUES ('p1', '/tmp/p1', '{}', 'true', 1, '2026-01-01T00:00:00Z', 'active', '2026-01-01T00:00:00Z')",
        [],
    )
    .unwrap();
    drop(conn);
    let out = tmp.join("out");
    let created = create_sqlite_backup(&db_path, &out.to_string_lossy()).unwrap();
    let file = created["file"].as_str().unwrap();
    let report = simulate_restore(file, None).unwrap();
    assert_eq!(report["pre_tables"]["projects"], 1);
    assert_eq!(report["post_tables"]["projects"], 1);
    assert_eq!(report["ok"], true);
    let _ = fs::remove_dir_all(&tmp);
}
