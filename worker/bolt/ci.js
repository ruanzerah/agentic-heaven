import { BACKGROUND_CONTEXT as ctx } from "@earendil-works/chord/context";
import { createModels } from "@earendil-works/pi-ai/models";
import { obj, str } from "@earendil-works/pi-schema";
import {
  createRegistry, defineDoc, defineExtension, defineSignal, defineTask, Harness,
} from "@earendil-works/pi-durable";
import { openNodeSqliteStorage } from "@earendil-works/pi-durable/storage/sqlite/node";

// The Rust parent owns the deadline, MCP and the authoritative result.
// This helper only parks and signals a task. No model or coding tools.
const result = defineSignal({ name: "exodus.ci", version: 1, schema: obj({ status: str() }) });
const wait = defineTask({
  name: "exodus.wait-ci", version: 1,
  initial: () => ({ phase: "park" }),
  phases: {
    park: (_task, runtime, context) => runtime.commit(() => ({
      status: "sleeping", signals: [result.key("ci")], checkpoint: { phase: "finish" },
    }), context),
    finish: async (_task, runtime, context) => {
      const signal = await runtime.readSignal(result, "ci", context);
      await runtime.commit(() => ({
        status: "terminal", outcome: { status: "completed", result: signal.value.status },
      }), context);
    },
  },
  abort: (_task, runtime, context) => runtime.commit(() => ({
    status: "terminal", outcome: { status: "aborted" },
  }), context),
});
const receipt = defineDoc({
  kind: "exodus.ci-receipt", version: 1, scope: "conversation", history: "latest",
  fork: "initial", initial: () => ({ id: null, key: "" }), checkpointWhen: () => false,
});

process.umask(0o077);
let input = "";
for await (const chunk of process.stdin) input += chunk;
const { key, status } = JSON.parse(input);
const registry = createRegistry();
registry.install(defineExtension({ name: "exodus-ci", tasks: [wait] }));
const storage = await openNodeSqliteStorage(process.argv[2]);
const harness = await Harness.open(storage, { models: createModels(), registry }, ctx);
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
