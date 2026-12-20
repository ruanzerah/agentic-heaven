import { BACKGROUND_CONTEXT as ctx } from "@earendil-works/chord/context";
import { createModels } from "@earendil-works/pi-ai/models";
import { fauxAssistantMessage, fauxProvider, fauxToolCall } from "@earendil-works/pi-ai/providers/faux";
import { existsSync } from "node:fs";
import { obj, str } from "@earendil-works/pi-schema";
import {
  AssistantEntry, createRegistry, defineExtension, defineSignal, defineTask, Harness, ToolResultEntry,
} from "@earendil-works/pi-durable";
import { openNodeSqliteStorage } from "@earendil-works/pi-durable/storage/sqlite/node";
import { CodingTools } from "@earendil-works/pi-durable/tools";
import { NodeExecutionEnv } from "@earendil-works/pi-durable/env/node";
import { createCodemodeExtension } from "@earendil-works/pi-durable/codemode";
import { BoundedSandbox } from "./codemode.js";

const answer = defineSignal({ name: "lab.answer", version: 1, schema: obj({ text: str() }) });
const question = defineTask({
  name: "lab.question", version: 1,
  initial: () => ({ phase: "ask" }),
  phases: {
    ask: (_task, runtime, context) => runtime.commit(() => ({
      status: "sleeping", signals: [answer.key("reply")], checkpoint: { phase: "resume" },
    }), context),
    resume: async (_task, runtime, context) => {
      const signal = await runtime.readSignal(answer, "reply", context);
      await runtime.commit(() => ({
        status: "terminal", outcome: { status: "completed", result: signal.value.text },
      }), context);
    },
  },
  abort: (_task, runtime, context) => runtime.commit(() => ({
    status: "terminal", outcome: { status: "aborted" },
  }), context),
});

async function bashExperiment(storage, start, nested) {
  const registry = createRegistry();
  registry.install(CodingTools);
  if (nested) registry.install(createCodemodeExtension({
    sandbox: new BoundedSandbox({ memoryLimitBytes: 64 * 1024 * 1024 }), models: false,
  }));
  const models = createModels();
  const faux = fauxProvider();
  models.setProvider(faux.provider);
  const command = "printf once >> /trial/effect && sleep 60";
  const code = `
    await tools.bash({command: "printf one >> /trial/finished"});
    try {
      await tools.bash({command: ${JSON.stringify(command)}});
    } catch (error) {
      if (!String(error).includes("interrupted")) throw error;
      await tools.bash({command: "printf after-interrupt >> /trial/continued"});
    }`;
  const call = nested ? fauxToolCall("codemode", { code }, { id: "script" })
    : fauxToolCall("bash", { command }, { id: "append" });
  faux.setResponses([start
    ? fauxAssistantMessage([call], { stopReason: "toolUse" })
    : fauxAssistantMessage("resumed")]);
  const harness = await Harness.open(storage, {
    models, registry, env: () => new NodeExecutionEnv({ cwd: "/trial" }),
  }, ctx);
  const root = await harness.root(ctx, { agent: { model: { provider: "faux", modelId: "faux-1" } } });
  harness.resume();
  if (start) {
    await root.submit({ type: "input", content: "append" }, ctx);
    while (!existsSync("/trial/effect")) await new Promise(resolve => setTimeout(resolve, 5));
    return { status: "running" };
  }
  await root.waitForIdle(ctx);
  const { items } = await root.entries({}, 20, undefined, ctx);
  const toolResults = items.filter(e => ToolResultEntry.is(e))
    .flatMap(e => (e.data.diagnostics ?? []).map(d => d.code));
  const answer = items.find(e => AssistantEntry.is(e))?.model[0].content[0].text;
  return { toolResults, answer };
}

async function checkpoint() {
  const storage = await openNodeSqliteStorage("/trial/experiment.sqlite");
  const id = process.env.TASK_ID === undefined ? undefined : JSON.parse(process.env.TASK_ID);
  if (id === "start-bash" || id === "resume-bash") return bashExperiment(storage, id === "start-bash", false);
  if (id === "start-code" || id === "resume-code") return bashExperiment(storage, id === "start-code", true);
  const registry = createRegistry();
  registry.install(defineExtension({ name: "lab", tasks: [question] }));
  const harness = await Harness.open(storage, { models: createModels(), registry }, ctx);
  if (process.env.TASK_ID === undefined) {
    const root = await harness.root(ctx);
    const id = await root.commit(tx =>
      tx.createTask(question, {}, { ownership: { kind: "conversation" } }), ctx);
    harness.resume();
    while ((await harness.getTask(id, ctx)).state.status !== "sleeping") {
      await new Promise(resolve => setTimeout(resolve, 5));
    }
    return { id, status: "sleeping" };
  }
  harness.resume();
  if ((await harness.getTask(id, ctx)).state.status === "sleeping") {
    await harness.signal(id, answer, "reply", { text: "received" }, ctx);
  }
  const { state } = await harness.waitForTask(id, ctx);
  return { id, ...state.outcome };
}

export default function extension(pi) {
  pi.on("session_start", async (_event, session) => {
    try {
      // Intentionally leave storage open: the test kills the whole sandbox on receipt.
      session.ui.notify(JSON.stringify(await checkpoint()), "info");
    } catch (error) {
      session.ui.notify(String(error.stack ?? error), "error");
    }
  });
}
