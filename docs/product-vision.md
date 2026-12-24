# Product vision

This file records the owner's north star for Agentic Heaven. It separates the
**current contract** — what the repository implements and what
[rules.md](rules.md) requires today — from **target capabilities** that are
planned, partial or experimental. Target statements are direction, not claims
that a feature already exists. Where this file and [rules.md](rules.md) differ
about current behavior, [rules.md](rules.md) takes precedence; target work must
not describe itself as current until implemented, tested and reviewed.

## North star

Agentic Heaven is a self-hosted, local-first platform for turning an owner's
ideas and repository context into reviewed, validated changes. Its target
experience is an integrated Console as the primary interface: the owner chats
and brainstorms with a PM, the PM plans tickets, and workers execute only those
tickets and submit changes for deterministic validation and independent review.
The target worker runtime is the full Pi-Bolt harness with Pi Durable
continuity, recovery and long sessions. The platform evolves toward
multi-agent and multi-project operation, generic Git and public/private GitHub,
an approved marketplace for worker upgrades, plugins, extensions and skills,
and Console panels for Validator visual evidence and model-proxy administration.

The product must run locally and optionally on a VPS, self-hosted, with no
mandatory paid service dependency, optimized small binaries and containers,
and a clear boundary between the source repository and release artifacts:
release images contain only runtime assets, never docs, tests, CI or
development files. Console configuration should offer simple and advanced
paths without exposing host secrets or weakening security. Secret handling
remains least-privilege, and any post-quantum capability is described with
honest limits rather than overclaimed. Existing SDLC, security, audit,
idempotency, fencing, deterministic validation and review/merge guarantees are
preserved as capabilities evolve.

## Current contract versus target capabilities

| Capability | Current contract | Target capability (not yet complete unless stated) |
|---|---|---|
| Integrated Console | Stateless operator adapter in its own container; workspace and fixed-project modes; chat, status, tickets, approvals, PR diff, artifacts and project metadata; access token stays in browser memory. | Integrated Console/Workspace as the primary interface for planning, execution tracking, visual evidence, model-proxy panels, marketplace and simple/advanced configuration; current host config, secrets and Docker lifecycle remain outside the browser. |
| PM/Brainstormer | PM container and `pm` role converse with the owner through control-plane chat, read the repository read-only through MCP, create/edit tickets and track status; PM does not implement, review or approve. | Richer brainstorming and planning conversation in the integrated Console while preserving the PM role boundary and read-only repository access. |
| Worker boundary | One worker claims one ticket at a time within a project; workers implement, commit and submit PRs, while validation, review, approval and merge remain separate roles and queues. | Workers only execute claimed tickets and submit changes for validation/review; retain this boundary with the full Pi-Bolt harness and no self-review or self-merge. |
| Worker harness and recovery | Q (Pi Durable) is the default worker runtime; Pi-Bolt is experimental and opt-in. Durable runs, leases, fencing and idempotent external effects are normative in the orchestrator. | Full Pi-Bolt harness as the single agent runtime, with Pi Durable checkpoints, recovery, long sessions and resumption of the same attempt without repeating effects; remove the temporary fallback only after parity, failure and isolation evidence. |
| Validation, review and evidence | Deterministic Validator runs build, Lua, server-side, visual and smoke phases and records immutable artifacts bound to the exact SHA; Reviewer works with clean context; approval and merge bind to the reviewed head. Console can currently view artifacts through its artifact routes. | Validator visual-evidence and model-proxy panels integrated into Console, alongside the existing deterministic validation, model-proxy APIs and SHA-bound review/merge gates. |
| Multi-agent and multi-project | Every domain row and call is scoped by `project_id` and role; per-project tokens and workspace-operator project management exist; `deploy/ah` manages one active project stack at a time. Projects from different owners require separate installations. Cross-project scheduling/cleanup and two-project acceptance remain open. | Multi-agent and multi-project operation with isolated projects, queues, credentials, volumes and evidence while keeping owner separation and fail-closed isolation. |
| Git and GitHub | Git remains the source of truth; local-only repositories and GitHub App-linked repositories are supported with fail-closed credential handling, durable external-effect intents and local mock/synthetic evidence. Real GitHub acceptance is optional validation. | Generic Git hosts and public/private GitHub as first-class sources under the same least-privilege credentials, reconciliation, review and merge guarantees. |
| Hosting, dependencies and size | Local-first Linux deployment with Docker Compose; no hosted control-plane SaaS is required, external model providers are operator-configured, and VPS use remains optional. | Local and optional VPS self-hosting with no mandatory paid service dependency, and optimized small binaries/containers measured by the release work. |
| Source versus release boundary | The source repository keeps development assets: docs, e2e, tests, fixtures/mocks, `.github` CI, dev configs, deploy helpers and dev-only host/fixture tools. | Release artifacts contain only usable runtime assets and licenses; docs, tests, CI, dev files, mocks/fixtures and other forbidden artifacts never ship in release. See [minimal release spec](specs/minimal-release.md); release compliance must be verified rather than assumed. |
| Console configuration | Console may edit project metadata and request read-only stack rediscovery; host config, `.env` secrets, resource limits and Docker lifecycle stay in `deploy/ah`. | Simple and advanced configuration in Console with safe defaults and explicit advanced controls, while preserving the same secret and host/Docker boundaries. |
| Secrets and cryptography | Least-privilege secret custody: agents, Console and logs never receive admin, provider or GitHub App credentials; scoped tokens are hashed and role/project-bound; Console keeps its browser token in memory. No post-quantum guarantee is claimed today. | Keep least-privilege secret custody and adopt post-quantum capabilities only with explicit scope, algorithms, migration, interoperability/performance limits and honest residual-risk documentation. |
| SDLC, security, audit and idempotency | Normative rules I1–I12 cover isolation, custody, fail-closed input, single lease/fencing, idempotent effects, deterministic validation, independent review/SHA-bound merge, bounded resources, backup/restore, versioned profiles/audit, extension safety and repository governance with ten required checks. | Preserve these guarantees in every new capability; no feature removal and no weakening of security, review, merge, audit or ten required checks. |

