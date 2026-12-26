# Phase U.4b upgrade and restore runbook

This runbook covers the Phase U.4b workspace changes and the operational
backup, verification, simulation and restore procedures for the orchestrator
SQLite database and compose named volumes.

## What U.4b changes

- **Workspace operator tokens.** Operators can issue, rotate and revoke
  workspace-level tokens (`orchestrator issue-workspace-operator-token
  --operator-id ID` and `revoke-workspace-operator-token --operator-id ID`).
  Tokens are stored only as hashes in `workspace_operators`, and privileged
  workspace actions are recorded in `workspace_audit_log`.
- **`project_id` lifecycle.** Workspace operators can create, list, inspect,
  update and archive projects, and act with owner capabilities inside an
  explicitly selected `project_id`. A project is identified by its immutable
  `project_id`; archiving marks it `archived` instead of deleting it. Archived
  project IDs cannot be reused; register a new project ID instead.
- **Archived projects are read-only.** Mutating tools reject archived projects
  with a clear error. Read tools remain available so history, tickets, PRs and
  audits can still be inspected or exported.

The schema change is additive: two new tables (`workspace_operators` and
`workspace_audit_log`) plus normal `CREATE TABLE IF NOT EXISTS` /
`ADD COLUMN` migrations. There is no destructive migration. On orchestrator
boot, `Database::new` applies the idempotent schema automatically; existing
databases and rows are preserved.

## Before upgrading

1. Take a fresh backup (see below) and keep the archive and manifest together
   in a local backup directory.
2. Verify the backup and run a restore simulation.
3. Deploy the new orchestrator image and start the stack normally. The
   additive migration runs on boot; confirm `/health` and inspect the
   orchestrator logs for migration errors.
4. Confirm existing projects and tokens still work. Legacy admin/owner/worker
   tokens are untouched; workspace operator tokens are new.

## Backup

### Orchestrator SQLite database

The backup uses SQLite `VACUUM INTO` through a read-write connection with a
busy timeout, so it is online-safe for the live WAL database and does **not**
require downtime. Each backup writes a standalone `.db` file plus the adjacent
`<backup>.db.manifest.json` manifest containing size, SHA-256, schema hash,
integrity result and per-table row counts. The manifest is written to a
same-directory temporary file, fsynced and atomically renamed; if manifest
writing fails, the partial backup database is removed so no unverifiable
backup file is left behind.

Direct CLI (or inside the orchestrator container):

```sh
orchestrator --db /data/orchestrator.db backup-db --out-dir /backup
```

Compose helper (mounts a host directory at `/backup` for a one-shot
`docker compose run`, no service restart):

```sh
deploy/u4b-migration.sh backup
# or choose the directory:
deploy/u4b-migration.sh backup --backup-dir backups/u4b/manual-2026-12-22
```

The script defaults to `backups/u4b/<UTC-timestamp>` (override with
`BACKUP_ROOT`) and records the compose volume inventory in `volumes.txt`.
`COMPOSE_FILE` defaults to `deploy/docker-compose.yml`; set
`COMPOSE_PROJECT_NAME` to select a non-default compose project.
For [project volumes](u4c-volumes.md), preserve the original project name,
file list (including overrides) and assignments for every operation.
SQLite backup, verification, simulation and database-only restore remain
available. They do not verify or recover worker state or volume archives.

Keep the backup **and its manifest together** in a local backup directory. A
backup without its manifest cannot be verified or restored. Retain the previous
backup until the upgrade has been validated.

### Named volumes

The SQLite backup excludes Docker named volumes. Treat `volumes.txt` as a
best-effort list of logical keys. Record the effective mapping separately
with the same Compose environment used by the helper:

```sh
export COMPOSE_FILE="${COMPOSE_FILE:-deploy/docker-compose.yml}"
docker compose config --format json | jq -er '.volumes | to_entries[] | [.key, .value.name] | @tsv'
```

