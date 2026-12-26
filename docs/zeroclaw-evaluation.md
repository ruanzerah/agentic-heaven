# Optional autonomous validation (ZeroClaw evaluation)

This document records the initial evaluation for phase **U.4g**. It does not
approve integrating ZeroClaw into the runtime: it defines the only role in which
the technology could be useful and the security boundary any later experiment
must preserve.

## Verdict

- **No as a replacement for the deterministic Validator.** Build, Lua, server,
  visual (Xvfb/XFCE/scrot) and smoke checks are reproducible, model-independent
  gates. A model-driven agent cannot become the required pass/fail authority.
- **Only for out-of-the-box exploratory testing**, to see whether unexpected
  results appear. This is its sole intended purpose: an optional signal in a
  later, separately reviewed phase, not deterministic validation, merge
  authority or a required check. It may explore adversarial scenarios, propose
  reproductions or surface surprising behavior in project repositories, while
  deterministic checks remain mandatory and fail-closed.

## Evaluated technology

| Item | Finding (2026-12-22) |
|---|---|
| Project | `zeroclaw-labs/zeroclaw` |
| License | Apache-2.0 / MIT |
| Implementation | Rust; standalone binary (roughly 40 MB in the inspected release) |
| Latest inspected release | `v0.9.1` (2026-12-13) |
| Configuration | TOML at `~/.zeroclaw/config.toml`, schema version 4 |
| Integration surface | OpenAI-compatible providers, MCP/tools, shell, HTTP and browser capabilities |
| Main hazard | YOLO mode disables workspace/tool/sandbox safeguards and is explicitly unsafe on shared infrastructure |

Sources are the public repository, release metadata and documentation under
`docs/book/src` (security overview, YOLO mode, provider configuration and
sandboxing). Re-check version, license and advisory status at the start of the
phase; pin the exact artifact and hash used in any candidate image.

## Required boundary if piloted

- **Opt-in per project/profile** and disabled by default; no project stack or PR
  can turn it on by itself.
- **Separate deployment unit** from the deterministic Validator and from the
  control plane. Prefer its own container/process identity with read-only base
  filesystem, dropped capabilities, no host mounts, no Docker socket, no shared
  network namespace and ephemeral writable scratch space.
- **No authority or credentials**: no orchestrator/GitHub App tokens, no
  provider API keys, no reviewer/worker/PM credentials. Inference may only call
  the model-proxy with an explicit role, token/resource limits and timeout.
- **Read-only checkout copy** of the exact reviewed SHA, bounded CPU, memory,
  pids, disk and wall-clock time, with orphan-process cleanup after timeout.
- **Deterministic gate stays first**: it always runs and decides pass/fail.
  Autonomous output is stored as separate advisory artifacts/suggestions and
  never as a required validation phase result.
- **No YOLO mode**, no unrestricted host shell, no arbitrary package installs
  and no secrets in prompts, environment, logs or artifacts.

## Acceptance criteria for a pilot

1. Isolation tests prove that a hostile repo instruction cannot reach the
   orchestrator, GitHub credentials, provider keys, host filesystem or other
   projects; a forced timeout kills the whole process group.
2. Disabling the feature, or the model-proxy being unavailable, leaves the
   existing deterministic validation flow and merge requirements unchanged.
3. Advisory results record the model, token usage, duration, exact SHA and
   artifact hashes without duplicating effects or blocking the queue.
4. License/version/provenance and dependency audit are recorded; operator
   approval is required before enabling any pilot.
