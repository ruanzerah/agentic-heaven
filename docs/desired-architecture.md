# Desired architecture — Agentic Heaven

> Owner decision (2026-12-21): simplify the worker to **a single
> agent with a full harness** and a **ticket queue**. This document
> describes the target; the current contract is summarized in
> [`blueprint.md`](blueprint.md) and migration history and evidence are in
> [blueprint history](archive/blueprint-history.md).

## 1. Core idea

Think of the worker as **a person with a full harness at their disposal**:

- a single worker;
- it pulls tickets from a queue, one at a time;
- the full Pi-Bolt harness runs inside it, with all available tools and
  features — like an agent in OpenCode, Pi or another harness;
- **Pi Durable** is the continuity layer of that same agent: it keeps the session,
  checkpoints and recovery after a crash, SIGKILL or lease loss, without repeating
  effects;
- **Code Mode** stays enabled because it keeps context clean and makes
  execution faster on composed calls.

There are no two workers or two executors competing per attempt. There is
**one agent, one harness, one session per attempt** and, behind it, a minimal
Rust supervisor that only handles identity, lease, security and
delivery.

## 2. What the agent has at its disposal

The Pi-Bolt harness runs in full inside the worker:

- code tools: `read`, `write`, `edit`, `bash`, `grep`, `find`, `ls`;
- **Code Mode** and `tool_search`;
- project MCP tools and resources;
- commands, hooks, context files (`AGENTS.md` etc.) and skills;
- sessions, models, `reasoning_effort` selection and reasoning levels;
- subagents/harness features when enabled by phase V/W;
- **harness packages/extensions**: skills, plugins, tools, profiles,
  templates and themes, installed from the approved catalog.

### 2.1 Harness packages, plugins and marketplace

The worker is not stuck only with what ships in the image: it can use
packages from the harness ecosystem — the same idea as an OpenCode/Pi with
plugins, skills and extra tools — as long as they go through the
orchestrator's control.

- **Catalog**: indexes Pi/Bolt, OpenSec packages, npm and authorized Git sources,
  separating the public catalog from the project-approved catalog.
- **Types**: skills, plugins, tools, profiles, templates and themes.
- **Discovery vs. activation**: finding a package does not mean it can
  run. The operator/policy approves; activation is per role, project and
  attempt.
- **Security**: every package enters quarantine, goes through ClamAV, origin/signature/hash
  verification, extraction limits and permission review.
- **Compatibility**: before activating, validate Pi-Bolt/harness version,
  RPC/web protocol, Durable support, JIT/AOT, available tools and
  Linux platform).
- **Isolated installation**: pinned version, own directory/volume, minimal
  permissions and no access to secrets; the agent uses the package, but does not receive
  control-plane tokens or provider keys.
- **Rust decides**: the agent may request/discover a package; whoever authorizes,
  installs, activates and records the audit is the Rust side (orchestrator/supervisor).
- **Lifecycle**: update tested in a candidate image, approval before
  the switch, preservation of active tasks and rollback to the previous version.
- **Visual marketplace**: evolution in Agentic Heaven Workspace (phase AE) with search,
  filters, profiles, installation, updates, compatibility diagnosis and
  rollback.

The Rust supervisor **is not a second agent** and does not trim the harness
tools. It only:

- holds the worker's scoped MCP token (the agent never sees secrets);
- renews the lease and terminates the process tree if it loses the lease;
- mediates external actions (`open_pr`, `post_chat`, `list_prs`) with an allowlist;
- collects the atomic bundle and performs idempotent finalization.

The child agent runs as UID/GID `10001`, with a sanitized environment, without
provider keys, without GitHub App credentials and without an MCP token in the process.

## 3. Roles

| Role | Where it lives | Responsibility |
|---|---|---|
| Operator | Console/CLI | chat, follow up, approve/reject PRs and promote tickets in manual mode |
| PM/Brainstormer | Own container + Console | read repo read-only, create/edit tickets, track status; chat with the owner |
| **Worker (single)** | Own container | pull the next ticket from the queue, implement with the full harness, commit and deliver PR |
| Validator | Deterministic runner | build, Lua, server-side, visual (Xvfb + XFCE + scrot) and smoke; generate artifacts |
| Reviewer | Own clean context | review another agent's PR; never review its own work |
| Orchestrator | Rust control plane | queues, tickets, leases, decisions, approvals, merge queue and audit |
| Model-proxy | Separate Rust service | inference with aliases, fallback, usage counters, rate limit and catalog |

## 4. Queue flow

The system is a pipeline of queues; each stage claims an item, works with
a lease and delivers the next step.

### 4.1 Ticket queue

