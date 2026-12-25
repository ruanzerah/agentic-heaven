# Local operations

Bootstrap, tokens, project registration, administrative CLI and Docker Compose.
Build and quick-start commands are in the [README](../README.md#quick-start).

## Project configuration and host CLI

`deploy/ah` (a POSIX launcher for the Rust `native/src/bin/ah.rs` binary)
manages one active project stack at a time. Non-secret project configuration
lives in `deploy/projects/<id>/project.toml`; the referenced `env_file`
(default `.env`, `0600`, ignored by git) holds the secrets. `deploy/projects/`
is local runtime state and is ignored by git. See
[`deploy/project.example.toml`](../deploy/project.example.toml) for every
supported key and default.

```bash
./deploy/ah add sample --repo /path/to/repository --profile sample
./deploy/ah up sample --build
./deploy/ah status
./deploy/ah switch other-project
./deploy/ah down sample [--volumes]
./deploy/ah list [--json]
./deploy/ah config sample [--json|--toml]
```

`add` options include `--repo <local-path|github-url>`, `--github owner/repo`,
`--profile core|sample`, `--database`/`--no-database`,
`--visual`/`--no-visual`, `--memory SERVICE=MiB`,
`--cpus SERVICE=DECIMAL`, `--pids SERVICE=N`, `--dockerfile PATH`,
`--compose-file PATH`, `--manifest PATH`, `--env-file NAME` and `--force`.
Generated `.env` files keep existing non-empty values; provider keys and GitHub
App credentials are operator-supplied and can be filled later. Explicit
configuration uses a strict TOML subset with unknown keys rejected fail-closed:
`core` starts `orchestrator`, `model-proxy`, `worker`, `validator`, `reviewer`,
`pm` and `console`; `sample` requires `[features] database = true` and
`visual = true` and adds `worker-db`. Resource limits are validated per
service (memory, CPU, PIDs; MariaDB floor 128 MiB; tmpfs covered by memory;
total memory at most 4095 MiB) and rendered into Compose through non-secret
`AH_*` variables. Secrets are passed to Compose only through the `0600`
`--env-file` and are never copied into the child environment or printed.

`up` checks the delegated cgroup root (`CI_CGROUP_ROOT`, default
`/sys/fs/cgroup/agentic-heaven-ci`) delegates `cpu`, `memory` and `pids`
before touching containers; opt out only for controlled diagnostics with
`--skip-cgroup-check`. It then bootstraps the project inside the orchestrator
container: verifies or issues the admin token (`--reissue-tokens` replaces a
rejected token after a database reset), registers or updates the project
(including `repo_path` when safe), registers/approves/selects the configured
profile preset, optionally syncs the repository and issues missing
worker/validator/reviewer/PM/owner/workspace tokens. Existing tokens are not
rotated unless reissued. Compose runs with project name `ah-<id>` and the core
file plus `deploy/features/database.yml` / `deploy/features/visual.yml` as
needed. Starting a second project while one is active fails closed; use
`switch`, which stops the previous stack without removing its volumes before
starting the new one. `down` preserves volumes unless `--volumes` is passed.
`status` reports the active project and container state.

Repository sync on first `up` (disable with `--no-sync`, force with `--sync`)
either pulls a GitHub repository using the GitHub App credentials from the
project `.env` (fails closed when absent) or bind-mounts a local Git repository
read-only at `/source` for `sync-repo pull` (paths containing `:` or `,` are
rejected). A missing or non-Git local path only warns when sync was not
explicitly requested, and stack discovery is refreshed after a successful
sync. The CLI never executes repository files.

### Host configuration versus web configuration

Console workspace mode can create/edit project metadata through the
orchestrator (including `repo_path` and `refresh_stack`). A `repo_path` change
is rejected with conflict once tickets or PRs exist, and `refresh_stack` only
re-discovers stack files read-only inside the repository. The web UI cannot
edit `project.toml`/`.env`, resource limits, features or Compose lifecycle and
never receives secrets; those remain host operations through `deploy/ah`.
Console runs in a container without a Docker socket or host access.

## Database bootstrap and tokens

```bash
DB=.runtime/orchestrator.db
mkdir -p .runtime
BIN=orchestrator/target/release/orchestrator

$BIN --db "$DB" init
ADMIN=$($BIN --db "$DB" issue-admin-token | jq -r .token)

# Role tokens (project-scoped)
$BIN --db "$DB" issue-worker-token --project-id default --worker-id pm-1 --agent-id pm-agent --role pm
$BIN --db "$DB" issue-worker-token --project-id default --worker-id worker --agent-id worker --role worker
$BIN --db "$DB" issue-worker-token --project-id default --worker-id r-1 --agent-id reviewer-1 --role reviewer
$BIN --db "$DB" issue-worker-token --project-id default --worker-id val-1 --agent-id validator-1 --role validator

# Legacy fixed-project Console token (role owner)
$BIN --db "$DB" issue-worker-token --project-id default --worker-id owner --agent-id owner --role owner

# Workspace operator token for multi-project Workspace/Console (`wop_` prefix)
$BIN --db "$DB" issue-workspace-operator-token --operator-id owner
```

Workspace operator tokens are stored only as hashes and recorded in
`workspace_audit_log`. Rotate with the same `--operator-id` command or revoke
with `revoke-workspace-operator-token --operator-id owner`. Project CLI
operations accept `--token`: `list-projects --status active`,
`get-project --project-id default` and
`archive-project --project-id default --confirm-project-id default`. Archived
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
  --project-id default \
  --repo-path /path/to/project \
  --ci-cmd "true" \
  --smoke-test-cmd "true" \
  --ticket-ready-mode auto \
  --human-approval-required \
  --github-repo example/project

$BIN --db "$DB" serve --host 127.0.0.1 --port 8765
curl -s http://127.0.0.1:8765/health
```

### GitHub external effects

For a project with `github_repo`, `open_pr` commits a durable
`external_effects` row (`status = pending`, `generation` starts at 1) before
pushing the branch or creating the GitHub PR. Worker calls record the expected
lease attempt/run fence. Administrative/operator calls that omit those fields
are not lease-fenced: their effect ID is keyed by `head_sha`, and they rely on
the same per-branch lock, `generation` checks, ownership checks and active-lease
deferral during reconciliation. Retrying an intent increments `generation` and
resets stale remote PR fields. The same local PR transaction that marks the
ticket `in_review` also marks the effect `applied` and stores the GitHub PR
number/URL; a failed push or API call leaves the intent pending with
`last_error`.

External-effect mutations and reconciliation are serialized per
project/branch with an advisory file lock shared by `serve` and the
`reconcile-external-effects` CLI. Before any remote mutation (including
`close_pr`), the reconciler re-reads the effect row and rejects stale snapshots
unless it is still `pending` at the same `generation`/attempt/run, checks local
open PRs and other pending/applied effects for conflicting ownership, and
re-reads the remote PR state, head SHA and branch. Status transitions are
conditional on `pending` plus the expected generation.

If the lease is lost or the final transaction conflicts after a remote PR was
created, the server immediately tries to reconcile the effect. The outcomes
are:

| Situation | Effect status | Remote/local action |
| --- | --- | --- |
| Open local PR already references the same GitHub number and branch | `reconciled` | keep local PR |
| Open local PR on the branch matches or supplies the GitHub number | `reconciled` | adopt number on effect |
| Local PR row for the same GitHub number is closed/merged or mismatched | not adopted | continue anomaly/orphan handling (an open mismatched PR is `superseded`) |
| Another applied effect, an actively fenced pending effect, or a newer pending retry owns the branch/head/PR | `superseded` | leave owner and remote PR untouched |
| Remote PR head advanced or branch changed | `superseded` | no mutation |
| Remote PR already merged | `failed` | no mutation |
| Remote PR already closed and not merged | `compensated` | no mutation |
| No open remote PR found for the intent | `failed` | record `last_error` |
| Remote PR open at matching head, but any active lease or attempt-bound fence exists | `pending` (deferred) | keep PR for retry |
| Remote PR open at matching head with no blocking owner/fence | `compensated` | close the PR, then record outcome |
| Transient `get_pr`/`find_open_pr`/`close_pr` error | `pending` (deferred) | record `last_error`, retry later |

Administrative `open_pr` intents without attempt/run are not lease-fenced, but
reconciliation still defers closing while a live ticket lease exists so a
worker can adopt or reuse the branch, and stale snapshots cannot mutate a
retried intent because status updates require the expected `generation`.

Run reconciliation manually after a crash or ambiguous GitHub response:

```bash
$BIN --db "$DB" reconcile-external-effects
$BIN --db "$DB" reconcile-external-effects --project-id default
```

The command requires the same GitHub App configuration as `github-sync-pr`;
without credentials it leaves pending rows in `pending` status, records the
configuration error in `last_error` and reports it in the summary. The summary
counts each examined row as `reconciled`, `compensated`, `superseded`, `skipped`,
`failed` or `pending` (with `errors` for pending failures). Stale snapshots that
changed while reconciliation was in progress are counted as `skipped` without
mutating the newer effect. Equal-timestamp administrative retries use the
lexicographically larger effect ID as the newer intent. Reconciliation never
force-pushes or closes a PR whose head or branch differs from the intent. This
reconciliation is implemented and tested locally against mock GitHub and
smart-HTTP git servers; it does not establish real GitHub acceptance.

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
  `sync-repo`, `run-ci`, `run-smoke`, `cleanup`, `reconcile-external-effects
  [--project-id PROJECT]`.
- GitHub/review/merge helpers: `github-sync-pr`, `github-pr-status`,
  `request-review`, `claim-review`, `release-review`, `list-review-tasks`,
  `enqueue-merge`, `list-merge-queue`, `process-merge-queue`, `list-audit`,
  `list-reviews`, `read-private-notes`, `complete-ci`, `push-observed`,
  `smoke-run`.

Run the binary without arguments for the current list. `call-tool` invokes
any MCP tool with a token:

```bash
$BIN --db "$DB" call-tool --token "$ADMIN" --name decide_approval \
  --args-json '{"project_id":"default","approval_ids":["AP-0001"],"decision":"approve"}'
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
  --repo-root /data/workspace/repos/default
$BIN --db "$DB" cleanup --apply --workspace-root /data/workspace \
  --repo-root /data/workspace/repos/default
```

## Docker Compose

The recommended path is `deploy/ah` above. For manual Compose usage, copy
`deploy/.env.example` to `deploy/.env`, run `chmod 600 deploy/.env`, and set
distinct random values for `WORKER_DB_PASSWORD`, `CONSOLE_ACCESS_TOKEN`,
`MODEL_PROXY_ADMIN_TOKEN`, role tokens and the provider/GitHub credentials as
needed. In existing volumes, also update the MariaDB password. `.env` is
ignored by git and must not be committed.

Create the delegated cgroup once per host boot (or via a systemd unit):

```bash
sudo env CI_CGROUP_OWNER=0:0 bash deploy/setup-ci-cgroup.sh /sys/fs/cgroup/agentic-heaven-ci
# core baseline (7 containers, 2880 MiB default limits)
docker compose -f deploy/docker-compose.yml up --build -d
# add optional project features when needed
docker compose -f deploy/docker-compose.yml \
  -f deploy/features/database.yml -f deploy/features/visual.yml up --build -d
docker compose -f deploy/docker-compose.yml logs -f orchestrator
```

The core baseline runs seven containers: `orchestrator` (loopback
`127.0.0.1:8765`), `model-proxy` (loopback `127.0.0.1:4000`), `worker`,
`validator`, `reviewer`, `pm` and `console` (loopback
`127.0.0.1:8089:8080` by default). The optional `database` feature adds the
project-scoped MariaDB `worker-db` service on an internal network and wires
`WORKER_DB_*` into the worker; the `visual` feature exposes `DISPLAY` to the
worker agent process. The single worker drains the ticket queue sequentially;
there is no second worker or `second` profile.
Each agent service has its own token and mounts only what its role needs;
agent containers are read-only, drop all capabilities except
`SETUID`/`SETGID` (workers also keep `KILL` to cancel an agent under another
UID), and have no published ports.

The baseline Compose exposes the entire read-only workspace cache to the
workers and validator. The CI sandbox runs inside the `orchestrator` container
using Bubblewrap namespaces, the seccomp profile in `deploy/` and rlimits, and
the `orchestrator` receives the delegated cgroup at `/ci-cgroup`; without a
delegated cgroup CI fails closed (`run-ci`/`wait_for_ci` return a
configuration error). A container-contained sandbox without host cgroup
delegation or AppArmor profile is the target of a separate slice and is not
active. SQLite, the source cache,
model-proxy state, worker/validator/reviewer/PM work and state, inboxes and
artifacts are named volumes; see the service comments and
[U.4b upgrade and backup runbook](upgrades/u4b.md).

Optional overrides are documented separately. Apply them in addition to
`deploy/docker-compose.yml` and keep the same Compose file list and project
name for every subsequent operation:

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

### Small-host resource budget and container layout

The baseline is sized for a trusted Linux host with less than 4 GiB of memory.
Core declared limits sum to 2880 MiB: orchestrator 512, model-proxy 192, worker
1024, validator 768, and reviewer/pm/console 128 each. The optional database
feature adds worker-db 256 MiB for a 3136 MiB sample total; the CLI enforces a
4095 MiB ceiling. Each service also sets `memswap_limit` to its memory limit
so a container cannot spill into swap, and `/tmp` tmpfs sizes count against
those limits. The worker-db service uses tuned single-buffer-pool MariaDB
settings and all Cargo images build without persistent BuildKit cache mounts.

A single monolithic container is intentionally not provided. The service
boundary is the security boundary: the orchestrator holds the GitHub App
credentials and control-plane database, the model proxy holds provider keys,
and each agent receives only its scoped MCP token and a read-only root
filesystem with restricted capabilities. Merging them into one container would
put admin/provider/agent credentials in shared memory and environment,
require a shared cgroup and process namespace, and lose the per-service
`read_only`, `cap_drop`, seccomp, tmpfs and memory limits that this deployment
relies on. If a future deployment needs fewer processes, any merged profile
must be a separate explicitly documented opt-in with its own credential and
isolation review, not a replacement for this baseline.

Do not let BuildKit retain unbounded cache mounts: the Dockerfiles deliberately
do not declare them. To reclaim unused local Docker build layers after a
verified build, an operator can use `docker builder prune` (dropping `--all`
keeps recently used layers); the repository's `orchestrator cleanup` command
covers repository build caches and CI leftovers inside managed workspaces.
