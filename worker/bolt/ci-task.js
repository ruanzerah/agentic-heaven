import { obj, str } from "@earendil-works/pi-schema";
import { defineDoc, defineSignal, defineTask } from "@earendil-works/pi-durable";

export const result = defineSignal({
  name: "agentic-heaven.ci", version: 1, schema: obj({ status: str() }),
});
export const wait = defineTask({
  name: "agentic-heaven.wait-ci", version: 1,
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
export const receipt = defineDoc({
  kind: "agentic-heaven.ci-receipt", version: 1, scope: "conversation", history: "latest",
  fork: "initial", initial: () => ({ id: null, key: "" }), checkpointWhen: () => false,
});
