# R.1 — Pi and Pi-Bolt in RPC

Linux x86-64 lab test. The Node script starts both executables in disposable
Bubblewrap sandboxes and measures the start of each session. The production
supervisor remains in Rust. No V1 image is required.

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
time, CPU, memory and tasks of the three backends with a delegated cgroup v2
(see R.2).

```bash
# At the root of infra-exodus, on a filesystem that allows execution.
set -euo pipefail
LAB=$(mktemp -d "$HOME/pi-lab-XXXXXXXX")
(
  cd "$LAB"
  repo=opensec-git/Pi-Bolt
  curl -fsSLo release.pub "https://raw.githubusercontent.com/$repo/bolt-v1.5.0/keys/release.pub"
  echo 'ca62e43535443d2bb7235c954d565ec843dabf58a457e4bfaf27de5df4594a51  release.pub' | sha256sum -c -
  for f in SHA256SUMS SHA256SUMS.sig pi-bolt-linux-x64.tar.xz; do
    curl -fsSLo "$f" "https://github.com/$repo/releases/download/bolt-v1.5.0/$f"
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

Release [bolt-v1.5.0](https://github.com/opensec-git/Pi-Bolt/releases/tag/bolt-v1.5.0),
file `pi-bolt-linux-x64.tar.xz`, SHA-256
`2c5c281395fffd58ce4d611c7211bf06fab9457d6b72988b321fa879b73a6a51`.
On the first run the Ed25519 signature, the hash and the extracted files were
checked with ClamAV. The `No models available` warning is expected in the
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
cost of more IPC and memory. The custom AOT build requires maintaining the
entry point and kit on every version. Keep both as alternatives to measure.
If a guarantee is missing, keep the Q runner and fall back between attempts,
without switching the executor in progress.
