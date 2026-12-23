import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { runCheckpoint } from "./probe.mjs";

test("a Durable task inside Bolt survives loss of the RPC process", async () => {
  const dir = mkdtempSync(join(tmpdir(), "agentic-heaven-durable-"));
  try {
    const pending = await runCheckpoint(dir);
    assert.equal(pending.status, "sleeping");
    const resumed = await runCheckpoint(dir, pending.id);
    assert.deepEqual(resumed, { id: pending.id, status: "completed", result: "received" });
    assert.deepEqual(await runCheckpoint(dir, pending.id), resumed);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("Bolt + Durable: restart reports interrupted bash without repeating the append", async () => {
  const dir = mkdtempSync(join(tmpdir(), "agentic-heaven-bash-"));
  try {
    const effect = () => readFileSync(join(dir, "effect"), "utf8");
    assert.deepEqual(await runCheckpoint(dir, "start-bash"), { status: "running" });
    assert.equal(effect(), "once");
    const result = await runCheckpoint(dir, "resume-bash");
    assert.equal(effect(), "once");
    assert.deepEqual(result, { toolResults: ["interrupted"], answer: "resumed" });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("Bolt + Durable: Code Mode replays its journal without repeating nested effects", async t => {
  const dir = mkdtempSync(join(tmpdir(), "agentic-heaven-codemode-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const effect = name => readFileSync(join(dir, name), "utf8");
  assert.deepEqual(await runCheckpoint(dir, "start-code"), { status: "running" });
  assert.equal(effect("finished"), "one");
  assert.equal(effect("effect"), "once");
  const resumed = await runCheckpoint(dir, "resume-code");
  assert.equal(resumed.answer, "resumed");
  assert.equal(effect("finished"), "one");
  assert.equal(effect("effect"), "once");
  assert.equal(effect("continued"), "after-interrupt");
});
