# Agentic Heaven

Local platform to organize tickets, run coding agents, validate changes and
review PRs. A Rust orchestrator keeps state in SQLite and exposes tools over
MCP HTTP/JSON-RPC. Agents (PM, worker, reviewer, validator) and the Console
operator UI authenticate with project-scoped tokens; Git remains the source of
truth for code.

The platform targets a trusted operator on Linux. Q (Pi Durable) is the
default worker runtime; Pi-Bolt is experimental and opt-in. Normative
guarantees are in [docs/rules.md](docs/rules.md); see also
[SECURITY.md](SECURITY.md) and the [roadmap](docs/roadmap.md).

## What it does

- The PM turns operator chat and repository context into tickets; the operator
  promotes work in `manual` mode or lets the PM do it in `auto` mode.
- A single worker claims one ticket at a time from a per-project priority/FIFO
  queue and delivers changes through the worker harness; see
  [docs/worker.md](docs/worker.md).
- The orchestrator observes PR heads, runs deterministic validation and CI in
  a sandbox, records artifacts, and keeps review, approval and merge bound to
  the reviewed head.
- An independent reviewer works with clean context; the operator approves when
  human approval is required; the merge queue revalidates and merges only the
  approved head.
- Console provides the operator UI; versioned profiles and repository-owned
  stacks keep the platform generic across projects.
- Local SQLite backup/restore verification and guarded legacy volume recovery
  are provided for upgrades.

The full normative contract is [docs/rules.md](docs/rules.md).

## Components

```text
orchestrator/        Rust crate: MCP server, SQLite, service, admin CLI, GitHub, CI sandbox
native/              Rust binaries: ah host CLI, model-proxy, worker supervisor, validator, reviewer, pm, console
worker/              Rust supervisor plus Node >= 22.19 Pi Durable child chain, checkout and Pi-Bolt extensions
model-proxy/         Provider/alias seed configuration
validator/           Validator image and visual harness
console/             Operator UI (console/public/) served by the Rust Console backend
profiles/            Versioned core and sample profile presets
deploy/              Host CLI, TOML project configs, Compose core baseline, features and overrides
e2e/                 Compose end-to-end test, CI verifiers and Pi-Bolt helper
docs/                Architecture, runbooks and specialized documentation

JavaScript remains only where it is mandatory: the Console browser UI, the Pi
Durable child modules inside the worker image (`worker/src/`), the Pi-Bolt
extensions (`worker/bolt/`) and JavaScript test/e2e harnesses. New platform
code is Rust.
```

## Requirements

- Linux (containers, sandbox and CI are Linux-only).
- Rust stable toolchain.
- Node.js >= 22.19 and npm for the worker Pi image, worker runtime tests and
  JavaScript test/e2e harnesses (`worker/` has its own manifest; there is no
  root `package.json`).
- Docker Engine with Compose >= 2.24.4 and unprivileged user namespaces.
- A delegated cgroup v2 root (`deploy/setup-ci-cgroup.sh`) for CI sandbox runs.
- `bash`, `jq` and `openssl` for Compose helpers and verification scripts.

