import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { promisify } from "node:util";
import test from "node:test";
import { sandboxCommand } from "./sandbox.mjs";

const exec = promisify(execFile);

test("refuse unsupported backends instead of changing isolation", () => {
  assert.throws(() => sandboxCommand("kvm"), /unsupported/);
});

test("two isolated sessions compile C++, use SQLite and run a private display", async t => {
  const run = async label => {
    const { file, args, cleanup } = sandboxCommand();
    t.after(cleanup);
    const start = performance.now();
    const { stdout } = await exec(file, [...args, "/bin/bash", "-euc", `
      test ! -e /dev/kvm
      test ! -e /var/run/docker.sock
      test ! -e /home
      test -z "\${LAB_PRIVATE+x}"
      grep -Eq '^CapEff:[[:space:]]+0+$' /proc/self/status
      test "$(awk -F: 'NR > 2 {gsub(/ /, "", $1); print $1}' /proc/net/dev)" = lo
      test ! -e /tmp/result.db
      echo 'int main() { return 0; }' > /tmp/check.cc
      g++ /tmp/check.cc -o /tmp/check
      /tmp/check
      sqlite3 /tmp/result.db "CREATE TABLE t(v); INSERT INTO t VALUES ('$1');"
      mkdir -m 1777 /tmp/.X11-unix
      export __EGL_VENDOR_LIBRARY_FILENAMES=/usr/share/glvnd/egl_vendor.d/50_mesa.json
      export LIBGL_ALWAYS_SOFTWARE=1
      Xvfb :98 -screen 0 320x240x24 -nolisten tcp -ac > /tmp/xlog 2>&1 &
      display=$!
      trap 'kill "$display" 2>/dev/null || true; wait "$display" || true' EXIT
      for i in {1..100}; do
        if xdpyinfo -display :98 > /tmp/visual 2>/dev/null; then break; fi
        kill -0 "$display" || { cat /tmp/xlog >&2; exit 1; }
        sleep .05
      done
      grep -q '320x240 pixels' /tmp/visual
      DISPLAY=:98 scrot -o /tmp/screen.png
      test -s /tmp/screen.png
      sqlite3 /tmp/result.db 'SELECT v FROM t'
    `, "lab", label], {
      env: { PATH: "/usr/bin", LAB_PRIVATE: "fixture" }, timeout: 30000, killSignal: "SIGKILL",
    });
    assert.equal(stdout.trim(), label);
    return Math.round(performance.now() - start);
  };
  console.log({ elapsedMs: await Promise.all(["alpha", "beta"].map(run)) });
});