## Sandbox target and approved quota design

The **current contract** is container-contained CI isolation inside the
orchestrator container using Bubblewrap namespaces, the seccomp profile,
process/rlimit/container controls and tmpfs quotas; it fails closed when
required isolation is unavailable and never falls back to unconfined execution.
No host AppArmor setup or host cgroup delegation is required.

The **target** is the self-contained Linux sandbox proposed in
[self-contained sandbox spec](specs/self-contained-sandbox.md): Landlock plus
an additive seccomp filter, unique per-run UID/GID, `no_new_privs`, empty
supplementary groups, capability verification, existing rlimits/watchdogs and
cleanup, with no sandbox package, host AppArmor profile, host cgroup
delegation, mount namespace or user namespace. It must remain fail-closed and
must never use an unconfined fallback.

**Approved quota design — one active CI per orchestrator:** only CI execution
serializes per orchestrator, while other SDLC work continues concurrently. The
self-contained backend uses static runtime/Compose-provided tmpfs mounts for
`/workspace`, `/ci-home` and `/tmp` with exact byte (`size`) and inode
(`nr_inodes`) limits. The serialized lifecycle is acquire lock -> clean ->
execute -> kill descendants -> clean -> release. Missing or misconfigured
quota mounts or limits fail closed; there are no per-run mounts, no polling
quotas and no unconfined fallback. Future parallel CI requires a new approved
spec and equivalent hard per-run quotas. No agent may substitute weaker
polling quotas or activate the backend without the prototype and adversarial
acceptance tests required by the spec. Until then the current fail-closed
Bubblewrap contract stays in force.

## Non-negotiable constraints and change control

- Do not add mandatory paid-service dependencies or weaken self-hosted
  operation.
- Do not add host AppArmor setup, delegated host-cgroup provisioning or
  unconfined production/test fallbacks.
- Do not include docs, tests, CI, fixtures/mocks or other development artifacts
  in release artifacts.
- Do not use weaker polling quotas or per-run mounts in the sandbox, and do not
  activate the self-contained backend without the required prototype and
  adversarial acceptance tests.
- Do not remove features or weaken security, audit, idempotency, review, merge
  or the ten required checks.
- Before changing architecture, sandbox, Console or release behavior, read
  [AGENTS.md](../AGENTS.md), this vision, [rules.md](rules.md) and the relevant
  specifications: [minimal release](specs/minimal-release.md) and
  [self-contained sandbox](specs/self-contained-sandbox.md).