The current Bubblewrap backend uses a delegated cgroup v2 and the documented
AppArmor setup on hosts that restrict unprivileged user namespaces. It fails closed when required
isolation is unavailable; see
[docs/rules.md](docs/rules.md#i8-containerized-execution-and-bounded-resources).
Removing those host prerequisites is a target of the Landlock work. Optional
rendered UI and Pi-Bolt dependencies are covered in
[docs/console.md](docs/console.md) and [docs/testing.md](docs/testing.md).

## Quick start

### Build and test

```bash
# Orchestrator
(cd orchestrator && cargo test --locked && cargo build --release --locked)

# Native Rust binaries (host CLI, proxy, worker supervisor, validator, reviewer, PM, Console)
# and their integration suites
cargo build --locked --manifest-path native/Cargo.toml
cargo test --locked --manifest-path native/Cargo.toml

# Mandatory JS runtime tests (Pi Durable child and Pi-Bolt extensions)
npm --prefix worker ci --ignore-scripts --no-audit --no-fund
PROXY_BIN="$PWD/native/target/debug/model-proxy" \
WORKER_NODE="$(command -v node)" \
WORKER_BIN="$PWD/native/target/debug/worker" \
  node --test worker/test/*.test.js
```

Compose composition tests (`node --test e2e/proxy-compose.test.mjs`) and
end-to-end options are described in [docs/testing.md](docs/testing.md).

### Run the orchestrator

```bash
DB=.runtime/orchestrator.db
mkdir -p .runtime
BIN=orchestrator/target/release/orchestrator
$BIN --db "$DB" init
$BIN --db "$DB" issue-admin-token
$BIN --db "$DB" serve --host 127.0.0.1 --port 8765
curl -s http://127.0.0.1:8765/health
```

MCP clients use `POST http://127.0.0.1:8765/mcp` with
`Authorization: Bearer <token>`. Tokens, project registration and
administrative CLI usage are documented in
[docs/operations.md](docs/operations.md).

### Project config and host CLI

One project is active at a time. Its non-secret configuration is
`deploy/projects/<id>/project.toml` (see
[`deploy/project.example.toml`](deploy/project.example.toml)); secrets live in
the referenced `0600` `.env` next to it and are never printed.

```bash
sudo env CI_CGROUP_OWNER=0:0 bash deploy/setup-ci-cgroup.sh /sys/fs/cgroup/agentic-heaven-ci
./deploy/ah add sample --repo /path/to/repository --profile sample
./deploy/ah up sample --build
./deploy/ah status
./deploy/ah switch other-project     # stops the active stack first, keeping volumes
./deploy/ah down sample              # volumes are preserved unless --volumes is passed
```

`deploy/ah` launches the Rust `ah` binary (`AH_ROOT` overrides the repository
root). Supported commands are `init`, `add`, `up`, `switch`, `down`, `status`,
`list`, `config` and `help`; `deploy/ah help` lists the options. The `core`
and `sample` profiles render per-service non-money limits into Compose; see
[docs/operations.md](docs/operations.md) and [docs/stacks.md](docs/stacks.md)
for layout, limits and optional overrides.

A single monolithic container is not provided because the service boundary is
also the credential and sandbox isolation boundary; see
[docs/rules.md](docs/rules.md#i2-secret-custody-and-agent-least-privilege).
Manual Compose usage is in [docs/operations.md](docs/operations.md).

## Documentation

- [Canonical rules](docs/rules.md) — single normative source (I1–I12)
- [Product vision](docs/product-vision.md) — owner north star vs current contract
- [Minimal release spec](docs/specs/minimal-release.md) · [Self-contained sandbox spec](docs/specs/self-contained-sandbox.md) — proposals; sandbox uses one active CI with exact static tmpfs quotas, pending prototype acceptance
- [Worker harness parity contract](docs/specs/worker-harness-parity.md) — Q (Pi Durable) remains default until Pi-Bolt + Durable parity gates pass
- [Desired architecture](docs/desired-architecture.md) · [Current architecture](docs/blueprint.md) · [Roadmap](docs/roadmap.md) · [Blueprint history](docs/archive/blueprint-history.md)
- [Local operations](docs/operations.md) — tokens, projects, CLI and Compose
- [Worker execution and recovery](docs/worker.md) · [Pi-Bolt worker](docs/bolt-worker.md)
- [Queue ordering](docs/u4d-queue.md) · [Single lease](docs/u4d-single-lease.md)
- [Model proxy](docs/model-proxy.md) · [Console UI](docs/console.md)
- [Versioned profiles](docs/profiles.md) · [Project stacks](docs/stacks.md)
- [Upgrade, backup and restore](docs/upgrades/u4b.md)
  - U.4c overrides: [cache](docs/upgrades/u4c-cache.md) · [logs](docs/upgrades/u4c-logs.md) ·
    [networks](docs/upgrades/u4c-networks.md) · [volumes](docs/upgrades/u4c-volumes.md)
- [Testing](docs/testing.md) · [CI](docs/ci.md) · [Publication](docs/publication.md)
- [Sandbox R.2](docs/sandbox-r2.md) · [Pi lab notes](e2e/pi-lab/README.md) ·
  [ZeroClaw evaluation](docs/zeroclaw-evaluation.md)
- [Security](SECURITY.md) · [MIT License](LICENSE)

## Security

Security boundaries, secret custody, isolation and safe backup/restore rules
are summarized in [SECURITY.md](SECURITY.md) and defined in
[docs/rules.md](docs/rules.md). Report vulnerabilities privately as described
in [SECURITY.md](SECURITY.md).

## License

MIT — see [LICENSE](LICENSE).
