# Agentic Heaven — implementation roadmap

## Objective

Agent infrastructure with 1 worker and a ticket queue, 1 reviewer and 1 PM/Brainstormer,
Pi-Bolt harness, MCP orchestrator and initial `sample` profile,
deterministic validation, model-proxy and durable continuity for long tickets.
The own web client (internal name `openbot`) evolves into Agentic Heaven Workspace,
without dependency on third-party Android apps. Phases R–AO describe the planned
evolution; phase Q documents the delivered runtime.

## Owner decision — 2026-12-21 (worker simplification)

- **A single worker** with a **ticket queue** in the orchestrator (FIFO/priority),
  analogous to the validation, review and merge queues. There is no second worker
  and no second executor competing per attempt.
- The worker is **one agent with the full Pi-Bolt harness**: all code tools
  (`read`, `write`, `edit`, `bash`, `grep`, `find`, `ls`), Code Mode,
  `tool_search`, project MCP tools and resources, commands, hooks, context files,
  skills, sessions, models and reasoning levels.
- **Pi Durable** is the continuity layer of that same agent (session,
  checkpoints, resuming the same attempt without repeating effects), not another
  executor. There is one agent, one harness and one session per attempt.
- **Code Mode stays enabled** because it keeps context clean and makes composed
  calls faster.
- **Harness packages/extensions** (skills, plugins, tools, profiles, templates
  and themes) enter through the approved catalog/marketplace: the catalog
  separates public and project-approved packages; discovery is separate from
  activation; quarantine + ClamAV, origin/signature/hash, extraction limits,
  compatibility, pinned version, minimum permissions and role/project activation
  are required; installation is isolated without secrets; the agent requests and
  Rust authorizes/installs/activates/audits; updates are tested in a candidate
  image, preserve active tasks and support rollback. The visual marketplace is
  phase AE.
- **Linux only**: the target is exclusively Linux; no support, tests or
  requirements for Windows/PowerShell.
- The Rust supervisor is minimal: scoped MCP token, lease, mediation of external
  actions, bundle collection and finalization; it is not a second agent and does
  not limit the harness tools.
- The validated phase Q runner remains only as a temporary fallback until
  Bolt's durable resumption is proven; afterward it ceases to be a parallel path.
- **Separate queues for validation/CI, review and merge stay**, now added to the
  ticket queue.
- Detailed target architecture in [`desired-architecture.md`](desired-architecture.md).
- **Nothing else in the roadmap is removed.** All objectives and phases in this
  document remain in force; historical references to two workers and two
  executors in the sections for phases A–S record the runtime validated so far,
  and only the worker and executor, harness, packaging and Linux-only decisions
  above changed.

## Repositories

- `example/project` — product: code, `AGENTS.md`, `docs/tickets/`, project tests
  (including visual validation scenarios/assertions).
- `ruanzerah/agentic-heaven` (this project) — orchestrator, workers,
  reviewer, validator, model-proxy, prompts, compose/Dockerfiles, infra tests
  and validation runner.

## Roles

| Role | Where it lives | Can |
|---|---|---|
| PM / Brainstormer | OpenBot (chat) | create/edit tickets, read repo (read-only), track status; does not implement or review |
| Worker (single) | own container | pull the next `ready` ticket from the queue; sees the project checkout, database and dev server; implements, commits, opens PR |
| Reviewer | own clean context | review another agent's PR; never its own work |
| Validator | deterministic runner | build, Lua tests, server-side, visual (Xvfb+XFCE+scrot), smoke; generates artifacts |
| Operator | OpenBot/CLI | approve/reject PRs; manual-mode human ready gate |

Workers do not access infra secrets, GitHub App key, provider keys
or credentials of other containers.

## Control plane

- Rust (`orchestrator/`) + SQLite WAL + MCP HTTP/JSON-RPC.
- No Docker socket in the orchestrator; containers connect via MCP.
- Domain tables scoped by `project_id`; projects are registered explicitly
  at runtime, keeping the design project-agnostic.
- **Leases + durable runs** in the orchestrator: `claim_ticket`, `renew_lease`,
  `release_lease`, `agent_runs`, `attempts`, `durable_task_id`.
- **Ticket queue**: automatic `claim_ticket` dispatches within one project via an
  atomic/idempotent transaction. Candidates are `ready` tickets and unleased
  `in_progress` tickets whose dependencies are `done`. Tickets that have waited
  at least eight successful automatic dispatches in that project are served
  first, oldest queue entry first; otherwise priority is urgent, high, medium,
  then low with queue-entry FIFO ties. An explicit `ticket_id` bypasses ordering.
  The dispatch clock, lease, run and queue position commit together; replays,
  explicit claims, renewals and rolled-back transactions do not advance the
  clock. Queue state is persisted in `queue_entries` and `queue_clock`; the
  schema additions need a reviewed upgrade before use with existing data, and
  old rows fall back to `created_at`, then ticket ID length and numeric ID. `release_lease` with
  failure returns the ticket to `ready`, while a crash or expired lease abandons
  the run and removes the lease, leaving the ticket claimable. See
  [docs/u4d-queue.md](u4d-queue.md).
