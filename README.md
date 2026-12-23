# Agentic Heaven

Local platform to organize tickets, run development agents, validate changes
and review PRs. The Rust orchestrator keeps state in SQLite and exposes tools
over MCP HTTP/JSON-RPC. Agents (PM, worker, reviewer, validator) and the
OpenBot operator UI use project-scoped tokens and talk to the orchestrator;
Git remains the source of truth for code.

The current branch contains the local U.4 work: versioned profiles, workspace
and project lifecycle, online backup/restore tooling, model-proxy project
tokens, project-owned worker stacks, ordered queue with promotion, one active
lease per `(project, worker)`, Q reclaim replay with delivery reconciliation
and opt-in proxy handling for ambiguous 5xx responses. This document describes the behavior present in the code and its
local tests. It does not claim hosted CI results, external review or
production Pi-Bolt validation. Q remains the default worker runtime; Pi-Bolt
is experimental and opt-in on the first attempt.

[Architecture](docs/desired-architecture.md) · [Roadmap](docs/blueprint.md) ·
[Profiles](docs/profiles.md) · [Project stacks](docs/stacks.md) ·
[Queue ordering](docs/u4d-queue.md) ·
[Single lease](docs/u4d-single-lease.md) ·
[Pi-Bolt worker](docs/bolt-worker.md) ·
[Upgrade and backup runbook](docs/upgrades/u4b.md) ·
[CI](docs/ci.md) · [Security](SECURITY.md) · [MIT License](LICENSE)

## What it does

1. The PM reads operator chat and repo files and creates/edits tickets. In
   `manual` ready mode the operator promotes `backlog -> ready`; in `auto`
   mode the PM may do it.
2. A worker claims one `ready` ticket at a time, receives a lease, durable run
   and model decision, works in its private checkout and opens a PR. The
   queue is per project, ordered by priority and waiting time, with promotion
   after sustained waiting.
3. The orchestrator observes the PR head, invalidates stale reviews/approvals,
   runs CI in an isolated sandbox and records deterministic validations and
   artifacts (logs, screenshots, reports).
4. An independent reviewer claims a review task with clean context, records
   its model decision and approves or requests changes.
5. With `human_approval_required=true` (default), the operator decides the
   approval for the current `head_sha`. Approval does not block workers on
   other tickets.
6. The sequential merge queue revalidates the PR and gate, merges only the
   approved head and records `merged`, `stale` or `blocked`.

The platform is intended for a trusted operator on Linux. For projects from
different owners, use separate installations, credentials, networks and
volumes; see [SECURITY.md](SECURITY.md) and the limits below.

## Components

```text
orchestrator/        Rust crate: MCP HTTP/JSON-RPC server, SQLite schema,
                     service, admin CLI, GitHub adapter, CI sandbox, backup
  src/               service, schemas, queue/lease logic, workspace, github, ci
  tests/             domain, MCP, CLI, workspace/CI, U.4a–U.4f tests
native/              Rust binaries: model-proxy, worker supervisor, validator,
                     reviewer, pm, openbot, plus integration tests
model-proxy/         initial provider/alias configuration and HTTP tests
worker/              Node >= 22.19 child on Pi Durable (Q), private checkout
validator/           validator image, visual harness and phase tests
reviewer/            reviewer compatibility tests
pm/                  PM/Brainstormer compatibility tests
openbot/             operator UI (static frontend in openbot/public/)
                     container and tests, including optional rendered test
profiles/            core and exodus profile presets (v1)
deploy/              Compose baseline, optional overrides, sandbox config
e2e/                 Compose end-to-end test, CI verifiers, Pi-Bolt helper
docs/                architecture, blueprint, specialized runbooks
.github/workflows/   CI of this repository
```

Key boundaries:

- **MCP is the control plane.** Agents, PM, the reviewer, the validator and
  OpenBot call the orchestrator over MCP HTTP with scoped bearer tokens.
  Shell/CLI is for bootstrap and administration.
- **SQLite is the operational source of truth**: tickets, leases, durable
  runs, queue entries and clock, PRs, reviews, CI, approvals, validations,
  artifacts, decisions, profiles, project stacks and audit.
- **Agents do not receive provider or GitHub App credentials.** The
  model-proxy owns provider keys and per-project policies; the orchestrator
  owns GitHub App credentials. The agent child runs as uid/gid `10001`
  (`infra`) via `setpriv`, with a closed environment and no MCP token.
- **Clean context per role/attempt.** Each role has a project-scoped token
  and a closed tool surface; the reviewer never reviews its own PR.
- **Project-owned stacks, platform-owned safety.** A project repository may
  declare a worker stack; the platform validates it fail-closed and keeps
  validation, agents and control plane generic. Validation does not execute
  repository code, and the orchestrator does not manage containers.

