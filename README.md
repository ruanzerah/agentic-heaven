# Agentic Heaven

Local platform to organize tickets, run development agents,
validate changes and review PRs. The Rust orchestrator keeps state in
SQLite and exposes tools via MCP. The first profile is Exodus;
generalization and multi-project support are planned in
[phase U.4](docs/blueprint.md#phase-u4--generalization-and-multiple-projects).

[Architecture](docs/desired-architecture.md) · [Roadmap](docs/blueprint.md) ·
[Profiles](docs/profiles.md) · [Project stacks](docs/stacks.md) ·
[U.4b upgrade and backup](docs/upgrades/u4b.md) ·
[CI](docs/ci.md) · [Security](SECURITY.md) · [MIT License](LICENSE)

The starting point of this `main` is phase R with security fixes.
Phases S (Pi-Bolt), T (recovery) and U (parity) have their own branches.
Examples with `exodus` and the second worker describe the legacy profile.
The goal is one worker with a queue, Pi-Bolt and Pi Durable, exclusively on Linux.

For Compose, copy `deploy/.env.example` to `deploy/.env` if it does not
exist yet, apply `chmod 600 deploy/.env` and set `WORKER1_DB_PASSWORD`,
`WORKER2_DB_PASSWORD` and `OPENBOT_ACCESS_TOKEN` with distinct values
(`openssl rand -hex 32` for each). Both profiles are interpolated.
In existing volumes, also update the MariaDB password.

> Hybrid architecture (phases I to Q): Rust control plane + SQLite +
> MCP + schema of leases, approvals, validations, artifacts and decisions;
> GitHub App adapter with clone/fetch/push via installation token, PR, checks,
> comments/reviews, sync and merge; model-proxy in a separate container with
> aliases/fallback/rate-limit/budget/catalog and deterministic rule engine for
> model/effort recorded in `decisions`; durable worker runner with Pi
> Durable, checkpoint/resume after crash without repeating side effects and
> idempotent PR/lease finalization; separate deterministic validator with
> build/Lua/server-side/visual/smoke phases, Xvfb+XFCE+scrot harness and
> artifacts linked to ticket/PR/validation; review queue with independent reviewer,
> clean context, recorded model decision, invalidation by
> push and sequential merge queue applying only the approved `head_sha`.
> Human PR approval is the default; `--no-human-approval-required` turns it off only
> for dev/tests. PM, OpenBot and the single worker with its ticket queue are
> described in [`docs/blueprint.md`](docs/blueprint.md); examples with the
> legacy second worker remain historical.

## Structure

Use `docker compose -f deploy/docker-compose.yml build` at the repo root.
The build uses additional contexts for the OpenBot UI and the supervisors.
In production only the worker image needs Node. Browser JavaScript
stays in `openbot/public/`. Compatibility tests use
Node 22 and keep previous implementations as a reference outside the
images. `npm test` alone exercises that reference. To test the Rust
binaries, use the variables `REVIEWER_BIN`, `PM_BIN`, `OPENBOT_BIN`, `WORKER_BIN`,
`VALIDATOR_BIN` and `PROXY_BIN` as in the CI `native` job.

The `bash e2e/run.sh` test uses the production images and a simulated
HTTP provider in a separate container. `PHASE_Q_CHAT_OK` confirms the PM response
via OpenBot. The test for OpenBot before continuing with CI, validation,
review, human approval and local merge. The one and two worker tests
continue using a synthetic repository.

Local proxy measurement (`e2e/proxy-benchmark.mjs`): three rounds of 300
sequential GETs to `/admin/status` after 30 warmup calls,
one provider and six aliases, in a container without external network. Medians:

| Process | Final RSS (KiB) | Time for 300 calls (ms) | CPU (ticks) |
|---|---:|---:|---:|
| Node 22 reference | 88.948 | 157 | 9 |
| Rust release | 5.844 | 104 | 1 |

The time includes the local HTTP client. CPU ticks have low resolution
in this short test. The measurement covers only the status query, without inference,
streaming or agent work.

```text
orchestrator/        Rust crate (MCP HTTP/JSON-RPC + SQLite + admin CLI)
  src/               lib, MCP server, service, SQL schema, git workspace, sanitized CI
  tests/             domain, MCP, CLI, workspace/CI and Phase A/B/C tests
native/              Rust binaries: model-proxy, worker, validator, reviewer, pm and openbot
model-proxy/         initial providers/models configuration and HTTP tests
worker/              Node child (Pi Durable + Code Mode, tools and checkout), image and tests
validator/           image, visual harness and validation tests
reviewer/            reviewer compatibility tests
pm/                  PM/Brainstormer compatibility tests
openbot/             operator container/mobile client (chat, status, artifacts/screenshots, approvals, manual ready)
docs/                blueprint and architecture decisions
deploy/              local compose, sandbox seccomp and container configuration
.github/workflows/   CI of the infra repo itself
.runtime/            (gitignored) local database, logs, checkouts and artifacts
```

## Principles

- **MCP is the control plane.** Agents (PM, workers, reviewer, validator) and
  OpenBot talk to the orchestrator via MCP HTTP. Shell/CLI serves only for bootstrap
  and administrative operation.
- **SQLite is the operational source of truth**: tickets, leases, durable runs,
  PRs, reviews, CI, approvals, validations, artifacts, decisions and audit.
- **Git is the source of truth for code.** Branches/PRs and merge remain in the Exodus repo;
  the orchestrator coordinates and records.
- **Clean context per role/attempt.** Worker/reviewer/PM receive their own
  project-scoped tokens; the reviewer never reviews its own PR.
- **No credentials in agents.** Workers do not receive provider keys or GitHub App
  tokens. The model-proxy (Phase C) and GitHub adapter (Phase B) stay out of
  their reach.
- **Project-owned stacks, platform-owned safety.** Each project repository may
  declare a root `Dockerfile` and/or compose stack plus an optional
  `.agentic-heaven/stack.json`. The platform validates it fail-closed, keeps the
  validator, agents and control plane generic, and propagates only declared
  endpoint env names; see [`docs/stacks.md`](docs/stacks.md).
- **Human approval does not block execution.** The queue of PRs awaiting the operator
  does not prevent workers from moving on to the next tickets; merge is sequential.

## Phase A: what already exists

### Schema and service

- Projects with `ticket_ready_mode` (`manual` | `auto`), `human_approval_required`
  (default `true`; use `false` explicitly in dev/tests), `github_repo`, CI and
  smoke config.
- Tickets with `difficulty`, `priority`, `attempts`, dependencies and validated
  transitions. In `auto` mode, the PM can create/promote tickets to `ready`; in
  `manual` mode, `backlog -> ready` requires the operator/admin.
- **Leases and durable runs**: atomic `claim_ticket`, `renew_lease`,
  `release_lease`, `list_agent_runs`. Expired lease is recovered on the next claim
  (old run becomes `abandoned`, `attempts` increments, `durable_task_id` is
  preserved/updated).
- **Approval queue**: `request_approval`, `list_approvals`, `decide_approval`
  (batch). Approvals are linked to the PR `head_sha`; new push marks
  pending/approved ones as `stale`. With `human_approval_required=true` (default), merge
  requires valid approval for the current head.
- **Validations and artifacts**: `request_validation`, `claim_validation`,
  `record_validation`, `list_validations`, `register_artifact`, `list_artifacts`
  (screenshots, logs, reports linked to ticket/PR/validation). `validation_config`
  in the project defines ordered phases (`build|lua|server|visual|smoke`), `cwd`,
  timeout, env and screenshots; the claim returns the trusted cache
  (`checkout_source`/`checkout_source_relative`), never a worker worktree, and
  the merge gate blocks pending/running/failed validation or missing mandatory
  validation for the current `head_sha`.
- **Model decisions**: `select_model` runs the deterministic rule engine
  (alias, effort, applied rule, context policy, fallback and details) and
  persists to `decisions`; `record_decision`, `list_decisions` remain
  available for manual decisions/audit. `claim_ticket` selects and
  automatically records the worker decision in the same claim transaction.
  `model_policy` in the project allows persistent overrides per role
  (`overrides.<role> = {alias, effort?, ignore_budget?}`).
- **Review/CI/merge**: independent review, invalidation by push, conflict via
  `git merge-tree`, CI in a disposable copy with sanitized environment and
  bubblewrap sandbox (no network, read-only rootfs, no `/proc`, `/data`, `/home`, `/root`,
  `/run` or `/sys`; fails closed if the sandbox is unavailable and the isolation
  test itself fails if `bwrap` cannot create namespaces), smoke with
  automatic hotfix and audit. Rigid limits per run via `ci_config`
  (defaults: `memory_mb=2048`, `cpu_secs=300`, `max_processes=256`,
  `max_file_mb=256`, `max_files=1024`, `max_disk_mb=1024`,
  `max_disk_files=32768`): each bubblewrap CI runs in a **dedicated cgroup v2**
  with `memory.max`, `memory.swap.max=0`, `memory.oom.group=1`, `pids.max`,
  `cpu.max` (1 aggregated CPU) and CPU budget checked via `cpu.stat`;
  `RLIMIT_AS`/`CPU`/`NPROC`/`FSIZE`/`NOFILE`/`CORE` per process; and tmpfs with
  byte and inode quota for `/`, `/dev`, `/workspace`, `/ci-home` and `/tmp`
  (the checkout is copied from read-only `/ci-src` to tmpfs, nothing is written to the
  host). The timeout kills the cgroup and the entire process group; without a delegated
  cgroup v2 CI fails closed. The compose uses `deploy/seccomp-bubblewrap.json`
  (Docker default profile + only the namespace/mount syscalls that
  bubblewrap needs), `no-new-privileges`, `cap_drop: ALL` +
  `SETUID/SETGID` (the CI process is dropped to uid 10001), read-only rootfs
  and `cgroup: host`; the runtime must allow unprivileged user namespaces.
  `merge_pr_git` only marks PR/ticket as merged/done after the real
  `git merge`, reverting the merge if finalization fails.

### Phase B: GitHub App

The adapter (`orchestrator/src/github.rs` + integration in `service.rs`/`workspace.rs`)
uses the `app-exodus-bot` App to talk to GitHub on behalf of the installation:

- **Credentials only in the control plane**: `GITHUB_APP_ID`,
  `GITHUB_APP_INSTALLATION_ID` (optional installation pin) and
  `GITHUB_APP_PRIVATE_KEY_B64` (recommended) or `GITHUB_APP_PRIVATE_KEY`.
  The orchestrator signs a short RS256 JWT and exchanges it for a short-lived
  **installation token**. Before issuance it queries the installation for the
  full `owner/repo` and checks any configured pin. A mismatch stops issuance.
  Tokens are restricted to one repository and cached in memory by full name
  within the App client. Workers never receive the key or token.
- **Authenticated Git without persisted secret**: clone/fetch/push use HTTPS with
  `http.<https://host/>.extraheader` passed only in the child git process
  environment (`RemoteAuth`); the token never enters URL, `remote`, persisted config,
  logs or process arguments.
- **Local-only vs GitHub project**: a project without `github_repo` remains 100%
  local (`open_pr` returns `github_sync: local_only`). A project with
  `github_repo` uses the App and **fails closed** (`github_not_configured`, HTTP
  503) if credentials are missing/invalid, without writing an orphan PR.
- **`open_pr`**: the worker exports the branch from the checkout as an atomic git bundle
  at `incoming/<project>/<branch>.bundle`; the control plane validates the file
  (regular, no symlink, 512 MiB limit), imports it into the root-owned cache and
  publishes the branch on GitHub, opens/updates the PR (idempotent by branch) and creates
  the `orchestrator/ci` check run `in_progress`; the local PR stores
  `github_pr_number`/`github_pr_url`.
- **`tick`**: when observing a new `head_sha` of a linked PR, imports the worker bundle
  into the cache, publishes the branch on GitHub before applying `push_observed`
  (which invalidates old reviews/approvals and schedules CI for the new head). CI runs
  in a root-owned copy exported from the cache to the observed `head_sha`, never
  in the agent worktree; `complete_ci` mirrors the result to the `orchestrator/ci`
  check run (best-effort, audited on failure).
- **`review_pr`**: the local review is the gate; the result is also mirrored as a
  comment on the GitHub PR (best-effort, audited if it fails).
- **`merge-pr`**: with `github_repo`, requires a linked PR and remote `head_sha` equal
  to the reviewed head, merges via the API with expected `sha` and then updates the
  base branch cache from the remote. `merge_pr_git` also refuses
  (`head_mismatch`) if the branch advanced without `push_observed`/re-review.
  Without `github_repo`, keeps the local git merge with rollback on failure.
- **Admin commands**:
  - `orchestrator --db PATH sync-repo --workspace-root DIR --project-id ID --github-repo owner/repo --direction pull|push`
    requires an active project whose registered `github_repo` matches the
    requested repository (case-insensitive). Registration and updates normalize
    a trailing `.git` and reject invalid names. Correct invalid legacy values
    before updating other settings. Projects with linked GitHub PRs (including
    closed PRs) cannot switch or clear repositories. Case-only updates keep the
    original spelling so the cache URL stays stable. Use `--source DIR` for
    local caches; local pulls cannot replace refs in a GitHub cache;
  - `github-sync-pr --token ADMIN --project-id ID --pr-id PR`: publishes branch,
    opens/updates PR and applies `push_observed` if the head changed;
  - `github-sync-pr ... --from-remote`: reads the remote head, brings the branch to the
    cache and applies `push_observed` (invalidates old reviews/approvals/CI);
  - `github-pr-status --token ADMIN --project-id ID --pr-id PR`: reads the PR, remote
    reviews and check-runs.
- **Local configuration**: copy `deploy/.env.example` to `deploy/.env`
  (ignored by git), fill in the IDs and the base64 key
  (`base64 -w0 app-exodus-bot.private-key.pem`), and start the compose. The compose
  passes these variables only to the `orchestrator` service. Migrations add
  the new columns (`prs.title/description/github_pr_number/github_pr_url`,
  `ci_runs.github_check_run_id`) automatically in existing databases.

### Phase C: model-proxy and rule engine

**Model-proxy** (`native/src/bin/model-proxy.rs`, separate Rust container):

- Agents receive `MODEL_PROXY_URL` and optionally one `MODEL_PROXY_TOKEN`.
  Only the proxy receives provider keys and the project maps. The orchestrator
  uses the admin token to read status with `X-Model-Project: <project_id>`.
- Configure the proxy with JSON maps, for example
  `MODEL_PROXY_PROJECT_TOKENS='{"alpha":"<random-alpha>","beta":"<random-beta>"}'`
  and `MODEL_PROXY_PROJECTS='{"alpha":{"budget_usd":25,"rate_limit_rpm":10,"max_concurrent":2}}'`.
  Each policy needs a token from the first map or its own `token` field. Generate
  unique values with `openssl rand -hex 32`; the admin token and `local` are reserved.
  In Compose set `WORKER1_MODEL_PROXY_TOKEN`, `WORKER2_MODEL_PROXY_TOKEN`,
  `REVIEWER_MODEL_PROXY_TOKEN` and `PM_MODEL_PROXY_TOKEN` to match each agent's
  project. Only the bearer credential identifies the project for `/v1/*`.
- Each project inherits the global budget unless overridden (zero disables it).
  Each project/provider pair has its own queue and RPM/concurrency limits;
  project caps can tighten provider defaults. Aggregate provider traffic can grow
  with the project count. Provider deletion and changes to RPM or concurrency
  return HTTP 409 while work is active, queued or within the RPM interval.
  Retry after the provider is idle. Keep one proxy writer per data volume. Back up
  `usage-<project_id>.json` alongside legacy `usage.json`; rotating a token
  preserves accounting. Admin status and usage include a `projects` map; the
  project header selects one view (unknown project: 404 with maps configured).
- **Authenticated installations:** add `-f deploy/project-proxy.yml` after
  `-f deploy/docker-compose.yml` for all Compose operations, or set
  `MODEL_PROXY_REQUIRE_PROJECT_TOKEN=1` directly on the proxy process.
  Configure the maps and agent tokens above first. The proxy refuses to start
  in this mode without a project and rejects mode values other than `0` or `1`.
  All `/v1/` routes including model discovery require a project bearer token.
  Health checks stay public; admin routes still require the admin credential.
  Verify anonymous model discovery returns 401 and each agent receives 200
  with its own token. Check usage against the intended project: presenting
  another valid token selects its account. Keep the proxy private and limit
  distribution of each token. Removing the override and recreating the proxy
  restores anonymous access; restrict ingress before rollback.
- **Legacy access (unset or `0`):** requests without Authorization use the separate
  default budget. Invalid credentials return 401; the SDK placeholder `Bearer local`
  works only without projects. Restrict proxy access to trusted clients and
  require credentials at ingress where anonymous spending must be prevented.
  A project token is available to its inference process; isolate it from other
  projects and keep secrets out of logs and rendered Compose output.
- OpenAI-compatible routes `/v1/chat/completions` and `/v1/responses`, `/v1/models`
  and `/health`. Providers configured by `wire` (`chat`, `responses`, `auto`)
  are adapted in both directions (including SSE streaming and tools); `responses-only`
  providers receive automatic translation.
- Aliases (`planner`, `worker-fast`, `worker-standard`, `worker-deep`, `reviewer`,
  `reviewer-deep`, `validator`, `budget`, or added by the operator) point
  to an ordered list of targets with fallback, inject `effort`
  (`reasoning_effort`/`reasoning.effort`) and support header/UA override.
- Per-provider rate limit (RPM + concurrency, FIFO queue bounded by
  quantity (`MODEL_PROXY_MAX_QUEUE`, default 32) and bytes
  (`MODEL_PROXY_MAX_QUEUE_BYTES`, default 64 MiB): `max_concurrent` (integer
  >= 1) applies even without RPM and the slot is retained until the end of response/streaming consumption;
  excess receives HTTP 429 `queue_full` and requests from disconnected clients
  leave the queue; by default retry on the same target for 429/502/503/504 and fallback to the
  next target on eligible errors.
- Set `MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX=1` on the proxy to stop both retry and
  fallback when a provider returns HTTP 500–599 for a chat or responses POST,
  including streaming requests before a successful stream starts. The proxy
  records the estimated usage once, releases the reservation and returns the
  original status with `error.type=upstream_ambiguous`, omitting the provider
  body and `Retry-After`. A provider may already have accepted the request.
  Disable automatic client retries for this error and reconcile provider usage
  before resubmitting. The estimate cannot establish actual billing or prevent
  replay by a caller after restart. HTTP 429, pre-connection failures and catalog
  sync retain their existing behavior. Unset or `0` preserves the default;
  other values besides `0` and `1` fail startup.
- Admin API at `/admin/*` protected by `MODEL_PROXY_ADMIN_TOKEN`
  (`/admin/status`, provider/alias CRUD, `/admin/sync-catalog`,
  `/admin/catalog`, `/admin/usage`); providers/aliases persist in the volume as
  `0600` JSON, keys never appear in status.
- Catalog synchronized from the providers' `/models` endpoints (startup, every
  `MODEL_PROXY_CATALOG_SYNC_SECS` and on demand), normalizing context,
  reasoning efforts and pricing; failure preserves the last good catalog.
- Usage/cost per alias/provider; with `MODEL_PROXY_BUDGET_USD` active, each
  call reserves the estimated cost before entering the rate limiter queue and
  revalidates the budget when leaving the queue (estimate uses request `max_tokens`/
  `max_output_tokens` or `MODEL_PROXY_BUDGET_DEFAULT_OUTPUT_TOKENS`,
  default 1024). Models without price are blocked with HTTP 402
  `pricing_missing` and become unavailable in `/admin/status`; configure price
  via `target.pricing` (per model in the alias), `provider.pricing` (fallback) or
  pricing from the synchronized catalog (partial prices without input and output are
  rejected/ignored). Ambiguous transport failures after sending the
  request are charged at the reserved estimate and end the request
  without retry or fallback (avoids duplication); pre-connection failures (e.g.
  `ECONNREFUSED`) are not charged and may try the next target. SSE
  events accept LF and CRLF terminators. With budget active, chat streaming requests
  `stream_options.include_usage` from the provider; if usage is missing, or on
  disconnect/stream failure before or after client headers, the proxy
  accounts for the available partial usage or the conservative reservation estimate.
  Once the budget is exhausted, expensive aliases receive HTTP 402 `budget_exhausted` and only
  the `MODEL_PROXY_BUDGET_ALIAS` alias (default `budget`) remains allowed.
- Seed configuration in `model-proxy/config.example.json`; the compose starts the
  `model-proxy` service with its own volume and injects `MODEL_PROXY_ADMIN_URL`/
  `MODEL_PROXY_ADMIN_TOKEN` only in the `orchestrator`.

**Deterministic rule engine** (`orchestrator/src/rule_engine.rs`):

- Precedence: base rules per role/facts -> manual override (admin argument
  `manual_override` `alias[:effort]` or `model_policy.overrides.<role>` policy)
  -> budget exhausted in the proxy (downgrade to the budget alias + `low` effort,
  unless an override with `ignore_budget`, which avoids only that local downgrade;
  the proxy remains authoritative and responds HTTP 402 `budget_exhausted` for
  any alias other than the budget alias while spending is exhausted,
  i.e. `ignore_budget` does not bypass the proxy block) -> availability
  in the proxy (fallback chain; fails closed `model_unavailable` HTTP 503 if
  no alias is available).
- Worker scores difficulty (`easy=1`, `normal=2`, `hard=3`) + attempts/failures
  + diff size (lines/files) + risk areas (`server`, `protocol`,
  `database`, `auth`, `client`, `ci`, ...) + visual validation: `<=2` ->
  `worker-fast/low`, `3..4` -> `worker-standard/medium`, `>=5` ->
  `worker-deep/high`; `attempts>=3` or `failures>=2` forces
  `worker-deep/high` (`worker_retry_escalation`).
- Reviewer starts at `reviewer/high`, escalates to `reviewer-deep/high` on a
  complex/visual/retry/risk-area diff; validator uses `low` effort (or `medium`
  with visual validation); PM uses `planner/high`; unknown role falls to
  `worker-standard/medium`.
- The availability/budget snapshot comes from the proxy `/admin/status` using
  `MODEL_PROXY_ADMIN_URL`/`MODEL_PROXY_ADMIN_TOKEN` (or derived from
  `MODEL_PROXY_URL`); without a configured/unreachable proxy the check is recorded
  as unverified and deterministic rules continue. With a configured proxy, an absent/false alias
  is unavailable.
- Each decision is written to `decisions` with applied rule, clean context,
  fallback and proxy metadata; `select_model` only accepts a role equal to the token
  (or admin) and `manual_override` requires an admin token.

### Phase D: durable worker (Pi Durable)

**Mandatory spike (complete)**: Pi-Bolt was evaluated in headless mode
(JSON/RPC/CLI) and `pi-durable` was exercised with SQLite storage, custom
provider pointing to model-proxy, `CodingTools`, own tools and resumption
after `SIGKILL` in the middle of a long `bash`. `harness.resume()` resumed the same
conversation/task and the interrupted tool was not re-executed (effect counter
stayed at 1); the model received the `interrupted` result and concluded. **Decision**:
the worker runner uses Pi Durable directly (not Pi-Bolt) because
Pi-Bolt session resumption does not guarantee absence of duplicate effects in
tool calls; the alternative planned in the blueprint (`pi-agent-core`/`pi-durable`)
was adopted.

Phase S adds an opt-in Pi-Bolt candidate on the first attempt
(`WORKER_EXECUTOR=bolt`), keeping Q as the default and as a fallback on
subsequent attempts. Bolt does not use session resumption yet; history
stays per attempt and delivery is mediated by the Rust supervisor. Target
approved on 2026-12-21: a single worker with full Pi-Bolt + Pi Durable and a
ticket queue; the Q fallback remains only until phase T. Details, parity and
limits in [docs/bolt-worker.md](docs/bolt-worker.md) and
[docs/desired-architecture.md](docs/desired-architecture.md).

**Runner** (`native/src/bin/worker.rs`, Node >= 22.19 child in `worker/`):

- The Rust supervisor holds the MCP token and claim state. It starts the child
  via `setpriv`, with a closed environment and line JSON IPC (4 MiB per received
  message). The supervisor binds `open_pr` arguments to the claim ticket and branch
  and fixes the `post_chat` identity.
- Code Mode combines conversation tools in QuickJS/WASM. The worker pins
  `pi-durable` and `pi-codemode` at 1.10.0. 64 MiB VM limit and a 60 s
  deadline counted from `startedAt`, including on resumption. `models` disabled.
  The journal helps on resumption; check external state after interruptions.

- Environment: `PROJECT_ID`, `WORKER_ID`, `AGENT_ID`, `ORCHESTRATOR_TOKEN`
  (worker token scoped to the project), `ORCHESTRATOR_MCP_URL` (default
  `http://orchestrator:8765/mcp`), `MODEL_PROXY_URL` (default
  `http://model-proxy:4000/v1`), `WORKER_WORKSPACE_ROOT` (default
  `/workspace`), `WORKER_SHARED_ROOT` (default `WORKER_WORKSPACE_ROOT`),
  `WORKER_DATA_DIR` (default `/data`), optional
  `WORKER_SOURCE_REPO`, `WORKER_ONCE=1`, `WORKER_TICKET_ID`,
  `WORKER_LEASE_SECONDS`, `WORKER_RENEW_INTERVAL_MS`, `WORKER_IDLE_POLL_MS`,
  `WORKER_MCP_TIMEOUT_MS`, `WORKER_MAX_TURNS`,
  `WORKER_MODEL_CONTEXT_WINDOW`, `WORKER_MODEL_MAX_TOKENS`,
  `WORKER_EXECUTOR` (`q` default or `bolt` on the first attempt; see
  [docs/bolt-worker.md](docs/bolt-worker.md)), `WORKER_LOG_LEVEL`.
- `claim_ticket` creates atomic `state.json` (`0600`: ticket, branch, attempt,
  `durable_task_id`, lease, run, `model_decision`, deterministic `request_id`
  `worker:<durable_task_id>:initial`). Each ticket/attempt uses its own
  Pi Durable conversation (`<data>/agent/durable.sqlite`); crash in the middle of the conversation
  reopens the same conversation and resends the submission with the same `requestId`
  (dedup), without creating a new task. `changes_requested`/new attempt = new
  clean conversation.
- Model/effort comes from the rule engine in the claim: alias becomes custom model of
  `model-proxy` provider (pi-ai `openai-completions`, `reasoning:true`) and
  `effort` (`low|medium|high`) becomes `thinkingLevel`, sending
  `reasoning_effort` to the proxy; the worker never receives provider keys.
- Tools: `CodingTools` (read/write/edit/bash) + `open_pr` (commit `git add -A`
  + `commit --allow-empty` and idempotent `open_pr` per branch/open PR) and
  `post_chat` (sender = worker agent). When finishing `done`, the finalizer
  guarantees the open PR (if the model did not call `open_pr`), releases lease
  `completed` and clears state; definitive failure releases `failed` (ticket returns
  to `ready`) and clears state.
- Lease: the supervisor renews periodically and aborts the conversation on loss of
  ownership (`forbidden`/`lease_expired`/`not_found`/local timeout). On resumption,
  a still-valid lease is renewed; an expired/absent lease triggers an explicit re-claim
  with `ticket_id` + `durable_task_id` preserving branch/conversation when the
  ticket is `ready`/`in_progress`; if the ticket already left for
  `in_review`/`done`/`changes_requested`/`blocked`, local state is shut down
  idempotently without claim. `SIGTERM` aborts, preserves state and exits 0.
- Checkout: `<workspace>/worktrees/<project>/agent-<agent_id>` cloned from a visible
  repo (`WORKER_SOURCE_REPO`, cache `<shared>/repos/<project>` or
  registered `repo_path` with `/data/workspace/` -> `<shared>/` remap);
  branch `feat/<slug>-attempt-<n>`. Worker writes with
  `core.sharedRepository=group` and umask `007` (gid `10001`) and, when opening the PR,
  exports the branch as an atomic bundle at
  `<shared>/incoming/<project>/<branch>.bundle` (mode `660`). The
  orchestrator imports that inert file into the root-owned cache; it never
  runs git in a checkout writable by the agent (no `diff.external`, filters,
  `textconv` or worktree hooks).
- Tests (`worker/test/`): unit + e2e with mock MCP HTTP, mock SSE model
  and temporary git repo, including `SIGKILL`/resumption without duplicating `bash`,
  expired lease/re-claim, lost lease, stale state post-release,
  `turn_limit`, `SIGTERM`, explicit/automatic `open_pr`, claim retry with
  `claim_key` after lost response, absence of token/secrets in the environment
  of model commands and config validation.

### Phase E: deterministic validator

**Runner** (`native/src/bin/validator.rs`, harness in `validator/bin/`):

- Environment: `ORCHESTRATOR_MCP_URL`, `ORCHESTRATOR_TOKEN` (`validator` role
  token), `VALIDATOR_PROJECT_ID`, `VALIDATOR_AGENT_ID`,
  `VALIDATOR_SOURCE_ROOT` (default `/workspace` in the container/`/workspace-src`
  in the image), `VALIDATOR_WORK_DIR` (`/work`), `VALIDATOR_ARTIFACTS_DIR`
  (`/artifacts`), `VALIDATOR_VISUAL_SCREEN` (default `1280x800x24`),
  `VALIDATOR_PHASE_PATH`, `VALIDATOR_CHILD_UID`/`VALIDATOR_CHILD_GID`
  (`10001`), `VALIDATOR_ONCE`, `VALIDATOR_POLL_MS`, timeouts, `VALIDATOR_LOG_LEVEL`.
- Supervisor/isolation: the parent process runs as read-only root in the container
  (only `SETUID`/`SETGID`) and holds the MCP token; git clone, phases, file
  helpers and visual harness run as uid/gid `10001` via
  `setpriv --reuid/--regid/--clear-groups`, with a sanitized explicit environment
  (never inherits `ORCHESTRATOR_TOKEN`/credentials). Phase `bash -c`/argv
  receive only declared env + work paths; timeouts and the end of each
  phase kill the entire process group (including descendants left in
  background). Invalid configuration fails closed without executing anything.
- Claim/resume: `claim_validation` is atomic (`BEGIN IMMEDIATE`): resumes its
  own `running` validation before taking another pending one, otherwise takes the
  next `pending`; conflict/invalid state is rejected. On finalization, the
  validator only records results/artifacts of the validation it claimed and
  does not rewrite a terminal result.
- Trusted checkout: clones the root-owned control plane cache
  (`repos/<project>`, mounted read-only at `/workspace-src`) to
  `/work/<project>/<validation_id>/checkout` with isolated git
  (own `HOME`/config, `safe.directory=*`, no persisted remote), does
  exact detached checkout of `head_sha` and checks `HEAD == head_sha`; removes the
  checkout at the end. Never runs git in a worktree writable by the worker.
- Phases: executed in `validation_config.phases` order; each writes
  `phase.log` (stdout/stderr/exit/signal/time/truncation) registered as a
  `log` artifact; failure/timeout stops execution and marks the following ones `skip`;
  progress is recorded via `record_validation` (`running` -> `pass|fail`).
  `cwd` relative is validated against traversal and symlink escaping the checkout.
- Visual: `kind=visual` runs the Exodus scenario inside the infra harness
  (`validator/bin/visual-harness.sh`), which starts Xvfb, lightweight XFCE WM (`xfwm4`),
  exports `DISPLAY`, captures `00-initial`/`99-final` via scrot and offers
  `$VALIDATOR_SCREENSHOT_HELPER <name>` for extra screenshots. Each regular PNG is
  validated (signature/dimensions/hash) and registered as a `screenshot` artifact
  (`mime=image/png`, metadata `phase/filename/width/height/bytes/sha256`).
  Scenario without valid screenshot fails the phase.
- Report/artifacts: at the end writes `validation-report.json` into the validation
  folder in `validator-artifacts` and registers it as a `report` artifact; all
  artifacts are linked to `project_id`, `ticket_id`, `pr_id` and
  `validation_id`.
- Tests (`validator/test/`): unit/e2e with mock MCP HTTP and temporary git repos
  covering exact checkout, phase order/failure/skip/timeout,
  env/token isolation, invalid config/traversal, artifacts and visual harness
  (fake Xvfb/scrot + real smoke in the container with Xvfb/xfwm4/scrot).
- Compose `validator`: image `exodus-infra/validator:local` (Rust +
  build-essential/cmake/lua5.1/git/util-linux + Xvfb/xfwm4/scrot/xdotool),
  read-only rootfs, `cap_drop: ALL` + `SETUID`/`SETGID`, without provider/GitHub/admin keys,
  `orchestrator-workspace` at `/workspace-src:ro`, volumes `validator-work`
  (`/work`) and `validator-artifacts` (`/artifacts`) owned by uid/gid `10001`,
  own `VALIDATOR_TOKEN`.

### Phase F: independent reviewer, review queue and merge queue

**Control plane** (`orchestrator/src/{schema.sql,db.rs,service.rs,schemas.rs,main.rs}`):

- New tables `review_tasks` and `merge_queue`; project gains `auto_merge`
  (default `false`, automatic migration in existing databases).
- `open_pr` (when there is already a valid `head_sha`) and `push_observed` create a
  pending `review_task` for the current head; new push marks previous
  pending/claimed tasks as `stale`, abandons the task's `agent_run` and marks
  active merge queue entries for that PR/head as `stale`.
- `claim_review` is atomic: expires overdue leases returning them to `pending`,
  marks tasks `stale` whose PR closed or whose head changed, resumes its own
  claimed task first (idempotent), never delivers a PR from its own author
  and records the rule engine decision (`reviewer`/`reviewer-deep`) in
  `decisions` + `review_tasks.model_decision_json`. The claim returns full
  context: task, PR, ticket, `head_sha`, diff, latest CI (truncated logs),
  validations, artifacts and `model_decision`.
- `review_pr` accepts `review_task_id`: requires task ownership, same PR/head and
  task not stale/completed; completes the task with `completed_review_id`, ends
  the `agent_run` as `completed`, invalidates other tasks of the same PR/head and,
  on `request_changes`, cancels merge queue entries. `release_review`
  returns the claimed task to `pending` or ends it as `failed`.
- **Approval queue**: `request_approval`/`list_approvals`/`decide_approval`
  (batch) remain non-blocking (other tickets proceed in parallel);
  approvals are linked to `pr_id + head_sha` and become `stale` on new push.
- **Merge queue** (`enqueue_merge`, `list_merge_queue`, `process_merge_queue`):
  sequential FIFO, revalidates open PR/`head_sha`/gate before each merge and
  calls the real merge (`merge_pr_git`), recording `merged`, `stale` or
  `blocked` (a blocked entry does not stop the following ones). Entries in
  `processing` with an expired lease (300s; e.g. crash in the middle of the merge) return
  to `queued` only in `process_merge_queue`/`tick` under the project lock
  and are revalidated before the merge; the lease is renewed in the background while the
  merge runs, an exclusive per-project flock surrounds all processing and the
  mutations that invalidate/enqueue entries (`push_observed`, `enqueue_merge`,
  `request_changes`), and manual merge (`merge_pr`/`merge_pr_git`) also
  serialize on that lock; ownership is rechecked before the
  merge and finalization requires the owning `claim_token` (without overwriting newer
  execution). While there is a valid `processing` entry, the following ones
  wait (strictly sequential queue). Conflict requires
  rebase and new push/re-review. Manual `enqueue_merge` (admin) requires a valid merge gate
  and is idempotent for the same `(pr_id, head_sha)`; with
  `auto_merge=true` the project automatically enqueues when the gate passes
  (after `review_pr` approve, `decide_approval` approve, `record_validation`
  pass or CI pass) and `tick` processes the queue. With `auto_merge=false` (default)
  the queue only runs through explicit `enqueue_merge`/`process_merge_queue`.

**Runner** (`native/src/bin/reviewer.rs`):

- Environment: `ORCHESTRATOR_MCP_URL`, `REVIEWER_TOKEN` (required, `reviewer` role
  token; does not accept fallback to `ORCHESTRATOR_TOKEN`),
  `REVIEWER_PROJECT_ID`, `REVIEWER_AGENT_ID`, `MODEL_PROXY_URL`,
  `REVIEWER_WORK_DIR` (`/work`), `REVIEWER_CHILD_UID`/`REVIEWER_CHILD_GID`
  (`10001`), `REVIEWER_ONCE`, `REVIEWER_POLL_MS`, timeouts,
  `REVIEWER_MAX_TOKENS`, `REVIEWER_MAX_DIFF_CHARS`, `REVIEWER_MAX_CONTEXT_CHARS`,
  `REVIEWER_MAX_COMMENTS`, `REVIEWER_MAX_COMMENT_ISSUE_CHARS`,
  `REVIEWER_MAX_ATTEMPTS`, `REVIEWER_LOG_LEVEL`.
- **Clean context and isolation**: the supervisor process holds the MCP token and
  speaks only `claim_review`/`review_pr`/`release_review`; for each attempt
  it creates a new child (no history) via `reviewer infer` dropped to
  uid/gid `10001` with `setpriv --clear-groups` and a closed explicit environment
  (`PATH`, `HOME`, `TMPDIR`, `LANG`, `LC_ALL`, `NODE_ENV`, `MODEL_PROXY_URL`, optional `MODEL_PROXY_TOKEN`),
  without inheriting token/credentials. The child receives context/diff via stdin (with
  configurable truncation), builds the review prompt and calls
  `/v1/chat/completions` on model-proxy with `model`/`reasoning_effort` from
  `model_decision`; token/secrets never enter the child's environment, log or payload.
- **Strict output**: the supervisor parses a single JSON from the model (object
  with only `decision`, `summary`, `comments`; `approve|request_changes`;
  `request_changes` requires >=1 comment `{file,line,issue}` with limits and no
  control characters; unknown fields/invalid line are rejected),
  calls `review_pr` with `review_task_id`, and on model/parse/execution failure
  calls `release_review` `pending` (or `failed` upon reaching
  `REVIEWER_MAX_ATTEMPTS`, which escalates the next attempt to
  `reviewer-deep`). A `stale`/`not_found`/`invalid_state` response from
  `review_pr` is ignored without failing; authentication error is fatal.
- **Tests** (`reviewer/test/`): unit + e2e with mock MCP HTTP and mock model-proxy
  covering approve/request_changes, full context (diff/ticket/CI/
  validations/artifacts), invalid JSON -> release pending, max attempts ->
  failed, proxy HTTP error, sanitized child environment (closed list without
  tokens/secrets), `review_pr` stale, no pending task and invalid token.
- **Compose** `reviewer`: image `exodus-infra/reviewer:local` (Rust +
  util-linux), read-only rootfs, `cap_drop: ALL` + `SETUID`/`SETGID`,
  `init: true`, without provider/GitHub/admin keys, `reviewer-work` volume
  (`/work`, uid/gid `10001`), own `REVIEWER_TOKEN`.

### Phase G: PM/Brainstormer and OpenBot

**Control plane** (`orchestrator/src/{schema.sql,db.rs,service.rs,schemas.rs,main.rs}`):

- New scoped role `owner` (issued with `issue-worker-token --role owner`) for
  the operator/OpenBot: decides approvals (`decide_approval`), promotes ticket
  `backlog -> ready` (`update_ticket_status`; in manual mode `owner` is the
  operator that unlocks the gate), chats as `sender=owner`
  (`post_chat` forces `owner`; other non-admin roles cannot forge `owner`),
  reads status/artifacts (`read_artifact`). The tool allowlist is closed on the
  server per role (`role_allows_tool`) and validated before the schema; owner/PM
  cannot create/claim tickets as worker, open PRs, review, enqueue merge or administer projects.
- `update_ticket` (admin/PM): edits content of tickets not yet started
  (`backlog|ready|blocked`) with `depends_on` validation (existence and no
  self-dependency); status changes remain in `update_ticket_status`.
- `read_artifact` (admin/PM/owner): reads the registered artifact inside
  `ORCHESTRATOR_ARTIFACTS_ROOT/<project_id>`, blocking path traversal, symlinked
  project directories or files and escape from the canonical project root, with
  an 8 MiB limit; UTF-8 text <=2 MiB returns `utf8`, otherwise `base64` (PNG
  screenshots from the validator).
- **Mutation idempotency**: `create_ticket`, `update_ticket`,
  `update_ticket_status` and `post_chat` accept an optional deterministic
  `request_id` (table `mutation_requests`, PK `project_id + request_id`, original
  response recorded in the same transaction). Identical resend (same tool and same
  arguments, via hash) after crash/restart returns the same response without
  duplicating ticket/message; reusing the same `request_id` with another tool or
  different arguments returns `conflict` (409).
- PM `post_chat` publishes as `sender=pm`; subscribers read via `read_chat`
  with `since_id`.
- `orchestrator/tests/phase_g.rs`: closed PM/owner surface, ticket editing,
  approvals/manual gate, text/binary artifact reading and escape blocking,
  idempotency by `request_id`.

**PM runner** (`native/src/bin/pm.rs`):

- Environment: `ORCHESTRATOR_MCP_URL`, `PM_TOKEN` (required, `pm` role; no
  fallback to `ORCHESTRATOR_TOKEN`), `PM_PROJECT_ID`, `PM_AGENT_ID`,
  `MODEL_PROXY_URL`, `PM_WORK_DIR` (`/work`), `PM_STATE_DIR` (`/state`),
  `PM_CHILD_UID`/`PM_CHILD_GID` (`10001`), `PM_ONCE`, `PM_POLL_MS`, timeouts,
  `PM_MAX_TOKENS`, `PM_MAX_CONTEXT_CHARS`, `PM_MAX_TOOL_RESULT_CHARS`,
  `PM_MAX_TOOL_ROUNDS`, `PM_MAX_ACTIONS_PER_ROUND`, `PM_MAX_REPLY_CHARS`,
  `PM_MAX_ATTEMPTS`, `PM_CHAT_HISTORY_LIMIT`, `PM_LOG_LEVEL`.
- **Closed surface**: root supervisor holds the MCP token and only calls `pm` role
  tools (tickets, read-only repo `list_files`/`read_file`/`search_code`,
  chat, status, artifacts, `select_model`). Each model round creates a new child
  via `setpriv --clear-groups` uid/gid `10001` with a closed environment
  (`PATH`, `HOME`, `TMPDIR`, `LANG`, `LC_ALL`, `NODE_ENV`, `MODEL_PROXY_URL`, optional `MODEL_PROXY_TOKEN`),
  without token/credentials; the child only calls `/chat/completions` on model-proxy.
- **Turns and clean context**: `read_chat` from the cursor persisted in
  `/state/pm-state.json` (root 0600, atomic write); owner message
  (`sender=owner`) starts a new turn with context (message + limited history
  + snapshot of tickets/PRs/approvals/validations/reviews/merge queue).
  Model decision via `select_model` (`role=pm`, `stage=plan`; baseline
  `planner_baseline` and retry `planner_retry` after failures); model response is
  strict JSON `{"reply":"...","actions":[{"tool":"...","arguments":{...}}]}`
  with tool allowlist and `project_id` injection. Up to `PM_MAX_TOOL_ROUNDS`
  rounds with action results returned to the model; at the end publishes
  `reply` as `pm`. Mutation actions use deterministic `request_id`
  (`pm:<message_id>:act-<seq>`), replies/failures use `pm:<message_id>:reply`/
  `:failure`. The model decision and returned actions/reply are persisted
  in `/state/pm-state.json` before executing any effect; after crash
  resumption re-executes the same actions (original arguments and `request_id`)
  or publishes the same reply without calling the model again, and does not reprocess the old
  message. Model/parse/execution failure exhausts `PM_MAX_ATTEMPTS` and publishes
  a failure notice; authentication/authorization error (HTTP 401, JSON-RPC
  `-32001`/`unauthorized` or `forbidden`/`cross_project` tool) is fatal, but
  business-rule rejections (`invalid_state`/`validation_error`) return to the
  model as the action result.
- **Tests** (`pm/test/`): config/token, child closed environment, strict
  parse, full turn with `read_file` and reply, ticket creation with
  `request_id`, tool error returned to the model, attempt exhaustion with
  model retry, resumption of pending turn (including persisted actions/reply
  without calling the model again), cursor advance, secret leakage
  and invalid token.

**OpenBot** (`native/src/bin/openbot.rs`, frontend in `openbot/public/`):

- Own container, only operator UI/mobile adapter; if it goes down,
  tickets/git/control plane keep working. Env: `ORCHESTRATOR_MCP_URL`,
  `OPENBOT_WORKSPACE_TOKEN` (workspace operator token, `wop_` prefix, for
  multi-project Workspace mode) or legacy `OWNER_TOKEN` (`owner` role) plus
  `OPENBOT_PROJECT_ID`, `OPENBOT_ACCESS_TOKEN` required outside loopback
  (default `127.0.0.1`). Workspace mode takes precedence and does not use a
  fixed project; each request selects an explicit `project_id`.
  The UI keeps the token in memory until the page reloads or the user leaves
  (only `Authorization: Bearer` or `x-openbot-token` headers; never in a query
  string), `OPENBOT_BIND`, `OPENBOT_PORT` (default `8080`), `OPENBOT_LOG_LEVEL`.
  The browser stores only the selected `project_id` in `localStorage`, never
  the token.
- The Rust backend validates inputs, restricts the owner/workspace token tools
  and exposes mobile UI (`public/index.html`) and API:
  `GET /health`, `GET /api/status` (counters + tickets/PRs + `project` and
  `workspace_mode`), `GET /api/chat`/`POST /api/chat` (as `owner`, with
  `request_id`), `GET /api/approvals`, `POST /api/approvals/decide` (batch
  approve/reject + note), `POST /api/tickets/:id/ready`, `GET /api/tickets`,
  `GET /api/prs`, `GET /api/prs/:id/diff`, `GET /api/artifacts`,
  `GET /api/artifacts/:id[/content]`, and project lifecycle endpoints
  `GET /api/projects?status=active|archived`, `GET /api/project?project_id=...`,
  `POST /api/projects`, `PATCH /api/projects/:id` and
  `POST /api/projects/:id/archive`. Domain routes require explicit `project_id`
  in workspace mode (HTTP 400 when missing) and mutations return
  `X-OpenBot-Project`. The UI shows a persistent active-project banner, uses
  native `<dialog>` confirmations before ticket promotion, approval decisions
  and project mutations (review/merge queues are displayed read-only), and
  makes archived projects read-only.
  `GET /api/artifacts/:id/content` serves PNG screenshots with safe mime,
  decoded base64, `X-Content-Type-Options: nosniff` and sandbox CSP; mimes
  outside safe images fall back to text/octet. Control plane errors become
  401/403/404/409/400/502 (orchestrator JSON-RPC `-32001` becomes 401; tool
  `forbidden`/`forbidden_tool` becomes 403) without taking OpenBot down;
  control plane down at boot does not prevent `/health`/UI.
- **Tests** (`openbot/test/`): config/token (legacy and workspace mode), closed
  MCP surfaces, project CRUD/archive validation, explicit project scoping and
  response headers, decide validation, HTTP auth, incremental chat as owner,
  batch approvals and invalid states, manual ticket promotion, text/PNG
  artifacts, control plane unavailable (502) and invalid token (401 without
  leakage).

### MCP surface (47 tools + 3 PM read-only)

Global: `register_project`, `list_projects`, `get_project`, `update_project`,
`archive_project`, `register_profile`, `list_profiles`, `get_profile`,
`approve_profile`, `select_project_profile`, `archive_profile`,
`create_ticket`, `get_tickets`, `update_ticket`, `update_ticket_status`,
`read_chat`, `post_chat`, `open_pr`, `list_prs`, `get_pr_diff`, `wait_for_ci`,
`review_pr`, `log_private_note`, `claim_ticket`, `renew_lease`,
`release_lease`, `list_agent_runs`, `request_approval`, `list_approvals`,
`decide_approval`, `request_validation`, `claim_validation`,
`record_validation`, `list_validations`, `register_artifact`,
`list_artifacts`, `read_artifact`, `record_decision`, `list_decisions`,
`select_model`, `request_review`, `claim_review`, `release_review`,
`list_review_tasks`, `enqueue_merge`, `list_merge_queue`,
`process_merge_queue`.

`pm` role only: `list_files`, `read_file`, `search_code` (read-only, restricted
to the project's `repo_path`).

Roles closed on the server: `pm` (tickets, read-only repo, chat, status,
artifacts, `select_model`), `owner` (OpenBot: approvals, manual `ready` gate,
chat as `owner`, status/artifacts), `workspace_operator` (project
registration/editing/archiving plus owner-scoped domain tools by explicit
`project_id`, with archived projects read-only), `worker`, `reviewer`,
`validator` and `admin`. `update_ticket` is admin/PM; `read_artifact` is
admin/PM/owner/workspace_operator; `open_pr` is worker-only and `review_pr` is
reviewer-only (admin allowed); project lifecycle tools are
workspace_operator-only (admin allowed). PM/operator mutations (`create_ticket`,
`update_ticket`, `update_ticket_status`, `post_chat`) accept idempotent
`request_id`.

Input schemas are strict (`additionalProperties: false`). Administrative tools
require an admin token; each role only sees its own `project_id`.

## How to run locally

### 1. Build and test

```bash
cd orchestrator
cargo test
cargo build --release
```

### 2. Database bootstrap and tokens

```bash
DB=.runtime/orchestrator.db
mkdir -p .runtime
BIN=orchestrator/target/release/orchestrator

$BIN --db "$DB" init
ADMIN=$($BIN --db "$DB" issue-admin-token | jq -r .token)

# Role tokens (worker/reviewer/pm/validator)
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id pm-1 --agent-id pm-exodus --role pm
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id w-1 --agent-id worker-1 --role worker
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id r-1 --agent-id reviewer-1 --role reviewer
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id val-1 --agent-id validator-1 --role validator
# Operator/OpenBot (Phase G, legacy fixed-project mode)
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id owner --agent-id owner --role owner
# Workspace operator token (Phase U.4b, multi-project Workspace/OpenBot)
$BIN --db "$DB" issue-workspace-operator-token --operator-id owner
```

The workspace operator token starts with `wop_` and is stored only as a hash.
Set it as `OPENBOT_WORKSPACE_TOKEN` to let Workspace select, create, edit and
archive projects by `project_id`; rotate it with the same command and
`--operator-id`, or revoke it with `revoke-workspace-operator-token
--operator-id owner`. List/get/archive projects from the CLI with `--token`,
for example `list-projects --status active`, `get-project --project-id exodus`
and `archive-project --project-id exodus --confirm-project-id exodus`.
Backups and the legacy migration runbook are in
[docs/upgrades/u4b.md](docs/upgrades/u4b.md).

### 3. Register the Exodus project

`--repo-path` points to the git clone/cache the control plane uses (in Phase B
it will be the clone managed by the GitHub adapter; in local tests it can be a local repo).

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
```

### 4. Start the MCP

```bash
$BIN --db "$DB" serve --host 127.0.0.1 --port 8765
curl -s http://127.0.0.1:8765/health
```

MCP clients use `POST http://127.0.0.1:8765/mcp` with `Authorization: Bearer <token>`.

### Phase H: validate the worker and the historical second-worker flow

On Linux with Docker Compose >= 2.24.4, user namespaces and delegated
cgroup v2 (section 5), run `bash e2e/run.sh` at the root. The test uses a temporary
Compose project without published ports, ignores `deploy/.env` and removes its
volumes and sub-cgroup on exit. The images provide Git, Node, compiler, Lua,
MariaDB, Xvfb, XFCE and scrot. The test uses a synthetic Git repo and local
model responses. It does not access GitHub nor compile the Exodus product.

`PHASE_H_ONE_OK` confirms claim, commit, PR, CI with bubblewrap, five validator
phases, PNG reading, reviewer, owner-role approval and local merge. Then
`PHASE_H_TWO_OK` confirms two authors with distinct tickets, branches
and commits. Agent commands test the database and display and write
markers at the same path in each private volume.

To exercise the [Bolt candidate](docs/bolt-worker.md) after the two Q
rounds, choose `BOLT_VARIANT=jit` (default; `pi-bolt-linux-x64-jit.tar.xz`) or
`BOLT_VARIANT=default` (`pi-bolt-linux-x64.tar.xz`) and set `BOLT_ARCHIVE` to
the verified archive path printed by
`BOLT_VARIANT=jit bash e2e/bolt-runtime.sh --archive`. The helper resolves the
latest stable official signed Pi-Bolt release dynamically, verifies the release
key fingerprint and the Ed25519 signature on `SHA256SUMS`, and returns the
archive after checking its signed SHA-256; no version is pinned. The test
verifies the signed SHA-256 and mounts the package read-only in the
temporary workers; both Bolt workers must overlap sessions. Chat and local
PRs are independent per worker, and `PHASE_S_BOLT_OK` confirms delivery.
The production image continues to use Q.

On Ubuntu runners with AppArmor, `docker-default` may deny Bubblewrap mount
propagation. The `phase-h` job loads an E2E-only profile on the disposable
runner and verifies a mount before the full build. The profile is not applied
in deployment. Keep the isolation tests active; if the mount is denied, CI
must fail.

In deployment, start without the profile; the target architecture is one worker
with the ticket queue. The `second` profile and the steps below are kept only
for historical two-worker test evidence. To upgrade an earlier environment,
finish active tickets before switching volumes: old checkouts and bundles
remain in the original volume. Preserve the IDs of open PR authors.
The historical second worker used this token/start command:

```bash
docker compose -f deploy/docker-compose.yml exec orchestrator \
  orchestrator issue-worker-token --project-id exodus \
  --worker-id worker-2 --agent-id worker-2 --role worker
# Save the token in WORKER2_TOKEN in deploy/.env.
docker compose -f deploy/docker-compose.yml --profile second up -d
```

Each worker has `/workspace`, `/data`, Xvfb (`:91` or `:92`, without TCP)
and MariaDB on its own internal network and volume, without a published port.
The agent receives `DISPLAY` and `WORKER_DB_HOST`, `WORKER_DB_PORT`,
`WORKER_DB_NAME`, `WORKER_DB_USER`, `WORKER_DB_PASSWORD`. The development passwords
`WORKER1_DB_PASSWORD` and `WORKER2_DB_PASSWORD` are applied when initializing new volumes.
The `exodus` database starts empty; import the product schema
from the checkout before running the development server.
The `/workspace-shared` volume of each author is mounted in the orchestrator at
`/inboxes/<agent_id>`; the claim uses the authenticated agent and the PR stores the
author for subsequent imports. Outside Compose, without
`ORCHESTRATOR_INBOXES`, the previous layout applies.

### 5. Docker Compose (local baseline)

The baseline exposes the entire read-only workspace cache to both workers and
the validator. For a pre-seeded, project-specific cache, follow the
[U.4c project cache runbook](docs/upgrades/u4c-cache.md) before starting them.

The CI sandbox requires a delegated cgroup v2 on the host. Create it once (and again
after reboot, or via a systemd unit) before starting the compose:

```bash
sudo env CI_CGROUP_OWNER=0:0 bash deploy/setup-ci-cgroup.sh /sys/fs/cgroup/exodus-infra-ci
docker compose -f deploy/docker-compose.yml up --build -d
docker compose -f deploy/docker-compose.yml logs -f orchestrator
```

The script enables `cpu`, `memory` and `pids` in `cgroup.subtree_control` and hands
the directory to the container root; the compose mounts it at `/ci-cgroup` (adjust
`CI_CGROUP_ROOT` if using another path) and the orchestrator creates one sub-cgroup per CI
run. Without a delegated cgroup, CI fails closed (the MCP server starts,
but `run-ci`/`wait_for_ci` return an error explaining how to configure it).

The compose stores SQLite in `orchestrator-data`, the Git cache in `orchestrator-workspace`
(mounted at `/data/workspace` in the orchestrator and `/workspace-src:ro` in the workers), the
model-proxy state in `model-proxy-data` and the worker-1 durable state in
`worker-1-data`. The `orchestrator` listens only on `127.0.0.1:8765` and
`model-proxy` on `127.0.0.1:4000` (compose internal network on port 4000).
Copy `deploy/.env.example` to `deploy/.env` and set
`MODEL_PROXY_ADMIN_TOKEN` (shared between services), optional budget,
the provider keys and `WORKER1_TOKEN` (issued with
`orchestrator issue-worker-token` for `--project-id exodus --worker-id
worker-1 --agent-id worker-1 --role worker`). `worker-1` runs read-only,
`cap_drop: ALL` with only `SETUID`/`SETGID` for the root supervisor to start the
agent process as uid/gid `10001` (`infra`), without ports and without
GitHub/provider credentials in the agent process; the `orchestrator` receives
`group_add: ["10001"]` to read/import the bundle without DAC_OVERRIDE. The project repo cache
must exist at `/data/workspace/repos/<project>`
(use `sync-repo --direction pull` or `github-sync-pr`/first `open_pr`); for a
local-only project, `WORKER_SOURCE_REPO` can point to a path visible to
both containers. After starting the compose, the worker waits for `ready` tickets
in a loop (use `WORKER_ONCE=1` for a single round).

Phase G adds `pm` and `openbot` to the compose: `pm` uses `PM_TOKEN` (`pm` role),
state in `pm-state` (`/state`, root 0700) and `pm-work` volume; `openbot` uses
`OPENBOT_WORKSPACE_TOKEN` for multi-project Workspace mode (or legacy
`OWNER_TOKEN` as `owner` with `OPENBOT_PROJECT_ID`), listens on
`127.0.0.1:8089:8080` (adjust `OPENBOT_HOST_PORT`), requires
`OPENBOT_ACCESS_TOKEN` in Compose and is only UI/adapter (stores no state; can
stop without affecting the control plane). Database and named-volume backup,
restore simulation and legacy migration are documented in
[docs/upgrades/u4b.md](docs/upgrades/u4b.md). The compose mounts `validator-artifacts` read-only at `/artifacts` in
`orchestrator` and sets `ORCHESTRATOR_ARTIFACTS_ROOT=/artifacts` for
`read_artifact`/screenshots in OpenBot/PM; PM reads the repo exclusively via MCP (`list_files`/`read_file`/
`search_code`), without mounting the workspace.

### 6. Model-proxy (admin API and providers)

The default seed is `model-proxy/config.example.json` (example providers with
`api_key_env`); real providers/aliases can be added or replaced via the admin
API without restarting (persisted in `model-proxy-data`):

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

To query the chosen model/effort before working, the agent calls
`select_model` via MCP (or simply `claim_ticket`, which already returns
`model_decision`); the operator can override per role via `update_project`
(`model_policy`) or `select_model` with an admin token (`manual_override`).

## Administrative CLI

Bootstrap/operation commands: `init`, `issue-admin-token`, `issue-worker-token`,
`register-project`, `serve`, `call-tool`, `tick`, `merge-pr`, `standup`,
`next-ready`, `sync-repo`, `run-ci`, `run-smoke`, `cleanup`,
`github-sync-pr`, `github-pr-status`,
`request-review`, `claim-review`, `release-review`, `list-review-tasks`,
`enqueue-merge`, `list-merge-queue`, `process-merge-queue`, `list-audit`,
`list-reviews`, among others (run without arguments to see the list).

`call-tool` allows calling any MCP tool with a token:

```bash
$BIN --db "$DB" call-tool --token "$ADMIN" --name decide_approval \
  --args-json '{"project_id":"exodus","approval_ids":["AP-0001"],"decision":"approve"}'
```

### Cleanup routine (caches, temporaries and leftovers)

The `cleanup` subcommand scans **by allowlist**, without touching
files versioned in git, symlinks or user data (`world/`, `content/`,
`incoming/`, `backups/`, database, active checkouts/worktrees). By default it only
reports what it would do; `--apply` removes for real.

```bash
# report (dry-run): deletes nothing
$BIN --db "$DB" cleanup --workspace-root /data/workspace \
  --exodus-root /data/workspace/repos/exodus

# applies cleanup (temporaries >1h, CI logs >7 days)
$BIN --db "$DB" cleanup --apply --workspace-root /data/workspace \
  --exodus-root /data/workspace/repos/exodus

# also removes the orchestrator cargo target/ (optional, more aggressive)
$BIN --db "$DB" cleanup --apply --include-infra-target
```

What is in the allowlist:

- old `orchestrator-ci-*` in the system temp dir and `orchestrator-ci-*` cgroups
  forgotten in the delegated cgroup; empty cgroups are
  removed, but a cgroup with processes is always preserved (may be an active CI)
  and reported as `skipped`;
- old logs in `<workspace>/ci-logs` (`--log-max-age-secs`, default 7 days);
- `orchestrator/target` caches (`tmp/`, `debug/incremental`,
  `release/incremental`; the entire `target/` only with `--include-infra-target`);
- in repositories registered in the database (and in caches `workspace/repos/<id>`),
  or passed via `--repo-root`/`--exodus-root`: cache directories at the root
  (`build/`, `client-exodus/`, `client-local/`, `generated/`, `engine/`, `tmp/`,
  `logs/`, `.cache/`, `node_modules/`, `__pycache__/`), files
  `compile_commands.json`/`CMakeCache.txt`, nested `__pycache__/`, `*.pyc`/
  `*.pyo` and nested CMake builds (`build/` with `CMakeCache.txt`/`CMakeFiles/`).
  Directories with any git-versioned file are skipped.

Options: `--temp-dir`, `--cgroup-root`, `--workspace-root`, `--infra-root`,
`--min-age-secs` (default 3600), `--log-max-age-secs` (default 604800),
`--repo-root` (repeatable), `--exodus-root`, `--dry-run` and `--apply`. The command
does not create the database if it does not exist and can run via cron/timer on the host or in the
container (mounting the volume and the delegated cgroup). Example daily cron on
the host:

```cron
15 4 * * * cd /path/to/agentic-heaven && ./orchestrator/target/release/orchestrator --db .runtime/orchestrator.db cleanup --apply --workspace-root .runtime --repo-root /path/to/exodus >> .runtime/cleanup.log 2>&1
```

## Operational flow summary

1. PM/Brainstormer creates tickets (backlog or already ready in auto mode).
2. Worker does `claim_ticket`, receives `lease` + `run` + `durable_task_id`, works
   in the checkout, renews lease and opens PR (`open_pr`).
3. Orchestrator observes new commits, invalidates old reviews/approvals, runs
   CI and records validations/artifacts.
4. Independent reviewer (`claim_review`) receives clean context, decides with
   recorded model/effort and calls `review_pr` (approve or request_changes).
5. Technical gates pass; human approval request is enqueued without
   blocking workers on the next tickets.
6. Operator approves/rejects (including in batch); merge queue applies in sequence
   only for the approved `head_sha` (with `auto_merge=true` enqueueing is
   automatic when the gate passes; default is manual).
7. Workers move on to the next tickets while approvals wait.

## Next phases

- **G**: complete — PM/Brainstormer and OpenBot as containers integrated into the
  control plane via MCP.
- **H**: 1 worker end to end complete; the historical 2-worker flow is superseded by the single-worker ticket queue (owner decision 2026-12-21).

Details in [`docs/blueprint.md`](docs/blueprint.md).
