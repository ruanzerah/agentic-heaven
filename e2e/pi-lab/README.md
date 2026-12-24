# R.1 — Pi and Pi-Bolt in RPC

> **Note (2026-12-21):** the current target is a single worker with the full
> Pi-Bolt harness + Pi Durable, a ticket queue and Linux only; the historical
> two-worker metrics below remain as phase S evidence until the simplification.
>
> **Bolt version note:** the historical lab measurements and capability results
> in this file were recorded on Bolt 1.5.0 (JIT off or JIT as noted in each
> section). Current CI and `e2e/bolt-runtime.sh` resolve the latest stable
> official Pi-Bolt release dynamically and verify its signed `SHA256SUMS` and
> release key; no version or archive hash is pinned.

Linux x86-64 lab test. The Node script starts both executables in disposable
Bubblewrap sandboxes and measures the start of each session. The production
supervisor remains in Rust. No V1 image is required.

## S.3 — Two sessions with dynamic extension

With the reproduction variables below, run five times
`node --test --test-reporter=spec e2e/pi-lab/turn.test.mjs`. Each round
starts two concurrent sessions per runtime, first Pi and then Bolt.
Medians of ten sessions per runtime, Bubblewrap, Intel i5-13420H, Node
26.15.0, Pi 1.10.0 and Bolt 1.5.0. No warm-up discard.

