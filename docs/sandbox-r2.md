# R.2 — Isolation without nested virtualization

## Initial state (2026-12-20)

The 2026-12-20 lab used Linux with native Docker Engine, `runc` 1.6.1,
seccomp and kernel cgroup v2 metrics. The local daemon had no `runsc`
registered. Current sandbox execution is
container-contained: it runs inside the orchestrator container with Bubblewrap
namespaces, the seccomp profile in `deploy/` and process/rlimit/container
controls; no host AppArmor profile or host cgroup delegation is required. The
inspection used `docker info` and
`docker compose -f deploy/docker-compose.yml config`
without starting services or changing the daemon.

- Compose declares read-only root, `no-new-privileges` and `cap_drop: ALL`.
  Orchestrator, workers, PM, reviewer and validator add back `SETUID` and
  `SETGID` to drop privileges. Each worker joins the default network
  and its database's internal network. The shared default network requires
  checking reachability between services and external egress.
- The orchestrator container runs the CI sandbox with its own seccomp profile;
  no host cgroup delegation is required. Compose does not declare global memory
  and PID limits per worker. Measure compilation peaks before proposing those
  limits.
- In R.1, Bubblewrap exposed only loopback, effective capabilities zeroed,
  without `/dev/kvm` and without the default Docker socket. That trial has less reach
  than needed for a worker to communicate with proxy and MariaDB.

## Local compatibility trial

After preparing [the R.1 lab](../e2e/pi-lab/README.md), in the same
Bash session with `set -euo pipefail` and zstd support:

```bash
(
  cd "$LAB"
  curl -fsSLo gvisor.tar.zstd https://storage.googleapis.com/gvisor/releases/release/20261214.0/x86_64/gvisor.tar.zstd
  echo '0017f87e94d855d103158a2d506933ba9ea047010d3edeaba5c8e93a6813a18c5fdb0e9e6c98b9605d8e8377244a121a9937eb0aec4154b4fa6d3c3bef6c51fb  gvisor.tar.zstd' | sha512sum -c -
  tar -xf gvisor.tar.zstd runsc gvisor-bin
  echo '3335f54e8fe03a51854f9670017a125c2fee6604f36495858285402bbd564978  runsc' | sha256sum -c -
  clamscan -ri --max-filesize=300M runsc gvisor-bin
  ./runsc --version
  ./runsc help bwrap 2>&1 | grep -F 'runs command in gVisor sandbox'
)
PI_LAB_SANDBOX=systrap RUNSC_BIN="$LAB/runsc" node --test --test-concurrency=1 e2e/pi-lab/*.test.mjs
```

In this version, `bwrap` is a native `runsc` subcommand. The local help prints
`bwrap [flags] <cmd> - runs command in gVisor sandbox with a bubblewrap-like cli.`
The subcommand creates the OCI bundle and assigns the ID `runsc-bwrap-<number>`.
If the help does not recognize the subcommand, stop the trial.

The ten tests in the 2026-12-20 trial passed on both Bubblewrap and rootless
`runsc` release-20261214.0 (`bwrap`, external network disabled). Two sessions
compiled C++, queried SQLite and captured a private Xvfb screen each.
RPC interrupt sends SIGKILL to the guest environment via `runsc kill --all`, preserving
the process responsible for cleanup. Killing only the launcher left helpers
active in the first trial. Each sandbox receives a temporary state directory.

The compatibility trial uses `--ignore-cgroups`: it configures no limits nor
measures group peaks. CPU and RSS seen by the guest do not allow comparing
total resource use.

## Resource measurement (2026-12-20)

Historical measurement note: the 2026-12-20 R.2 lab collected whole-group
metrics through kernel cgroup v2. The kernel prevented moving a process from
the session to a sibling cgroup without privilege in that lab, so a short
wrapper used `sudo` to write the PID and drop back to the original UID.
Sampling host `/proc` in that harness undercounted gVisor: guest processes are
threads inside the sentry (2–6 visible PIDs vs. 59–60 in the reported group),
so only group totals were compared. That historical harness is not part of the
current container-contained sandbox and no host cgroup delegation is required.

Three backends: `bwrap`, `systrap` and the `runc` reference via Docker with the
Compose policy (`--read-only`, `--cap-drop ALL`, `--network none`,
`no-new-privileges`, `--user 10001:10001`, `--tmpfs /tmp:rw,exec`). The image
`agentic-heaven-r2-ref` is Arch Linux with MariaDB 13.1.2 and the same tools as the
workload; the recipe pins the base image digest and an Arch Linux
Archive snapshot (2026-12-20), with recorded versions (bash 5.3.20, gcc 16.2.1, sqlite
3.55.0, glibc 2.44, mariadb 13.1.2). The historical measurement used the
systemd driver, so the parent cgroup was `agentic-heaven-r2.slice`; the
container waited for the scope to be read before exiting, and the script
required `--runtime=runc`, the effective runtime `runc` and all cgroup
metrics. `runc` time includes the Docker client and container
creation; CPU, memory and tasks come only from the container scope. Same
CachyOS x86-64, Node 26.15, five alternating rounds per backend, synthetic
workload without provider and without a project checkout, on an interactive-use machine
(variable background load). Medians with range in parentheses:

