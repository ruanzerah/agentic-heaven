// Manual resource comparison for R.2 (not a CI test). Samples the sandbox
// process tree through host /proc for peak RSS, PID count and CPU time; no
// host cgroup delegation is required.
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { sandboxCommand } from "./sandbox.mjs";

const WORKLOAD = `
set -euo pipefail
test ! -e /dev/kvm
test ! -e /var/run/docker.sock
test ! -e /home/ruanzerah
grep -Eq '^CapEff:[[:space:]]+0+$' /proc/self/status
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
I=/opt/db/bin/mariadb-install-db D=/opt/db/bin/mariadbd OPT=""
if [ ! -x "$I" ]; then I=mariadb-install-db D=mariadbd OPT=--basedir=/usr; fi
"$I" --no-defaults $OPT --datadir=/tmp/data --auth-root-authentication-method=normal --skip-test-db >/tmp/i.log 2>&1
"$D" --no-defaults --datadir=/tmp/data --socket=/tmp/d.sock --skip-networking --skip-grant-tables >/tmp/d.log 2>&1 &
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
let clockTicks = 100;
try {
  const value = Number(execFileSync("getconf", ["CLK_TCK"], { encoding: "utf8" }).trim());
  if (Number.isFinite(value) && value > 0) clockTicks = value;
} catch {}

function processTicks(pid) {
  const stat = readFileSync(`/proc/${pid}/stat`, "utf8");
  const fields = stat.slice(stat.lastIndexOf(")") + 2).trim().split(/\s+/);
  // After state/ppid/pgrp/session/tty/tpgid/flags/minflt/cminflt/majflt/cmajflt
  // come utime, stime, cutime and cstime.
  let ticks = 0;
  for (const index of [11, 12, 13, 14]) ticks += Number(fields[index]) || 0;
  return ticks;
}

function sampleTree(rootPid) {
  const pids = tree(rootPid);
  let rss = 0, ticks = 0;
  for (const pid of pids) {
    try { rss += Number(readFileSync(`/proc/${pid}/statm`, "utf8").split(" ")[1]) * pages; } catch {}
    try { ticks += processTicks(pid); } catch {}
  }
  return { rss, pids: pids.length, ticks };
}

export async function measure(backend, workload = WORKLOAD) {
  const { file, args, cleanup } = sandboxCommand(backend);
  const start = performance.now();
  const child = spawn(file, [...args, "/bin/bash", "-euc", workload], {
    env: { PATH: "/usr/bin", HOME: "/tmp" }, stdio: ["ignore", "ignore", "inherit"],
  });
  let peakRss = 0, peakPids = 0, peakTicks = 0;
  const timer = setInterval(() => {
    const sample = sampleTree(child.pid);
    peakRss = Math.max(peakRss, sample.rss);
    peakPids = Math.max(peakPids, sample.pids);
    peakTicks = Math.max(peakTicks, sample.ticks);
  }, 25);
  const code = await new Promise(resolve => child.on("close", resolve));
  clearInterval(timer);
  cleanup();
  if (code !== 0) throw new Error(`${backend} exited ${code}`);
  return { backend, elapsedMs: Math.round(performance.now() - start),
    peakRssMiB: Math.round(peakRss / 1048576), peakPids,
    cpuMs: Math.round(peakTicks * 1000 / clockTicks) };
}

// Reference Docker runc with the Compose policy: read-only rootfs, all caps
// dropped, no external network, no-new-privileges, tmpfs /tmp. Reads the
// container process tree from host /proc while the workload runs.
const TIMEOUT = Symbol("timeout");
function waitWithTimeout(promise, ms) {
  return new Promise(resolve => {
    let done = false;
    const timer = setTimeout(() => {
      if (done) return;
      done = true;
      resolve(TIMEOUT);
    }, ms);
    promise.then(value => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      resolve(value);
    });
  });
}

export async function measureDocker(workload = WORKLOAD,
  { readyTimeoutMs = 120000, opTimeoutMs = 15000 } = {}) {
  const name = `lab-runc-${process.pid}-${Date.now()}`;
  const dir = mkdtempSync("/tmp/runc-marker-");
  chmodSync(dir, 0o777);
  const createdPath = `${dir}/created`, startPath = `${dir}/start`;
  const readyPath = `${dir}/ready`, stopPath = `${dir}/stop`;
  // The container reports creation, waits for Node to start host /proc
  // sampling and only then runs the workload. It signals completion and
  // waits for Node to stop before exiting.
  const script = `touch /marker/created\n` +
    `while [ ! -e /marker/start ]; do sleep .05; done\n` +
    `${workload}\ntouch /marker/ready\n` +
    `for ((i=0; i<600; i++)); do [ -e /marker/stop ] && break; sleep .05; done`;
  const start = performance.now();
  let child, finished, stderr = "", spawnError, closed = false, closeCode, primaryError;
  let timer;
  try {
    child = spawn("docker", ["run", "--name", name, "--runtime=runc",
      "--user", "10001:10001",
      "--read-only", "--cap-drop", "ALL", "--network", "none",
      "--security-opt", "no-new-privileges:true", "--tmpfs", "/tmp:rw,exec",
      "--mount", `type=bind,source=${dir},target=/marker`, "agentic-heaven-r2-ref",
      "/bin/bash", "-euc", script], { stdio: ["ignore", "ignore", "pipe"] });
    child.on("error", err => { spawnError = err; });
    child.stderr.on("data", chunk => { stderr += chunk; });
    finished = new Promise(resolve => child.on("close", code => {
      closed = true;
      closeCode = code;
      resolve(code);
    }));
    const deadline = performance.now() + readyTimeoutMs;
    let created = false;
    while (!created) {
      if (spawnError || closed) break;
      if (performance.now() > deadline) {
        throw new Error(`runc timed out waiting for container: ${stderr.slice(-400)}`);
      }
      created = existsSync(createdPath);
      if (!created) await new Promise(resolve => setTimeout(resolve, 10));
    }
    if (spawnError) throw new Error(`docker spawn failed: ${spawnError.message}`);
    if (!created) throw new Error(
      `runc did not finish (code ${closeCode}, signal ${child.signalCode}): ${stderr.slice(-400)}`);
    const inspect = spawnSync("docker",
      ["inspect", "-f", "{{.Id}} {{.HostConfig.Runtime}} {{.State.Pid}}", name],
      { encoding: "utf8", timeout: opTimeoutMs, killSignal: "SIGKILL" });
    if (inspect.error?.code === "ETIMEDOUT") {
      throw new Error(`docker inspect timed out after ${opTimeoutMs} ms`);
    }
    if (inspect.error) throw new Error(`docker inspect error: ${inspect.error.message}`);
    if (inspect.status !== 0) throw new Error(`docker inspect failed: ${inspect.stderr.slice(-400)}`);
    const [id, runtime, pidText] = inspect.stdout.trim().split(/\s+/);
    if (runtime !== "runc") throw new Error(`docker runtime was ${runtime}, expected runc`);
    const pid = Number(pidText);
    if (!id || !Number.isInteger(pid) || pid <= 0) {
      throw new Error(`docker inspect did not report a container PID: ${inspect.stdout.trim()}`);
    }
    let peakRss = 0, peakPids = 0, peakTicks = 0;
    const sample = () => {
      const usage = sampleTree(pid);
      peakRss = Math.max(peakRss, usage.rss);
      peakPids = Math.max(peakPids, usage.pids);
      peakTicks = Math.max(peakTicks, usage.ticks);
    };
    sample();
    timer = setInterval(sample, 25);
    writeFileSync(startPath, "1");
    let ready = false;
    while (!ready) {
      if (spawnError || closed) break;
      if (performance.now() > deadline) {
        throw new Error(`runc timed out waiting for workload: ${stderr.slice(-400)}`);
      }
      ready = existsSync(readyPath);
      if (!ready) await new Promise(resolve => setTimeout(resolve, 10));
    }
    if (!ready) throw new Error(
      `runc did not finish (code ${closeCode}, signal ${child.signalCode}): ${stderr.slice(-400)}`);
    sample();
    clearInterval(timer);
    timer = undefined;
    const elapsedMs = Math.round(performance.now() - start);
    const result = { backend: "runc", elapsedMs,
      peakRssMiB: Math.round(peakRss / 1048576), peakPids,
      cpuMs: Math.round(peakTicks * 1000 / clockTicks) };
    writeFileSync(stopPath, "1");
    const code = await waitWithTimeout(finished, opTimeoutMs);
    if (code === TIMEOUT) throw new Error(`runc did not exit within ${opTimeoutMs} ms after stop`);
    if (code !== 0) throw new Error(`runc exited ${code}: ${stderr.slice(-400)}`);
    return result;
  } catch (err) {
    primaryError = err;
    throw err;
  } finally {
    if (timer) clearInterval(timer);
    const cleanupErrors = [];
    if (child) {
      const rm = spawnSync("docker", ["rm", "-f", name],
        { stdio: "ignore", timeout: opTimeoutMs, killSignal: "SIGKILL" });
      if (rm.error?.code === "ETIMEDOUT") cleanupErrors.push(`docker rm timed out after ${opTimeoutMs} ms`);
      else if (rm.error) cleanupErrors.push(`docker rm error: ${rm.error.message}`);
      else if (rm.status !== 0) cleanupErrors.push(`docker rm exited ${rm.status ?? rm.signal}`);
      if (!closed) child.kill("SIGKILL");
      if (finished) {
        const end = await waitWithTimeout(finished, opTimeoutMs);
        if (end === TIMEOUT) cleanupErrors.push("docker client did not exit after SIGKILL");
      }
    }
    rmSync(dir, { recursive: true, force: true });
    if (cleanupErrors.length) {
      if (primaryError) primaryError.message += ` (cleanup: ${cleanupErrors.join("; ")})`;
      else throw new Error(`cleanup failed: ${cleanupErrors.join("; ")}`);
    }
  }
}

if (import.meta.url === `file://${process.argv[1]}`) {
  const rounds = Number(process.env.LAB_ROUNDS ?? 3);
  const backends = (process.env.LAB_BACKENDS ?? "bwrap,systrap,runc").split(",");
  const workload = process.env.LAB_DB ? DB_WORKLOAD : WORKLOAD;
  for (let i = 0; i < rounds; i++) {
    for (const backend of i % 2 ? [...backends].reverse() : backends) {
      const run = backend === "runc" ? measureDocker : measure;
      console.log(JSON.stringify({ ...await run(backend === "runc" ? workload : backend, workload), db: !!process.env.LAB_DB }));
    }
  }
}