Verify each physical name against the actual mounts and project assignment
before archiving. Stop on any discrepancy. Name each tar after the logical
Compose key. Example for a worker volume:

```sh
mkdir -p backups/u4b/<stamp>/volumes
docker run --rm --user 0:0 \
  -v "<actual_volume_name>:/from:ro" \
  -v "$PWD/backups/u4b/<stamp>/volumes:/to" \
  --entrypoint bash agentic-heaven/orchestrator:local \
  -c 'tar -C /from -cf /to/worker-data.tar .'
```

Quiesce writers (stop dependent services) before archiving database/data
volumes so the archive is consistent. Keep archives together with the SQLite
backup in the local backup directory.

Local synthetic exercise:

```sh
bash e2e/u4b-backup-restore-real.sh
```

It creates a disposable Compose project using the local
`agentic-heaven/orchestrator:local` image, writes synthetic SQLite and volume
sentinels, and exercises the real `backup`, `simulate` and
`restore --apply --replace-volumes --confirm-restore` paths with real named
volumes and tar archives (including proving that an `orchestrator-data.tar`
archive is ignored in favor of SQLite restore). It removes only its own
containers, volumes, networks and temporary directory on exit and prints
`U4B_REAL_BACKUP_RESTORE_OK`. This local Docker/Compose/SQLite exercise is
synthetic evidence and is not run by hosted CI (hosted CI runs only the
offline fake-`docker` script test).

## Verify and simulate restore

Verify the manifest, file size, SHA-256, SQLite integrity, schema hash and
table row counts before touching the live database:

```sh
orchestrator --db /tmp/unused.db verify-backup --file /backup/orchestrator-<stamp>.db
deploy/u4b-migration.sh simulate --backup backups/u4b/<stamp>/orchestrator-<stamp>.db
```

Simulation copies the backup to a disposable directory, runs the current
`Database::new` migrations on the copy and reports pre/post table counts,
integrity results, schema hashes and `migrations_applied`. It never opens or
modifies the live database. The CLI equivalent is:

```sh
orchestrator --db /tmp/unused.db simulate-restore \
  --file /backup/orchestrator-<stamp>.db --work-dir /tmp/u4b-sim
```

These commands dispatch before `OrchestratorService::new`; a nonexistent
`--db` path is not created as a side effect.

## Restore

Restore requires the orchestrator service to be stopped. A `serve` process
holds an exclusive advisory lock on `<db>.lock` for its whole lifetime;
`restore-backup` apply acquires the same lock non-blocking and fails with
`invalid_state` if the service (or another restore) is running. Apply also
holds an exclusive SQLite locking-mode connection and pending WAL checkpoint
on an existing target across the pre-restore copy, atomic rename and sidecar
cleanup, and rejects a target locked by any other writer. The script
additionally refuses to continue while the `orchestrator` compose container is
running.

1. Stop the service:

   ```sh
   docker compose -f deploy/docker-compose.yml stop orchestrator
   docker compose -f deploy/docker-compose.yml ps
   ```

2. Preview the restore (default for the script; dry-run only verifies the
   backup and manifest, and never opens, locks, checkpoints or creates the
   target path, lock file or pre-restore copy):

   ```sh
   deploy/u4b-migration.sh restore --backup backups/u4b/<stamp>/orchestrator-<stamp>.db
   # CLI equivalent:
   orchestrator --db /data/orchestrator.db restore-backup \
     --file /backup/orchestrator-<stamp>.db \
     --target /data/orchestrator.db --replace --dry-run
   ```

