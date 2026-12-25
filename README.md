# Agentic Heaven

Local platform to organize tickets, run coding agents, validate changes and
review PRs. A Rust orchestrator keeps state in SQLite and exposes tools over
MCP HTTP/JSON-RPC. Agents (PM, worker, reviewer, validator) and the Console
operator UI authenticate with project-scoped tokens; Git remains the source of
truth for code.

The platform targets a trusted operator on Linux. Use separate installations,
credentials, networks and volumes for projects with different owners. Q
(Pi Durable) is the default worker runtime; Pi-Bolt is experimental and
opt-in. See [SECURITY.md](SECURITY.md) and the [roadmap](docs/blueprint.md).

## What it does

- The PM turns operator chat and repository context into tickets; the operator
  promotes work in `manual` mode or lets the PM do it in `auto` mode.
- Workers claim one ticket at a time from a per-project priority/FIFO queue
  with anti-starvation promotion, a single active lease per `(project, worker)`
  and project-scoped isolation.
- The orchestrator observes PR heads, runs CI in a sandbox, records
  validations and artifacts, and keeps approvals bound to the current head.
- An independent reviewer works with clean context; the operator approves when
  human approval is required; the merge queue revalidates and merges only the
  approved head.
- Console provides the operator UI; project profiles and repository-owned
  stacks keep the platform generic across projects.
- Online SQLite backup/restore verification and guarded legacy volume recovery
  are provided for upgrades.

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

The CI sandbox currently needs that delegated host cgroup: it runs inside the
orchestrator container with Bubblewrap namespaces, the seccomp profile in
`deploy/`, per-run cgroup v2 limits, rlimits and quota tmpfs. A
container-contained sandbox without host cgroup delegation or host AppArmor
setup is the target of a separate slice and is not active yet.
Optional rendered UI and Pi-Bolt dependencies are covered in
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
profile starts seven containers within 2880 MiB of declared memory limits; the
`sample` profile enables the database and visual features (eight containers
within 3136 MiB) for a trusted Linux host with less than 4 GiB RAM. See
[docs/operations.md](docs/operations.md) and [docs/stacks.md](docs/stacks.md).

A single monolithic container is not provided because the service boundary is
also the credential and sandbox isolation boundary; see the
[small-host resource budget](docs/operations.md#small-host-resource-budget-and-container-layout).
Optional overrides and manual Compose usage are in
[docs/operations.md](docs/operations.md).

## Documentation

- [Desired architecture](docs/desired-architecture.md) · [Blueprint / roadmap](docs/blueprint.md)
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

Keep MCP, Console and the model proxy on private networks; use distinct tokens
per role, project and environment; never give agents host access, Docker
sockets, GitHub App keys, provider keys or production secrets; use disposable
data. The baseline Compose shares the read-only source cache, so a read-only
mount is still readable. Report vulnerabilities privately as described in
[SECURITY.md](SECURITY.md).

## License

MIT — see [LICENSE](LICENSE).