- Tickets are in `backlog`, `ready`, `in_progress` or `changes_requested` in
  the orchestrator.
- In automatic mode the PM promotes `backlog → ready`; in manual mode the operator
  promotes.
- The **single worker** performs atomic/idempotent `claim_ticket` within one
  project. Automatic selection considers `ready` and unleased `in_progress`
  tickets without a pending Bolt generation whose dependencies are all `done`.
  Explicit ticket IDs (including `WORKER_TICKET_ID`) bypass ordering.
- Ordering first serves tickets that have waited at least eight successful
  automatic claims since their queue entry, oldest queue entry first; otherwise
  priority is `urgent`, `high`, `medium`, then other (`low`), with queue-entry
  FIFO ties. A promoted ticket cannot be overtaken by later entries; failed or
  expired attempts rejoin at the tail.
- While it works on one ticket, the others wait in the queue — there
  is no second worker competing. `claim_ticket` enforces one active lease per
  `(project_id, worker_id)`, returning `lease_active` (409) for automatic and
  explicit claims before ticket selection; changing the agent or rotating a
  token keeps the lease.
- The dispatch clock, lease, run and queue position commit transactionally;
  replay, explicit claims, renewal and rollback do not advance the clock.
- On definitive failure (`release_lease` with failure), the ticket returns to
  `ready` and rejoins the queue at the tail; on crash or expired lease, the old
  run is abandoned and the lease removed, keeping the ticket `in_progress`
  claimable by `claim_ticket`.