| Runtime | Up to get_state (ms) | First response (ms) | Final RSS (MiB) | CPU (ms) | Total (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Pi | 445.26 | 49.45 | 191.43 | 887 | 659.5 |
| Bolt | 47.32 | 6.93 | 72.70 | 413.5 | 411.5 |

`startupMs` includes sandbox creation. `firstResponseMs` measures from prompt
submission to the assistant's first `message_end` with a simulated local
provider. The total ends at `agent_settled`. RSS and CPU are for the process
at `agent_end`, without subprocesses.

`toolMs` follows the completion order validated in the test. Observed intervals
between RPC events at the client, in ms:

| Runtime | write | edit | read | find | ls | grep | bash | tool_search | diagnostic | internal read | codemode |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Pi | 2.925 | 2.744 | 2.852 | 14.969 | 1.653 | 4.250 | 4.308 | 2.112 | 0.237 | 1.765 | 72.211 |
| Bolt | 1.330 | 1.187 | 0.004 | 0.955 | 0.004 | 0.783 | 2.569 | 0.004 | 0.003 | 0.072 | 330.876 |

Events may arrive together through the pipe, compressing short intervals.
The internal `read` is included in `codemode`. The regression observed in
Code Mode requires investigation before promotion. In
`e2e/pi-lab/codemode.test.mjs`, repeated calls in the same session with
`return "constant-ok"` measured, without medians, 337–384 ms on Bolt and 55–63 ms
on Pi for the first call, 322–327 ms and 29–34 ms for the second. Bolt's
`Script completed` result reports `Wall time 0.3 seconds` even for the
constant, indicating per-call overhead before the file read participates. These
numbers come from local runs before the JIT variant; the approved budget for
Bolt JIT is recorded below. Measurement with external inference remains
pending. The comparison with the AOT extension and the metrics of the two full
workers in Compose are also below.

### S.1 — Pi versus Bolt matrix

| Tool/feature | Pi 1.10.0 in the lab | Bolt 1.5.0 (JIT off) in the lab | Bolt worker (opt-in production) |
| --- | --- | --- | --- |
| `read`, `write`, `edit`, `bash` | Yes (`turn.test.mjs`) | Yes (`turn.test.mjs`) | Yes; paths confined to the checkout, `bash` under the agent UID and without the MCP token (E2E) |
| `ls`, `find`, `grep`, `tool_search` | Yes (`turn.test.mjs`) | Yes (`turn.test.mjs`) | Yes; confined root, `deferred` tool discovered after search (E2E) |
| `codemode` | Yes (`turn.test.mjs`, `codemode.test.mjs`) | Yes (`turn.test.mjs`, `codemode.test.mjs`) | Yes; nested calls pass through the filter, enforced 60 s deadline; 256 MiB heap versus 64 MiB in Q |
| MCP tools and resources | Yes (`parity.test.mjs`: stdio tool, resource list/read) | Yes (`parity.test.mjs`, Bolt 1.5.0 JIT off) | Yes; checkout `.pi/mcp.json`, server under the agent UID without token, tool/resource blocked after `open_pr` (E2E) |
| Context files and skills | Yes (`parity.test.mjs`: `AGENTS.md` and project skill metadata) | Yes (`parity.test.mjs`, Bolt 1.5.0 JIT off) | Yes; `AGENTS.md` and `.pi/skills` filtered by the hook; `SYSTEM.md`, `APPEND_SYSTEM.md` and override neutralized (E2E) |
| Hooks | `session_start` and `agent_end` in the lab | Same in the lab | `before_agent_start` and `tool_call` active in the worker, failing closed (unit/E2E tests) |
| Sessions | Two concurrent RPC sessions (`turn.test.mjs`) | Two concurrent sessions and JSONL reopen after SIGKILL (`turn.test.mjs`) | New session per attempt, history in `$HOME/sessions` outside the checkout; diagnostic, not resumed and not a receipt |
| Model and reasoning | RPC with simulated local provider; `medium` to `high` (`parity.test.mjs`) | Yes (`parity.test.mjs`, Bolt 1.5.0 JIT off) | `low`, `medium` and `high` checked in `get_state` before the prompt and in the proxy `reasoning_effort` (E2E) |
| `open_pr`, `post_chat`, `list_prs` | Not native Pi tools | Not measured in this lab; mediated by the Rust supervisor in the worker | Yes; lease, attempt, sender and transactional receipts tested (E2E) |
| Extension commands (`/...`) | Yes (`parity.test.mjs`: `/lab-id probe` notification) | Yes (`parity.test.mjs`, Bolt 1.5.0 JIT off) | Not exposed in the worker: fixed supervisor prompt, no interactive channel (as in Q, owner decision 2026-12-21) |

Phase U.1 covers MCP, context, skills and commands on Pi 1.10.0 and Bolt
1.5.0 (JIT off) in the lab (`parity.test.mjs`). The S.3 measurements use
standard Bolt, the JIT variant (`pi-bolt-linux-x64-jit.tar.xz`, also used by
`e2e/bolt-runtime.sh`) and the AOT build as recorded in their sections. Bolt
reuses the same Pi packages and `builtin:mcp`. In the worker profile (U.2),
every matrix row is enabled with the limits in this table except extension
commands, kept unexposed as in Q by
the owner decision of 2026-12-21; the profile omits no feature used by the Q
runner. The repository must be trusted because `.pi/mcp.json` runs project
commands at startup; the worker extension remains dynamically loaded (JIT) and
the AOT variant was measured separately in the lab. Details in
[docs/bolt-worker.md](../../docs/bolt-worker.md).

### S.3 — JIT variant for Code Mode (2026-12-21)

Medians of ten sessions per variant on the same host under Bubblewrap,
alternating the order of Pi 1.10.0, standard Bolt 1.5.0 and Bolt 1.5.0 JIT.
Each session runs two `return "constant-ok"` calls and one write followed by a
read in Code Mode. Times in ms; final process RSS in MiB, without measuring the
peak.

| Variant | Start | Constant 1 | Constant 2 | Write + read | RSS | CPU | Total |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Pi | 484.23 | 65.13 | 32.10 | 35.59 | 200.96 | 990.50 | 693 |
| Standard Bolt | 57.23 | 346.95 | 343.32 | 348.78 | 108.99 | 1115 | 1117 |
| Bolt JIT | 55.87 | 61.87 | 23.37 | 25.06 | 172.61 | 562.50 | 183 |

The CI candidate uses the [official JIT variant](https://pi-bolt.opensec.in/docs/builds.html).
The second call fell 93% compared with standard Bolt, with about 64 MiB more
RSS per process in this trial. The comparison isolates the runtime variant; it
does not separate the overhead of the thread, WASM and script execution. The sandbox
still creates one thread and one QuickJS VM per call. The 256 MiB per-VM heap
cap is neither preallocated memory nor a worker RSS limit. Do not extrapolate
to remote inference, other CPUs or the Q runner.

To reproduce, repeat the signature, SHA and antivirus verification below
also for `pi-bolt-linux-x64-jit.tar.xz` (same 1.5.0 release; historical SHA-256
`1f38578bde17bedac314fe6e3d71f245ede7dcb7bbe397c227e6df0bd533bd1c`).
With `PI_NODE_MODULES` set, run `node --test e2e/pi-lab/codemode.test.mjs`
ten times with `BOLT_DIR` pointing to each distribution. Compare the medians
of `codeMs`, `startupMs`, `rssBytes`, `cpuMs` and `elapsedMs`.

### S.3 — AOT extension (2026-12-21)

We compiled `e2e/pi-lab/fixture.ts` on Bolt 1.5.0 with
`pi --agent-dir DIR compile --out OUT`. The command downloaded the runtime and
kit from the official release, generated an executable with the embedded
extension and `doctor` confirmed `compiled in .../fixture.ts`. The same flow
also compiled `worker/bolt` (with an `index.js` entry re-exporting `worker.js`)
and `doctor` confirmed the embedded extension; that worker extension was not
measured in E2E in this trial.

Medians of ten rounds alternating dynamic Bolt and AOT, with no warm-up
discard, Bubblewrap, Intel i5-13420H, Node 26.15.0, Pi 1.10.0 and Bolt 1.5.0.
In `turn.test.mjs`, each round starts two concurrent sessions: n=20 Bolt
sessions per variant and n=40 for Pi, repeated in both halves. In
`codemode.test.mjs`, one session per round: n=10 for each Bolt variant and
n=20 for Pi. Times in ms; final process RSS in MiB.

| Runtime | Up to `get_state` | First response | RSS | CPU | Total |
| --- | ---: | ---: | ---: | ---: | ---: |
| Pi | 482.40 | 52.55 | 196.73 | 934.0 | 705 |
| Dynamic Bolt | 53.45 | 7.02 | 121.50 | 348.5 | 151 |
| Bolt AOT | 25.01 | 7.08 | 127.41 | 330.5 | 133 |

| Runtime | Start | Constant 1 | Constant 2 | Write + read | RSS | CPU | Total |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Pi | 497.81 | 70.47 | 32.05 | 37.36 | 188.48 | 1002.0 | 718.5 |
| Dynamic Bolt | 62.51 | 60.28 | 21.96 | 22.81 | 146.74 | 567.5 | 191.5 |
| Bolt AOT | 29.48 | 57.38 | 23.21 | 25.95 | 151.31 | 498.5 | 151.0 |

AOT reduced Bolt startup by about 28 ms and total turn time by 12%, with no
relevant difference in Code Mode calls or the first response. Final RSS was
5–6 MiB higher. The gain is smaller than the JIT variant's, requires
downloading the kit and recompiling for every Bolt version and does not change
isolation. By owner decision, the image and opt-in worker continue to use Bolt
JIT with a dynamic extension; AOT remains a lab alternative.

To reproduce, in the extracted directory of the verified Bolt JIT:

```bash
mkdir -p "$LAB/aot-agent/extensions"
cp e2e/pi-lab/fixture.ts "$LAB/aot-agent/extensions/fixture.ts"
"$BOLT_DIR/pi" --agent-dir "$LAB/aot-agent" compile --out "$LAB/aot-out"
export PI_LAB_AOT=1 PI_LAB_AGENT_DIR="$LAB/aot-agent"
export BOLT_DIR="$LAB/aot-out" PI_NODE_MODULES="$LAB/stock/node_modules"
node --test --test-reporter=spec e2e/pi-lab/turn.test.mjs
node --test --test-reporter=spec e2e/pi-lab/codemode.test.mjs
```

`probe.mjs` mounts the agent-dir writable for Bolt's trust locks. `PI_LAB_AOT=1`
covers only the `turn` and `codemode` trials with `fixture.ts`; the guard
rejects the `checkpoint`, `bridge`, `parity`, `mcp` and `context` scenarios and
the standard inventory/RPC probe without `experiment`. `doctor` confirms
compilation, but the test above is the functional verification.

### S.3 — Two full workers in Compose

On 2026-12-21 we ran the full E2E with two Q workers and then two concurrent
Bolt JIT workers, a simulated provider and a synthetic repository:
`BOLT_ARCHIVE=/path/to/pi-bolt-linux-x64-jit.tar.xz BOLT_VARIANT=jit bash e2e/run.sh`.
It returned 0 in 64.371 s, including image builds and all Q phases.
The markers `PHASE_Q_CHAT_OK`, `PHASE_H_ONE_OK`, `PHASE_H_TWO_OK` and
`PHASE_S_BOLT_OK` were confirmed at the time (the single-worker E2E now emits
`E2E_CHAT_OK`, `E2E_ONE_OK`, `E2E_QUEUE_OK` and `E2E_BOLT_OK`).

Container memory peak (`memory.peak` in the historical trial), CPU
(`cpu.stat`) and container lifetime for
each worker run during the trial:

| Worker | Executor | Peak memory | CPU | Lifetime |
| --- | --- | ---: | ---: | ---: |
| worker-1 | Q (concurrent pair) | 102.75 MiB | 1.24 s | 7.26 s |
| worker-2 | Q (concurrent pair) | 100.71 MiB | 1.29 s | 7.26 s |
| worker-1 | Bolt JIT (concurrent pair) | 100.94 MiB | 0.87 s | 0.37 s |
| worker-2 | Bolt JIT (concurrent pair) | 102.14 MiB | 0.80 s | 0.37 s |

Supporting services in the same trial, not summed because they share pages and
have different lifetimes:

| Container | Peak memory | CPU | Lifetime |
| --- | ---: | ---: | ---: |
| worker-1-db | 169.10 MiB | 2.95 s | 56.62 s |
| worker-2-db | 169.74 MiB | 2.11 s | 20.47 s |
| validator | 60.97 MiB | 1.15 s | 1.51 s |
| simulated provider | 30.36 MiB | 6.04 s | 59.93 s |
| orchestrator | 11.13 MiB | 2.68 s | 50.72 s |
| model-proxy | 10.50 MiB | 2.78 s | 56.97 s |
| console | 9.41 MiB | 0.19 s | 7.08 s |

The values include container overhead and come from one host, one run and a
simulated provider; they do not extrapolate to real load. The Bolt JIT worker
did not use more peak memory than Q in this trial and finished earlier.

### Approved budget for Bolt JIT (S.3)

The owner approved on 2026-12-21 this reference budget for the opt-in Bolt
JIT, on the same host and benchmark with a simulated provider:

| Metric | Ceiling | Measured |
| --- | ---: | ---: |
| Median Bolt startup (two RPC sessions) | 80 ms | 53–56 ms |
| Median first response | 20 ms | 6.93–7.02 ms |
| Code Mode, constant-call median | 100 ms | 61.87 ms |
| Worker container memory peak in Compose | 120 MiB | 102.14 MiB |
| Worker container CPU in Compose | 1.5 s | 0.80–0.87 s |

Any median more than 10% above the median recorded in the same trial or any
ceiling violation blocks promotion and requires investigation and a new owner
approval. External inference latency is outside this budget because it depends
on the provider; the simulated provider measures only the local response.
The lab tests and E2E do not fail automatically on these limits: they are
checked before promoting the candidate.

Owner decisions on 2026-12-21, also recorded in
[docs/bolt-worker.md](../../docs/bolt-worker.md): extension commands
`/...` remain unexposed in the worker, as in Q; the image and opt-in worker use
Bolt JIT with a dynamic extension and the AOT build remains a lab alternative.

## Reproduction

Linux with user namespaces, `bwrap`, `rustc` ≥ 1.77 in PATH, `rg`, `fd`,
`/usr/bin/node` ≥ 22.19.0 (Pi minimum), npm, Bash, g++, sqlite3, Xvfb,
xdpyinfo, scrot, awk, grep, curl, OpenSSL 3, an up-to-date ClamAV, tar and xz.
The test uses the CachyOS layout (`/usr/lib` contains the ELF loader),
software Mesa and `/usr/share/glvnd/egl_vendor.d/50_mesa.json`.
The lab stays out of Ubuntu CI because it depends on that layout, on local
namespaces and on verified external binaries. Run it manually before promoting
any candidate; for the second backend and the Docker reference see
[R.2](../../docs/sandbox-r2.md). Optionally, `LAB_DB_ROOT=<usr extracted from the
mariadb package>` adds MariaDB to the sandbox trial; `measure.mjs` measures
time, CPU, memory and tasks of the three backends (historical lab reference
only; see R.2).

```bash
# At the root of agentic-heaven, on a filesystem that allows execution.
set -euo pipefail
LAB=$(mktemp -d "$HOME/pi-lab-XXXXXXXX")
(
  cd "$LAB"
  repo=opensec-git/Pi-Bolt
  tag=$(basename "$(curl -fsSL -o /dev/null -w '%{url_effective}' \
    "https://github.com/$repo/releases/latest")")
  echo "Resolved Pi-Bolt release: $tag"
  curl -fsSLo release.pub "https://raw.githubusercontent.com/$repo/$tag/keys/release.pub"
  echo 'ca62e43535443d2bb7235c954d565ec843dabf58a457e4bfaf27de5df4594a51  release.pub' | sha256sum -c -
  for f in SHA256SUMS SHA256SUMS.sig pi-bolt-linux-x64.tar.xz; do
    curl -fsSLo "$f" "https://github.com/$repo/releases/download/$tag/$f"
  done
  openssl pkeyutl -verify -pubin -inkey release.pub -rawin -in SHA256SUMS -sigfile SHA256SUMS.sig
  grep ' pi-bolt-linux-x64\.tar\.xz$' SHA256SUMS | sha256sum -c -
  tar -xf pi-bolt-linux-x64.tar.xz
  clamscan -ri --max-filesize=500M pi-bolt-linux-x64
)
# Require Signature Verified Successfully, hashes OK and Infected files: 0.
npm install --prefix "$LAB/stock" --ignore-scripts --no-audit --no-fund \
  @earendil-works/pi-coding-agent@1.10.0
export PI_NODE_MODULES="$LAB/stock/node_modules"
export BOLT_DIR="$LAB/pi-bolt-linux-x64"  # extracted directory containing pi
"$BOLT_DIR/pi" --version
PI_LAB_ROUNDS=10 node --test e2e/pi-lab/rpc.test.mjs
# For the trials with Durable, install the worker's pinned dependencies:
npm ci --prefix worker --ignore-scripts --no-audit --no-fund
node --test --test-concurrency=1 e2e/pi-lab/*.test.mjs
```

The commands above resolve the latest stable release tag from `releases/latest`
and verify the release key, the signed `SHA256SUMS` and the archive hash for
that tag; the JIT variant uses the same verification with
`pi-bolt-linux-x64-jit.tar.xz` (or `BOLT_VARIANT=jit bash
e2e/bolt-runtime.sh --archive`). This extracts the standard distribution (JIT
off); the JIT variant is a separate archive used by the S.3 comparison and CI.
Historical evidence recorded on 2026-12-21 used release
[bolt-v1.5.0](https://github.com/opensec-git/Pi-Bolt/releases/tag/bolt-v1.5.0),
file `pi-bolt-linux-x64.tar.xz`, SHA-256
`2c5c281395fffd58ce4d611c7211bf06fab9457d6b72988b321fa879b73a6a51`.
On the first run the
Ed25519 signature, the hash and the extracted files were checked with ClamAV. The `No models available` warning is expected in the
inventory and in the extension that opens Durable. The other trials register
a simulated HTTP provider, reachable only on each sandbox's loopback.

## First trial — 2026-12-20

CachyOS x86-64, Node 26.15.0, Bubblewrap 0.13.1. Ten rounds with alternating
order and fresh processes. Medians, without clearing the OS page cache:

| Executable | Up to `get_state` + inventory | RSS at `session_start` |
|---|---:|---:|
| Pi 1.10.0 on Node | 457.5 ms | 151,226 KiB |
| Pi-Bolt 1.5.0 (Pi 1.10.0, JIT off) | 48.5 ms | 81,960 KiB |

The time includes starting `bwrap` and loading the TypeScript extension. RSS
includes shared pages. The numbers measure RPC startup, without inference, tool
execution or integrated Durable. The test requires the same active list in
both processes: `bash`, `codemode`, `edit`, `find`, `grep`, `ls`, `read`,
`tool_search` and `write`. `--no-extensions` also disables the built-in
extensions: explicitly enable `builtin:codemode` and `builtin:tool-search`.

The test checks for an empty session, absence of a sentinel variable, zero
effective capabilities, loopback only and no `/dev/kvm` or default Docker
socket. The diagnostic extension is trusted. These observations
do not certify the security of third-party extensions. The trial does not rely
on nested virtualization. Production isolation analysis belongs to R.2.

Separately, `npm test` in `worker/` passed the 26 tests of the JS reference
and the 27 with `WORKER_BIN` pointing to the phase Q Rust supervisor.
Those tests exercise the current runner on Node. The candidate remains in the
lab.

## Tools, concurrent sessions and recovery

`turn.test.mjs` starts two sessions per runtime. Each writes and edits
`sample.txt` with its own content. The local SSE server returns the same
sequence of calls to both. The test requires the results of the nine tools,
the nested read in Code Mode, two response fragments and the discovery of
`lab_diagnostic` only after `tool_search`. To preserve deferred tools,
we use additive selection (`+grep,+find,+ls,+codemode,+tool_search`); the
inventory's closed list left the diagnostic out of the search in the first
trial.

A run with two simultaneous processes in each group:

| Runtime | Time to `agent_settled` (ms) | Process CPU (ms) |
|---|---:|---:|
| Pi | 685 / 679 | 915 / 915 |
| Bolt | 424 / 419 | 422 / 422 |

These are observations from one round, with no guarantee of a production gain.
CPU sums the process's user and system time up to `agent_end`, including the
simulated provider and the runtime threads, excluding child processes.

The interruption test kills the sandbox with SIGKILL after the write and
before Bash finishes. Bolt's session file reopens with the call,
without the tool result. Inspecting the history did not repeat the write.

`durable.test.mjs` tests a TypeScript extension loaded by Bolt 1.5.0
(JIT off), with the worker's npm packages, Durable 1.10.0 and SQLite via
Chord. Only the test's temporary directory at `/trial` persists between
processes.

- The sleeping task survived shutdown, received a signal on reopen
  and kept the result after a second shutdown.
- A simulated Durable model triggered Bash. After the first append and before
  the command finished, the test shut down the process. On reopen, Durable
  recorded `interrupted`, the model completed the turn and the file contained a
  single copy.
- In Code Mode, the script completed one append and started another before the
  interruption. The resumed script read the journal, handled the interruption
  of the nested call and wrote a third file. Each effect occurred once. The
  test uses the worker's `BoundedSandbox`, a 64 MiB limit and `models: false`.

### Bridge between the Bolt loop and Durable persistence

`bridge.test.mjs` registers `lab_effect` as a tool of Bolt itself.
The extension writes an intent identifier to a Durable document in
SQLite before asking for confirmation via RPC. A Rust test program, outside
the sandbox, accepts a single fixed operation per private directory. It checks
the simulated owner, the call identifier and the operation receipt.

The test shuts down the sandbox after creating the receipt and before confirming
to Bolt. When the same call is resent, the old owner is refused during a
simulated transfer. When the owner becomes authorized again, the existing
receipt allows confirming the original intent. A different identifier is
refused.

Limits: the simulated provider deliberately resends the same `call_0` in a
new session. The receipt is the test effect itself; there is no distributed
transaction with GitHub. The owner file simulates sequential transfer, without
a concurrent race or real expiration. The RPC confirmation serves only as test
transport. No dialogue or identifier coming from the model authorizes
production operations.

## U.1 — commands, hooks, sessions, context and MCP

`parity.test.mjs` runs three scenarios per runtime (Pi 1.10.0 and Bolt 1.5.0
JIT off) in the sandbox. The verified `bolt-v1.5.0` release reported
`Pi-Bolt 1.5.0, Pi 1.10.0, linux-x64, JIT off` and passed six parity tests in
Bubblewrap and systrap. This run uses the standard `pi-bolt-linux-x64.tar.xz`
archive; the JIT archive used by CI is covered separately in S.3. No prompt
reaches a remote model: the simulated provider listens only on each sandbox's
loopback, and the parity scenario uses a closed port on that loopback.

- **Commands, hooks and sessions.** The extension registers `/lab-id probe`
  and the `session_start` hook. The test discovers the command via
  `get_commands`, checks the initial `medium` thinking level, invokes
  `/lab-id probe` and verifies the `command:probe` notification, both
  `session_start` notifications and the new identifier after `new_session`. It
  sets the thinking level to `high` and verifies the value in `get_state` with
  zero messages. `turn.test.mjs` covers the `agent_end` hook through the
  fixture metrics notifications.
- **MCP tools and resources.** Only this scenario enables `builtin:mcp` and
  mounts `mcp.mjs`; the other scenarios pass `--no-mcp`. The fixture registers
  the local stdio server with Pi's extension API
  (`pi.registerMcpServer("lab", ...)`, documented for Pi 1.10.0). Each runtime
  calls `mcp__lab__echo`, `list_mcp_resources` and `read_mcp_resource`; the
  test verifies the three tool results, the `fixture://sample` resource
  metadata (`name: sample`, `mimeType: text/plain`), the content and the final
  response. Other fixture-based scenarios fail if any MCP tool appears in the
  request; the parity and inventory probes rely on `--no-mcp` and the absence
  of `builtin:mcp`.
- **Context files and skills.** A temporary project directory contains
  `AGENTS.md` and `.pi/skills/sample/SKILL.md`. The sandbox starts in `/trial`
  with `--approve` and without `--no-context-files --no-skills`. The test
  verifies that `get_commands` exposes `skill:sample` with its description; the
  fixture provider verifies that the system prompt contains the
  `/trial/AGENTS.md` path and marker plus the skill name, description and
  location, without the skill body. The other scenarios pass
  `--no-context-files --no-skills`, isolating them from host configuration.

| Platform and profile | Verified capability | Limit |
|---|---|---|
| Linux x86-64, Pi 1.10.0 and Bolt 1.5.0 (JIT off) in the lab | Commands, hooks, sessions, local model, thinking levels `medium`/`high`, context file and project skill metadata, `read`, `write`, `edit`, `bash`, `find`, `ls`, `grep`, `tool_search`, `codemode`, MCP tool and text resource | Fixed extensions; local MCP, context and skills with synthetic data; Bubblewrap and systrap lab, not CI |
| Linux x86-64, worker Bolt candidate (opt-in) | Phase S profile: tools, Code Mode, MCP, context files and skills, hooks, sessions, reasoning and supervisor-mediated PR/chat actions; extension commands deferred as in Q | See [phase S matrix](../../docs/bolt-worker.md); Q remains the default until the single-worker Pi-Bolt target replaces the temporary fallback |
| PM and reviewer | Keep the Q flow and existing permissions | No Bolt enablement |
| Validator | Deterministic checks | No model dependency |

### U.2 — production profile

The [phase S matrix](../../docs/bolt-worker.md) classifies every feature tested
for Pi and Bolt in this lab. The opt-in Bolt worker enables the file, shell and
search tools, Code Mode, `tool_search`, project MCP, context files, skills,
hooks, sessions, reasoning levels and supervisor-mediated PR/chat actions, each
with its recorded limits and evidence. Extension commands remain unexposed
because the worker has no interactive channel, matching Q under the owner
decision of 2026-12-21. No matrix row is left unknown or silently omitted. The
current production default remains Q until the single-worker Pi-Bolt target
replaces the temporary fallback; this lab does not promote the candidate by
itself.

The target is Linux only. The supervisor uses `/proc` and process groups.

## Decision for the next prototype

Prioritize the extension in official Bolt with a single executor per turn. The
[Coding Agent](https://github.com/opensec-git/Pi-Bolt/tree/bolt-v1.5.0/packages/coding-agent)
uses `pi-agent-core`. Opening a [Durable Harness](https://github.com/opensec-git/Pi-Bolt/tree/bolt-v1.5.0/packages/durable)
inside the extension proved interoperability; persistence only covered actions
started by Durable itself. The trial does not turn Bolt's RPC loop into
a durable loop. The dynamically loaded extension was also not compiled AOT.

In phase S, the Rust supervisor must generate the identity from the attempt,
the operation and the validated arguments, verify the real lease at execution
time and reconcile receipts without relying on IDs repeated by the model.
Test client reconnection and a real lease race before enabling the new
runner. Use examples 19, 20, 38–44 and
[P4](https://github.com/opensec-git/Pi-Bolt/tree/bolt-v1.5.0/apps/p4) as references.
The separate process keeps compatibility with the phase Q Node runtime, at the
overhead of more IPC and memory. The custom AOT build requires maintaining the
entry point and kit on every version. Keep both as alternatives to measure.
If a guarantee is missing, keep the Q runner and fall back between attempts,
without switching the executor in progress.
