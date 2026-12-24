# Roadmap — open capabilities

This file lists open, planned and target capabilities. Nothing here is a claim
that a capability is implemented; current behavior and the normative contract
are defined by [rules.md](rules.md) and summarized in
[current architecture](blueprint.md). The owner's north star is in
[product vision](product-vision.md), the target design in
[desired architecture](desired-architecture.md), and phase checklists,
owner decisions, commit/PR/test evidence and earlier execution narratives in
[blueprint history](archive/blueprint-history.md).

## Current/next

- **Single worker with full Pi-Bolt harness + Pi Durable:** consolidate phases
  S and T: one agent, one harness and one session per attempt; resumption after
  crash/SIGKILL/restart without duplicating PRs, destructive commands or usage
  counters; durable wait for CI or a human response with a deadline, signals
  and lease revalidation; remove the temporary Q fallback only after recovery,
  compatibility and isolation evidence. Local evidence exists for S and for T
  delivery/recovery; full acceptance remains open.
- **Pi parity (U):** finish U.1/U.2/U.3 so the Linux feature matrix is 100%
  classified, enabled features are tested, limits are documented and deferrals
  have owner approval. U.1–U.2 have local evidence on the
  `feat/phase-u-parity` branch.
- **Phase R follow-ups:** the R.1 candidate is the extension in official Bolt;
  a custom AOT build is not validated. R.2 comparison limits are documented in
  [sandbox R.2](sandbox-r2.md).
