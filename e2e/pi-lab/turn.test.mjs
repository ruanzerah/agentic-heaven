import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { runTurn } from "./probe.mjs";

// The second read is invoked by Code Mode, and emits a separate execution event.
const tools = ["write", "edit", "read", "find", "ls", "grep", "bash", "tool_search",
  "lab_diagnostic", "read", "codemode"];

for (const runtime of ["pi", "bolt"]) {
  test(`${runtime}: two concurrent RPC sessions run tools and stream distinct answers`, async () => {
    const runs = ["alpha", "beta"].map(label => runTurn(runtime, { label }));
    const results = await Promise.all(runs);
    for (const [i, result] of results.entries()) {
      const label = ["alpha", "beta"][i];
      assert.deepEqual(result.tools.map(t => t.toolName), tools);
      assert.equal(result.tools.at(-2).toolCallId, `${result.tools.at(-1).toolCallId}/1`);
      for (const t of result.tools) {
        assert.equal(t.isError, false, JSON.stringify(t.result));
        const text = JSON.stringify(t.result.content);
        if (["read", "bash", "grep", "codemode"].includes(t.toolName)) {
          assert.match(text, new RegExp(`done-${label}`));
        }
        if (["find", "ls"].includes(t.toolName)) assert.match(text, /sample\.txt/);
        if (t.toolName === "lab_diagnostic") assert.match(text, /discovered-ok/);
      }
      assert.deepEqual(result.deltas, ["Done: ", label]);
      assert.ok(result.cpuMs > 0);
      const { startupMs, rssBytes, toolMs, firstResponseMs, cpuMs, elapsedMs } = result;
      assert.ok(startupMs > 0 && startupMs <= elapsedMs + 1);
      assert.ok(rssBytes > 0 && firstResponseMs > 0);
      assert.equal(toolMs.length, tools.length);
      assert.ok(toolMs.every(ms => Number.isFinite(ms) && ms >= 0));
      console.log(JSON.stringify({ runtime, label, cpuMs, elapsedMs, startupMs, rssBytes, firstResponseMs, toolMs }));
    }
  });
}

test("Bolt: inspect persisted RPC messages after SIGKILL during bash", async () => {
  const dir = mkdtempSync(join(tmpdir(), "agentic-heaven-rpc-"));
  try {
    const effect = () => readFileSync(join(dir, "effect"), "utf8");
    const interrupted = await runTurn("bolt", { dir, label: "crash" });
    assert.equal(interrupted, "interrupted");
    assert.equal(effect(), "once");
    const reopened = await runTurn("bolt", { dir, label: "reopen" });
    assert.equal(effect(), "once");
    assert.deepEqual(reopened.messages.map(m => m.role), ["system", "user", "assistant"]);
    assert.ok(reopened.messages.at(-1).content.some(c => c.type === "toolCall" && c.name === "bash"));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
