import assert from "node:assert/strict";
import test from "node:test";
import { runParity, runTurn } from "./probe.mjs";

for (const runtime of ["pi", "bolt"]) {
  test(`${runtime}: local MCP tool and text resource`, async () => {
    const { tools, deltas } = await runTurn(runtime, { label: "mcp" });
    assert.deepEqual(tools.map(t => t.toolName),
      ["mcp__lab__echo", "list_mcp_resources", "read_mcp_resource"]);
    for (const t of tools) assert.equal(t.isError, false, JSON.stringify(t.result));
    assert.match(JSON.stringify(tools[0].result.content), /echo-ok/);
    assert.match(JSON.stringify(tools[1].result.content), /fixture:\/\/sample/);
    assert.match(JSON.stringify(tools[2].result.content), /resource-ok/);
    assert.deepEqual(deltas, ["Concluído: ", "mcp"]);
  });
  test(`${runtime}: extension command, hooks, reasoning and fresh RPC session`, async () => {
    const { initial, commands, notice, configured, fresh, starts } = await runParity(runtime);
    assert.equal(initial.model.provider, "fixture");
    assert.equal(initial.model.id, "local");
    assert.equal(initial.messageCount, 0);
    assert.ok(commands.some(c => c.name === "lab-id" && c.source === "extension"));
    assert.equal(notice, "command:probe");
    assert.equal(configured.thinkingLevel, "high");
    assert.equal(configured.messageCount, 0);
    assert.equal(configured.sessionId, initial.sessionId);
    assert.ok(initial.sessionId && fresh.sessionId);
    assert.notEqual(fresh.sessionId, initial.sessionId);
    assert.equal(fresh.messageCount, 0);
    assert.equal(starts, 2);
  });
}
