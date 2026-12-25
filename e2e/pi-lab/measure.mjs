// Manual resource comparison for R.2 (not a CI test). Samples host /proc and,
// when LAB_CGROUP_ROOT is a delegated cgroup v2 directory, reads the group's
// own memory.peak, pids.peak and cpu.stat. The launcher is moved into the
// cgroup before it forks, because moving only the parent leaves already-forked
// children (bwrap's init, runsc helpers) charged to the caller's cgroup.
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, rmdirSync, writeFileSync } from "node:fs";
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

// Reference Docker runc with the Compose policy: read-only rootfs, all caps
// dropped, no external network, no-new-privileges, tmpfs /tmp. Uses the
// systemd-driver parent slice name and reads the container scope afterwards.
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
  const readyPath = `${dir}/ready`, stopPath = `${dir}/stop`;
  // The container signals completion and waits for Node to read the cgroup
  // scope before exiting, so systemd does not remove the scope too early.
  const script = `${workload}\ntouch /marker/ready\n` +
    `for ((i=0; i<600; i++)); do [ -e /marker/stop ] && break; sleep .05; done`;
  const start = performance.now();
  let child, finished, stderr = "", spawnError, closed = false, closeCode, primaryError;
  try {
    child = spawn("docker", ["run", "--name", name, "--runtime=runc",
      "--cgroup-parent=agentic-heaven-r2.slice", "--user", "10001:10001",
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
    let ready = false;
    const deadline = performance.now() + readyTimeoutMs;
    while (!ready) {
      if (spawnError || closed) break;
      if (performance.now() > deadline) {
        throw new Error(`runc timed out waiting for workload: ${stderr.slice(-400)}`);
      }
      ready = existsSync(readyPath);
      if (!ready) await new Promise(resolve => setTimeout(resolve, 10));
    }
    if (spawnError) throw new Error(`docker spawn failed: ${spawnError.message}`);
    const elapsedMs = Math.round(performance.now() - start);
    if (!ready) throw new Error(
      `runc did not finish (code ${closeCode}, signal ${child.signalCode}): ${stderr.slice(-400)}`);
    const inspect = spawnSync("docker",
      ["inspect", "-f", "{{.Id}} {{.HostConfig.Runtime}}", name],
      { encoding: "utf8", timeout: opTimeoutMs, killSignal: "SIGKILL" });
    if (inspect.error?.code === "ETIMEDOUT") {
      throw new Error(`docker inspect timed out after ${opTimeoutMs} ms`);
    }
    if (inspect.error) throw new Error(`docker inspect error: ${inspect.error.message}`);
    if (inspect.status !== 0) throw new Error(`docker inspect failed: ${inspect.stderr.slice(-400)}`);
    const [id, runtime] = inspect.stdout.trim().split(" ");
    if (runtime !== "runc") throw new Error(`docker runtime was ${runtime}, expected runc`);
    const scope = `/sys/fs/cgroup/agentic-heaven.slice/agentic-heaven-r2.slice/docker-${id}.scope`;
    const read = f => {
      try { return readFileSync(`${scope}/${f}`, "utf8"); } catch { return null; }
    };
    const peak = read("memory.peak"), pids = read("pids.peak"), cpu = read("cpu.stat");
    const cpuMatch = cpu && cpu.match(/usage_usec (\d+)/);
    if (!peak || !pids || !cpuMatch) throw new Error(`missing cgroup metrics in ${scope}`);
    const result = { backend: "runc", elapsedMs,
      cgroupRssMiB: Math.round(Number(peak) / 1048576),
      cgroupPids: Number(pids),
      cpuMs: Math.round(Number(cpuMatch[1]) / 1000) };
    writeFileSync(stopPath, "1");
    const code = await waitWithTimeout(finished, opTimeoutMs);
    if (code === TIMEOUT) throw new Error(`runc did not exit within ${opTimeoutMs} ms after stop`);
    if (code !== 0) throw new Error(`runc exited ${code}: ${stderr.slice(-400)}`);
    return result;
  } catch (err) {
    primaryError = err;
    throw err;
  } finally {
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
