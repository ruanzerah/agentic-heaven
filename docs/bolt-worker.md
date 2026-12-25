# Phase S — experimental candidate for the Linux worker

> **Owner's current target (2026-12-21):** a single worker with the full Pi-Bolt
> harness + Pi Durable and a ticket queue; Linux-only target. The
> `WORKER_EXECUTOR=q`/`bolt` fallback described below is the validated
> temporary runtime until phase T. Q remains the default until all gates in the
> [worker harness parity contract](specs/worker-harness-parity.md) pass. See
> [`desired-architecture.md`](desired-architecture.md).

The supervisor reads `WORKER_EXECUTOR=q` (default) or `bolt` only in the worker
role. PM, reviewer and validator remain in the Q flow. The worker records the
choice in the pending claim and in the job. Only attempt 1 can use Bolt.
If initialization fails, the worker ends the attempt as `failed`;
the next claim of the ticket uses Q. Old jobs without an executor use Q.
For rollback, set `q` before new claims.

The Bolt binary is not part of the image. For local testing with an unprivileged
user, use the directory of the binary verified in lab R.1:

```sh
cargo build --locked --manifest-path native/Cargo.toml --bin worker
WORKER_BIN="$PWD/native/target/debug/worker" WORKER_NODE="$(command -v node)" \
  BOLT_DIR=/path/pi-bolt-linux-x64-jit node --test worker/test/*.test.js
```

CI tests the official JIT variant of Pi-Bolt for Linux x64. CI and the local
helper `e2e/bolt-runtime.sh` resolve the latest stable official Pi-Bolt release
dynamically from `https://github.com/opensec-git/Pi-Bolt/releases/latest`;
no version or archive SHA-256 is pinned in the repository. Each run downloads
`keys/release.pub` from the resolved tag, verifies the release public key
fingerprint `ca62e43535443d2bb7235c954d565ec843dabf58a457e4bfaf27de5df4594a51`,
verifies the Ed25519 signature of `SHA256SUMS` with OpenSSL (`SHA256SUMS.sig`),
and checks the downloaded archive against the signed SHA-256. A scheduled CI
run also validates the latest release.

`BOLT_VARIANT` selects `jit` (default; asset `pi-bolt-linux-x64-jit.tar.xz`,
directory `pi-bolt-linux-x64-jit`) or `default`
(`pi-bolt-linux-x64.tar.xz`, directory `pi-bolt-linux-x64`). The helper supports
`--archive` (verified archive path), `--sha` (signed expected SHA-256) and
`--tag` (resolved tag). To repeat in Compose:

```sh
export BOLT_VARIANT=jit
BOLT_ARCHIVE="$(bash e2e/bolt-runtime.sh --archive)" bash e2e/run.sh
```

The `default` variant keeps the binary without JIT for comparison. See
[latency and memory measurements](../e2e/pi-lab/README.md). The Compose E2E has
exercised this flow locally and in hosted CI integration with the verified
Pi-Bolt v1.6.0 JIT archive against the synthetic Rust fixture provider,
orchestrator and Console (`E2E_BOLT_OK`); this is local synthetic evidence.

The test assumes `worker` dependencies are installed. As root, the
supervisor accepts only `/opt/pi-bolt/pi`, with the distribution directory
mounted read-only. Compose remains with Q. Run the candidate
only in a disposable environment with a synthetic repository and provider.
File isolation depends on the container. In addition, extension
`worker/bolt/worker.js` filters `read`, `write` and `edit` by the real path of the
checkout: it blocks external absolute paths, `..`, `~`, NUL and symlinks
(including pending ones) that leave the checkout, and passes the already validated
canonical path to the tool. The filter fails closed and is covered by unit and
E2E tests with real Bolt; the container remains a second layer, especially
against what does not go through these tools. The shell and MCP processes can
create symlinks and write in parallel. Path validation does not guarantee
isolation against concurrent swaps between validation and opening.

The Git helper prepares the checkout before RPC. Bolt receives a new HOME,
without MCP token. The helper writes into that HOME a protected `.gitconfig` (0600) with
`safe.directory` pointing only to the resolved path of the job's source repository
(including when Compose mounts it at another path, such as
`/workspace-src/repos/...`) and to that repository's `.git`, plus
`core.sharedRepository = group`: the source repository belongs to the orchestrator
(another UID) and the `git-upload-pack` of the local clone validates the gitdir and only accepts
`safe.directory` coming from protected configuration, not from `GIT_CONFIG_*`. Without
these two paths Compose fails with "detected dubious ownership".
The supervisor enters the checkout with `env -C` after `setpriv`.
Each attempt starts an empty session. `--session-dir` pins the JSONL history
at `$HOME/sessions` in the attempt's exclusive HOME, outside the checkout,
even if `.pi/settings.json` points to another directory. The history may contain
ticket data, code and tool outputs. It remains in the volume until
cleanup by the operator and is accessible to processes with the agent's UID.
It is for diagnostics; the supervisor does not use it as a delivery receipt nor
reopens the conversation automatically after failure.

