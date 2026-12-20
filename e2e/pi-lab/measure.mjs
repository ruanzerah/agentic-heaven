// Manual resource comparison for R.2 (not a CI test). Samples host /proc and,
// when LAB_CGROUP_ROOT is a delegated cgroup v2 directory, reads the group's
// own memory.peak, pids.peak and cpu.stat. The launcher is moved into the
// cgroup before it forks, because moving only the parent leaves already-forked
// children (bwrap's init, runsc helpers) charged to the caller's cgroup.
import { execFileSync, spawn } from "node:child_process";
import { mkdirSync, readdirSync, readFileSync, rmdirSync } from "node:fs";
import { sandboxCommand } from "./sandbox.mjs";

const WORKLOAD = `
set -euo pipefail
printf 'int main(){return 0;}' > /tmp/a.cc
g++ -O1 /tmp/a.cc -o /tmp/a
/tmp/a
sqlite3 /tmp/w.db "CREATE TABLE t(v); INSERT INTO t VALUES (1);"
mkdir -m 1777 /tmp/.X11-unix
export __EGL_VENDOR_LIBRARY_FILENAMES=/usr/share/glvnd/egl_vendor.d/50_mesa.json LIBGL_ALWAYS_SOFTWARE=1
Xvfb :97 -screen 0 320x240x24 -nolisten tcp -ac >/tmp/x.log 2>&1 &
x=$!
trap 'kill $x 2>/dev/null || true' EXIT
for i in {1..100}; do xdpyinfo -display :97 >/dev/null 2>&1 && break; sleep .05; done
DISPLAY=:97 scrot -o /tmp/s.png
test -s /tmp/s.png
`;

export const DB_WORKLOAD = `set -euo pipefail
/opt/db/bin/mariadb-install-db --no-defaults --datadir=/tmp/data --auth-root-authentication-method=normal --skip-test-db >/tmp/i.log 2>&1
/opt/db/bin/mariadbd --no-defaults --datadir=/tmp/data --socket=/tmp/d.sock --skip-networking --skip-grant-tables --user=root >/tmp/d.log 2>&1 &
trap "kill %1 2>/dev/null || true" EXIT
for i in {1..400}; do [ -S /tmp/d.sock ] && break; sleep .05; done
mariadb --no-defaults --socket=/tmp/d.sock -e "CREATE DATABASE t; SELECT VERSION();" >/tmp/v.out
grep -q MariaDB /tmp/v.out`;

function tree(rootPid) {
  const kids = new Map();
  for (const name of readdirSync("/proc")) {
    if (!/^\d+$/.test(name)) continue;
    try {
      const stat = readFileSync(`/proc/${name}/stat`, "utf8");
      const ppid = Number(stat.slice(stat.lastIndexOf(")") + 2).split(" ")[1]);
      if (!kids.has(ppid)) kids.set(ppid, []);
      kids.get(ppid).push(Number(name));
    } catch {}
  }
  const out = [];
  const stack = [rootPid];
  while (stack.length) {
    const pid = stack.pop();
    out.push(pid);
    stack.push(...(kids.get(pid) ?? []));
  }
  return out;
}

const pages = 4096;

export async function measure(backend, workload = WORKLOAD) {
  const { file, args, cleanup } = sandboxCommand(backend);
  const cgroup = process.env.LAB_CGROUP_ROOT && `${process.env.LAB_CGROUP_ROOT}/run-${process.pid}-${Date.now()}`;
  if (cgroup) mkdirSync(cgroup);
  const start = performance.now();
  // Only root may move a process out of the session cgroup, so this manual
  // comparison needs passwordless sudo for exactly this write.
  // Kernel denies moving from this session's cgroup to a delegated sibling,
  // so a short root wrapper places the launcher in the cgroup and drops back
  // to our uid before exec.
  const child = cgroup
    ? spawn("sudo", ["-n", "sh", "-c",
        'echo $$ > "$1/cgroup.procs" && { shift; uid=$1; gid=$2; shift 2; ' +
        'exec setpriv --reuid="$uid" --regid="$gid" --clear-groups env -i PATH=/usr/bin HOME=/tmp "$@"; }',
        "sh", cgroup, String(process.getuid()), String(process.getgid()),
        file, ...args, "/bin/bash", "-euc", workload], { stdio: ["ignore", "ignore", "inherit"] })
    : spawn(file, [...args, "/bin/bash", "-euc", workload], {
        env: { PATH: "/usr/bin", HOME: "/tmp" }, stdio: ["ignore", "ignore", "inherit"],
      });
  let peakRss = 0, peakPids = 0;
  const timer = setInterval(() => {
    let rss = 0;
    const pids = tree(child.pid);
    for (const pid of pids) {
      try { rss += Number(readFileSync(`/proc/${pid}/statm`, "utf8").split(" ")[1]) * pages; } catch {}
    }
    peakRss = Math.max(peakRss, rss);
    peakPids = Math.max(peakPids, pids.length);
  }, 25);
  const code = await new Promise(resolve => child.on("close", resolve));
  clearInterval(timer);
  cleanup();
  if (code !== 0) {
    if (cgroup) {
      rmdirSync(cgroup);
      throw new Error(`${backend} exited ${code}: LAB_CGROUP_ROOT needs passwordless sudo for the ` +
        `cgroup.procs write; unset LAB_CGROUP_ROOT to use host /proc sampling only`);
    }
    throw new Error(`${backend} exited ${code}`);
  }
  const result = { backend, elapsedMs: Math.round(performance.now() - start),
    peakRssMiB: Math.round(peakRss / 1048576), peakPids };
  if (cgroup) {
    // Under gVisor guest processes run as threads inside the sentry, so host
    // /proc sampling counts fewer PIDs; the cgroup group totals cover them.
    result.cgroupRssMiB = Math.round(Number(readFileSync(`${cgroup}/memory.peak`, "utf8")) / 1048576);
    result.cgroupPids = Number(readFileSync(`${cgroup}/pids.peak`, "utf8"));
    result.cpuMs = Math.round(Number(readFileSync(`${cgroup}/cpu.stat`, "utf8")
      .match(/usage_usec (\d+)/)[1]) / 1000);
    rmdirSync(cgroup);
  }
  return result;
}

if (import.meta.url === `file://${process.argv[1]}`) {
  const rounds = Number(process.env.LAB_ROUNDS ?? 3);
  const backends = (process.env.LAB_BACKENDS ?? "bwrap,systrap").split(",");
  const workload = process.env.LAB_DB ? DB_WORKLOAD : WORKLOAD;
  for (let i = 0; i < rounds; i++) {
    for (const backend of i % 2 ? [...backends].reverse() : backends) {
      console.log(JSON.stringify({ ...await measure(backend, workload), db: !!process.env.LAB_DB }));
    }
  }
}