- Cross-project scheduling and guaranteed process/context cleanup when one
  physical worker switches projects remain open in U.4d. External GitHub
  effects use fence-bound durable intents with orphan-PR compensation and a
  local reconciler (see [operations](operations.md#github-external-effects));
  local tests use mock GitHub and smart-HTTP git fixtures.

### 4.2 Execution in the worker

1. `claim_ticket` returns `{ticket, lease, run, model_decision}`; `attempt`
   is nested in `run`/`lease`, while `ticket.attempts` stores the
   attempt counter, and `executor` is local worker configuration
   persisted alongside the pending claim.
2. The Pi-Bolt agent starts a durable session for the attempt
   (stable `durable_task_id`).
3. The agent uses the full harness: code tools, Code Mode, MCP,
   commands, hooks, context, skills, chosen model/effort.
4. Inference always through model-proxy, with no key in the agent.
5. On crash/SIGKILL/lease loss, Durable resumes the **same attempt** with
   checkpoints and without repeating already confirmed effects.
6. New attempt (`changes_requested`) opens a new session with clean context.
7. On completion, the agent requests `open_pr`; the supervisor exports an atomic bundle and
   publishes it through the orchestrator.

### 4.3 Validation/CI queue

- `open_pr` creates/updates PR, check and validation task.
- The Validator performs atomic `claim_validation` and runs the exact `head_sha` in
  read-only checkout.
- The CI sandbox runs the same `head_sha` in a disposable copy without network.
- Results and artifacts are recorded against ticket, PR and SHA.

### 4.4 Review queue

- `review_tasks` receives one task per PR/head.
- The Reviewer claims with `claim_review`, always excluding the PR author.
- Receives diff, CI, validation, artifacts and model decision; responds with strict
  JSON (`approve` or `request_changes`).
- A new push invalidates old review/approval.

### 4.5 Approval and merge queue

- Human approval is linked to `pr_id + head_sha`; a new push makes it `stale`.
- The `merge_queue` is sequential: revalidates open PR, head, gate, validation and CI
  before applying the merge exactly on the approved `head_sha`.
- Conflict or head change → `stale`/`blocked`, requiring rebase and new
  review.
- Failed smoke on the integrated head creates a hotfix ticket and an
  `EMERGENCY MEETING` message in chat.

## 5. Pi-Bolt + Pi Durable, without confusion

| Piece | What it is | What it is not |
|---|---|---|
| **Pi-Bolt** | the agent's full harness: tools, Code Mode, MCP, commands, hooks, context, skills, sessions, model/effort | not a second agent nor a security supervisor |
| **Pi Durable** | persistence/continuity layer: journal/checkpoints, `durable_task_id`, resuming the same attempt, deduplication of effects | not another executor nor another harness |
| **Rust Supervisor** | worker gatekeeper: scoped token, lease, external mediation, bundle, finalization | not the agent's brain nor does it limit harness tools |

The target is **a single agent runtime**: Pi-Bolt as harness and Durable as
continuity. During the transition, the already validated runner remains as an
internal fallback. Q must not be retired until all gates in the
[worker harness parity contract](specs/worker-harness-parity.md) pass; durable
resumption alone is not sufficient.

## 6. Limits that still apply

- Secrets only in the control plane and model-proxy; never in the agent.
- The agent talks only to model-proxy and authorized MCP.
- Control-plane git never executes in a worktree writable by the agent; every
  fetch/diff/merge/push uses neutral environment and config.
- Bundles are validated inert files (regular, no symlink, ≤ 512 MiB).
- External actions have `request_id`/receipt and reconciliation to avoid duplicating PR,
  inference request or command.
- CI runs without network inside the orchestrator container with Bubblewrap
  namespaces, the seccomp profile in `deploy/`, rlimits, quota tmpfs and group
  kill. The current backend uses a delegated cgroup and needs the documented
  AppArmor setup on hosts that enforce it.
- Containers with read-only rootfs, `cap_drop: ALL` and minimal capabilities.
- Everything scoped by `project_id` and role; cross-project operation is rejected.
- Project repositories supply their own worker stack via a root `Dockerfile`
  and/or compose file plus optional `.agentic-heaven/stack.json`; the platform
  owns the validator, agents and control plane, validates the declaration
  fail-closed and keeps the Docker socket and host privilege out of the control
  plane. Per-project networks, volumes, healthchecks and container lifecycle are
  deployment-layer responsibilities; see [`stacks.md`](stacks.md).
- Local-first operation, without nested virtualization; VPS is optional.

## 7. What changes compared with the previous design

- **The second worker leaves**; an explicit ticket queue for a single
  worker **enters**.
- **The idea of two executors/"modes" competing leaves**; a full Pi-Bolt harness
  with Durable as continuity **enters**.
- **Exposure of supervisor internals as if they were the
  agent leaves**; a minimal Rust supervisor invisible for security/lease **stays**.
- **Code Mode stays** as an important context and performance feature.
- **Harness packages/extensions and marketplace are included** (skills, plugins,
  tools, profiles, templates and themes) with pinned version, quarantine,
  approval, role-based activation and rollback.
- **Separate queues for validation/CI, review and merge stay**, now added to the
  ticket queue.

## 8. Phases and evolution

Open capabilities, acceptance criteria and remaining gaps are in
[roadmap.md](roadmap.md); phase checklists, owner decisions, merge status and
test evidence are preserved in the
[execution record](archive/blueprint-history.md#execution-record-rao).

- **Current/next**: close phases S and T to consolidate the single worker with
  full Pi-Bolt + Durable under the [worker parity gates](specs/worker-harness-parity.md), then U Pi
  parity. Local evidence exists for S, T delivery/recovery and U.1–U.2.
- **U**: inventory and test full Pi harness parity (tools, commands, hooks,
  context, sessions, models and reasoning) — Linux-only target. U.1–U.2 have
  local evidence on the `feat/phase-u-parity` branch.
- **U.4**: generalization and multiple projects. U.4a (profiles), U.4b
  (registration) and U.4f (project stacks) are merged; the U.4b backup guard,
  U.4c (isolation) code, U.4d (single queue) code and partial U.4e local
  evidence are preserved in history. U.4c, U.4d and U.4e remain open for the
  remaining local acceptance evidence and gaps in the
  [U.4 roadmap](roadmap.md#phase-u4--generalization-and-multiple-projects).
  Project-owned stacks declare the project's worker services and endpoints
  without taking over the platform validator, agents or control plane; see
  [`stacks.md`](stacks.md). Cross-project scheduling and process/context cleanup
  on project switch remain open in U.4d, and local two-project acceptance
  remains open in U.4e. External GitHub effect intents and reconciliation are
  implemented and mock-tested locally. U.4g is only the
  [ZeroClaw evaluation](zeroclaw-evaluation.md), with no runtime.
- **Self-contained sandbox and minimal release**: target work is specified in
  [the sandbox spec](specs/self-contained-sandbox.md) and
  [the minimal release spec](specs/minimal-release.md); the current
  Bubblewrap contract remains in force until activation
  criteria pass.
- **V**: subtasks inside the same worker, with inherited quotas and cancellation.
- **W/X**: extensibility and Pi/Bolt catalog with pinned versions, minimal
  permissions and rollback.
- **Y**: specialized tools (web, PDF, browser, LSP).
- **Z–AE**: Agentic Heaven Workspace Web/PWA, conversations with
  streaming/attachments, local STT/TTS voice, tracking, management, quarantine
  import and marketplace.
- **AF–AN**: provider administration, global fallback, circuit breaker,
  evaluations, observability, versions, updates, performance and extended E2E.
- **AO**: optional VPS with HTTPS, backup and restore, keeping independent
  local operation.