The native `Bolt: fake Pi` test runs without `BOLT_DIR` as a non-root user.
It starts two one-shot workers for `default` and `atlas` with the same agent,
workspace and data roots. The fixture checks distinct homes, `PI_CODING_AGENT_DIR`
at `$HOME/pi`, `--session-dir` at `$HOME/sessions`, and the contents of
`.pi/mcp.json` read from each project's checkout. It also checks that the
child receives none of the injected XDG, Node, npm, Bun and pnpm cache or
package path variables. This covers the supervisor's launch configuration.
The separate `BOLT_DIR` tests exercise real Pi session files and MCP tools.
The fixture cannot establish package resolution behavior or prevent a process
with the same UID from accessing another attempt's files.

The extension offers `list_prs` and `post_chat` through the supervisor. For chat,
Rust fixes the sender and project, renews the lease and identifies each send
by run and sequential number. The orchestrator checks `expected_run_id` and
lease in the message transaction. A resend with the same `request_id` and
content recovers the receipt. A new model call is a new send.
The profile includes `read`, `write`, `edit`, `bash`, `ls`, `find`, `grep`,
`codemode` and `tool_search`. The filter also validates the root of each search (by
default, the checkout), including in nested Code Mode calls, which
inherit the edit block after `open_pr`. Context files (`AGENTS.md`) and skills enter the system prompt only when
they belong to the checkout; the hook removes instructions read from ancestor or global
directories before sending. The project is explicitly trusted
(`--approve`) to load `.pi/skills` and `.pi/mcp.json`; `--no-extensions`
continues closing third-party extensions. Project MCP servers run as
the agent's UID, without `ORCHESTRATOR_TOKEN`; MCP tools and resources remain
available in the conversation, in addition to the fixed `--tools` profile; `tool_search`
discovers and declares MCP tools with `deferred` exposure for the next
call. `.pi/mcp.json` is project code and its commands are executed automatically on
attempt startup, so the repository must be trusted. `.pi/SYSTEM.md` and
`.pi/APPEND_SYSTEM.md` of the project are neutralized in the hook, and `.pi/settings.json`
applies in the container. Before the first prompt Rust requires that `get_state`
confirms the `agentic-heaven` provider, the alias, the claim reasoning level and
zero messages. A divergence ends the attempt as an initialization failure.
Tests with Bolt verify `reasoning_effort` in the proxy for `low`, `medium`
and `high`. Code Mode receives `// @options: {"timeout_ms":
60000}` forced (preserving `max_output_tokens`); Q uses 64 MiB of memory
in the sandbox, Bolt's built-in uses 256 MiB — recorded limit divergence.
The image ships
`fd-find` and `ripgrep` for the agent to search without downloading executables. The shell
runs in the checkout with `TERM=dumb`, `GIT_TERMINAL_PROMPT=0` and
`GIT_CONFIG_NOSYSTEM=1`; the supervisor clears the environment first, without MCP token.
The container bounds shell access, as in Q.
When starting `open_pr`, the extension starts accepting only `read`, `ls`, `find`,
`grep`, `list_prs`, `post_chat`, `open_pr` and `codemode` with the same filter
in nested calls. New calls to MCP tools and resources are
blocked. Before executing Git, Rust suspends Bolt and the attempt's
descendants with `SIGSTOP`, including MCP servers, processes in another
session and adopted orphans. It inspects threads in `/proc`, uses `pidfd` to
signal and terminates descendants with `SIGKILL` before the commit, confirming
the exit through file descriptors. The deadline is two seconds. Inspection or
signaling failure interrupts delivery. Services predating the attempt are left out.
The supervisor checks the lease, prepares delivery, publishes and persists the ID.
Only Bolt receives `SIGCONT` to finish the conversation. This assumes the worker's private volume,
without external writers or third parties sending `SIGCONT`. Subsequent calls return that ID;
the finalizer checks the open PR and does not recreate an already delivered PR.
Without an explicit request, automatic delivery uses the bundle after ending
Bolt. The `WORKER_TIMEOUT_SECONDS` limit (default 7200) applies per agent
run. The supervisor uses process groups and a Linux subreaper to clean up
descendants; it requires `/proc` and permission to signal the agent's UID.

## Parity with the Q runner (S.1)

The matrix below links each feature to the production profile behavior
(opt-in) and the corresponding evidence. Q remains the default and the
fallback for the next attempt.

