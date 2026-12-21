import assert from "node:assert/strict";
import test from "node:test";
import { runTurn } from "./probe.mjs";

for (const runtime of ["pi", "bolt"]) {
  test(`${runtime}: repeated Code Mode calls in one RPC session`, async () => {
    const { tools, toolMs, deltas, startupMs, rssBytes, cpuMs, elapsedMs } =
      await runTurn(runtime, { label: "repeat" });
    assert.deepEqual(deltas, ["Concluído: ", "repeat"]);
    assert.deepEqual(tools.map(t => t.toolName), [
      "codemode", "codemode", "write", "read", "codemode",
    ]);
    assert.deepEqual(tools.map(t => t.toolCallId), [
      "call_0", "call_1", "call_2/1", "call_2/2", "call_2",
    ]);
    for (const tool of tools) assert.equal(tool.isError, false);
    assert.match(JSON.stringify(tools[2].result.content), /Successfully wrote to sample\.txt/);
    assert.match(JSON.stringify(tools[3].result.content), /read-ok/);
    const codeMs = [0, 1, 4].map(i => {
      assert.ok(Number.isFinite(toolMs[i]) && toolMs[i] >= 0);
      return toolMs[i];
    });
    assert.match(JSON.stringify(tools[0].result.content), /constant-ok/);
    assert.match(JSON.stringify(tools[1].result.content), /constant-ok/);
    assert.match(JSON.stringify(tools[4].result.content), /read-ok/);
    console.log(JSON.stringify({ runtime, codeMs, startupMs, rssBytes, cpuMs, elapsedMs }));
  });
}
