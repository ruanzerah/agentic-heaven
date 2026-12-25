# Tests and validation

Local verification is split by component and by end-to-end flow:

- **Orchestrator:** `cargo test --locked` in `orchestrator/` covers domain,
  MCP/CLI, workspace/CI sandbox, profiles (`phase_u4a.rs`), workspace/backup/
  locking (`phase_u4b*.rs`), proxy/project isolation (`phase_u4c.rs`),
  queue ordering (`phase_u4d.rs`), single lease (`single_lease.rs`),
  project stacks (`phase_u4f*.rs`), workspace CI/security, artifacts and
  GitHub external-effect intents/reconciliation (`external_effects.rs`, using
  a local mock GitHub API and smart-HTTP git server). The sandbox tests require
  Bubblewrap and a delegated cgroup v2; they fail closed if unavailable. A
  container-contained sandbox without host cgroup delegation or AppArmor setup
  is the target of a separate slice and is not active.
- **Native Rust suites:** `cargo test --locked --manifest-path
  native/Cargo.toml` covers platform contracts, the host `ah` CLI and project
  TOML/env handling (with a fake `docker` in `PATH` for unit/idempotency
  cases, plus `cli_generated_projects_validate_with_real_docker_compose` which
  requires the host `docker compose` and checks generated core/sample project
  `.env` files against the real Compose files, rendered limits, fail-closed
  empty `deploy/.env.example` and missing `WORKER_DB_PASSWORD`), model-proxy
  (`proxy`, `proxy_config`, `proxy_limits`), the worker supervisor (`worker`),
  validator, reviewer, PM and Console. These suites spawn the real Rust
  binaries against temporary repositories, local mock MCP/HTTP servers and
  synthetic scripts; no network or real credentials are used. The worker suite
  includes `physical_worker_kill_resume_and_project_switch_are_isolated`,
  which runs the real Rust worker binary (Q executor) against a mock
  orchestrator with two project configs/data dirs (`alpha`/`beta`), kills the
  process before lease release, resumes without duplicate `post_chat`/`open_pr`,
  and verifies a project switch with identical worker/agent/ticket IDs gets
  fresh state without cross-project tokens or arguments. This is a synthetic
  Q-process test, not a two-stack Compose or Bolt acceptance run.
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
  checks `E2E_CHAT_OK` (PM response via Console), `E2E_ONE_OK` (claim,
  commit, PR, CI with Bubblewrap, five validator phases, PNG reading,
  reviewer, owner approval and local merge) and `E2E_QUEUE_OK` (the single
  worker drains queued tickets sequentially with distinct
  tickets/branches/commits, isolated volume/display/db checks). It does not
  access GitHub or compile a real product repository.
- **Release image inventory:** `node e2e/release-inventory.mjs` inspects the
  filesystem listings of the seven built release images (`orchestrator`,
  `model-proxy`, `console`, `reviewer`, `pm`, `worker`, `validator`) without
  running their code, failing on development trees/assets (`tests/`, `e2e/`,
  `docs/`, `.github`, Cargo files, `target/`, `package-lock.json`, mocks,
  fixtures, `npm`/`npx`/`yarn`/`corepack`, Node outside the worker,
  `e2e-fixture` and host `ah`) while preserving package directory entries,
  distro package copyrights, repository `LICENSE` and required runtime
  binaries. Development names are checked across every image path (including
  `node_modules` and `/usr/share` payloads with explicit distro-runtime
  exceptions), and tar metadata verifies required files are regular,
  readable/executable assets or the expected `nodejs` symlink. Offline
  regression tests for the role rules live in
  `node --test e2e/release-inventory.test.mjs`.
  Hosted CI runs the offline tests in `native` and the image inventory in
  `integration` after `bash e2e/run.sh`, which builds all seven images.