| Feature | Bolt profile | Evidence and limit |
| --- | --- | --- |
| `read`, `write`, `edit` | Enabled, confined to the checkout | `bolt-paths.test.js` and E2E with real Bolt block external absolutes, `..`, `~`, NUL and symlinks; the tool receives the validated canonical path. |
| `bash` | Enabled in the checkout, as the agent's UID | Environment without MCP token, `TERM=dumb`, non-interactive Git; blocked after `open_pr`. The container remains the access limit. |
| `ls`, `find`, `grep` | Enabled with confined root | E2E covers recursive search ignoring external links; image ships `fd-find` and `ripgrep`. |
| `codemode`, `tool_search` | Built-ins enabled | Nested calls pass through the same filter and post-delivery block; `timeout_ms` forced to 60 s. Built-in heap is 256 MiB vs. 64 MiB in Q (recorded divergence). |
| MCP tools and resources | Project `.pi/mcp.json` via `builtin:mcp` | Real local server covers tool, resource list/read and `deferred` discovery; MCP runs as the agent's UID, without `ORCHESTRATOR_TOKEN`, and is blocked after `open_pr`. Config is project code, executed under `--approve` trust. |
| Hooks | `before_agent_start` and `tool_call` active | They filter context, skills and paths with fail-closed behavior; `SYSTEM.md`, `APPEND_SYSTEM.md` and `forceSystemPrompt` are neutralized. |
| Context files and skills | `AGENTS.md` and `.pi/skills` from the checkout | Tests cover removed external or global instruction/skill and neutralization of prompt override. |
| Sessions | One new session per attempt; JSONL history outside the checkout | `--session-dir` pins `$HOME/sessions` even with `.pi/settings.json`; history is diagnostic and is not used as a receipt nor resumed (phase T). |
| Reasoning | `low`, `medium`, `high` | Rust requires `get_state` with `agentic-heaven` provider, alias, level and zero messages before the prompt; tests check `reasoning_effort` in the proxy. |
| `open_pr`, `post_chat`, `list_prs` | Mediated by the Rust supervisor | Lease/attempt, sender and project fixed by Rust; explicit Q child `open_pr` renews first, injects current lease fences and validates the receipt identity/head before persisting, while worker `open_pr` rejects missing or stale fences; transactional receipts and recovery after crash tested. |
| Extension commands (`/...`) | Not exposed in the worker | The supervisor sends a fixed prompt; there is no interactive command channel and Q also does not expose commands. The owner decided on 2026-12-21 to keep the omission equal to Q; the phase U lab validates runtime commands. |

Owner decisions on 2026-12-21: the Bolt JIT reference budget is in
[e2e/pi-lab/README.md](../e2e/pi-lab/README.md)
(median startup ≤ 80 ms, first response ≤ 20 ms, Code Mode constant
≤ 100 ms, worker container peak ≤ 120 MiB, CPU ≤ 1.5 s; regression greater
than 10% over the recorded median or ceiling violation blocks promotion;
external inference outside the budget). The image and the opt-in worker continue
with Bolt JIT and dynamic extension; the AOT build remains a lab
alternative.

## Delivery and recovery

Deploy the orchestrator first and drain older experimental attempts. Bolt
requires a local project without a GitHub remote. Use Q for remote projects.
Bolt gets the same display, database and logging variables as Q. The Compose
test checks UID 10001, MariaDB, Xvfb and isolation from the other worker.

Before prompting, the supervisor persists `bolt_started` and reserves the
generation through `renew_lease` with `begin_bolt`. Heartbeats, delivery and
release identify the run and attempt. Lease expiry alone cannot authorize
another generation. Publication replaces the disposable clone's Git config,
ignores the agent's global config, disables hooks and reaps helper descendants.
The supervisor saves `bolt_commit` before export and verifies the bundle ref.
Recovery can export the saved commit without another prompt. The supervisor
allows three export attempts across restarts and stops on checkout divergence.
The orchestrator stages objects without moving the cache branch and promotes
the SHA under the lease transaction. Git and SQLite have separate durability
boundaries: check the ref and PR if a crash interrupts the database commit.
The PR must
match the ticket, branch, author and SHA. Creating it consumes that reserved
generation.

The supervisor saves `release_intent` before releasing the lease. After a
lost response it replays the same `request_id` and checks the terminal receipt
before accepting new work. Startup failure before the Bolt generation starts
can release the attempt as `failed`.

For an ambiguous generation without a commit, stop the worker and preserve
its volume. Check the run, usage counters, checkout, PRs and `bolt_started` audit event.
If a new attempt is safe, an administrator can move the ticket to `blocked`
and, after lease expiry, to `ready` via `update_ticket_status`. This records
`bolt_reconciled`. Archive the old `state.json` outside the active path before
restarting. The next attempt uses Q. Do not enable in production.

## Phase T: durable CI wait

Set `WORKER_BOLT_WAIT_CI_SECONDS` to 1–86400 seconds to wait after local
publication (default 0). The supervisor records the absolute deadline with
the release intent. It replays the release receipt before parking a Pi Durable
task in `/data/agent/ci-<uuid>.sqlite`. Rust polls `wait_for_ci` every two
seconds and validates the project, PR and head before signaling `pass`, `fail`,
`stale` or `timeout`. The worker remains occupied during this wait. The result
is informational; the orchestrator retains merge authority. The uid-10001
helper removes the per-wait SQLite database and sidecars after validating a
terminal result and before `state.json` is cleared; startup also sweeps orphan
regular `ci-*.sqlite*` files when no CI wait is active, skipping other entries
created by the agent UID. Preserve the data volume across restarts and drain
existing waits before rolling back.

With `PROXY_BIN` pointing to the native model proxy, the bundle recovery test
uses the synthetic fixture provider and verifies unchanged usage counters across
restarts. Interrupted inference remains ambiguous and requires reconciliation
rather than an automatic retry.