3. Apply the restore:

   ```sh
   deploy/u4b-migration.sh restore --backup backups/u4b/<stamp>/orchestrator-<stamp>.db --apply
   # CLI equivalent:
   orchestrator --db /data/orchestrator.db restore-backup \
     --file /backup/orchestrator-<stamp>.db \
     --target /data/orchestrator.db --replace
   ```

   If the target exists and `--replace` is missing, restore fails with a 409
   `conflict` even in dry-run mode. When replacing an existing target, the
   current database is exclusively locked, checkpointed and preserved as
   `/data/orchestrator.db.pre-restore-<timestamp>.bak` (reported as
   `pre_restore_backup`) before the verified backup is copied to a same-directory
   temp file, fsynced, atomically renamed over the target, and stale
   `-wal`/`-shm` sidecars are removed while the target lock remains held. The
   backup itself cannot be used as the target path.

4. Start the orchestrator and check health/logs:

   ```sh
   docker compose -f deploy/docker-compose.yml up -d orchestrator
   curl -fsS http://127.0.0.1:8765/health
   ```

### Volume restore caveat

Restoring named volumes is destructive to the volume contents and is never
done by default. It is only allowed through the script with **all three**
flags: `--replace-volumes --apply --confirm-restore`. Without `--apply` the
command stays a dry-run; without `--confirm-restore` the script refuses to
touch volumes.

**Legacy installations only.** Stop all writers and keep the stack, Docker
context and configuration unchanged throughout recovery. Before writing SQLite,
the helper requires `jq`, a rendered Compose JSON model, the default database
path on `orchestrator-data` at `/data`, and existing, idle volumes named
`<project>_<logical>` with exactly one matching project/volume label pair each.
The only optional mount under `/data` is the declared `orchestrator-workspace`
volume at `/data/workspace`. Include its archive when declared. Keep `/backup`
and its descendants free for the helper's read-only backup mount.
Every volume, including `orchestrator-data`, must use the default `local`
driver without options in both Compose and Docker. Before running any container
for volume replacement, the helper inspects each existing volume and verifies
its name, Compose labels, driver, options and non-overlapping mountpoint.
Inspection failures block replacement. Bind-backed volumes can share storage
under different names, so removing `driver_opts` from Compose alone is unsafe.
Custom names (including `project-volumes.yml`), external volumes, ambiguous or
missing targets and failed inventory checks block replacement. Never remove an
override to bypass this check. Project-scoped volume recovery requires a
separately verified recovery plan; this helper cannot migrate assignments.

Provide `<backup-dir>/volumes/<logical>.tar` (or `<backup-dir>/<logical>.tar`)
for each rendered volume **except `orchestrator-data`**. Its tar is ignored,
even when present, to preserve the restored SQLite file and pre-restore copy.
Recover other files on that volume separately. At least one eligible volume
is required. Check archive provenance, assignments, contents and consistency
manually: the helper checks file existence only. It cannot detect a wrong
source stack from logical tar names. After SQLite succeeds, it clears and
extracts each eligible volume in sequence. There is no lock against concurrent
Docker changes or atomic rollback. On failure, keep services stopped and
reconcile the entire backup set before restarting.
**Never run `docker compose down -v`** — it deletes named volumes and the
backups stored in them.

```sh
deploy/u4b-migration.sh restore \
  --backup backups/u4b/<stamp>/orchestrator-<stamp>.db \
  --replace-volumes --apply --confirm-restore
```

## Rollback guidance

- **Post-upgrade code rollback:** redeploy the previous orchestrator image.
  U.4b migrations are additive, so the old binary can open the migrated
  database; workspace operator rows and audit history remain harmlessly
  present. Do not run destructive schema edits or drop the new tables.
- **Data rollback:** stop the orchestrator, verify the pre-restore copy or
  older backup, then restore it. If using the `.pre-restore-<timestamp>.bak`
  copy (which is a raw SQLite file without a manifest), copy it over the
  target in a one-shot container after removing stale `-wal`/`-shm` sidecars,
  or first take a `backup-db` backup of the current state and restore the
  older verified backup with `restore-backup --replace`.
- **Legacy volume rollback:** restore eligible tars only with the explicit
  `--replace-volumes --apply --confirm-restore` path while services are
  stopped. Keep the previous archives and pre-restore copy in the local backup
  directory until the rollback is confirmed healthy.
