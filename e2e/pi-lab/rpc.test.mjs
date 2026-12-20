import test from "node:test";
import assert from "node:assert/strict";
import { runProbe } from "./probe.mjs";

const expected = ["bash", "codemode", "edit", "find", "grep", "ls", "read", "tool_search", "write"];

test("Pi and Bolt expose the Linux tools to an isolated RPC extension", async () => {
  const rounds = Number(process.env.PI_LAB_ROUNDS ?? 1);
  assert.ok(Number.isInteger(rounds) && rounds > 0 && rounds <= 30);
  const samples = { pi: [], bolt: [] };
  for (let round = 0; round < rounds; round++) {
    const order = round % 2 ? ["bolt", "pi"] : ["pi", "bolt"];
    for (const runtime of order) {
      const result = await runProbe(runtime);
      assert.deepEqual(result.active, expected);
      assert.equal(result.mode, "rpc");
      assert.equal(result.canaryVisible, false);
      assert.equal(result.capabilities, 0);
      assert.equal(result.kvmVisible, false);
      assert.equal(result.dockerVisible, false);
      assert.deepEqual(result.interfaces, ["lo"]);
      assert.equal(result.messages, 0);
      assert.ok(result.startMs > 0);
      assert.ok(result.rssKiB > 0);
      samples[runtime].push(result);
    }
  }
  for (const [runtime, results] of Object.entries(samples)) {
    const median = key => {
      const sorted = results.map(r => r[key]).sort((a, b) => a - b);
      return (sorted[Math.floor((rounds - 1) / 2)] + sorted[Math.floor(rounds / 2)]) / 2;
    };
    console.log({ runtime, rounds, startMs: median("startMs"), rssKiB: median("rssKiB") });
  }
});
