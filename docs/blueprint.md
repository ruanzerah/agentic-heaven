# Agentic Heaven — current architecture and contract

This guide summarizes the architecture and contract currently implemented and
operated. The single normative source is [rules.md](rules.md); if this summary
conflicts with it, `rules.md` takes precedence. The owner's north star and the
separation between the current contract and target capabilities are in
[product-vision.md](product-vision.md). The target design is in
[desired-architecture.md](desired-architecture.md), open work in
[roadmap.md](roadmap.md), and historical phase checklists, owner decisions,
commit/PR/test evidence and earlier deployment narratives in
[blueprint history](archive/blueprint-history.md).

## Current runtime

- **Platform:** trusted operator on Linux, local-first with Docker Compose and
  optional VPS; no nested virtualization; operation works with the browser
  closed.
- **Control plane:** Rust orchestrator with SQLite WAL and MCP HTTP/JSON-RPC.
  No Docker socket in the orchestrator; services connect through MCP with
  role/project-scoped tokens. Domain rows and calls are scoped by immutable
  `project_id`.
- **Worker:** a single worker claims one ticket at a time from a per-project
  priority/FIFO ticket queue with anti-starvation promotion and one active lease
  per `(project_id, worker_id)`. Q (Pi Durable) is the default runtime and
  fallback; Pi-Bolt is experimental and opt-in. See [worker](worker.md),
  [queue ordering](u4d-queue.md) and [single lease](u4d-single-lease.md).
- **Execution and delivery:** durable runs, attempts, leases, idempotent claim
  replay, attempt/run fences and durable external-effect intents with PR
  reconciliation. The supervisor holds the scoped token while the agent runs as
  uid/gid `10001` in a closed environment. Git remains the source of truth;
  control-plane git never runs in an agent-writable worktree, and bundles are
  validated inert files. See [worker execution and recovery](worker.md),
  [Pi-Bolt worker](bolt-worker.md) and
  [GitHub external effects](operations.md#github-external-effects).
- **Model access:** a separate Rust model-proxy service; agents receive
  `MODEL_PROXY_URL` and optionally their project token, never provider keys.
  It provides aliases/fallback, streaming adapters, per-provider limits and
  bounded queues, per-project usage counters and provider queues, and opt-in
  authenticated mode plus ambiguous 5xx stop. A deterministic rule engine in
  the orchestrator records model decisions. See [model proxy](model-proxy.md).
- **Validation and merge flow:** the deterministic Validator runs build, Lua,
  server-side, visual (Xvfb/XFCE/scrot) and smoke phases on the exact
  `head_sha` from a trusted cache and records immutable artifacts. An
  independent Reviewer works with clean context; approvals and the sequential
  merge queue bind to `pr_id + head_sha`, revalidating the gate, head,
  validation and CI. CI runs without network inside the orchestrator container
  with Bubblewrap namespaces, the seccomp profile in `deploy/`, rlimits, tmpfs
  quotas, timeout and process-group kill, failing closed when isolation is
  unavailable. The current backend needs a delegated cgroup and, on hosts
  enforcing AppArmor, the documented profile. See
  [testing](testing.md), [CI](ci.md) and [sandbox R.2](sandbox-r2.md).
- **Operator surfaces and projects:** the PM/Brainstormer and stateless Console
  containers use scoped tokens; Console provides chat, status, tickets,
  approvals, PR diff, artifacts and project metadata without storing domain
  state. Versioned profiles and repository-owned stacks keep the platform
  generic; local and GitHub App-linked repositories are supported with
  fail-closed credentials. Host CLI, Compose layout, tokens, backup/restore and
  guarded legacy volume recovery are documented in [operations](operations.md),
  [console](console.md), [profiles](profiles.md), [stacks](stacks.md) and
  [the upgrade runbook](upgrades/u4b.md).
- **Security and governance:** rules I1–I12 cover isolation, secret custody,
  fail-closed input, serialized work and fencing, idempotency, deterministic
  validation, independent review and merge, bounded resources, backup/restore,
  versioned change control, supply-chain safety and repository delivery
  governance. See [rules.md](rules.md) and [SECURITY.md](../SECURITY.md).

## Target and planned work (not current claims)

- **Worker consolidation:** the full Pi-Bolt harness as the single agent runtime
  with Pi Durable continuity, removing the temporary Q fallback only after
  the [worker harness parity gates](specs/worker-harness-parity.md) pass. See
  [desired architecture](desired-architecture.md) and [roadmap](roadmap.md).
- **Self-contained sandbox:** proposal using Landlock, an additive seccomp
  filter, unique per-run UID/GID and the owner-approved one-active-CI static
  tmpfs quota design. It is not active until prototype and adversarial
  acceptance tests pass; the current Bubblewrap contract
  remains in force. See
  [product vision](product-vision.md#sandbox-target-and-approved-quota-design)
  and [the sandbox spec](specs/self-contained-sandbox.md).
- **Minimal release:** release artifacts must contain only runtime assets; the
  source-versus-release boundary and allowed inventory are in the
  [minimal release spec](specs/minimal-release.md).
- **Other open capabilities:** Pi parity, multi-project isolation and
  acceptance, extensibility and catalog, specialized tools, Workspace Web/PWA
  and voice, provider administration/fallback/health, observability, updates,
  extended E2E and optional VPS. Open criteria are in [roadmap.md](roadmap.md);
  past evidence is in
  [blueprint history](archive/blueprint-history.md).
