import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { runContext, runParity, runTurn } from "./probe.mjs";

for (const runtime of ["pi", "bolt"]) {
  test(`${runtime}: local MCP tool and text resource`, async () => {
    const { tools, deltas } = await runTurn(runtime, { label: "mcp" });
    assert.deepEqual(tools.map(t => t.toolName),
      ["mcp__lab__echo", "list_mcp_resources", "read_mcp_resource"]);
    for (const t of tools) assert.equal(t.isError, false, JSON.stringify(t.result));
    assert.match(JSON.stringify(tools[0].result.content), /echo-ok/);
    assert.deepEqual(JSON.parse(tools[1].result.content[0].text), {
      server: "lab",
      resources: [{ server: "lab", uri: "fixture://sample", name: "sample", mimeType: "text/plain" }],
    });
    assert.match(JSON.stringify(tools[2].result.content), /resource-ok/);
    assert.deepEqual(deltas, ["Done: ", "mcp"]);
  });
  test(`${runtime}: extension command, hooks, reasoning and fresh RPC session`, async () => {
    const { initial, commands, notices, configured, fresh, starts } = await runParity(runtime);
    assert.equal(initial.model.provider, "fixture");
    assert.equal(initial.model.id, "local");
    assert.equal(initial.messageCount, 0);
    assert.equal(initial.thinkingLevel, "medium");
    assert.ok(commands.some(c => c.name === "lab-id" && c.source === "extension"));
    assert.deepEqual(notices, [
      { message: "started", notifyType: "info" },
      { message: "command:probe", notifyType: "info" },
      { message: "started", notifyType: "info" },
    ]);
    assert.equal(starts, 2);
    assert.equal(configured.thinkingLevel, "high");
    assert.equal(configured.messageCount, 0);
    assert.equal(configured.sessionId, initial.sessionId);
    assert.ok(initial.sessionId && fresh.sessionId);
    assert.notEqual(fresh.sessionId, initial.sessionId);
    assert.equal(fresh.messageCount, 0);
  });
  test(`${runtime}: project context file and skill metadata`, async t => {
    const dir = mkdtempSync(join(tmpdir(), "pi-lab-context-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    writeFileSync(join(dir, "AGENTS.md"), "LAB_CONTEXT_MARKER\n");
    mkdirSync(join(dir, ".pi/skills/sample"), { recursive: true });
    writeFileSync(join(dir, ".pi/skills/sample/SKILL.md"),
      "---\nname: sample\ndescription: Lab project skill marker\n---\nBODY_MARKER\n");
    const { commands, deltas } = await runContext(runtime, dir);
    assert.ok(commands.some(c => c.name === "skill:sample" && c.source === "skill" &&
      c.description === "Lab project skill marker"));
    assert.deepEqual(deltas, ["Done: ", "context"]);
  });
}