- **Synthetic two-project Compose acceptance:** `bash e2e/u4e-two-project.sh`
  (Linux, Docker Compose, delegated cgroup v2, local images) starts two
  isolated disposable Compose projects: `alpha` with the sample profile and
  database/visual overlays, and `beta` with the core profile and base stack
  only. It proves equal `T-0001` ticket IDs, cross-stack admin/proxy token
  rejection, disjoint volumes/networks/repositories, absence of `worker-db` in
  the core stack, persistence across stop/switch/restart, and local SQLite
  backup/verify/simulate/restore on `alpha`. It prints
  `E2E_U4E_ISOLATION_OK`, `E2E_CHAT_OK`, `E2E_QUEUE_OK`,
  `E2E_U4E_SWITCH_OK`, `E2E_U4E_BACKUP_RESTORE_OK` and
  `E2E_U4E_TWO_PROJECT_OK`, and removes its own containers, volumes, networks
  cgroup subpaths and temporary files. Inside the containers it uses the native
  `orchestrator health` command for proxy-status and cross-stack MCP
  authorization probes, so the production orchestrator image needs no `curl`.
  It builds the local images by default; set
  `U4E_TWO_PROJECT_SKIP_BUILD=1` to reuse prebuilt local images. This is local
  synthetic evidence with the fixture provider and synthetic repository; it
  does not use external providers or GitHub or establish AppArmor acceptance on a deployment host.
- **Optional Bolt E2E:** set `BOLT_ARCHIVE` to the path printed by
  `bash e2e/bolt-runtime.sh --archive` and optionally
  `BOLT_VARIANT=jit` (default) or `default`. The helper resolves the latest
  stable official signed Pi-Bolt release dynamically, verifies the release
  key fingerprint and Ed25519 signature over `SHA256SUMS`, and checks the
  signed archive SHA-256; no version or hash is pinned. The test mounts the
  archive read-only in temporary workers and expects `E2E_BOLT_OK` after two
  sequential Bolt RPC sessions. This is synthetic evidence with the Rust
  fixture provider/orchestrator/Console; it runs locally and in hosted CI
  integration without external providers or GitHub. Production Compose
  remains Q by default;
  Bolt requires a local project (no GitHub remote). On Ubuntu AppArmor
  hosts, `E2E_APPARMOR=1` loads an E2E-only Bubblewrap profile; it is not a
  deployment setting.
- **Local backup/restore exercise:** `bash e2e/u4b-backup-restore-real.sh`
  (Linux, Docker Compose, local `agentic-heaven/orchestrator:local` image, `jq`,
  `tar`) runs Phase U.4b `backup`, `simulate` and
  `restore --apply --replace-volumes --confirm-restore` against a disposable
  Compose project with SQLite backup/restore, named volumes and synthetic
  sentinel data, then removes its own containers, volumes, networks
  and temp directory and prints `U4B_REAL_BACKUP_RESTORE_OK`. The existing
  `e2e/u4b-backup-guard.test.mjs` still covers guard/rejection paths with fake
  `docker` mocks. `e2e/u4b-backup-restore-real.test.mjs` runs the script offline
  with a fake `docker`/tool sandbox to verify the `U4B_REAL_ORCHESTRATOR_IMAGE`
  override, default image, Compose interpolation/equality check and fail-closed
  behavior. Hosted CI runs this offline fake-`docker` harness; the Docker/
  Compose/SQLite exercise above remains local synthetic evidence and is
  not run by hosted CI.
- **Optional rendered Console test:** described under [Console UI](console.md);
  it is separate from the Rust integration suite and does not replace the
  Console HTTP/MCP or Rust tests.

## CI workflow

This repository's `.github/workflows/ci.yml` runs `CI` on ready PRs to
`main` and pushes to `main`: there are nine functional jobs (`native`,
`integration`, `orchestrator`, `model-proxy`, `worker`, `validator`,
`reviewer`, `pm`, `console`) plus the `security` check. The per-service jobs
run the corresponding Rust integration suites (`native/tests/proxy*.rs`,
`worker.rs`, `validator.rs`, `reviewer.rs`, `pm.rs`, `console.rs`); the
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
