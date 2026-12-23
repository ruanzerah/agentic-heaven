# Tests and validation

Local verification is split by component and by end-to-end flow:

- **Orchestrator:** `cargo test --locked` in `orchestrator/` covers domain,
  MCP/CLI, workspace/CI sandbox, profiles (`phase_u4a.rs`), workspace/backup/
  locking (`phase_u4b*.rs`), proxy/project isolation (`phase_u4c.rs`),
  queue ordering (`phase_u4d.rs`), single lease (`single_lease.rs`),
  project stacks (`phase_u4f*.rs`), workspace CI/security and artifacts.
  The sandbox tests require Bubblewrap and a delegated cgroup v2; they fail
  closed if unavailable.
- **Native Rust suites:** `cargo test --locked --manifest-path
  native/Cargo.toml` covers platform contracts, the host `ah` CLI and project
  TOML/env handling (with a fake `docker` in `PATH`), model-proxy (`proxy`,
  `proxy_config`, `proxy_limits`), the worker supervisor (`worker`), validator,
  reviewer, PM and OpenBot. These suites spawn the real Rust binaries against
  temporary repositories, local mock MCP/HTTP servers and synthetic scripts;
  no network or real credentials are used.
- **Mandatory worker JavaScript suites:** `worker` keeps only the Pi Durable
  child chain (`worker/src/`) and Pi-Bolt extensions (`worker/bolt/`). With
  `WORKER_BIN`, `WORKER_NODE` and `PROXY_BIN` set, `node --test
  worker/test/*.test.js` runs the unit/codemode/job-context and Bolt tests plus
  `worker.recovery.test.js` (re-claim, `lease_expired`, transferred lease, stale
  state, replay and renewal), `worker.q-delivery.test.js` (PR receipt
  validation and re-listing on conflicts/`invalid_state`) and
  `worker.e2e.test.js` (claim replay, delivery reconciliation, Q recovery and
  Bolt recovery/fencing tests when `BOLT_DIR` is provided). Older Node service
  implementations and their compatibility suites were removed after their
  coverage moved to Rust.
- **Compose composition:** `node --test e2e/proxy-compose.test.mjs` renders
  Compose with `docker compose --env-file /dev/null ... config --format json`
  for the single-worker baseline and override combinations. It also asserts
  that the declared memory limits sum below 4 GiB. It does not exercise
  Docker Engine log rotation or network routing.
- **Compose end-to-end:** `bash e2e/run.sh` (Linux, Compose >= 2.24.4,
  delegated cgroup v2) builds the production images with the core Compose
  file plus the database and visual feature overlays, and uses a temporary
  project `agentic-heaven-e2e-$$-$RANDOM`, `--env-file /dev/null` (ignoring
  `deploy/.env`), a synthetic Git repo and local model responses from the
  dependency-free Rust `e2e-fixture` binary (`native/src/bin/e2e-fixture.rs`,
  built as the `fixture` target in `native/Dockerfile`), which also provides
  the `token`, `check` and `health` helpers. It creates a temporary sub-cgroup,
  removes its volumes and sub-cgroup on exit, and
  checks `E2E_CHAT_OK` (PM response via OpenBot), `E2E_ONE_OK` (claim,
  commit, PR, CI with Bubblewrap, five validator phases, PNG reading,
  reviewer, owner approval and local merge) and `E2E_QUEUE_OK` (the single
  worker drains queued tickets sequentially with distinct
  tickets/branches/commits, isolated volume/display/db checks). It does not
  access GitHub or compile a real product repository.
- **Optional Bolt E2E:** set `BOLT_ARCHIVE` to the path printed by
  `bash e2e/bolt-runtime.sh --archive` and optionally
  `BOLT_VARIANT=jit` (default) or `default`. The helper resolves the latest
  stable official signed Pi-Bolt release dynamically, verifies the release
  key fingerprint and Ed25519 signature over `SHA256SUMS`, and checks the
  signed archive SHA-256; no version or hash is pinned. The test mounts the
  archive read-only in temporary workers and expects `E2E_BOLT_OK` after two
  sequential Bolt RPC sessions. Production Compose remains Q by default;
  Bolt requires a local project (no GitHub remote). On Ubuntu AppArmor
  hosts, `E2E_APPARMOR=1` loads an E2E-only Bubblewrap profile; it is not a
  deployment setting.
- **Optional rendered OpenBot test:** described under [OpenBot UI](openbot.md);
  it is separate from the Rust integration suite and does not replace the
  OpenBot HTTP/MCP or Rust tests.

## CI workflow

This repository's `.github/workflows/ci.yml` runs `CI` on ready PRs to
`main` and pushes to `main`: there are nine functional jobs (`native`,
`integration`, `orchestrator`, `model-proxy`, `worker`, `validator`,
`reviewer`, `pm`, `openbot`) plus the `security` check. The per-service jobs
run the corresponding Rust integration suites (`native/tests/proxy*.rs`,
`worker.rs`, `validator.rs`, `reviewer.rs`, `pm.rs`, `openbot.rs`); the
`worker` job also installs the Pi manifest and runs the mandatory JavaScript
Pi Durable/Pi-Bolt suites. Node is no longer used for legacy service
implementations. Draft PRs skip the functional jobs. Pi-Bolt is resolved
dynamically in CI, and a weekly `main` run checks the latest signed release and
security audit. The Dependabot review workflow is
separate and runs in the `dependency-review` environment, splitting model
analysis and App publication across distinct jobs/runners so neither receives
both sets of secrets. See [CI](ci.md) and
[publication](publication.md).

Operator checks for a ready PR: run the verifier from a trusted copy with
`node e2e/verify-pr-ci.mjs NUMBER`, require zero exit status and use its
printed SHA for the merge condition, check `security` and the independent
review on the same commit. This guide does not record or assert hosted CI
results or external approvals for the current branch; those must be checked
on GitHub for the exact head SHA.