- **Self-contained sandbox (target):** complete the prototype and adversarial
  acceptance tests in the
  [self-contained sandbox spec](specs/self-contained-sandbox.md) before
  production activation. Respect the owner-approved quota design: one active CI
  per orchestrator, static tmpfs mounts for `/workspace`, `/ci-home` and `/tmp`
  with exact byte/inode limits, and acquire lock -> clean -> execute -> kill
  descendants -> clean -> release. Missing or misconfigured quotas fail closed;
  no per-run mounts, polling quotas or unconfined fallbacks. Future parallel CI
  requires a new approved spec and equivalent hard per-run quotas. The current
  fail-closed Bubblewrap contract remains in force until then. See
  [product vision](product-vision.md#sandbox-target-and-approved-quota-design).
- **Minimal release (target):** verify release compliance against the allowed
  runtime inventory; docs, tests, CI, fixtures/mocks and other development
  assets must not ship. See
  [minimal release spec](specs/minimal-release.md).

### Phase U.4 — Generalization and multiple projects

U.4a profiles, U.4b registration and U.4f project stacks are merged. Open items:

- **U.4c — Isolation:** validate every combination of project, identity, role
  and resource in Rust; complete process/filesystem isolation inside one
  container, volume-reassignment automation and the full permission matrix;
  cover Docker log delivery and volume-reassignment migration. U.4c remains
  open until U.4e acceptance evidence exists. See [profiles](profiles.md),
  [model proxy](model-proxy.md) and the
  [U.4c override guides](upgrades/u4c-volumes.md).
- **U.4d — Single queue:** cross-project scheduling and guaranteed
  process/context cleanup when one physical worker switches projects remain
  open; add Bolt loss/recovery and local Compose two-project switch evidence.
  External GitHub effect intents and reconciliation are implemented and
  mock-tested locally. See [queue](u4d-queue.md) and
  [single lease](u4d-single-lease.md).
- **U.4e — Acceptance:** full local two-project acceptance run including a
  project without the sample preset; effective A→B ticket alternation by one
  worker in a local Compose two-stack switch; kill/resume proof for Q and Bolt
  against the synthetic fixture provider without duplicate PRs or double-counted
  usage; local backup/restore acceptance evidence. Authorization between owners,
  full Durable conversation continuity, idempotent delivery/chat and durable
  receipts remain open. Local and containerized synthetic evidence is the
  accepted scope for now. See
  [the upgrade runbook](upgrades/u4b.md).
- **U.4g — Optional autonomous validation:** evaluation only; runtime
  implementation has not started. ZeroClaw may be an opt-in isolated advisory
  layer for out-of-the-box exploratory testing behind the mandatory
  deterministic Validator, never a replacement for validation gates, merge
  authority or required CI, with separate sandboxing, model-proxy-only
  inference, bounded resources and no platform credentials or host access. See
  [ZeroClaw evaluation](zeroclaw-evaluation.md).

## Runtime continuation

- **V — Subtasks:** live graph, supervised children, inherited quotas,
  cancellation and resumption; keep the single worker isolated and an
  independent reviewer.
- **W — Extensibility:** approved-catalog packages and extensions (skills,
  plugins, tools, profiles, templates and themes) with pinned versions, minimal
  permissions, isolated installation without secrets, role/project/attempt
  activation after review, candidate-image updates preserving active tasks and
  rollback.
- **X — Pi and Bolt catalog:** index the public catalog, OpenSec packages, npm
  and authorized Git sources; require quarantine + ClamAV, origin/signature/hash
  and extraction limits; separate public discovery from the project-approved
  catalog and activation; check compatibility (RPC/web, Durable, JIT/AOT); keep
  approval, role/project activation, audit and rollback in Rust.
- **Y — Specialized tools:** web search and reading, PDFs, browser and LSP with
  validated sources, output limits and credential protection.

## Site, communication and marketplace

- **Z — Own Web/PWA:** apply `modern-web-guidance` before frontend work; test
  local HTTPS, authentication, reconnection, keyboard, WCAG 2.2 AA
  accessibility and phone/tablet/computer layouts.
- **AA.1 — Conversations:** streaming, attachments, paginated history, session
  tree, compaction, steering during execution and message queue.
- **AA.2 — Speech-to-text:** microphone button, explicit permission, tap/hold,
  recording indicator, silence, cancellation and editing before sending;
  discard audio by default and keep text available without permission.
- **AA.3 — PM/Brainstormer text-to-speech:** hear the response or summary,
  choose voice and speed, pause and stop; omit code and long logs.
- **AA.4 — Fluid conversation:** turn taking, user speech interruption, echo
  control and text fallback on failure or disconnect; require authenticated
  visual confirmation for critical decisions.
- **Voice selection for AA.2–AA.4:** re-evaluate technologies at phase start;
  prioritize free local CPU execution with MIT license; record license, version
  and origin of engine/weights/voices/dependencies; require approval for
  exceptions; no mandatory paid API and no external sending by default. Compare
  on the same authorized PT-BR audio and measure naturalness, technical-term
  errors, improper cuts, memory/CPU/size, latency to first transcription/audio,
  turn switching and interruption (median/p95), also with the worker active;
  document the choice per hardware and how to unload models.
- **AB — Tracking:** events, tools, subtasks, diffs and controlled terminal;
  reconnect without losing progress or revealing secrets.
- **AC — Management:** tickets, plans, decisions, review and merge queue linked
  to the approved SHA and diff.
- **AD — Import via the site:** quarantine, ClamAV, extraction limits,
  attachments per conversation/ticket and blocking on verification failure.
- **AE — Visual marketplace:** search, filters, profiles, installation,
  updates, compatibility diagnosis and rollback.

## Administration, reliability and delivery

- **AF — Providers:** panel URL and key; validate destination and
  authentication, list models, test and activate without exposing keys to
  agents; display the fallback chain per AI profile and alert when a second
  compatible authorized option is missing; test unavailability before
  selection and failure during a call separately; keep the deterministic
  Validator independent of models.
- **AG — Model metadata:** identify base model and capabilities, recording
  official source, date and confidence.
- **AG.1 — Global fallback in Rust:** after profile targets and alternatives,
  search the full catalog authorized for the role; apply permissions, privacy,
  protocol, tools, modality, remaining context and resource limits before
  ordering by measured quality, health, latency and capacity; use deterministic
  tie-breaking; cover PM/Brainstormer, workers, reviewer and optional validator
  calls; keep deterministic tests independent of inference; limit attempts and
  duration; deduplicate targets across profiles; record cause and token usage
  per attempt without private content; respect restrictive overrides and
  permissions at every level.
- **AG.2 — Health and resumption in Rust:** circuit breaker per target and
  provider with bounded wait, `Retry-After` and controlled probing before
  readmission; distinguish transient failure from invalid configuration or
  request error; with no eligible option persist the wait, release resources,
  notify the operator and revalidate the lease on resumption; test total
  unavailability/recovery, concurrency and restart; do not automatically repeat
  ambiguous effects or concatenate streams from different models; require
  reconciliation after partial output or an ambiguous provider request.
- **AH — Evaluations:** compare quality, token usage and time on the same
  evaluation tasks; routing changes depend on operator decision.
- **AI — Visual:** compare screenshots, results and Validator artifacts.
- **AJ — Observability:** correlate ticket, attempt, model, tools and token
  usage without double counting.
- **AK — Versions:** monitor Pi-Bolt, Pi base version, Durable and extensions.
- **AL — Updates:** verify signature, test the candidate image and rollback,
  preserve active tasks and request approval before switching.
- **AM — Performance:** compare CPU, RSS, storage, tokens and concurrency.
- **AN — Extended E2E:** project repositories, external integrations,
  authorized providers, mobile devices and voice, including disconnect and
  recovery.
- **AO — Optional VPS:** validate migration, HTTPS, backups, restoration and
  remote access while keeping local deployment independent.

## Cross-cutting product targets

From [product vision](product-vision.md):

- Integrated Console/Workspace as the primary interface for planning,
  execution tracking, visual evidence, model-proxy panels, marketplace and
  simple/advanced configuration, without moving host configuration, secrets or
  Docker lifecycle into the browser.
- Generic Git hosts and public/private GitHub as first-class sources under the
  same least-privilege credentials, reconciliation, review and merge guarantees.
- Local and optional VPS self-hosting with no mandatory paid service dependency
  and optimized small binaries/containers measured by release work.
- Post-quantum capability only with explicit scope, algorithms, migration,
  interoperability/performance limits and honest residual-risk documentation.
