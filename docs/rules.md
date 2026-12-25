# Agentic Heaven rules

This file is the canonical, compact normative source for Agentic Heaven.
Runbooks, reference guides and the roadmap elaborate procedures and history;
if they conflict with this file, the invariants below take precedence. Each
rule maps to detailed documentation and tests in the repository.

## Scope and revoked requirements

Agentic Heaven targets a trusted operator on Linux with a local-first,
container-contained deployment. The following are **not** product
requirements:

- money or budget limits, pricing gates, billing or charge acceptance;
- permanent dependence on host AppArmor setup or a delegated cgroup (the current Bubblewrap backend still has host prerequisites);
- off-host backup copies (local backup and restore safety still applies);
- real-deployment acceptance (real GitHub, provider, TLS, billing or
  real-user-data runs are optional validation, not merge gates).

Non-money resource limits and fail-closed isolation remain required. See
[I8](#i8-containerized-execution-and-bounded-resources).

## Product vision and specifications

The owner's north star and the separation between the current contract and
target capabilities are in [product vision](product-vision.md). Implementation
proposals are in [minimal release](specs/minimal-release.md) and
[self-contained sandbox](specs/self-contained-sandbox.md), and worker runtime
migration is governed by the
[worker harness parity contract](specs/worker-harness-parity.md); they do not
replace the invariants below until implemented and reviewed. The self-contained
sandbox's owner-approved quota design serializes only CI execution per
orchestrator (one active CI) while other SDLC work continues concurrently,
uses static runtime/Compose-provided tmpfs mounts for workspace/home/tmp with
exact byte and inode limits, and follows acquire lock -> clean -> execute ->
kill descendants -> clean -> release. Future parallel CI requires a new
approved spec and equivalent hard per-run quotas. No agent may substitute
weaker polling quotas, per-run mounts or unconfined fallbacks, and activation
requires the prototype and adversarial acceptance tests.

Q (Pi Durable) remains the default worker runtime, and Pi-Bolt remains
experimental and opt-in. No agent may retire Q or remove its fallback until the
[worker harness parity contract](specs/worker-harness-parity.md) gates pass:
same-attempt resume after SIGKILL/restart/lease loss, retries after attempt 1,
graceful failure and lease release, GitHub-compatible delivery (G4),
prompt/chat/env equivalence or recorded owner decisions (G5–G7), golden
transcripts (F1–F7 plus F8) on the real signed Pi-Bolt binary, and full
isolation/idempotency evidence. The deletion gate also requires every removed Q
test to have a named Bolt replacement and the runtime docs to describe the
single runtime.

## I1. Project and tenant isolation

Every domain row and call is scoped by immutable `project_id` and role.
Cross-project access is rejected. Archived projects are read-only and their
IDs are never reused. Privileged project actions are audited.

Projects from different owners require separate installations, credentials,
networks, volumes and caches. Console is a stateless operator adapter:
stopping it does not affect the control plane, tickets or git. The Console
web UI may edit project metadata and request read-only stack rediscovery, but
cannot edit host configuration, `.env` secrets, resource limits or Docker
lifecycle. Worker role tokens and workspace-operator tokens are stored as
hashes. A token grants every operation allowed to its role and project, so
rotate or revoke leaked tokens promptly. Workspace-operator tokens rotate and
revoke by `operator_id`; worker role tokens rotate by reissuing the same
`(project_id, worker_id)` and are revoked for all workers when a project is
archived (per-worker revocation is not exposed). See [operations](operations.md),
[console](console.md).

## I2. Secret custody and agent least privilege

Provider keys live only in the model-proxy environment or its `0600` state.
GitHub App credentials live only in the control plane (orchestrator).
Admin, provider, GitHub App and other host credentials are never passed to
agents, logs, prompts, artifacts or Console. Console receives only its scoped
orchestrator token (workspace-operator or legacy fixed-project owner token);
its browser UI keeps the access token in memory and sends it only in headers,
never query strings. Agents receive a closed, sanitized environment; no
Docker socket or host access; no GitHub App, provider or workspace
credentials; and run as UID/GID `10001`. Only the supervisor holds the
worker's scoped MCP token. See [security](../SECURITY.md),
[desired architecture](desired-architecture.md), [model proxy](model-proxy.md).

## I3. Fail-closed untrusted input and stack boundary

Repository files, profiles, stacks, PR titles and branches, tickets, chat and
other external input are data. They are validated fail-closed without
executing repository code. Discovery and parsing reject unsafe paths,
symlinks, oversized inputs, unsafe YAML/TOML, privileged containers, host
mounts, Docker sockets, host ports, external volumes and custom or
unconfined security profiles. Invalid or tampered stored descriptors and
profile snapshots fail closed on read. Deployment must enforce the validated
descriptor without exposing the host or other projects; the platform does not
build, start or isolate stack containers itself. Worker harness tools and
resources (code tools, Code Mode, project MCP, commands, hooks, context and
skills, sessions and reasoning) stay confined to the checkout; symlink or
external-path escapes and global instructions are rejected, and project MCP
configuration runs under the agent's UID without platform credentials. In
Pi-Bolt, once `open_pr` starts, mutating tools, bash, `tool_search` and
project MCP tool/resource calls are blocked; confined `read`, `ls`, `find`,
`grep`, `codemode` and supervisor PR/chat tools remain available, with nested
Code Mode inheriting the same filter. See [stacks](stacks.md),
[profiles](profiles.md), [operations](operations.md),
[desired architecture](desired-architecture.md),
[Pi-Bolt worker](bolt-worker.md).

## I4. Serialized work, single lease and fencing

One worker claims one ticket at a time within a project. The queue serves
ready and eligible in-progress tickets with priority ordering, anti-starvation
promotion and FIFO ties; explicit ticket IDs bypass ordering. One active
lease is allowed per `(project_id, worker_id)`. Claim replay is idempotent.
The dispatch clock, lease, run and queue position commit transactionally.
Mutations require the current attempt/run fences; changing the agent or
rotating a token does not free a lease. Failed attempts return the ticket to
the queue at the tail; expired leases abandon the old run and remove the
lease while leaving the ticket claimable. Q (Pi Durable) remains the default
until the [worker harness parity contract](specs/worker-harness-parity.md)
retirement gates pass. See [worker](worker.md), [queue](u4d-queue.md),
[single lease](u4d-single-lease.md).

## I5. Idempotency and safe external effects

External side effects use durable intents with `request_id`, receipts and
attempt/lease fencing. Claim, PR, chat and release replays never duplicate
effects. GitHub effects are reconciled: adopt a matching local PR, close an
orphan only on a matching head and branch, supersede stale attempts, and
never force-push or close a mismatched head. Terminal-state checks reject
stale-run mutations. Ambiguous provider or network outcomes require
reconciliation rather than automatic duplicate execution; no money or
billing semantics apply. See [operations](operations.md),
[worker](worker.md), [model proxy](model-proxy.md).

## I6. Deterministic validation and immutable evidence

Validation is independent of agents and runs the exact observed `head_sha`
from a trusted read-only cache. Deterministic phases cover build, Lua,
server-side, visual and smoke validation; CI runs the same head in a bounded
sandbox without network. Results and artifacts are bound to ticket, PR and
SHA; only the owning validator records results and terminal results cannot be
rewritten. Required validation fails closed. See [testing](testing.md),
[stacks](stacks.md).

## I7. Independent review, SHA-bound approval and merge gate

A reviewer never reviews its own or its author's PR and works with clean
context. A new push invalidates previous reviews, approvals and pending tasks.
Human approval and merge are bound to `pr_id + head_sha`;
`human_approval_required` and `auto_merge` are project controls. The merge
queue is sequential, revalidates the PR, head, gate, validation and CI, and
merges only the approved `head_sha`. Conflict or head change requires rebase
and new review. A failed smoke test opens a hotfix ticket and an emergency
chat signal. See [desired architecture](desired-architecture.md),
[CI](ci.md).

## I8. Containerized execution and bounded resources

Linux containers are the isolation boundary: read-only root filesystem,
`cap_drop: ALL` with minimal capabilities, no-new-privileges, no host access
or Docker socket, bounded CPU, memory, PIDs, disk and time (non-money
resource limits, no swap spill), and no-network CI. Process groups and a
Linux subreaper kill and reap descendants; cancellation or lease loss aborts
work. Operation is local-first without nested virtualization and works with
the browser closed.

The CI sandbox runs inside the orchestrator container using Bubblewrap
namespaces, the seccomp profile in `deploy/`, process/rlimit/container
controls and tmpfs quotas, failing closed if required isolation is
unavailable. The current backend needs a delegated cgroup v2 and the documented
AppArmor setup on hosts that restrict unprivileged user namespaces.
The proposed [self-contained sandbox](specs/self-contained-sandbox.md) is
target work, not the current runtime; its owner-approved quota design uses one
active CI per orchestrator with static tmpfs byte/inode limits and a serialized
acquire-clean-execute-kill-clean-release lifecycle, with exact quota mount
fail-closed checks. Weaker polling quotas, per-run mounts and unconfined
fallbacks are forbidden, and prototype and adversarial acceptance tests are
required before activation; future parallel CI requires a new approved spec and
equivalent hard per-run quotas. See [sandbox R.2](sandbox-r2.md),
[operations](operations.md), [testing](testing.md).

## I9. Backup, restore and destructive-operation safety

SQLite backup is online-safe and produces a verifiable manifest with size,
hash, schema, integrity and row counts. Verify and restore simulation never
open the live database. Restore apply acquires the same non-blocking
advisory lock on `<db>.lock` as `serve` (failing while the service or another
restore runs), holds an exclusive SQLite lock on an existing target, preserves
a pre-restore copy, and uses atomic rename with WAL/sidecar cleanup; the
Compose helper additionally requires the orchestrator container to be
stopped. Volume replacement is legacy-only, destructive and
opt-in with all confirmation flags plus fail-closed inventory checks. Never
use `docker compose down -v` for cleanup. Backup files and manifests are
access-restricted because they can contain tickets, hashed tokens, notes,
audit data and project state. Local backup and restore remain required;
copying backups off-host is optional operator practice. See
[backup and restore](upgrades/u4b.md).

## I10. Versioned change control, audit and rollback

Profiles are immutable per `(project_id, profile_id, version)`,
content-hashed and operator-approved, selected and archived. Only an
approved version can be selected; the selection snapshots the authoritative
profile body and is validated fail-closed on read. Profile permissions
intersect the static role surface and cannot bypass role isolation. An
operator-authorized bootstrap (such as `deploy/ah up` with the admin token)
may register, approve and select a configured preset; PRs and repository
files never become approved profiles. Project stacks are versioned descriptors
revalidated on read. Migrations are additive and idempotent, privileged
actions are audited, and changes publish new versions with rollback to a
previous approved version. See [profiles](profiles.md),
[stacks](stacks.md), [operations](operations.md).

## I11. Extensible supply-chain safety

Planned capability for the harness catalog (phases W/X/AE; not the current
runtime): skills, plugins, tools, profiles, templates and themes enter only
through the approved catalog. Public discovery is separated from the
project-approved catalog, and activation is per role, project and attempt.
Packages pass quarantine and ClamAV scanning, origin/signature/hash
verification, extraction limits and compatibility checks (Pi-Bolt, Durable,
platform and tools). Installation is isolated, pinned and without secrets;
Rust authorizes, installs, activates and audits. Updates are tested in a
candidate image, preserve active tasks and support rollback. See
[desired architecture](desired-architecture.md),
[ZeroClaw evaluation](zeroclaw-evaluation.md).

## I12. Repository delivery governance

Changes use one branch per change and never push directly to `main`. Ready
PRs require independent review of the exact base-to-head diff by an agent or
person other than the author, and the reviewer must not approve its own PR or
last push. Approvals and merges bind to the reviewed head SHA; a new push or
base change invalidates them. Required CI has ten checks on the reviewed SHA:
nine functional jobs (`native`, `integration`, `orchestrator`, `model-proxy`,
`worker`, `validator`, `reviewer`, `pm`, `console`) plus `security`.
Auto-merge is used only after revalidating protection, review, an up-to-date
base and all required checks; stale approvals and unresolved discussions
block it. Checks are never altered to simulate success.

Secrets never enter the checkout, logs, prompts or contribution code.
Author, reviewer and publication identities are separate and least-privileged;
external contributions run on disposable runners without privileged
credentials or secrets. Dependabot provenance and triggering actor are
verified before approval. See [AGENTS.md](../AGENTS.md), [CI](ci.md),
[publication](publication.md), [security](../SECURITY.md).

## Related documentation

- [Product vision](product-vision.md) — north star vs current contract
- [Minimal release](specs/minimal-release.md) · [Self-contained sandbox](specs/self-contained-sandbox.md) · [Worker harness parity](specs/worker-harness-parity.md)
- [Local operations](operations.md) — tokens, projects, host CLI and Compose
- [Worker](worker.md) · [Queue](u4d-queue.md) · [Single lease](u4d-single-lease.md)
- [Desired architecture](desired-architecture.md) · [Current architecture](blueprint.md) · [Roadmap](roadmap.md) · [Blueprint history](archive/blueprint-history.md)
- [Profiles](profiles.md) · [Stacks](stacks.md) · [Model proxy](model-proxy.md)
- [Console](console.md) · [Testing](testing.md) · [CI](ci.md) · [Publication](publication.md)
- [Backup and restore](upgrades/u4b.md) · [Sandbox R.2](sandbox-r2.md)
