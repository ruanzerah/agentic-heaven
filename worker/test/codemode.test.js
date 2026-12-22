import test from "node:test";
import assert from "node:assert/strict";
import { BoundedSandbox } from "../src/codemode.js";

test("Code Mode interrupts loop without timeout even if the model asks for more time", {timeout: 5000}, async () => {
  const sandbox = new BoundedSandbox();
  try {
    for (const timeoutMs of [undefined, 600000]) {
      const run = sandbox.start("while (true) {}", {
        startedAt: Date.now() - 59800, timeoutMs, seed: 1, tools: [],
      });
      const result = await run.result;
      assert.match(JSON.stringify(result), /timed out/i);
    }
    assert.throws(() => sandbox.start("return 1", {startedAt: Date.now() - 61000}), /deadline/);
  } finally {
    await sandbox.close();
  }
});
