import { BACKGROUND_CONTEXT as ctx } from "@earendil-works/chord/context";
import { createModels } from "@earendil-works/pi-ai/models";
import {
  createRegistry, defineExtension, Harness,
} from "@earendil-works/pi-durable";
import { openNodeSqliteStorage } from "@earendil-works/pi-durable/storage/sqlite/node";
import { receipt, result, wait } from "../bolt/ci-task.js";

// Test fixture: turn a parked CI SQLite snapshot into a terminal task without
// deleting the database, so replay can reopen an existing terminal task.
const [db, status] = process.argv.slice(2);
const registry = createRegistry();
registry.install(defineExtension({ name: "agentic-heaven-ci", tasks: [wait] }));
const storage = await openNodeSqliteStorage(db);
const harness = await Harness.open(storage, { models: createModels(), registry }, ctx);
try {
  const root = await harness.root(ctx);
  const id = await root.commit(async tx => {
    const record = await tx.doc(receipt, root.id);
    if (record.id === null) throw new Error("missing parked task");
    return record.id;
  }, ctx);
  harness.resume();
  for (;;) {
    const { state } = await harness.getTask(id, ctx);
    if (state.status === "terminal") {
      if (state.outcome.result !== status) throw new Error("CI result mismatch");
      break;
    }
    if (state.status === "sleeping") {
      await harness.signal(id, result, "ci", { status }, ctx);
    }
    await new Promise(resolve => setTimeout(resolve, 10));
  }
} finally {
  await harness.close(ctx);
}
