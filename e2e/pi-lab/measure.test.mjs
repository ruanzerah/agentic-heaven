import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { measureDocker } from "./measure.mjs";

function withFakeDocker(script, fn) {
  const dir = mkdtempSync(join(tmpdir(), "measure-docker-"));
  writeFileSync(join(dir, "docker"), script, { mode: 0o755 });
  const path = process.env.PATH;
  process.env.PATH = `${dir}:${path}`;
  return Promise.resolve().then(() => fn(path)).finally(() => {
    process.env.PATH = path;
    rmSync(dir, { recursive: true, force: true });
  });
}

const SIGNAL_SCRIPT =
  '#!/bin/sh\nif [ "$1" = "run" ]; then sleep 0.05; kill -TERM $$; fi\nexit 0\n';

const READY_RUN = [
  'if [ "$1" = "run" ]; then',
  '  for a in "$@"; do',
  '    case "$a" in type=bind,source=*) d=${a#type=bind,source=}; d=${d%%,*}; touch "$d/created" "$d/ready";; esac',
  '  done',
].join("\n");

test("Docker reference fails cleanly when docker is unavailable", async () => {
  const path = process.env.PATH;
  process.env.PATH = "/nonexistent";
  try {
    await assert.rejects(measureDocker(), /docker spawn failed/);
  } finally {
    process.env.PATH = path;
  }
});

test("Docker reference stops waiting when the client is killed by a signal",
  { timeout: 5000 }, async () => {
    await withFakeDocker(SIGNAL_SCRIPT, async () => {
      await assert.rejects(measureDocker(), /runc did not finish/);
    });
  });

test("Docker reference bounds a blocked inspect and cleanup",
  { timeout: 5000 }, async () => {
    const script = `#!/bin/sh\n${READY_RUN}\n  exec sleep 5\nfi\n` +
      'if [ "$1" = "inspect" ]; then exec sleep 5; fi\nexit 0\n';
    await withFakeDocker(script, async () => {
      await assert.rejects(measureDocker(undefined, { opTimeoutMs: 150 }),
        /docker inspect timed out after 150 ms/);
    });
  });

test("Docker reference bounds a blocked rm and preserves the original error",
  { timeout: 5000 }, async () => {
    const script = `#!/bin/sh\n${READY_RUN}\n  exec sleep 5\nfi\n` +
      'if [ "$1" = "inspect" ]; then printf "fakeid runc\\n"; exit 0; fi\n' +
      'if [ "$1" = "rm" ]; then exec sleep 5; fi\nexit 0\n';
    await withFakeDocker(script, async () => {
      await assert.rejects(measureDocker(undefined, { opTimeoutMs: 200 }),
        /did not report a container PID.*cleanup: docker rm timed out after 200 ms/);
    });
  });

test("Docker reference reports a failed rm without losing the original error",
  { timeout: 5000 }, async () => {
    const script = `#!/bin/sh\n${READY_RUN}\n  exec sleep 5\nfi\n` +
      'if [ "$1" = "inspect" ]; then printf "fakeid runc\\n"; exit 0; fi\n' +
      'if [ "$1" = "rm" ]; then exit 1; fi\nexit 0\n';
    await withFakeDocker(script, async () => {
      await assert.rejects(measureDocker(undefined, { opTimeoutMs: 500 }),
        /did not report a container PID.*cleanup: docker rm exited 1/);
    });
  });
