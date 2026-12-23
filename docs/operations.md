# Local operations

Bootstrap, tokens, project registration, administrative CLI and Docker Compose.
Build and quick-start commands are in the [README](../README.md#quick-start).

## Database bootstrap and tokens

```bash
DB=.runtime/orchestrator.db
mkdir -p .runtime
BIN=orchestrator/target/release/orchestrator

$BIN --db "$DB" init
ADMIN=$($BIN --db "$DB" issue-admin-token | jq -r .token)

# Role tokens (project-scoped)
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id pm-1 --agent-id pm-exodus --role pm
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id w-1 --agent-id worker-1 --role worker
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id r-1 --agent-id reviewer-1 --role reviewer
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id val-1 --agent-id validator-1 --role validator

# Legacy fixed-project OpenBot token (role owner)
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id owner --agent-id owner --role owner

# Workspace operator token for multi-project Workspace/OpenBot (`wop_` prefix)
$BIN --db "$DB" issue-workspace-operator-token --operator-id owner
```

Workspace operator tokens are stored only as hashes and recorded in
`workspace_audit_log`. Rotate with the same `--operator-id` command or revoke
with `revoke-workspace-operator-token --operator-id owner`. Project CLI
operations accept `--token`: `list-projects --status active`,
`get-project --project-id exodus` and
`archive-project --project-id exodus --confirm-project-id exodus`. Archived
projects are read-only; their IDs cannot be reused. See
[U.4b upgrade and backup runbook](upgrades/u4b.md).

## Register a project and start MCP

`--repo-path` points to the git clone/cache used by the control plane. A
project without `github_repo` is local-only (`open_pr` returns
`github_sync: local_only`); a project with `github_repo` requires the GitHub
App configuration and fails closed if absent.

```bash
$BIN --db "$DB" register-project \
  --token "$ADMIN" \
  --project-id exodus \
  --repo-path /path/to/exodus \
  --ci-cmd "true" \
  --smoke-test-cmd "true" \
  --ticket-ready-mode auto \
  --human-approval-required \
  --github-repo ruanzerah/exodus

$BIN --db "$DB" serve --host 127.0.0.1 --port 8765
curl -s http://127.0.0.1:8765/health
```

MCP clients use `POST http://127.0.0.1:8765/mcp` with
`Authorization: Bearer <token>`. The server holds an exclusive advisory lock
on `<db>.lock` while it runs; see [Backup and restore](upgrades/u4b.md).

## Administrative CLI

Bootstrap and operation commands include:

- `init`, `issue-admin-token`, `issue-worker-token`,
  `issue-workspace-operator-token`, `revoke-workspace-operator-token`.
- `register-project`, `list-projects`, `get-project`, `archive-project`.
- `backup-db --out-dir DIR`, `verify-backup --file FILE`,
  `simulate-restore --file FILE [--work-dir DIR]`,
  `restore-backup --file FILE [--target DB] [--replace] [--dry-run]`.
- `serve`, `call-tool`, `tick`, `merge-pr`, `standup`, `next-ready`,
  `sync-repo`, `run-ci`, `run-smoke`, `cleanup`.
- GitHub/review/merge helpers: `github-sync-pr`, `github-pr-status`,
  `request-review`, `claim-review`, `release-review`, `list-review-tasks`,
  `enqueue-merge`, `list-merge-queue`, `process-merge-queue`, `list-audit`,
  `list-reviews`, `read-private-notes`, `complete-ci`, `push-observed`,
  `smoke-run`.

Run the binary without arguments for the current list. `call-tool` invokes
any MCP tool with a token:

```bash
$BIN --db "$DB" call-tool --token "$ADMIN" --name decide_approval \
  --args-json '{"project_id":"exodus","approval_ids":["AP-0001"],"decision":"approve"}'
```

`cleanup` scans by allowlist and is dry-run unless `--apply` is given. It
covers old temporary CI directories and empty leftover cgroups (non-empty
cgroups are preserved), old CI logs, orchestrator Cargo incremental caches
with `--include-infra-target`, and known build/cache files in registered
project caches. It does not touch git-versioned files, symlinks, user data
(`world/`, `content/`, `incoming/`, `backups/`, the database or active
checkouts). Example:

```bash
$BIN --db "$DB" cleanup --workspace-root /data/workspace \
  --exodus-root /data/workspace/repos/exodus
$BIN --db "$DB" cleanup --apply --workspace-root /data/workspace \
  --exodus-root /data/workspace/repos/exodus
```

## Docker Compose

Copy `deploy/.env.example` to `deploy/.env` if needed, run
`chmod 600 deploy/.env`, and set distinct random values for
`WORKER1_DB_PASSWORD`, `WORKER2_DB_PASSWORD` (both profiles are
interpolated), `OPENBOT_ACCESS_TOKEN`, `MODEL_PROXY_ADMIN_TOKEN`, role
tokens and the provider/GitHub credentials as needed. In existing volumes,
also update the MariaDB password. `.env` is ignored by git and must not be
committed.

Create the delegated cgroup once per host boot (or via a systemd unit):

```bash
sudo env CI_CGROUP_OWNER=0:0 bash deploy/setup-ci-cgroup.sh /sys/fs/cgroup/exodus-infra-ci
docker compose -f deploy/docker-compose.yml up --build -d
docker compose -f deploy/docker-compose.yml logs -f orchestrator
```

The baseline runs `orchestrator` (loopback `127.0.0.1:8765`), `model-proxy`
(loopback `127.0.0.1:4000`), `worker-1` with its MariaDB, `validator`,
`reviewer`, `pm` and `openbot` (loopback `127.0.0.1:8089:8080` by default).
`worker-2` and `worker-2-db` are behind the `second` profile and remain for
compatibility and two-worker tests; the intended single-worker deployment uses
the ticket queue. Each agent service has its own token and mounts only what
its role needs; agent containers are read-only, drop all capabilities except
`SETUID`/`SETGID` (workers also keep `KILL` to cancel an agent under another
UID), and have no published ports.

The baseline Compose exposes the entire read-only workspace cache to the
workers and validator. The `orchestrator` receives the delegated cgroup at
`/ci-cgroup`; without a delegated cgroup CI fails closed (`run-ci`/
`wait_for_ci` return a configuration error). SQLite, the source cache,
model-proxy state, worker/validator/reviewer/PM work and state, inboxes and
artifacts are named volumes; see the service comments and
[U.4b upgrade and backup runbook](upgrades/u4b.md).

Optional overrides are documented separately. Apply them in addition to
`deploy/docker-compose.yml` and keep the same Compose file list, project name
and profiles for every subsequent operation:

- [Project cache](upgrades/u4c-cache.md): `deploy/project-cache.yml`
  mounts only each worker/validator's own `repos/<project_id>` read-only;
  requires pre-seeded cache subpaths and Engine/Compose with subpath support.
- [Log rotation](upgrades/u4c-logs.md): `deploy/project-logs.yml` adds
  per-container `json-file` rotation and project/stack labels. Labels are not
  ACLs; restrict Docker access and route logs by trusted metadata.
- [Internal networks](upgrades/u4c-networks.md):
  `deploy/project-networks.yml` gives each agent service its own internal
  network. It restricts direct Compose peers but does not isolate the host,
  DNS or processes, and breaks internet access for offline builds.
- [Private volumes](upgrades/u4c-volumes.md): `deploy/project-volumes.yml`
  names agent volumes by project and service. Use only before the first start
  of a new installation; it cannot migrate existing data and assignments
  must not be rotated live.
- [Authenticated proxy](../deploy/project-proxy.yml): requires project bearer
  tokens on all `/v1/*` routes; see [Model proxy](model-proxy.md).