- **Single lease per project worker**: after `claim_key` replay,
  `claim_ticket` returns `lease_active` (409) before ticket selection when the
  authenticated `(project_id, worker_id)` already holds an unexpired lease;
  both automatic and explicit claims share the check and grant transaction
  (`BEGIN IMMEDIATE`). Changing the agent or rotating a token does not free the
  lease. Legacy overlapping leases remain individually releasable, and identical
  worker IDs in different projects stay independent. This is an orchestrator
  lease limit, not proof of cross-project scheduling or process cleanup;
  external-effect intents and reconciliation after lease loss are recorded
  separately in `external_effects` (see [operations](operations.md#github-external-effects)).
  See [docs/u4d-single-lease.md](u4d-single-lease.md).
- **Approvals**: linked to `pr_id + head_sha`; new push -> `stale`. Queue
  does not block dispatch of other tickets. `decide_approval` accepts a batch.
  `human_approval_required` (default `true`; can be turned off per project) makes the merge
  gate require a valid approval.
- **Ready modes**: `auto` (PM creates/promotes ready) or `manual` (operator promotes).
- **Review queue + merge queue** (Phase F): `review_tasks` with atomic claim/resume/lease, clean context and recorded model decision; push
  invalidates pending/claimed tasks; sequential `merge_queue` that
  revalidates PR/head/gate and applies only the approved `head_sha`, with
  mandatory rebase/re-review on conflict. `auto_merge` is opt-in per project
  (default `false`); human approval remains user-controlled.
- **Failed smoke** creates a hotfix ticket and an `EMERGENCY MEETING` message in chat.
- **CI sandbox** (`orchestrator/src/ci.rs` + `orchestrator/src/cgroup.rs`):
  disposable tmpfs copy of a root-owned checkout exported from the cache to
  the observed `head_sha` (the checkout enters read-only at `/ci-src` and is copied
  to `/workspace`), sanitized environment, bubblewrap without network/rootfs
  read-only/without `/proc`, rlimits (`AS`/`CPU`/`NPROC`/`FSIZE`/`NOFILE`/`CORE`)
  + **dedicated cgroup v2 per run** (`memory.max`, `memory.swap.max=0`,
  `memory.oom.group=1`, `pids.max`, `cpu.max` 1 CPU + CPU budget per
  `cpu.stat`) + tmpfs with byte/inode quota (`max_disk_mb`,
  `max_disk_files`) for `/`, `/dev`, `/workspace`, `/ci-home` and `/tmp` +
  timeout that kills the cgroup and the entire group; fails closed if `bwrap` or the
  delegated cgroup does not work. `deploy/setup-ci-cgroup.sh` prepares the cgroup
  on the host/CI; `deploy/seccomp-bubblewrap.json` adds to Docker's default profile
  only the namespace/mount syscalls used by the sandbox.

## Pi-Bolt + Pi Durable (Phase D — complete)

- **Spike (complete)**: Pi-Bolt was evaluated in headless mode (JSON/RPC CLI);
  `pi-durable` was validated with SQLite storage, custom provider pointing
  to model-proxy, `CodingTools`, own tools and `SIGKILL` in the middle of a
  long `bash`. `harness.resume()` resumed the same conversation/task, the interrupted tool
  was not re-executed (effect counter = 1) and the model received
  the `interrupted` result, then concluding.
- **Decision**: the runner uses Pi Durable directly (blueprint fallback),
  because Pi-Bolt session resumption does not guarantee absence of duplicate
  effects in tool calls. `durable_task_id` is stable per attempt;
  Pi Durable conversation (`/data/agent/durable.sqlite`) is per ticket/attempt, with
  deterministic `requestId` and submission dedup. New attempt
  (`changes_requested`) opens a new conversation with clean context; crash resumes the
  same conversation.
- **Runner** (`worker/`): `CodingTools` tools + `open_pr`/`post_chat`, lease
  keeper with renewal/abort on loss, idempotent finalizer (guarantees PR and
  releases lease `completed`; failure releases `failed` returning the ticket to `ready`),
  state recovery `state.json` + SQLite after crash/SIGTERM, explicit re-claim
  with `ticket_id`/`durable_task_id` when the lease expired and
  idempotent shutdown if the ticket already left `in_progress`.
- **Supervisor/agent isolation**: read-only root supervisor (`SETUID`/`SETGID`)
  holds the scoped token, MCP, lease and `state.json` (`0600` in `/data` `0750`);
  agent child process runs as uid/gid `10001` via
  `setpriv --clear-groups`, sanitized environment without token/secrets, executing
  `CodingTools`/git/commit and requesting `open_pr`/`list_prs`/`post_chat` over a pipe
  with allowlist and job fields enforced by the supervisor. `/data/agent`
  belongs to uid/gid `10001` (`0700`) and holds `durable.sqlite`, `home`
  (global git with `safe.directory=*` and `core.sharedRepository=group`) and the job's local
  context. Fresh Q jobs ignore `job-context.json`. Recovery requires matching
  project, worker, agent, ticket, attempt and Durable task IDs. If the supervisor
  already recorded a conversation, the local ID must agree. Reclaiming a lease
  may change the run ID. Drain active Q jobs before upgrading: legacy local
  context without scope is ignored and may contain progress missing from
  `state.json`. Keep a separate data volume per project; the SQLite database
  and agent home still share the volume's filesystem boundary.
- **Idempotent claim**: worker persists `pending_claim`/`claim_key` before
  `claim_ticket` and reuses the same key on retry/restart; orchestrator keeps
  `claim_requests` to return the same ticket/lease/run/decision while the
  lease is active (conflict for another worker/agent; key removed when
  releasing the lease or changing that ticket's key).
- **Compose**: workers without provider/GitHub credentials in the agent process,
  own scoped token only in the supervisor, read-only rootfs,
  `cap_drop: ALL` + `SETUID`/`SETGID`; shared volume
  `orchestrator-workspace` (`/data/workspace` in the orchestrator, `/workspace-src:ro`
  in the workers). Each author delivers bundles in its own `/workspace-shared` volume,
  mounted at `/inboxes/<agent_id>` in the orchestrator.
- **Control plane git boundary**: the worker exports the branch as an atomic bundle
  at `incoming/<project>/<branch>.bundle` (mode `660`); the orchestrator
  validates the file (regular, no symlink, <= 512 MiB), copies it to the root-owned
  cache and runs every fetch/diff/merge-tree/merge/push with isolated environment and config
  (`HOME=/nonexistent`, neutral global/system config,
  `--no-ext-diff --no-textconv --no-color`). It never runs git in a
  worktree/checkout writable by the agent, eliminating RCE via `diff.external`,
  filters, `textconv`, hooks or `uploadpack.packObjectsHook` with GitHub App
  credentials.
- Orchestrator holds the work state (ticket, lease, PR, approvals);
  Pi Durable holds the long execution state; git is the code safety net
  (incremental commits).

## Model proxy and rule engine (Phase C)

- Single gateway in a separate container; agents receive `MODEL_PROXY_URL` and optionally their project token. Project bearer tokens isolate budgets, usage, reservations and provider queues; opt-in authenticated mode (`MODEL_PROXY_REQUIRE_PROJECT_TOKEN=1`, applied by `deploy/project-proxy.yml`) rejects anonymous inference and model discovery, while the legacy mode keeps its separate anonymous scope.
- Implemented in `native/src/bin/model-proxy.rs` and `native/src/bin/proxy/`: routes
  `/v1/chat/completions` and `/v1/responses`, aliases with fallback/effort,
  chat<->responses adapters (SSE streaming + tools), headers/UA per provider,
  rate limit and concurrency per provider, retry/fallback, admin API with token,
  catalog sync preserving the last good catalog, usage/cost per
  alias/provider and budget with estimated reservation before queue/revalidation,
  blocking models without complete pricing (402 `pricing_missing`),
  `stream_options.include_usage` and reserved estimate when usage is missing,
  conservative charge on disconnect/streaming failure (including before the
  client headers) and on ambiguous transport failure without retry or fallback
  (ends the request), SSE parser with LF/CRLF, concurrency in effect without RPM
  and retained until the end of streaming, rate limit queue bounded by
  quantity/bytes (429 `queue_full`, removal of disconnected clients) and
  402 `budget_exhausted` blocking except on the downgrade alias (the
  rule engine's `ignore_budget` is local and does not bypass the proxy).
- **Opt-in upstream 5xx stop** (`MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX=1`): for
  chat/responses POSTs, including a streaming response that fails before
  streaming starts, provider HTTP 500–599 ends retry/fallback, destroys or omits
  the provider body and `Retry-After`, returns the original status with error
  type `upstream_ambiguous`, and charges the existing estimate once. The default
  `0`/unset keeps legacy retries/fallback; any other value fails startup. Local
  JS and Rust tests use loopback providers; this is not real provider billing.
- Local deterministic rule engine in the orchestrator (`rule_engine.rs`) chooses
  alias + effort per role, difficulty, attempts/failures, diff size,
  area, visual validation, manual override/project policy, availability
  and budget read from `/admin/status`. Every decision goes to `decisions` via
  `select_model`/`claim_ticket` and can be queried with `list_decisions`.

## GitHub App (Phase B)

Existing App `app-agentic-heaven-bot` with permissions already adjusted by the owner:

- Metadata: read
- Actions: read/write
- Checks: read/write
- Contents (Code): read/write
- Issues: read/write
- Pull requests: read/write
- Workflows: read/write

No Administration, Secrets, Environments, Members or Organization.
App credentials stay outside git and outside workers; only the infra generates
short-lived installation tokens. Actions: clone/fetch, branch push, open/
update PR, checks/status, comments, reading reviews/approvals and merge.

Implemented (`orchestrator/src/github.rs` + `workspace.rs`/`service.rs`):
- RS256 JWT + installation token with in-memory cache; credentials read only
  in the control plane (`GITHUB_APP_ID`, `GITHUB_APP_INSTALLATION_ID`,
  `GITHUB_APP_PRIVATE_KEY_B64`/`GITHUB_APP_PRIVATE_KEY`).
- Authenticated HTTPS Git via `RemoteAuth` (`http.<scope>.extraheader` in the git
  process environment), without token in URL, remote, persisted config or arguments.
- `open_pr` publishes branch + opens/updates PR + initial check run; `tick`
  publishes new heads and keeps the CI check run; `review_pr` mirrors a comment;
  `merge-pr` merges via the API with expected `sha` and syncs the base.
- `sync-repo --github-repo`, `github-sync-pr [--from-remote]` and
  `github-pr-status` cover clone/fetch/push, bidirectional sync and reading
  reviews/checks. A project with `github_repo` fails closed without credentials;
  a project without `github_repo` remains local-only.

## Validation (Phase E — complete)

- Deterministic, separated from the agents and outside the project repository.
- Steps: build, pure Lua tests, server-side tests, visual (Xvfb + lightweight XFCE +
  scrot; scenarios/assertions in the project, harness/runner in the infra) and smoke.
- `validation_config` per project (strict JSON): `required` and ordered list
  of phases `{name, kind: build|lua|server|visual|smoke, cmd, cwd?,
  timeout_secs?, env?, screenshots?}`. Atomic `claim_validation` resumes its
  own running validation and returns the trusted cache (`checkout_source` +
  `checkout_source_relative`), never a worker worktree; merge gate requires
  last validation `pass` for the current `head_sha` when there is a pending/running/failed validation or `required=true` without validation.
- Runner (`native/src/bin/validator.rs`) with root supervisor separation
  (MCP token only in the parent) and uid/gid `10001` children via
  `setpriv --clear-groups`; exact clone/checkout of `head_sha` in `/work` from
  the read-only cache; phases with group kill timeout, truncated logs
  and failure interrupts/marks `skip`; `record_validation` only by the validator owning
  the claim and without rewriting a terminal result.
- Visual: infra harness `visual-harness.sh` starts Xvfb + `xfwm4`, exposes
  `DISPLAY`, captures `00-initial`/`99-final` and a screenshot helper; regular PNGs
  are validated (signature/dimensions/hash) and registered as
  `screenshot` (`image/png`, metadata). Final report
  `validation-report.json` and logs registered as artifacts linked to
  ticket/PR/validation.
- Compose `validator`: read-only rootfs, `cap_drop: ALL` + `SETUID`/`SETGID`,
  without provider/GitHub/admin keys, read-only cache at `/workspace-src`,
  volumes `validator-work`/`validator-artifacts` (uid/gid `10001`), own
  `VALIDATOR_TOKEN`.

## Independent reviewer and merge queue (Phase F — complete)

- **Reviewer** (`native/src/bin/reviewer.rs`): read-only root supervisor
  holds `REVIEWER_TOKEN` (`reviewer` role, no fallback to master token);
  each attempt creates a new child as uid/gid `10001` via
  `setpriv --clear-groups` with a closed environment (`MODEL_PROXY_URL` etc., without
  token/credentials) that calls model-proxy with `model`/`reasoning_effort` from the
  recorded decision. The supervisor validates strict JSON
  (`decision`/`summary`/`comments`), calls `review_pr` with `review_task_id` and
  returns the task to `pending`/`failed` on failure. Never reviews the PR of its own
  author.
- **Review queue**: `open_pr`/`push_observed` create `review_tasks`;
  `claim_review` is atomic (lease/resume/own-first, excludes author, marks stale
  by closed PR/changed head, records `reviewer|reviewer-deep` decision in
  `decisions` and returns task/PR/ticket/diff/CI/validations/artifacts);
  `release_review` returns or fails; `review_pr` accepts `review_task_id` and
  completes the task; new push invalidates tasks and old merge queue entries.
- **Approvals + merge queue**: approval queue does not block other tickets;
  `decide_approval` in batches; approvals linked to `pr_id+head_sha` become
  `stale` on new push. `enqueue_merge` (admin) requires a valid gate and is
  idempotent per `(pr_id, head_sha)`; `process_merge_queue` processes FIFO,
  revalidates gate/head/open PR and calls the real merge, marking `merged`,
  `stale` or `blocked` without blocking the following entries; `processing` entries
  with an expired lease (300s) return to `queued` only in `process_merge_queue`
  under the project lock and are revalidated, the lease is renewed during the merge,
  a per-project flock surrounds active processing and the mutations that
  invalidate/enqueue entries, and manual merge (`merge_pr`/`merge_pr_git`)
  also serialize on the same lock, ownership is rechecked before the merge and
  finalization requires the owning `claim_token`; the queue waits for any valid
  `processing` entry (sequential). `auto_merge=true`
  automatically enqueues after the gate passes and `tick` processes the queue
  (default `false`: explicit enqueueing/processing).
- **Compose/CI**: isolated `reviewer` service (read-only rootfs, without
  provider/GitHub/admin keys, `SETUID`/`SETGID`, `/work` volume uid/gid `10001`);
  Rust tests `phase_f` and `reviewer` (`native/tests/reviewer.rs`) in CI.

## PM/Brainstormer and OpenBot (Phase G)

- **PM/Brainstormer** (`pm/`): own container with `pm` role token; converses
  with the owner only via the control plane chat, reads the repo read-only via MCP
  (`list_files`/`read_file`/`search_code`), creates/edits tickets and tracks
  status; does not implement, review or approve. Clean context per turn:
  root supervisor holds the token and calls model-proxy through a new child
  uid/gid `10001` via `setpriv --clear-groups` with a closed environment. Model/effort
  decision recorded via `select_model` (`role=pm`, `stage=plan`;
  `planner_baseline`/`planner_retry`). Cursor/turn state persisted in a
  0700 root volume; mutations use idempotent `request_id` to resume after
  crash without duplicating.
- **OpenBot** (`openbot/`): own container, owner's mobile client. Usage:
  chat with PM/Brainstormer, view status/artifacts/screenshots and
  approve/reject PRs in the queue, and promote `backlog -> ready` tickets in manual
  mode. Integration via a thin adapter over MCP with a closed `owner` token
  (approvals, manual gate, chat as owner, reading status/artifacts); if it
  goes down, tickets/git/control plane continue. In workspace mode, switching
  projects clears old status/ticket/approval/chat views, closes stale dialogs,
  revokes artifact blob URLs and rejects late callbacks through a request epoch;
  a create-project refresh preserves a newer manual selection and only announces
  the created selection if it still applies. The rendered Electron UI tests are
  opt-in and require host Linux namespaces/Bubblewrap, Xvfb and Electron; they
  do not replace the Node/MCP tests.

## Operational cleanup

- `orchestrator cleanup` subcommand (dry-run by default; `--apply` executes) with
  allowlist: `orchestrator-ci-*` temporaries/cgroups, old CI logs,
  incremental cargo caches and disposable caches of registered repositories
  (for example `build/`, `generated/`, `engine/`,
  `tmp/`, `logs/`, `__pycache__/`, `*.pyc`), always preserving versioned
  files, symlinks and user data. It can run via cron/timer on the host or
  in the container.

## Deploy

- Local first (`deploy/docker-compose.yml`), with isolated volumes and services.
- Container design lets the same compose run on a VPS later, changing
  only bindings/secrets/domain.
- The target deployment has one worker pulling from the ticket queue; `bash
  e2e/run.sh` validates through local merge with a simulated model. The former
  second worker and its MariaDB/profile were removed; the single-worker queue
  is the deployed layout. `/workspace`, `/data`, database and Xvfb remain
  private.

## Implementation order

- [x] Phase A — repo, adapted Rust orchestrator, schema and MCP + tests.
- [x] Phase B — GitHub App adapter.
- [x] Phase C — model-proxy + catalog sync + rule engine.
- [x] Phase D — Pi-Bolt + Pi Durable spike/integration and worker runner.
- [x] Phase E — deterministic validator + artifacts.
- [x] Phase F — complete reviewer + approval queue + merge queue.
- [x] Phase G — OpenBot + PM.
- [x] Phase H — 1 worker end to end; the second worker was validated as
  historical runtime and is superseded by the single-worker ticket queue (owner
  decision 2026-12-21).

## Hybrid migration (I–Q)

Objective: services and supervisors in Rust, Node only in the Pi Durable child.
Browser JavaScript and compatibility tests remain outside privileged
processes. Each phase requires tests, independent review and its own commit.
Preserve persisted formats and MCP/HTTP contracts; keep the previous image
until the equivalence tests pass. For rollback, stop the new supervisor
before restoring the previous image, preserving volumes and identities.

- [x] I — Code Mode in Pi Durable: QuickJS, conversation tools, no direct
  access to models; test composed calls and resumption without repeating effects.
- [x] J — Shared Rust base and reviewer: MCP, authentication, isolated child,
  strict decision, retry, stale PR and E2E gate.
- [x] K — PM in Rust: preserve cursor, pending actions and response, closed scope,
  replay with request_id and failure messages.
- [x] L — OpenBot in Rust: keep UI, API, authentication, limits and safe
  artifact delivery. Test with PM and owner role.
- [x] M — Worker supervisor in Rust: limited IPC with Pi Durable,
  claims, leases, renewal, recovery and idempotent finalization.
- [x] N — Validator in Rust: checkout by SHA, phases, process isolation,
  limits, logs, reports, screenshots and cleanup.
- [x] O — Model proxy in Rust: configuration, providers, aliases, catalog,
  persistence, secrets and administration. Keep the current proxy until P.
- [x] P — Proxy traffic: chat/responses, SSE, fallback, cancellation,
  limits, reservations and charging; swap the image after parity tests.
- [x] Q — Consolidation: remove superseded implementations from images, measure resources,
  run suites and the validated one- and two-worker flows on the final images
  (the two-worker flow is historical; the target is one worker with a ticket
  queue).

Code Mode uses the official extension `@earendil-works/pi-durable/codemode`
and its execution journal. The Pi-Bolt executable remains outside the
resumption path; two concurrent sessions on the same ticket could duplicate
effects. Acceleration and consumption must be measured separately from model time.

### Execution record — 2026-12-19

The boxes above represent published phases. The local implementation may
be ahead of review. Before each publication: check the
phase diff, run tests, obtain independent review, handle findings,
revalidate and publish only the approved tree.

| Phase | Local evidence | Publication |
|---|---|---|
| I | 25 worker tests, including SIGKILL and infinite loop; `start()` limits remaining time from the persisted start | Approved and published in `b21d795` |
| J | MCP base and reviewer; 12 compatibility tests and review/merge E2E | `7192fcd` |
| K | PM with persistent state and idempotent actions; 18 tests | `3b32ceb` |
| L | OpenBot with authenticated API, PNG delivery and startup without MCP; 14 tests | `b18eee9` |
| M | Rust supervisor and Pi child; 27 tests, including resumption, lease transfer and credentials | `0489241` |
| N | Validator; 10 tests, including visual timeout and checkout cleanup after SIGKILL | `8bdd728` |
| O | Rust proxy with administration, catalog, traffic, SSE, limits and charging; 26 compatibility and rollback tests | `e90f001` |
| P | Compose switches to the Rust proxy; one and two worker E2E with simulated provider | `0c0b53f` |
| Q | E2E: `E2E_CHAT_OK`, `E2E_ONE_OK`, `E2E_QUEUE_OK` (formerly two-worker markers); `/admin/status` measurement in README | Consolidation commit `phase-q` |

Joint validation: 15 tests of the `native` crate and 107 compatibility tests
in six suites, with binaries selected by environment variables. Part
of the unit tests and environment fixtures still exercise the JS reference.
Production images dispense with that reference; keep the tests until porting
the remaining assertions. The E2E uses synthetic Git, MariaDB and private displays.
It does not validate product compilation, real providers or remote GitHub.

Verification of the six images: installed binaries, without the JS supervisors.
Only the worker contains Node (22.24.0) and the Pi child. The E2E passed again
after limiting the JS files copied into the worker image. The proxy and OpenBot
healthchecks passed in Compose.

To locate the consolidation: `git log -1 --fixed-strings --grep='(phase-q)'`.
On rollback, rebuild the image from the commit before the service switch and
stop the current image before reusing the volumes.

## Agentic Heaven Workspace — phases R to AO

### Permanent requirements

- **Critical parts always in Rust.** The orchestrator, the supervisors and the
  Rust services control authentication, secrets, permissions, sandbox, process
  execution, leases, decision persistence, recovery of external effects,
  budget, package installation, validation, approvals and merges.
  Rust is also responsible for validating files, tool calls and voice
  operations. The browser and the isolated Pi process may request actions; Rust
  authorizes and applies the limits, including for indirect calls via Code Mode.
- **Single worker and ticket queue.** One worker processes one ticket at a
  time; there is no second worker and no second executor competing per attempt.
  Separate validation/CI, review and merge queues remain part of the pipeline.
- Pi-Bolt is the agent's full harness in the target (tools, Code Mode,
  MCP, commands, hooks, context, skills, sessions, models and reasoning).
  Durable keeps the continuity of the same agent. One agent, one harness and
  one session per attempt; no definitive parallel path. Keep the validated
  fallback only until proving recovery, compatibility and isolation of the
  target harness. Preserve fresh context per role/task/attempt and reopen only
  the same attempt.
- Local operation by default. **No nested virtualization** in development,
  CI or VPS. Optional remote execution, without requiring KVM, Docker Desktop or VMM.
  The platform must work with the browser closed.
- Record evidence, limitations and independent review before each
  commit/publication. Complete a phase only after validating the criteria below.

### Runtime and tools

- [ ] **R.1 — Pi lab.** [Trials and results](../e2e/pi-lab/README.md).
  Compare Pi, Bolt RPC and Durable integration, including Chord and the P4
  references. Evaluate extension, separate process and custom AOT build. Measure
  startup, RSS, CPU, streaming, tools, two sessions and recovery
  after SIGKILL with a simulated local provider. Document the choice and rollback.
- [ ] **R.2 — Sandboxes.** Compare the current Linux isolation (runc, seccomp,
  namespaces, cgroups and CI Bubblewrap) with user-space alternatives
  such as gVisor/runsc in systrap mode. Discard options that require a nested VM.
  Verify network, file, secret, process and memory limits; measure
  impact on AOT, compilation, MariaDB, Xvfb and single-worker execution.
  [Initial inventory and scenarios](sandbox-r2.md).
- [ ] **S — Pi-Bolt.** [Worker candidate](bolt-worker.md). Minimal Rust
  supervisor, full Pi-Bolt harness (tools, Code Mode, MCP, commands,
  hooks, context, skills, sessions, models and reasoning; detailed parity
  in phase U), single-worker ticket queue, cancellation and temporary fallback
  until T. Validate initialization failure, lease loss and termination of the
  entire process tree.
  - **S.1 — Functional parity with Q.** The Bolt production profile must
    enable the same feature set as the Q runner: `bash`, `read`, `write`,
    `edit`, `grep`, `find`, `ls`, `codemode`, `tool_search`, MCP tools and
    resources, commands, hooks, sessions, context files, skills and reasoning
    levels, plus `open_pr`/`post_chat` mediated by the supervisor. No feature
    may be silently omitted; any absence requires a recorded owner decision.
  - **S.2 — Lifecycle.** Validate initialization failure, lease loss, SIGKILL,
    descendant cancellation in another session, two concurrent sessions in
    the lab and a serial queue in the single worker. One executor per attempt;
    Bolt failure falls back to Q on the next attempt.
  - **S.3 — Performance.** Measure startup, RSS, CPU, tool and inference
    latency and two sessions in the lab. Compare AOT against the dynamic
    extension. Define a budget and do not accept regression without approval.
  - **Acceptance criteria:** Pi versus Bolt matrix per tool/feature; E2E
    with real Bolt; failure and cancellation tests; recorded benchmark;
    documented limits.
- [ ] **T — Durable.** Checkpoints, signals, waiting for CI or a human response
  with a deadline, resumption and reconciliation of the full Pi-Bolt harness. Repeat only
  safe operations; prove that failures and restarts do not duplicate a PR, local
  charge or destructive command; then remove the previous fallback.
  - **T.6 — Durable in the Bolt loop.** Persist turns, tool calls, results
    and signals in Durable; resume after SIGKILL/restart without repeating
    effects; reconcile ambiguous responses; keep checkpoints per SHA.
  - **T.7 — Delivery idempotency.** PRs, commits, bundles and charges must not
    duplicate on a crash before or after each step. The charge test must keep
    proving unchanged usage after resumption.
  - **T.8 — Durable wait.** CI or human response with a deadline, signals and
    reopening; validate project, PR and SHA; revalidate lease and budget on
    resumption.
  - **Acceptance criteria:** failure injection at each point; single-worker
    queue; state survives restart; no duplicate effects; tests with real Bolt
    and Rust proxy.
- [ ] **U — Pi parity.** Test execution of read, write, edit, bash, grep,
  find, ls, codemode, tool_search, resources and MCP tools. Linux-only
  target (no Windows/PowerShell). Include commands, hooks, context, sessions,
  models, reasoning levels and inventory per version, platform and role.
  - **U.1 — Complete matrix.** Test commands, hooks, sessions,
    models/thinking, context, skills, MCP tools/resources, Code Mode and
    file/shell tools. Document the Linux profile.
  - **U.2 — Production profile.** Every matrix feature must be enabled or
    explicitly deferred with owner approval. No "unknown" or silent omission.
  - **U.3 — Regression.** Run the same matrix on Pi and Bolt; automate what is
    possible in CI and keep the manual lab for host dependencies.
  - **Acceptance criteria:** matrix 100% classified; tests for everything
    enabled; documented limits; owner approval for any deferral.

#### Phase U.4 — Generalization and multiple projects

After U parity, before V subtasks. Preserve phase identifiers
and existing PR references. Deliver in verifiable steps:

- [x] **U.4a — Profiles.** Extract names, prompts, build commands, tests,
  database requirements, server, Lua and visual validation into versioned profiles.
  The core works with an empty Linux repository without game configurations;
  the sample profile still passes the current tests. Commands and permissions
  require operator approval, without trusting a PR's configuration.
  See [docs/profiles.md](profiles.md).
- [x] **U.4b — Registration.** Implement creation, editing, selection and archiving
  by `project_id` in the Workspace and MCP. Show the active project before creating
  tickets, approving, reviewing or merging. Migrate legacy databases and volumes
  with documented backup, simulation and restoration. See
  [docs/upgrades/u4b.md](upgrades/u4b.md).
- [ ] **U.4c — Isolation.** Validate in Rust every combination of project,
  identity, role and resource. Separate tokens, networks, source cache,
  checkouts, databases, logs, artifacts, MCP configurations, packages and Durable
  sessions. Restrict each GitHub installation to the authorized repo. The proxy
  now separates authenticated project budgets, usage and provider queues;
  [authenticated mode](model-proxy.md)
  rejects anonymous traffic while legacy mode retains its separate anonymous
  scope.
  - **Local evidence (not complete):** Rust role/tool gates fail closed before
    schema validation (including worker-only `open_pr`, reviewer-only `review_pr`
    and workspace-operator project lifecycle tools); `read_artifact` is confined
    to the canonical project subdirectory and rejects symlinked roots; project
    Git operations bind to the verified `github_repo` and installation before
    scoped tokens are issued; proxy tokens, reservations, queues, usage and
    persisted budgets are project-local; worker/reviewer/PM inference calls and
    rule-engine status carry the project credential. Optional Compose overrides
    provide project-named private volumes for **new installations only**
    ([volumes](upgrades/u4c-volumes.md)), separate internal agent networks for
    offline use ([networks](upgrades/u4c-networks.md)), read-only per-project Git
    cache subpaths ([cache](upgrades/u4c-cache.md)) and per-container `json-file`
    rotation plus project labels (labels are not ACLs;
    [logs](upgrades/u4c-logs.md)). The U.4c code merged in PR #26 (`f770f35`)
    with hosted CI/audit green and a static independent approval. Compose model
    tests and SQLite/loopback tests remain synthetic/local evidence and do not
    establish a real multi-project deployment, Docker log delivery or
    volume-reassignment migration. U.4c remains open until the U.4e acceptance
    evidence exists. Volume reassignment automation, complete
    process/filesystem isolation inside one container and the full permission
    matrix for every resource remain open. Existing deployment upgrades must
    preserve the volume/Compose plan and use the
    [U.4b backup runbook](upgrades/u4b.md).
- [ ] **U.4d — Single queue.** One worker processes one ticket at a time, with
  priority, FIFO tie-breaking and protection against indefinite waiting. Terminate
  processes and clean context before switching projects. When recovering a
  lease, validate project and attempt and reconcile external effects.
  - **Implemented locally:** per-project automatic claims use queue-entry order
    with priority classes and promote tickets waiting at least eight successful
    dispatches in that project; the clock, lease/run and queue position are
    transactional, with SQLite fixture tests for equal ticket IDs across
    projects, explicit bypass, restart ordering, failed/expired tickets rejoining
    at the tail and equal-ID clock isolation. `claim_ticket` enforces one active
    lease per `(project_id, worker_id)` with replay-before-limit and
    `lease_active` (409). Q guards recovery with a persisted
    `reclaim_intent`, guarded server reclaim and immediate post-replay
    renewal, and Q delivery reconciles divergent/absent PRs and the
    `invalid_state`/`in_review` race without releasing the attempt. The worker
    registers as a Linux child subreaper per
    attempt: cleanup preserves pre-existing children (for example entrypoint
    services), reaps ordinary and `setsid` detached descendants, and exits the
    worker if cleanup fails; a process-group guard covers cancellation, with a
    two-second descendant deadline and `/proc`/signal-permission requirements.
  - **Q recovery and delivery (implemented locally):** Q persists a
    `reclaim_intent` (claim key, expected previous attempt and original
    arguments) before the network call; an exact replay runs before reading
    preconditions or mutating state, the server rejects a divergent
    `expected_previous_attempt` with `checkpoint_mismatch` (409), and a
    successful replay renews the lease immediately before resuming work or
    delivery. The renewal threshold shares the effective heartbeat interval,
    startup wait and whole-second timestamp precision, while genuinely
    insufficient renewals still stop with reconciliation required. For Q PR
    delivery the worker records `delivery.commitHead`/`q_opened_head`,
    validates the complete list/open receipt (project, head, branch, ticket,
    author, non-empty/known open PR ID), re-lists once after a conflict or
    `invalid_state` (including the `in_review` race), and returns
    `checkpoint_mismatch` without releasing the job, checkpoint or attempt
    when the PR is missing, ambiguous, foreign or divergent. Explicit Q child
    `open_pr` renews and persists current lease fences
    (`expected_attempt`/`expected_run_id`) before opening and validates the
    receipt project, ticket, branch, author, open status, known non-empty PR ID
    and non-zero 40-hex head before persisting `pr_id`/`q_opened_head`; a
    mismatch requires reconciliation without releasing the lease. Worker
    `open_pr`, `renew_lease`, `release_lease` and `post_chat` calls require
    both lease fences (`expected_attempt`/non-empty `expected_run_id`), and a
    worker can only post chat as its authenticated agent; missing or stale
    fences are rejected with `checkpoint_mismatch`/`lease_expired` (409) or
    `forbidden` (403) before ticket, chat or GitHub mutation. Bolt retains its
    `release_intent` replay, lease verification and `checkpoint_mismatch` path. Local Rust/Node suites cover the replay,
    rejection and receipt cases. A Compose E2E exercised the integrated stack with the real
    Pi-Bolt v1.6.0 JIT binary and the synthetic Rust fixture provider,
    orchestrator and OpenBot locally and in hosted CI; it remains synthetic
    evidence and does not cover real provider billing/TLS, real GitHub or Bolt
    loss/recovery and charges. Explicit PR edits after `open_pr` are not
    re-verified before delivery.
  - **Merged state:** the U.4d code merged in PR #26 (`f770f35`) with hosted
    CI/audit green and a static independent approval; U.4d remains open.
  - **External effects (implemented locally):** GitHub `open_pr` persists a
    fence-bound `external_effects` intent before pushing or creating a PR and
    marks it `applied` only in the transaction that saves the local PR. On
    lease loss, conflict or ambiguous API response, reconciliation adopts a
    local PR, closes an orphaned remote PR whose head still matches the intent,
    or records `superseded`/`failed` anomalies; `reconcile-external-effects`
    retries pending intents. Local mock GitHub + smart-HTTP git tests cover
    success, compensation, push failure and anomaly cases; real GitHub
    behavior remains unvalidated.
  - **Open gaps:** cross-project scheduling and guaranteed process/context
    cleanup when one physical worker switches projects remain open. Local
    queue/lease/worker tests (including a synthetic Q worker kill/resume and
    project-switch test against a mock orchestrator) do not establish a real
    Compose two-stack switch, Bolt loss/recovery and charges or external charge
    reconciliation.
- [ ] **U.4e — Acceptance.** Run two independent projects, one of them
  without the sample preset, with equal ticket IDs. Test denial of cross access
  in MCP, Git, files, tools, costs and UI. Alternate tickets, kill
  and resume the worker, prove absence of duplicate PR and charge,
  restore the backup and record independent review evidence.
  - **Partial local evidence merged:** SQLite/loopback tests cover equal IDs in
    tickets, leases, runs, PRs, reviews, validations and artifacts; Q and Bolt
    launch fixtures use separate homes, MCP configs and project tokens; proxy
    tests cover project budgets/queues and the opt-in 5xx stop; the backup guard
    restricts legacy volume replacement to verified storage with
    `--replace-volumes --apply --confirm-restore`, preserves SQLite and the
    pre-restore copy and is tested with shell fixtures plus a local synthetic
    Docker/Compose exercise (`e2e/u4b-backup-restore-real.sh`, real SQLite and
    named volumes); OpenBot selection, worker descendant cleanup, a synthetic
    Q worker kill/resume/project-switch test and service-level two-project
    switch/reclaim tests have local coverage. A Compose E2E exercised the real
    Pi-Bolt v1.6.0 JIT binary against the synthetic Rust fixture provider,
    orchestrator and OpenBot locally and in hosted CI. The code and partial
    evidence merged in PR #26 (`f770f35`) with hosted CI/audit green and a
    static independent approval; the pre-merge static review noted missing env
    bytes/mode rollback and automated image-override regression tests as
    residual caveats, and follow-up offline regression coverage now addresses
    both locally (hosted CI validation pending for the follow-up branch). U.4e
    remains open.
  - **Still required:** a full two-project acceptance run (including a project
    without the sample preset), effective A→B ticket alternation by one worker
    in a real Compose two-stack switch, kill/resume proof without duplicate PRs
    or charges in both Q and Bolt with a real provider, an off-host
    backup/restore exercise with real data, and real GitHub/provider
    billing/TLS evidence. The Compose E2E and synthetic backup/restore remain
    synthetic evidence only and do not establish these items. Authorization
    between owners, full Durable conversation continuity, idempotent
    delivery/chat and durable receipts remain open. The U.4b backup guard is
    described in [docs/upgrades/u4b.md](upgrades/u4b.md).
- [x] **U.4f — Project stacks.** Let each project repository supply its own
  worker stack (root `Dockerfile`/compose plus optional
  `.agentic-heaven/stack.json`) with a validated manifest of services and
  declared endpoint host/port environment variable names. Keep the platform
  validator, agents and control plane generic; reject unsafe compose features,
  secrets and paths outside the repository. See
  [docs/stacks.md](stacks.md).
- [ ] **U.4g — Optional autonomous validation.** Evaluate ZeroClaw only for
  out-of-the-box exploratory testing, to see whether unexpected results appear.
  It is an opt-in, isolated advisory layer behind the mandatory deterministic
  Validator — never a replacement for build, Lua, server, visual or smoke
  gates, never the merge authority and never a required CI check. Require
  separate sandboxing, model-proxy-only inference, bounded resources and no
  platform credentials or host access. See
  [docs/zeroclaw-evaluation.md](zeroclaw-evaluation.md).

#### Runtime continuation

- [ ] **V — Subtasks.** Live graph, supervised children, inherited quotas,
  cancellation and resumption. Keep the single worker isolated and an independent reviewer.
- [ ] **W — Extensibility.** Packages/extensions — skills, plugins, tools,
  profiles, templates and themes — from the approved catalog, with pinned
  versions, minimal permissions, isolated installation without secrets and
  per-role/project/attempt activation after review. Updates are tested in a
  candidate image, preserve active tasks and support rollback.
- [ ] **X — Pi and Bolt catalog.** Index the public catalog, OpenSec packages,
  npm and authorized Git sources. Require quarantine + ClamAV, origin/signature/
  hash and extraction limits; separate public discovery from project-approved
  catalog and activation; check compatibility (RPC/web, Durable, JIT/AOT) and
  keep approval, activation by role/project, audit and rollback in Rust.
- [ ] **Y — Specialized tools.** Web search and reading, PDFs,
  browser and LSP. Validate sources, output limits and credential protection.

### Site and communication

- [ ] **Z — Own Web/PWA.** Install and apply the `modern-web-guidance` skill
  before the frontend. Test local HTTPS, authentication, reconnection, keyboard,
  WCAG 2.2 AA accessibility and layouts for phone, tablet and computer.
- [ ] **AA.1 — Conversations.** Streaming, attachments, paginated history, session
  tree, compaction, steering during execution and message queue.
- [ ] **AA.2 — STT.** Microphone button, explicit permission, tap or
  hold, recording indicator, silence, cancellation and editing before
  sending. Discard audio by default. Keep text available without permission.
- [ ] **AA.3 — PM/Brainstormer TTS.** Hear the response or summary, choose
  voice and speed, pause and stop. Omit code and long logs from speech.
- [ ] **AA.4 — Fluid conversation.** Turn taking, speech interruption
  by the user, echo control and fallback to text on failure or disconnect.
  Require authenticated visual confirmation for critical decisions.
- [ ] **AB — Tracking.** Events, tools, subtasks, diffs and
  controlled terminal. Reconnect without losing progress or revealing secrets.
- [ ] **AC — Management.** Tickets, plans, decisions, review and merge queue
  linked to the approved SHA and diff.
- [ ] **AD — Import via the site.** Quarantine, ClamAV, extraction limits,
  attachments per conversation/ticket and blocking if verification fails.
- [ ] **AE — Visual marketplace.** Search, filters, profiles, installation,
  updates, compatibility diagnosis and rollback.

#### Voice selection in phases AA.2–AA.4

Re-evaluate the available technologies at the start of these phases. Prioritize
free local execution on CPU with an MIT license. Record license, version and origin
of the engine, weights, voices and dependencies separately; require approval
for exceptions. No mandatory paid API and no external sending by default.
Compare with the same authorized PT-BR audios (natural speech, noise, pauses,
file names, OTClient, TFS, Lua and Rust). Measure errors in words and technical
terms, naturalness evaluated by the user, improper cuts, memory,
CPU, size, time to first transcription and first audio, turn-switching latency
and interruption (median and p95). Also measure with the worker active.
Document the choice per hardware and how to unload models.

### Administration and delivery

- [ ] **AF — Providers.** URL and key in the panel; validate destination, authentication,
  list models, test and activate without exposing keys to agents. Display the
  fallback chain per AI profile and alert if a second option compatible
  and authorized by the budget is missing. Test unavailability before
  selection and failure during the call separately. The deterministic Validator
  is independent of models.
- [ ] **AG — Pricing.** Identify base model and capabilities, record official
  source, date and confidence. Separate reference, contracted rate, estimated cost
  and unknown price.
- [ ] **AG.1 — Global fallback in Rust.** After the profile targets and
  alternative profiles, search the entire catalog authorized for the
  role. Apply permissions, privacy, protocol, tools, modality,
  remaining context and cost ceiling before ordering by measured quality,
  health, latency, price and available capacity. Deterministic tie-breaking.
  Cover PM/Brainstormer, workers, reviewer and optional validator AI calls;
  keep deterministic tests independent of inference.
  Limit attempts and duration, deduplicate targets across profiles and record
  the cause and cost per attempt without private content. Respect restrictive
  overrides and budget even at the last level.
- [ ] **AG.2 — Health and resumption in Rust.** Circuit breaker per target and
  provider, with bounded wait, `Retry-After` and controlled probing before
  readmission. Distinguish transient failure from invalid configuration and
  request error. With no eligible option, persist the wait, release resources,
  notify the operator and revalidate lease and budget on resumption. Test
  total unavailability and recovery, concurrency and restart. Do not repeat
  ambiguous effects automatically nor concatenate streams from different models;
  require reconciliation after partial output or possible charge.
- [ ] **AH — Evaluations.** Compare quality, cost and time on the same evaluation
  tasks; routing changes depend on operator decision.
- [ ] **AI — Visual.** Compare screenshots, results and Validator artifacts.
- [ ] **AJ — Observability.** Correlate ticket, attempt, model,
  tools and consumption without double counting.
- [ ] **AK — Versions.** Monitor Pi-Bolt, Pi base version, Durable and extensions.
- [ ] **AL — Updates.** Verify signature, test candidate image and
  rollback, preserve active tasks and request approval before the switch.
- [ ] **AM — Performance.** Compare CPU, RSS, storage, tokens and concurrency.
- [ ] **AN — Real E2E.** Real project repositories, GitHub, authorized providers, mobile
  devices and voice, including disconnect and recovery.
- [ ] **AO — Optional VPS.** Validate migration, HTTPS, backups, restoration and
  remote access while keeping local deployment independent.

### Execution record R–AO

| Stage | Local evidence | Status |
|---|---|---|
| R.1 | Lab with two sessions per runtime, Code Mode, signals, SIGKILL and Rust receipt. Candidate: extension in official Bolt. | Reviewed in `ceacbdc`; custom AOT build not validated |
| R.2 | Five-round measurements with Bubblewrap, gVisor systrap and Docker runc reference. | Reviewed up to `df2b69e`; [comparison limits](sandbox-r2.md) |
| S | [Worker Bolt supervisor](bolt-worker.md), Q fallback on the next attempt, cancellation including a grandchild in another session, file paths confined to the checkout. | `c041788`, `23015d7`, `d458206`, `b4d196e`, `c4b12cc`; opt-in, Q remains default |
| T.1–T.5 | Local delivery by SHA, cross-worker repeat blocking, CI wait with Pi Durable, local charge and checkout of another UID's repo. 41 worker tests. | `a9654b8`, `785e2fa`, `12d2b2a`, `8b8345e`; interruptions before recording the commit require reconciliation |
| T — recovery/CI wait | PR #3: Durable CI wait and terminal cleanup as uid 10001, startup sweep skipping non-file entries. 77 worker tests with `WORKER_BIN`; 30 in JS reference mode. | Merged in `2d889c4` |
| U.1–U.2 | Local commands, hooks, reasoning, sessions, context files, skills, tools and MCP resources; production profile classified in [docs/bolt-worker.md](bolt-worker.md) (extension commands owner-deferred as in Q). 23 tests in Bubblewrap and 23 in systrap. | Branch `feat/phase-u-parity` (PR #4); [Linux matrix](../e2e/pi-lab/README.md) |
| U.4a | Versioned project profiles with operator registration/approval/selection/archiving, immutable content hashes, built-in core fallback without game configuration, sample preset, effective profile delivered to worker/reviewer/PM/validator claims, and permission intersection with required role baselines and non-fatal `profile_forbidden` denials. See [docs/profiles.md](profiles.md). | Merged in `97b23d7` (PR #12) |
| U.4b | Project registration/editing/selection/archiving by `project_id` in Workspace (OpenBot UI/API) and MCP; workspace operator token (`wop_`) with closed surface; active-project banner and confirmation dialogs before ticket promotion, approval decisions and project mutations (review/merge queues displayed read-only); archived projects read-only; backup/verify/simulate/restore CLI and runbook for SQLite and named volumes. See [docs/upgrades/u4b.md](upgrades/u4b.md). | Merged in `8312c2d` (PR #13) |
| U.4b backup guard | Volume replacement allowed only for verified legacy storage with default local volumes, canonical `/data` mounts and an operator-provided `--replace-volumes --apply --confirm-restore`; requires rendered Compose inventory, preserves the restored SQLite database and pre-restore copy, and ignores `orchestrator-data` archives. Shell fixture tests plus a local synthetic Docker/Compose backup/simulate/restore exercise (`e2e/u4b-backup-restore-real.sh`) pass; no off-host restore with real user data. | Merged in `f770f35` (PR #26); hosted CI/audit green and static independent approval. Pre-merge static review noted missing env bytes/mode rollback regression coverage; follow-up offline regression coverage now addresses it locally. Hosted CI runs the offline fake-`docker` script test; the real Docker/Compose/SQLite exercise remains local and is not run by hosted CI. |
| U.4c | Role-gated MCP surfaces, project-local artifacts with canonical subdirectory checks, verified project GitHub repository/installation binding, project bearer tokens with isolated proxy budgets/usage/queues, project inference credentials and rule-engine status, optional project volumes/internal networks/cache mounts/log rotation and Compose model tests. U.4e acceptance and live multi-project deployment still pending. | Merged in `f770f35` (PR #26); hosted CI/audit green and static independent approval. U.4c remains open pending U.4e acceptance evidence. |
| U.4d | Automatic per-project queue ordering with priority, queue-entry FIFO ties and eight-dispatch waiting promotion; transactional queue clock; single active lease per `(project_id, worker_id)` with `lease_active` (409) and replay-before-limit; Linux subreaper descendant cleanup preserving baseline children; OpenBot project-selection epoch/reset and post-create manual-selection preservation; Q `reclaim_intent`/guarded replay with immediate renewal and Q PR receipt/full-reconciliation for conflicts and `invalid_state`/`in_review`. | Merged in `f770f35` (PR #26); hosted CI/audit green and static independent approval. U.4d remains open pending real Bolt loss/recovery/charges and two-project Compose switch evidence. |
| U.4e | Partial evidence only: equal IDs across projects, Q/Bolt launch isolation, proxy project separation and opt-in 5xx stop, backup guard fixtures and local synthetic backup/restore, descendant cleanup, synthetic Q worker kill/resume/project-switch and service-level two-project switch/reclaim tests. A Compose E2E exercised the real Pi-Bolt v1.6.0 JIT binary with the synthetic Rust fixture provider, orchestrator and OpenBot locally and in hosted CI. No two-project Compose acceptance run, off-host/real-data restore or real GitHub/provider billing/TLS evidence yet. Local Compose E2E and backup/restore remain synthetic evidence. | Partial evidence merged in `f770f35` (PR #26); hosted CI/audit green and static independent approval (pre-merge static review noted missing env bytes/mode rollback and automated image-override regression tests; follow-up offline regression coverage now addresses both locally, with hosted CI validation pending). U.4e remains open. |
| U.4c–U.4e local Compose E2E | Local and hosted-CI `bash e2e/run.sh` with the verified signed Pi-Bolt v1.6.0 JIT archive and the synthetic Rust fixture provider/orchestrator/OpenBot; markers `E2E_CHAT_OK`, `E2E_ONE_OK`, `E2E_QUEUE_OK` and `E2E_BOLT_OK`. Synthetic evidence only: not real provider billing/TLS, real GitHub, off-host/real-data restore or a two-project real acceptance run. | Merged in `f770f35` (PR #26); hosted CI/audit green and static independent approval for the merged code. |
| U.4f | Project-owned worker stacks via root `Dockerfile`/compose and optional `.agentic-heaven/stack.json`; strict manifest validation, safe compose subset, declared endpoint env names delivered to worker and validator claims, fail-closed stored descriptors. See [docs/stacks.md](stacks.md). | Merged in `3d49d52` (PR #23) |
| U.4g | Initial ZeroClaw evaluation only for optional out-of-the-box exploratory testing, never a deterministic gate, merge authority or required check. See [docs/zeroclaw-evaluation.md](zeroclaw-evaluation.md). | Documented in `1ce89d6`; runtime implementation not started |
| Routing (phase C base) | Rust test of unavailability per role; 7 phase C tests and 26 proxy tests passed. Global selection AG.1 and circuit AG.2 remain pending. | Awaiting independent review |
