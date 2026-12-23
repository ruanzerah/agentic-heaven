# Agentic Heaven

Local platform to organize tickets, run coding agents, validate changes and
review PRs. A Rust orchestrator keeps state in SQLite and exposes tools over
MCP HTTP/JSON-RPC. Agents (PM, worker, reviewer, validator) and the OpenBot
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
- OpenBot provides the operator UI; project profiles and repository-owned
  stacks keep the platform generic across projects.
- Online SQLite backup/restore verification and guarded legacy volume recovery
  are provided for upgrades.

## Components

```text
orchestrator/        Rust crate: MCP server, SQLite, service, admin CLI, GitHub, CI sandbox
native/              Rust binaries: model-proxy, worker supervisor, validator, reviewer, pm, openbot
worker/              Node >= 22.19 agent child on Pi Durable (Q) with private checkout
model-proxy/         Provider/alias seed configuration and HTTP tests
validator/           Validator image, visual harness and phase tests
reviewer/            Reviewer compatibility tests
pm/                  PM/Brainstormer compatibility tests
openbot/             Operator UI (openbot/public/) container and tests
profiles/            Versioned core and sample profile presets
deploy/              Compose baseline, optional overrides and sandbox config
e2e/                 Compose end-to-end test, CI verifiers and Pi-Bolt helper
docs/                Architecture, runbooks and specialized documentation
```

## Requirements

- Linux (containers, sandbox and CI are Linux-only).
- Rust stable toolchain.
- Node.js >= 22.19 and npm (each suite has its own manifest; there is no root
  `package.json`).
- Docker Engine with Compose >= 2.24.4 and unprivileged user namespaces.
- A delegated cgroup v2 root (`deploy/setup-ci-cgroup.sh`) for CI sandbox runs.
- `bash`, `jq` and `openssl` for Compose helpers and verification scripts.

Optional rendered UI and Pi-Bolt dependencies are covered in
[docs/openbot.md](docs/openbot.md) and [docs/testing.md](docs/testing.md).

## Quick start

### Build and test

```bash
# Orchestrator
(cd orchestrator && cargo test --locked && cargo build --release --locked)

# Native binaries and worker supervisor tests
cargo build --locked --manifest-path native/Cargo.toml
cargo test --locked --manifest-path native/Cargo.toml
npm --prefix worker ci --ignore-scripts --no-audit --no-fund
PROXY_BIN="$PWD/native/target/debug/model-proxy" \
WORKER_NODE="$(command -v node)" \
WORKER_BIN="$PWD/native/target/debug/worker" \
  node --test worker/test/*.test.js
```

Other language suites and end-to-end options are described in
[docs/testing.md](docs/testing.md).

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

### Docker Compose

```bash
cp deploy/.env.example deploy/.env   # fill secrets and chmod 600 deploy/.env
sudo env CI_CGROUP_OWNER=0:0 bash deploy/setup-ci-cgroup.sh /sys/fs/cgroup/agentic-heaven-ci
docker compose -f deploy/docker-compose.yml up --build -d
```

The baseline starts the orchestrator, model proxy, worker with MariaDB,
validator, reviewer, PM and OpenBot as eight containers sized within 3136 MiB
of declared memory limits for a trusted Linux host with less than 4 GiB RAM. A
single monolithic container is not provided because the service boundary is
also the credential and sandbox isolation boundary; see the
[small-host budget](docs/operations.md#small-host-budget-and-container-layout).
Optional overrides and operational details are in
[docs/operations.md](docs/operations.md).

## Documentation

- [Desired architecture](docs/desired-architecture.md) · [Blueprint / roadmap](docs/blueprint.md)
- [Local operations](docs/operations.md) — tokens, projects, CLI and Compose
- [Worker execution and recovery](docs/worker.md) · [Pi-Bolt worker](docs/bolt-worker.md)
- [Queue ordering](docs/u4d-queue.md) · [Single lease](docs/u4d-single-lease.md)
- [Model proxy](docs/model-proxy.md) · [OpenBot UI](docs/openbot.md)
- [Versioned profiles](docs/profiles.md) · [Project stacks](docs/stacks.md)
- [Upgrade, backup and restore](docs/upgrades/u4b.md)
  - U.4c overrides: [cache](docs/upgrades/u4c-cache.md) · [logs](docs/upgrades/u4c-logs.md) ·
    [networks](docs/upgrades/u4c-networks.md) · [volumes](docs/upgrades/u4c-volumes.md)
- [Testing](docs/testing.md) · [CI](docs/ci.md) · [Publication](docs/publication.md)
- [Sandbox R.2](docs/sandbox-r2.md) · [Pi lab notes](e2e/pi-lab/README.md) ·
  [ZeroClaw evaluation](docs/zeroclaw-evaluation.md)
- [Security](SECURITY.md) · [MIT License](LICENSE)

## Security

Keep MCP, OpenBot and the model proxy on private networks; use distinct tokens
per role, project and environment; never give agents host access, Docker
sockets, GitHub App keys, provider keys or production secrets; use disposable
data. The baseline Compose shares the read-only source cache, so a read-only
mount is still readable. Report vulnerabilities privately as described in
[SECURITY.md](SECURITY.md).

## License

MIT — see [LICENSE](LICENSE).
