import { BACKGROUND_CONTEXT as ctx } from "@earendil-works/chord/context";
import { Type } from "@earendil-works/pi-ai";
import { createModels } from "@earendil-works/pi-ai/models";
import { createRegistry, defineDoc, Harness } from "@earendil-works/pi-durable";
import { openNodeSqliteStorage } from "@earendil-works/pi-durable/storage/sqlite/node";
import { randomUUID } from "node:crypto";

const intent = defineDoc({
  kind: "lab.intent", version: 1, scope: "conversation", history: "latest", fork: "initial",
  initial: () => ({ call: "", taskId: "", state: "empty" }),
  checkpointWhen: () => false,
});

// Bolt owns generation. Durable only journals this single fixed tool's intent
// and acknowledgment. The trusted test client simulates delivery of the same call.
export default async function bridge(pi) {
  const storage = await openNodeSqliteStorage("/trial/tool.sqlite");
  const harness = await Harness.open(storage, { models: createModels(), registry: createRegistry() }, ctx);
  const root = await harness.root(ctx);
  pi.registerTool({
    name: "lab_effect", label: "Effect", description: "Create one test receipt",
    parameters: Type.Object({}),
    async execute(call, _args, _signal, _update, context) {
      const taskId = await root.commit(async tx => {
        const record = await tx.doc(intent, root.id);
        if (record.state === "empty") {
          record.call = call;
          record.taskId = randomUUID();
          record.state = "pending";
        }
        if (record.call !== call || record.state !== "pending") throw new Error("unexpected intent");
        return record.taskId;
      }, ctx);
      const accepted = await context.ui.confirm("lab_effect", JSON.stringify({ call, taskId }));
      if (!accepted) throw new Error("denied");
      await root.commit(async tx => {
        (await tx.doc(intent, root.id)).state = "acknowledged";
      }, ctx);
      return { content: [{ type: "text", text: "acknowledged" }], details: {} };
    },
  });
}