| Workload | Backend | Time (ms) | Group CPU (ms) | Peak memory (MiB) | Peak tasks |
|---|---|---:|---:|---:|---:|
| C++, SQLite, Xvfb, scrot | Bubblewrap | 221 (169–226) | 164 (128–184) | 20 (19–20) | 6 (6–6) |
| C++, SQLite, Xvfb, scrot | gVisor systrap | 333 (323–387) | 510 (497–594) | 53 (51–55) | 60 (60–61) |
| C++, SQLite, Xvfb, scrot | runc (Docker) | 378 (366–397) | 257 (221–274) | 19 (18–19) | 6 (6–6) |
| MariaDB init + query | Bubblewrap | 716 (578–1049) | 588 (435–901) | 305 (305–307) | 20 (20–20) |
| MariaDB init + query | gVisor systrap | 1456 (1209–1646) | 2055 (1781–2359) | 315 (312–317) | 79 (73–80) |
| MariaDB init + query | runc (Docker) | 1045 (801–1527) | 842 (596–1315) | 306 (305–307) | 22 (17–30) |

Reading: on the short workload `bwrap` was the lightest; `runc` paid ~1.7× the
time and ~1.6× the CPU of `bwrap` for container startup, with the same
memory; `systrap` took ~1.5× the time and ~3.1× the CPU of `bwrap`, with ~2.7×
the memory. With MariaDB, `systrap` took ~2× the time, ~3.5× the CPU of `bwrap`
and similar memory (~315 MiB vs. ~305 MiB); `runc` was at ~1.5× the
time and ~1.4× the CPU, with the same memory (~306 MiB). The ranges overlap in
part because of the machine's variable background load; `runc` also includes
the Docker daemon overhead, absent in the other two. The task count includes
sentry threads in gVisor; in Docker, 17–30 tasks reflect MariaDB
thread variation between rounds. These are five rounds on one machine; they do not
replace measurement with the real worker, project checkout, AOT and single worker.
gVisor can expose finer metrics via `runsc metric-server`, not yet
collected.

The `sandbox.test.mjs` test accepts `LAB_DB_ROOT` (root of the extracted MariaDB
package, mounted at `/opt/db`): with the variable, each session initializes
MariaDB and queries the version. It passed the ten compatibility tests of the
2026-12-20 trial on both backends. `measure.test.mjs` covers the absence of
Docker, client signal termination and wait limits in inspection and in cleanup
of the `runc` collector.

```bash
docker build -q -t agentic-heaven-r2-ref - <<'EOF'
FROM archlinux:latest@sha256:41533ff3bb032b592d715e3b9cb77853bb2135778af096eb618cec6e80eac08c
RUN printf 'Server = https://archive.archlinux.org/repos/2026/12/20/$repo/os/$arch\n' > /etc/pacman.d/mirrorlist.pinned \
    && sed -i 's|/etc/pacman.d/mirrorlist|/etc/pacman.d/mirrorlist.pinned|' /etc/pacman.conf \
    && pacman -Syu --noconfirm --needed bash gcc sqlite \
      xorg-server-xvfb xorg-xdpyinfo scrot mariadb && pacman -Scc --noconfirm
EOF
```

Historical note: these measurements came from the earlier 2026-12-20 lab
harness and are not part of the current container-contained sandbox. No host
cgroup delegation is required for development or CI.

Variables: `LAB_BACKENDS` (default `bwrap,systrap,runc`), `LAB_ROUNDS`
(default 3), `LAB_DB=1` for the MariaDB workload and `RUNSC_BIN` for the
verified gVisor binary.

## Comparison to run

Use the same disposable checkout, toolchain, simulated responses, temporary
database and single-worker workload. Record versions, architecture, time
to first event, CPU, peak memory, PIDs and duration of compilation, tests and
rendering. Measure the whole group, including the overhead of the sandbox
process. Repeat in alternating order.

1. Reference: `runc` with the current policies and Bubblewrap in CI.
2. Candidate: `runsc` with platform explicitly `systrap`, in a disposable
   environment. Check host requirements before testing. Avoid
   changes to the default runtime. Exclude KVM modes and any option that
   depends on nested virtualization.
3. For both, use synthetic data and verify the separation of checkouts,
   databases, displays and credentials. Confirm that only the necessary destinations
   are accessible and that termination on lease loss removes descendants.
4. Test Bolt AOT, SQLite, QuickJS/WASM, C++ build, MariaDB and Xvfb. Record
   regressions and incompatibilities, including silent fallback to bytecode.

Keep the current runtime until proving that the alternative meets the isolation
requirements and fits the resource budget. A failure in restricted mode
must block the task and preserve the diagnosis. Never widen permissions
automatically to complete the test.