## Requirements

- Linux for the container stack and sandbox (the target is Linux-only).
- Rust stable toolchain for the orchestrator and native binaries.
- Node.js >= 22.19 and npm for the worker, validator, reviewer, PM, OpenBot
  and model-proxy test suites. There is no root `package.json`; each suite
  has its own manifest.
- Docker Engine with Compose (2.24.4 or later for `!override`; project cache
  subpath mounts require Engine/Compose support for volume subpaths) and
  unprivileged user namespaces for Docker Compose use.
- A delegated cgroup v2 root on the host for CI sandbox runs. Create it with
  `deploy/setup-ci-cgroup.sh` (see [Docker Compose](#docker-compose)).
- For Compose verification and helper scripts: `bash`; `jq` (required by
  volume replacement and the Compose JSON checks); `openssl` (used by the
  Compose end-to-end script).
- Optional rendered OpenBot test: Bubblewrap, Xvfb, xauth, `timeout`,
  Electron (`electron44` on the Arch `/usr` layout) and unprivileged user and
  network namespaces.
- Optional Pi-Bolt candidate: a verified official signed archive resolved by
  `e2e/bolt-runtime.sh`; the binary is not part of the worker image.

## Local setup and development

### Build and run tests

```bash
# Orchestrator (inside the delegated cgroup when running CI sandbox tests)
cd orchestrator
cargo test --locked
cargo build --release --locked

# Native binaries and compatibility suites
cargo test --locked --manifest-path native/Cargo.toml
cargo build --locked --manifest-path native/Cargo.toml
REVIEWER_BIN="$PWD/native/target/debug/reviewer" npm --prefix reviewer test
PM_BIN="$PWD/native/target/debug/pm" npm --prefix pm test
OPENBOT_BIN="$PWD/native/target/debug/openbot" npm --prefix openbot test
PROXY_BIN="$PWD/native/target/debug/model-proxy" npm --prefix model-proxy test
VALIDATOR_BIN="$PWD/native/target/debug/validator" npm --prefix validator test
node --test e2e/verify-pr-ci.test.mjs e2e/dependency-review.test.mjs \
  e2e/bolt-runtime.test.mjs e2e/proxy-compose.test.mjs

# Worker (Q default; add WORKER_BIN for supervisor tests and BOLT_DIR for Bolt)
npm --prefix worker ci --ignore-scripts --no-audit --no-fund
PROXY_BIN="$PWD/native/target/debug/model-proxy" \
WORKER_NODE="$(command -v node)" \
WORKER_BIN="$PWD/native/target/debug/worker" \
  node --test worker/test/*.test.js
```

For the optional Bolt worker tests, build the worker binary and point
`BOLT_DIR` at a verified Pi-Bolt directory. See
[docs/bolt-worker.md](docs/bolt-worker.md) and
[e2e/pi-lab/README.md](e2e/pi-lab/README.md). Real Bolt tests need the
verified archive and a disposable environment.

### Database bootstrap and tokens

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
[docs/upgrades/u4b.md](docs/upgrades/u4b.md).

### Register a project and start MCP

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
on `<db>.lock` while it runs; see [Backup and restore](#backup-and-restore).

### Administrative CLI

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

### Docker Compose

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
[docs/upgrades/u4b.md](docs/upgrades/u4b.md).

Optional overrides are documented separately. Apply them in addition to
`deploy/docker-compose.yml` and keep the same Compose file list, project name
and profiles for every subsequent operation:

- [Project cache](docs/upgrades/u4c-cache.md): `deploy/project-cache.yml`
  mounts only each worker/validator's own `repos/<project_id>` read-only;
  requires pre-seeded cache subpaths and Engine/Compose with subpath support.
- [Log rotation](docs/upgrades/u4c-logs.md): `deploy/project-logs.yml` adds
  per-container `json-file` rotation and project/stack labels. Labels are not
  ACLs; restrict Docker access and route logs by trusted metadata.
- [Internal networks](docs/upgrades/u4c-networks.md):
  `deploy/project-networks.yml` gives each agent service its own internal
  network. It restricts direct Compose peers but does not isolate the host,
  DNS or processes, and breaks internet access for offline builds.
- [Private volumes](docs/upgrades/u4c-volumes.md): `deploy/project-volumes.yml`
  names agent volumes by project and service. Use only before the first start
  of a new installation; it cannot migrate existing data and assignments
  must not be rotated live.
- [Authenticated proxy](deploy/project-proxy.yml): requires project bearer
  tokens on all `/v1/*` routes; see [Model proxy](#model-proxy).

### Model proxy

The proxy (`native/src/bin/model-proxy.rs`, seed in
`model-proxy/config.example.json`) is a separate container and the single
gateway for OpenAI-compatible providers and aliases. Agents receive
`MODEL_PROXY_URL` and optionally one project `MODEL_PROXY_TOKEN`; provider
keys live only in the proxy environment or `0600` state in `model-proxy-data`.

- Routes: `/v1/chat/completions`, `/v1/responses`, `/v1/models`, `/health`
  and admin `/admin/*` protected by `MODEL_PROXY_ADMIN_TOKEN`. Streaming,
  tools, `reasoning_effort` injection and OpenAI Responses/Chat translation
  are supported.
- Aliases (`planner`, `worker-fast`, `worker-standard`, `worker-deep`,
  `reviewer`, `reviewer-deep`, `validator`, `budget`, plus operator aliases)
  have ordered targets with fallback; the deterministic rule engine in the
  orchestrator chooses alias/effort and records the decision.
- Per-provider/per-project RPM, concurrency and bounded FIFO queue
  (`MODEL_PROXY_MAX_QUEUE`, `MODEL_PROXY_MAX_QUEUE_BYTES`). Budget is tracked
  per project; models without pricing fail with `402 pricing_missing` when a
  budget is active; exhausted budget allows only the budget alias (default
  `budget`).
- Project maps use JSON, for example
  `MODEL_PROXY_PROJECT_TOKENS='{"alpha":"<random-alpha>"}'` and
  `MODEL_PROXY_PROJECTS='{"alpha":{"budget_usd":25,"rate_limit_rpm":10,"max_concurrent":2}}'`.
  The admin token and `local` are reserved. A token must be unique per
  project; usage files are `usage-<project_id>.json`.
- Legacy access (unset or `0`): anonymous requests use a separate default
  budget; invalid credentials return 401. For authenticated installations,
  add `-f deploy/project-proxy.yml` to Compose or set
  `MODEL_PROXY_REQUIRE_PROJECT_TOKEN=1` directly on the proxy. The proxy
  refuses to start in that mode without a project configuration and rejects
  mode values other than `0` or `1`. All `/v1/*` routes, including model
  discovery, require a project bearer token; health stays public and admin
  still requires the admin token. The bearer token selects the project.
- **Opt-in 5xx behavior:** with `MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX=1`, a
  provider HTTP 500–599 on a chat or responses POST (including streaming
  before a successful stream starts) stops both retry and fallback. The proxy
  records the estimated usage once, releases the reservation and returns the
  original status with `error.type=upstream_ambiguous`, omitting the provider
  body and `Retry-After`. The provider may already have accepted the request;
  disable automatic client retries for this error and reconcile provider
  usage before resubmitting. The estimate does not establish actual billing.
  Unset or `0` keeps the previous retry/fallback behavior; any value other
  than `0` or `1` fails startup. `deploy/docker-compose.yml` defaults it to
  `0`.

Admin API example (from a trusted operator shell):

```bash
ADMIN_TOKEN=$MODEL_PROXY_ADMIN_TOKEN
curl -s -H "Authorization: Bearer $ADMIN_TOKEN" http://127.0.0.1:4000/admin/status
curl -s -X POST -H "Authorization: Bearer $ADMIN_TOKEN" -H 'content-type: application/json' \
  http://127.0.0.1:4000/admin/providers \
  -d '{"id":"my-provider","base_url":"https://api.example.com/v1","wire":"chat","api_key_env":"MY_PROVIDER_API_KEY"}'
curl -s -X PUT -H "Authorization: Bearer $ADMIN_TOKEN" -H 'content-type: application/json' \
  http://127.0.0.1:4000/admin/aliases/worker-fast \
  -d '{"targets":[{"provider":"my-provider","model":"cheap-model","effort":"low"}]}'
curl -s -X POST -H "Authorization: Bearer $ADMIN_TOKEN" http://127.0.0.1:4000/admin/sync-catalog
```

The orchestrator reads `/admin/status` with the admin credential to evaluate
availability/budget; if the proxy is unavailable the rule engine records the
check as unverified and continues deterministically. `claim_ticket` selects
and records the worker decision; operators can override per role via
`update_project` (`model_policy`) or `select_model` with an admin token.

## Queue, leases and worker flow

### Ticket queue

`claim_ticket` dispatches within one project. The queue rules are documented
in detail in [docs/u4d-queue.md](docs/u4d-queue.md):

- An explicit ticket ID (including `WORKER_TICKET_ID`) bypasses ordering.
  `next_ready` remains a dependency-ready list by ID and does not predict the
  next automatic claim.
- Automatic claims consider `ready` and `in_progress` tickets without a lease
  or pending Bolt generation, skipping candidates whose dependencies are not
  all `done`.
- Tickets that have waited for at least eight successful automatic claims in
  the project are served first, oldest queue entry first. Other candidates
  are ordered urgent, high, medium, low, breaking ties by queue entry order.
- The dispatch clock, lease, run and queue changes commit together in the
  claim transaction. A replay, explicit claim, renewal or rolled-back
  transaction does not advance the clock.
- Eight is a scheduling policy independent of heartbeat and wall time. A
  backlog of promoted tickets can delay even urgent work; once promoted, a
  ticket cannot be overtaken by a later entry. A failed or expired attempt
  rejoins at the tail.
- Persistence uses `queue_entries` and `queue_clock`; SQLite triggers record
  entry on creation or transition into a waiting state and on lease removal.
  Status changes reset the position; edits that keep status preserve it.
  Missing history on older databases falls back to creation time and numeric
  ID deterministically.

**Upgrade note:** these schema additions need a reviewed upgrade before use
with existing data. Use a single orchestrator version; older versions do not
advance the dispatch clock or honor promotion. Keep database and queue state
together. The local ordering tests in `orchestrator/tests/phase_u4d.rs` use
disposable SQLite fixtures. Cross-project scheduling, worker process cleanup
and reconciliation of external effects after lease loss are not provided by
this queue.

### One active lease per project worker

`claim_ticket` first handles `claim_key` replay for the authenticated worker.
If the worker already holds an unexpired lease in the same project, both
explicit and automatic claims return `lease_active` (409) before ticket
selection. Retry a lost response with the original `claim_key`; release the
current lease before requesting another ticket. The check and grant share a
SQLite `BEGIN IMMEDIATE` transaction.

Lease scope is `(project_id, worker_id)`. Changing the agent ID or rotating a
token leaves the lease in place. Overlapping leases created by older versions
remain individually releasable, but new claims are blocked until all expire or
are released. Identical worker IDs in different projects are independent.
`orchestrator/tests/single_lease.rs` covers concurrent connections, replay,
release, agent changes and expiry; `phase_a.rs` covers legacy overlap and
`phase_u4c.rs` verifies cross-project independence. An expired lease alone
does not prove the previous process stopped; the queue docs note the remaining
process-cleanup and external-effect reconciliation gaps.

### Worker execution and recovery

The worker supervisor (`native/src/bin/worker.rs`) holds the MCP token, binds
`open_pr`/`post_chat` arguments to the claimed ticket/branch/identity and
launches the Node child (`worker/src/agent-child.js`) with a closed
environment as uid/gid `10001`. Q (Pi Durable) is the default and the
fallback; `WORKER_EXECUTOR=bolt` uses Pi-Bolt only on attempt 1 with the
limits in [docs/bolt-worker.md](docs/bolt-worker.md).

- **Claim and state:** a claim key is persisted in `state.json` (`0600`)
  before `claim_ticket`, so a lost response replays the same key without
  duplicating a ticket. The job stores ticket, branch, attempt, lease, run,
  model decision and deterministic delivery `request_id`
  (`worker:<durable_task_id>:initial`).
- **Startup validation:** persisted state is validated before doing work.
  Out-of-scope project/worker/agent/claim, missing claim key, invalid state or
  unknown fields fail closed; for root containers the data directory layout
  and ownership are checked.
- **Recovery:** a still-valid lease is renewed immediately before resuming;
  a pending `claim_ticket` is replayed with the same key. A committed
  `release_lease` receipt is replayed before renewal (after a lost response)
  and checked for matching project, ticket, run, attempt, final status and
  terminal ticket state, rather than repeating the attempt. Q persists a
  `reclaim_intent` (claim key, expected previous attempt and original
  arguments) before the reclaim request; an exact replay runs before reading
  preconditions or mutating state, the server checks the previous attempt
  fence (`checkpoint_mismatch`, 409 on divergence), and a successful replay
  renews immediately before resuming. For an expired/absent lease, Q claims
  with `ticket_id`, `lease_seconds` and `durable_task_id` when the ticket is
  still claimable; if it already reached a terminal state, local state is shut
  down idempotently without another claim, and a transferred lease stops with
  reconciliation required. Q uses Pi Durable checkpoint/resume so an
  interrupted tool effect is not repeated; `SIGKILL`, lease expiry, replay
  and post-release recovery are covered in `worker/test/`.
- **Heartbeat:** renewal starts after child checkout and is bounded by the
  lease interval (`WORKER_RENEW_INTERVAL_MS`, capped at lease/3; a slow
  checkout still gets a renewal before the initial lease expires). The
  renewal acceptance check is derived from the same effective heartbeat,
  startup wait and second-precision server timestamps, and still rejects
  genuinely insufficient renewals. Lease loss aborts the attempt;
  authentication errors are fatal. `SIGTERM` preserves state and exits.
- **Delivery/idempotent finalization:** delivery first looks for an open PR on
  the claimed branch/ticket, verifies author/head/ticket where applicable
  and reuses it; otherwise it calls `open_pr` with the deterministic request
  ID and retries on conflict. For Q it records the opened head
  (`q_opened_head`) and validates the complete PR receipt (project, head,
  branch, ticket, author and open PR ID); it re-lists once after a conflict
  or `invalid_state` (including the `in_review` race), and missing,
  ambiguous, foreign or divergent PRs return `checkpoint_mismatch` without
  releasing the job, checkpoint or attempt. Final release reports
  `completed`/`failed`; after a committed release with a lost response,
  `not_found` for the lease is accepted only when the ticket already reached
  the matching terminal state. Bolt additionally records `bolt_started`,
  `bolt_commit` and `release_intent`; ambiguous Bolt states stop with
  `Bolt interrupted: reconciliation required` rather than guessing. Neither
  path claims safety for external side effects outside Pi Durable/receipts;
  check external state after interruptions.
- **Checkout and isolation:** the checkout lives in the worker volume,
  branches are `feat/<slug>-attempt-<n>`, and PR delivery exports an atomic
  git bundle to `incoming/<project>/` for the orchestrator to import into the
  control-plane cache. Agents never receive GitHub App or provider
  credentials. See [docs/desired-architecture.md](docs/desired-architecture.md)
  for the single-worker target and [docs/bolt-worker.md](docs/bolt-worker.md)
  for the experimental Bolt candidate, delivery fencing and CI wait.

## Profiles and project stacks

### Versioned project profiles

Profiles ([details](docs/profiles.md)) separate project configuration from
the orchestrator core. Without a selected profile,
the built-in `core` v1 profile supplies generic prompts, no validation phases,
no database requirement and no extra permissions.

- Profiles are stored per `(project_id, profile_id, version)`, start
  `pending`, are immutable per version and require the `admin` role to
  register, list, get, approve, select or archive. Selecting requires an
  `approved` version; the approved body is copied into the project snapshot
  and audited. Stored rows and snapshots are revalidated fail-closed on read
  (body schema, role baselines, `content_hash`, snapshot agreement).
- Profile body fields: `display_name`, optional `prompts`
  (`worker`/`reviewer`/`pm`), `commands` (`build`/`test`/`lint`/`smoke`/`ci`),
  `database` (`required`, `engine`, allowed `WORKER_DB_*` env names),
  `validation` phases by kind and optional `permissions` per role. When a
  selected profile exists, its approved validation/CI/smoke definitions are
  authoritative over legacy project fields.
- `permissions` lists per-role tool names intersected with the static role
  surface; omissions of runtime-required tools are rejected at registration,
  and a profile denial returns non-fatal `profile_forbidden` (distinct from
  role/scope `forbidden`).
- Every claim result (including `claimed: false` from review/validation) and
  project responses include `effective_profile`. Presets are
  `profiles/core/1.json` and `profiles/exodus/1.json`; register, review
  `get_profile`, approve and select them as the operator. Profiles are
  separate from project stacks.

### Project-owned worker stacks

Each active project repository may supply its own worker stack at the root.
Validation rules and the manifest contract are documented in
[docs/stacks.md](docs/stacks.md):

- Discovery runs once at registration and on explicit `update_project` with
  `refresh_stack: true`. It looks for an optional root `Dockerfile` (256 KiB
  limit), at most one root compose file among `docker-compose.yml`,
  `docker-compose.yaml`, `compose.yml`, `compose.yaml` (1 MiB), and an
  optional `.agentic-heaven/stack.json` manifest (64 KiB). Without stack
  files, or with legacy/empty stored descriptors, the neutral `generic`
  descriptor applies.
- The manifest version 1 has exactly `version`, `services` (1..64 with
  `name` and `role` in `server|client|database|other`) and `endpoints`
  (declared service, safe uppercase `host_env`/`port_env` names and port
  1..65535). Endpoints never carry values, credentials or secrets; sensitive
  names and platform/package reserved keys are rejected. With compose, service
  names must match exactly; Dockerfile-only requires one service.
- Validation is fail-closed and never executes repository code: symlink
  components, non-regular/oversized files, invalid UTF-8/JSON, path escapes,
  host bind mounts, external volumes, Docker socket references, flow
  collections, anchors/aliases/merge keys/tags, and unsafe compose features
  are rejected. Compose support is a strict block-style YAML subset, not full
  Compose semantics.
- The normalized descriptor is stored in `projects.stack_json` (empty legacy
  rows read as generic) and revalidated on every read; corruption returns
  `internal_error`. It is returned as `stack` in project and claim responses
  (worker, reviewer, validator including empty claims). The worker prompt
  lists the stack; the worker child and validator phase environments receive
  only declared, safe endpoint host/port variable names present in their own
  environment. PM reads `stack` from project responses.
- **Deployment limit:** the orchestrator has no Docker socket and does not
  execute or manage the stack. Container build/start/stop, per-project
  networks/volumes, healthchecks, resource limits and isolation are
  deployment-layer responsibilities that must enforce the validated
  descriptor. ZeroClaw remains an unrelated exploratory evaluation
  ([docs/zeroclaw-evaluation.md](docs/zeroclaw-evaluation.md)).

## OpenBot UI

OpenBot is a stateless operator adapter in its own container (frontend in
`openbot/public/`, backend in `native/src/bin/openbot.rs`). It stores no
domain state; stopping it does not affect the control plane, tickets or git.

- **Modes:** workspace mode (`OPENBOT_WORKSPACE_TOKEN`, `wop_` prefix) takes
  precedence over fixed-project mode. In workspace mode each request carries
  an explicit `project_id`; domain routes return HTTP 400 when it is missing
  and mutations return `X-OpenBot-Project`. Legacy mode uses `OWNER_TOKEN`
  and `OPENBOT_PROJECT_ID`; a token for one fixed project is rejected with
  401 by another fixed-project instance.
- **UI behavior:** the Workspace UI selects, creates, edits and archives
  projects, shows a persistent active-project banner, uses native `<dialog>`
  confirmations for ticket promotion, approval decisions and project
  mutations, and keeps archived projects read-only. Switching projects
  synchronously clears tickets, status/PRs, counters, approvals, artifacts,
  chat/editor drafts and unsent selections; pending or failed responses for
  the previous selection cannot render old data. Project creation
  auto-selects the new project, while a manual selection made during a
  post-create list refresh is preserved. The browser stores only the selected
  `project_id` in `localStorage`; the access token stays in memory and is sent
  only in the `Authorization` header (the server also accepts
  `x-openbot-token` for existing clients), never in query strings.
- **API:** `GET /health`; `GET /api/status`; `GET/POST /api/chat`;
  `GET /api/approvals`; `POST /api/approvals/decide`;
  `GET /api/tickets`; `POST /api/tickets/:id/ready`; `GET /api/prs`;
  `GET /api/prs/:id/diff`; `GET /api/artifacts` and
  `GET /api/artifacts/:id[/content]` (safe image mime, decoded base64,
  `nosniff` and sandbox CSP); project lifecycle routes
  `GET /api/projects`, `GET /api/project?project_id=...`,
  `POST /api/projects`, `PATCH /api/projects/:id`,
  `POST /api/projects/:id/archive`. Errors map to 400/401/403/404/409/502
  without taking OpenBot down; `/health` and the UI still serve when the
  control plane is down at boot.
- **Rendered UI test:** `openbot/test/rendered/README.md` documents the
  optional test, run separately from `npm test`:
  `OPENBOT_BIN="$PWD/native/target/debug/openbot" sh openbot/test/rendered/run.sh`.
  It needs Bubblewrap, Xvfb, xauth, Mesa, `electron44` and unprivileged user
  and network namespaces; the renderer is sandboxed with loopback-only access
  and the test fails if namespaces or the sandbox are unavailable. It
  verifies fixed-project cross-token 401, workspace switching with held
  responses, clearing of old views/drafts, cleared state on network failure
  and retry, and preserved manual selection during post-create refresh. It
  uses a local MCP fixture: it does not by itself prove orchestrator
  authorization or ticket mutation behavior, which are covered by the
  OpenBot unit/HTTP tests and Rust tests.

## Backup and restore

The runbook in [docs/upgrades/u4b.md](docs/upgrades/u4b.md) covers upgrades,
backups, restore verification and legacy volume recovery. Key behavior:

- **Online SQLite backup:** `orchestrator --db DB backup-db --out-dir DIR`
  uses `VACUUM INTO` with a busy timeout, so it is safe against the live WAL
  database without downtime. Each backup writes `<name>.db` and an adjacent
  `<name>.db.manifest.json` containing size, SHA-256, schema hash, integrity
  result and per-table row counts. The manifest is fsynced and atomically
  renamed; if manifest writing fails, the partial database is removed.
  `deploy/u4b-migration.sh backup [--backup-dir DIR]` wraps this in a
  one-shot container and records a volume inventory in `volumes.txt`.
  Copy the backup **and manifest together** off-host.
- **Verify and simulate:** `verify-backup --file FILE` checks the manifest,
  size, SHA-256, SQLite integrity, schema hash and table counts;
  `simulate-restore --file FILE [--work-dir DIR]` copies the backup to a
  disposable directory, runs current `Database::new` migrations and reports
  pre/post counts and schema hashes. Both commands dispatch before
  `OrchestratorService::new` and never open or create the live database.
  Compose wrappers: `deploy/u4b-migration.sh simulate --backup FILE`.
- **Restore locking:** `serve` holds an exclusive advisory lock on
  `<db>.lock` for its lifetime. `restore-backup` apply acquires the same lock
  non-blocking and fails with `invalid_state` while the service or another
  restore runs. Apply also holds an exclusive SQLite locking connection and
  pending WAL checkpoint across the pre-restore copy
  (`<db>.pre-restore-<timestamp>.bak`), atomic rename and sidecar cleanup, and
  rejects a target locked by another writer. Replacing an existing target
  requires `--replace`; without it the command returns `conflict` (409), even
  for a dry-run. Dry-run (`restore-backup ... --dry-run --replace`, or the
  helper without `--apply`) plans and verifies without modifying the target,
  creating a pre-restore copy, or creating the lock file or target. The
  compose helper additionally refuses while the `orchestrator` container is
  running.
- **Volumes:** SQLite backup excludes Docker volumes; `volumes.txt` is only a
  best-effort logical list. Verify the effective Compose mapping and archive
  eligible volumes manually with writers stopped. The helper's volume restore
  is destructive and requires **all three** flags
  `--replace-volumes --apply --confirm-restore`. It supports **legacy
  installations only** (default `local` volumes named `<project>_<logical>`
  with matching Compose labels, no custom/external/bind options, default
  `/data` database and optional `orchestrator-workspace` mount). It ignores an
  `orchestrator-data` tar to preserve SQLite, requires at least one other
  volume tar, and does not migrate project-scoped volume assignments or lock
  against concurrent Docker changes. Check archive provenance yourself; there
  is no atomic rollback across volumes. **Never run
  `docker compose down -v`.**

For [project volumes](docs/upgrades/u4c-volumes.md), preserve the original
Compose project name, file list, profiles and assignments for backup and
restore. SQLite backup, verification, simulation and database-only restore
remain available; they do not recover worker state or volume archives.

## Tests and validation

Local verification is split by component and by end-to-end flow:

- **Orchestrator:** `cargo test --locked` in `orchestrator/` covers domain,
  MCP/CLI, workspace/CI sandbox, profiles (`phase_u4a.rs`), workspace/backup/
  locking (`phase_u4b*.rs`), proxy/project isolation (`phase_u4c.rs`),
  queue ordering (`phase_u4d.rs`), single lease (`single_lease.rs`),
  project stacks (`phase_u4f*.rs`), workspace CI/security and artifacts.
  The sandbox tests require Bubblewrap and a delegated cgroup v2; they fail
  closed if unavailable.
- **Native and Node suites:** `cargo test --locked --manifest-path
  native/Cargo.toml`, model-proxy tests and the reviewer, PM, OpenBot,
  validator and worker suites listed under [Local setup](#local-setup-and-development).
  Worker tests include `worker.recovery.test.js` (re-claim,
  `lease_expired`, transferred lease, stale state, replay and renewal),
  `worker.q-delivery.test.js` (PR receipt validation and re-listing on
  conflicts/`invalid_state`) and `worker.e2e.test.js` (claim replay, delivery
  reconciliation, Q recovery and Bolt recovery/fencing tests when `BOLT_DIR`
  is provided).
- **Compose composition:** `node --test e2e/proxy-compose.test.mjs` renders
  Compose with `docker compose --env-file /dev/null ... config --format json`
  for both profiles and override combinations. It does not exercise Docker
  Engine log rotation or network routing.
- **Compose end-to-end:** `bash e2e/run.sh` (Linux, Compose >= 2.24.4,
  delegated cgroup v2) builds the production images and uses a temporary
  project `phase-h-$$-$RANDOM`, `--env-file /dev/null` (ignoring
  `deploy/.env`), a synthetic Git repo and local model responses. It creates
  a temporary sub-cgroup, removes its volumes and sub-cgroup on exit, and
  checks `PHASE_Q_CHAT_OK` (PM response via OpenBot), `PHASE_H_ONE_OK`
  (claim, commit, PR, CI with Bubblewrap, five validator phases, PNG reading,
  reviewer, owner approval and local merge) and `PHASE_H_TWO_OK` (two authors
  with distinct tickets/branches/commits and isolated volumes/display/db).
  It does not access GitHub or compile the Exodus product.
- **Optional Bolt E2E:** set `BOLT_ARCHIVE` to the path printed by
  `bash e2e/bolt-runtime.sh --archive` and optionally
  `BOLT_VARIANT=jit` (default) or `default`. The helper resolves the latest
  stable official signed Pi-Bolt release dynamically, verifies the release
  key fingerprint and Ed25519 signature over `SHA256SUMS`, and checks the
  signed archive SHA-256; no version or hash is pinned. The test mounts the
  archive read-only in temporary workers and expects `PHASE_S_BOLT_OK` with
  two overlapping sessions. Production Compose remains Q by default; Bolt
  requires a local project (no GitHub remote). On Ubuntu AppArmor hosts,
  `E2E_APPARMOR=1` loads an E2E-only Bubblewrap profile; it is not a
  deployment setting.
- **Optional rendered OpenBot test:** described under [OpenBot UI](#openbot-ui);
  it is not part of `npm test` and does not replace the OpenBot unit/HTTP or
  Rust tests.

### CI workflow

This repository's `.github/workflows/ci.yml` runs `infra-ci` on ready PRs to
`main` and pushes to `main`: there are nine functional jobs (`native`,
`phase-h`, `orchestrator`, `model-proxy`, `worker`, `validator`, `reviewer`,
`pm`, `openbot`) plus the `security` check. Draft PRs skip the functional
jobs. Pi-Bolt is resolved dynamically in CI, and a weekly `main` run checks
the latest signed release and security audit. The Dependabot review workflow is
separate and runs in the `dependency-review` environment, splitting model
analysis and App publication across distinct jobs/runners so neither receives
both sets of secrets. See [docs/ci.md](docs/ci.md) and
[docs/publication.md](docs/publication.md).

Operator checks for a ready PR: run the verifier from a trusted copy with
`node e2e/verify-pr-ci.mjs NUMBER`, require zero exit status and use its
printed SHA for the merge condition, check `security` and the independent
review on the same commit. This README does not record or assert hosted CI
results or external approvals for the current branch; those must be checked
on GitHub for the exact head SHA.

## Current limits and gaps

- **Local evidence only here:** the statements above describe code and local
  tests. No hosted CI result, independent external review, deployment
  validation or real provider billing behavior is asserted for this branch.
- **Q remains default:** Pi-Bolt is experimental and opt-in for attempt 1
  only; it needs a verified archive and a disposable local-project
  environment, and ambiguous Bolt states require operator reconciliation. The
  target single-worker Pi-Bolt + Pi Durable design is described in
  [docs/desired-architecture.md](docs/desired-architecture.md), not enabled by
  default in Compose.
- **Queue/lease limits:** queue promotion and single-lease enforcement are
  implemented locally, with schema upgrade caveats. Cross-project scheduling,
  worker process cleanup after lease loss, and reconciliation of external
  effects are explicitly outside the current guarantees.
- **Stacks:** the platform validates and propagates descriptors only; it does
  not run or isolate project containers. The deployment layer must do that.
- **Profiles/OpenBot/stacks authorization:** the rendered OpenBot test uses a
  fixture and does not prove orchestrator authorization; project-scoped token
  and role enforcement live in orchestrator tests. Multi-owner use requires
  separate installations and infrastructure.
- **Backup/restore:** volume archives and project-scoped volume recovery are
  manual and legacy-only; verify provenance and keep backups off-host. The
  helper does not verify worker state.
- **Rust/JS binaries:** compatibility tests may use reference JS
  implementations; native binaries are exercised when `*_BIN` variables are
  supplied. There is no root `package.json`.

## Security

See [SECURITY.md](SECURITY.md). In short: keep MCP, OpenBot and model-proxy on
private networks; use distinct tokens per role, project and environment;
never give agents host access, Docker sockets, GitHub App keys, provider keys
or production secrets; use disposable data; and for projects from different
owners use separate installations, credentials, networks, volumes and caches.
The baseline Compose shares the read-only source cache between processes, and
a read-only mount still allows reading. The agent process executes project
code and receives access to its development database; the container and
per-role environment are the boundary. Report vulnerabilities privately as
described in [SECURITY.md](SECURITY.md).

## Documentation links

- [Desired architecture](docs/desired-architecture.md) — single worker,
  full harness, queue target and limits.
- [Blueprint / roadmap](docs/blueprint.md) — phases, decisions and history.
- [Versioned profiles](docs/profiles.md) ·
  [Project stacks](docs/stacks.md)
- [U.4d queue](docs/u4d-queue.md) ·
  [U.4d single lease](docs/u4d-single-lease.md)
- [Pi-Bolt worker](docs/bolt-worker.md) ·
  [Pi lab notes](e2e/pi-lab/README.md) ·
  [Sandbox R.2](docs/sandbox-r2.md)
- [U.4b upgrade, backup and restore](docs/upgrades/u4b.md)
- U.4c overrides: [cache](docs/upgrades/u4c-cache.md) ·
  [logs](docs/upgrades/u4c-logs.md) ·
  [networks](docs/upgrades/u4c-networks.md) ·
  [volumes](docs/upgrades/u4c-volumes.md)
- [OpenBot rendered test](openbot/test/rendered/README.md)
- [CI](docs/ci.md) · [Publication](docs/publication.md) ·
  [ZeroClaw evaluation](docs/zeroclaw-evaluation.md)
- [Security](SECURITY.md) · [MIT License](LICENSE)
