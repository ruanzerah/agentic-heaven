import fs from "node:fs";
import { BACKGROUND_CONTEXT as ctx } from "@earendil-works/chord/context";
import { createModels } from "@earendil-works/pi-ai/models";
import {
  createRegistry, defineExtension, Harness,
} from "@earendil-works/pi-durable";
import { openNodeSqliteStorage } from "@earendil-works/pi-durable/storage/sqlite/node";
import { receipt, result, wait } from "./ci-task.js";

// The Rust parent owns the deadline, MCP and the authoritative result.
// This helper only parks and signals a task. No model or coding tools.
// It runs as the agent UID, which owns /data/agent, so terminal cleanup
// removes the SQLite database and sidecars before state.json is cleared.
const db = process.argv[2];
process.umask(0o077);
let input = "";
for await (const chunk of process.stdin) input += chunk;
const { key, status } = JSON.parse(input);
const registry = createRegistry();
registry.install(defineExtension({ name: "agentic-heaven-ci", tasks: [wait] }));
const storage = await openNodeSqliteStorage(db);
const harness = await Harness.open(storage, { models: createModels(), registry }, ctx);
let terminal = false;
try {
  const root = await harness.root(ctx);
  const id = await root.commit(async tx => {
    const record = await tx.doc(receipt, root.id);
    if (record.id === null) {
      record.key = key;
      record.id = await tx.createTask(wait, {}, { ownership: { kind: "conversation" } });
    }
    if (record.key !== key) throw new Error("CI identity mismatch");
    return record.id;
  }, ctx);
  harness.resume();
  for (;;) {
    const { state } = await harness.getTask(id, ctx);
    if (state.status === "terminal") {
      if (!status || state.outcome.result !== status) throw new Error("CI result mismatch");
      terminal = true;
      break;
    }
    if (state.status === "sleeping") {
      if (!status) break;
      await harness.signal(id, result, "ci", { status }, ctx);
    }
    await new Promise(resolve => setTimeout(resolve, 10));
  }
} finally {
  await harness.close(ctx);
}
if (terminal) {
  for (const suffix of ["", "-wal", "-shm", "-journal"]) {
    const file = db + suffix;
    try {
      const stat = fs.lstatSync(file);
      if (!stat.isFile()) throw new Error(`unexpected CI database path: ${file}`);
      fs.unlinkSync(file);
    } catch (error) {
      if (error?.code !== "ENOENT") throw error;
    }
  }
}
