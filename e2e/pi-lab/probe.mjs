import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import { realpathSync } from "node:fs";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import { sandboxCommand } from "./sandbox.mjs";

// Use a private HOME and network namespace even when the caller has a configured Pi.
function launch(runtime, experiment) {
  const bolt = runtime === "bolt";
  const dir = process.env[bolt ? "BOLT_DIR" : "PI_NODE_MODULES"];
  if (!dir) throw new Error("Set BOLT_DIR and PI_NODE_MODULES (see README.md)");
  const command = bolt ? ["/runtime/pi"] : ["node", "/node_modules/.bin/pi"];
  const durable = experiment?.label === "checkpoint";
  const bridge = experiment?.label === "bridge";
  const mcp = experiment?.label === "mcp";
  const context = experiment?.label === "context";
  const extension = experiment?.label === "parity" ? "./parity.ts"
    : durable ? "./checkpoint.ts" : experiment ? "./fixture.ts" : "./inventory.ts";
  // Lab AOT: the extension is compiled into the Bolt binary. The agent
  // directory with its source must stay visible and writable for trust locks.
  const aotAgentDir = process.env.PI_LAB_AOT === "1" && bolt ? process.env.PI_LAB_AGENT_DIR : undefined;
  if (process.env.PI_LAB_AOT === "1" && bolt) {
    if (!aotAgentDir) throw new Error("PI_LAB_AOT=1 requires PI_LAB_AGENT_DIR");
    if (!experiment || durable || bridge || mcp || context || experiment.label === "parity") {
      throw new Error("PI_LAB_AOT supports only the turn/codemode fixture experiments");
    }
  }
  const mounts = { runtime: realpathSync(dir), trial: experiment?.dir && realpathSync(experiment.dir) };
  const cwd = context ? "/trial" : "/tmp";
  const { file, args, state, cleanup } = sandboxCommand();
  args.push(
    "--ro-bind", mounts.runtime, bolt ? "/runtime" : "/node_modules",
    ...(aotAgentDir
      ? ["--bind", realpathSync(aotAgentDir), realpathSync(aotAgentDir)]
      : ["--ro-bind", fileURLToPath(new URL(extension, import.meta.url)), "/lab.ts"]),
    ...(durable || bridge ? ["--ro-bind", fileURLToPath(new URL("../../worker/node_modules", import.meta.url)), "/node_modules"] : []),
    ...(durable ? ["--ro-bind", fileURLToPath(new URL("../../worker/src/codemode.js", import.meta.url)), "/codemode.js"] : []),
    ...(bridge ? ["--ro-bind", fileURLToPath(new URL("./bridge.ts", import.meta.url)), "/bridge.ts"] : []),
    ...(mounts.trial ? ["--bind", mounts.trial, "/trial"] : []),
    ...(durable && experiment.id !== undefined ? ["--setenv", "TASK_ID", JSON.stringify(experiment.id)] : []),
    ...(mcp ? ["--ro-bind", fileURLToPath(new URL("./mcp.mjs", import.meta.url)), "/mcp.mjs"] : []),
    // runsc's bwrap ignores --chdir; enter the directory before exec.
    "/bin/sh", "-c", 'cd "$1" && shift && exec "$@"', "sh", cwd,
    ...command, "--mode", "rpc", "--offline", ...(mcp ? [] : ["--no-mcp"]),
    ...(aotAgentDir ? ["--agent-dir", realpathSync(aotAgentDir)] : []),
    ...(experiment?.dir && !durable && !bridge ? ["--session", "/trial/session.jsonl"] : ["--no-session"]),
    ...(experiment && !durable ? ["--model", "fixture/local"] : []),
    ...(context ? ["--approve"] : ["--no-context-files", "--no-skills"]),
    ...(aotAgentDir ? [] : ["--no-extensions"]),
    "-e", "builtin:codemode", "-e", "builtin:tool-search",
    ...(aotAgentDir ? [] : ["-e", "/lab.ts"]),
    ...(mcp ? ["-e", "builtin:mcp"] : []),
    ...(bridge ? ["-e", "/bridge.ts"] : []),
    "--tools", experiment ? "+grep,+find,+ls,+codemode,+tool_search"
      : "read,write,edit,bash,grep,find,ls,codemode,tool_search",
  );
  const child = spawn(file, args, {
    env: { PATH: "/usr/bin", LAB_PRIVATE: "fixture" },
    detached: true, stdio: ["pipe", "pipe", "inherit"],
  });
  return { child, state, file, cleanup };
}

async function* rpc(runtime, experiment) {
  const { child, state, file, cleanup } = launch(runtime, experiment);
  const closed = once(child, "close");
  const deadline = setTimeout(() => child.stdout.destroy(new Error(`${runtime}: RPC timeout`)), 20000);
  const send = request => child.stdin.write(JSON.stringify(request) + "\n");
  try {
    const lines = createInterface({ input: child.stdout });
    send({ id: "lab", type: "get_state" });
    for await (const line of lines) {
      const event = JSON.parse(line);
      if (event.success === false) throw new Error(JSON.stringify(event));
      yield { event, send };
    }
    throw new Error(`${runtime}: RPC ended before experiment finished`);
  } finally {
    clearTimeout(deadline);
    const force = setTimeout(() => {
      if (!child.pid) return;
      try { process.kill(-child.pid, "SIGKILL"); }
      catch (err) { if (err.code !== "ESRCH") throw err; }
    }, 8000);
    try {
      if (state && child.exitCode === null && child.signalCode === null && child.pid) {
        // Kill the guest, leaving runsc alive to reap its helpers and remove OCI state.
        const control = (...args) => execFileSync(file, [`--root=${state}`, ...args],
          { encoding: "utf8", timeout: 3000 });
        const ids = control("list", "--quiet").trim().split(/\s+/);
        if (ids.length !== 1 || !/^runsc-bwrap-\d+$/.test(ids[0])) throw new Error("unexpected sandbox ID");
        control("kill", "--all", ids[0], "KILL");
      } else child.kill("SIGKILL");
    } finally {
      try { await closed; } finally { clearTimeout(force); cleanup(); }
    }
  }
}

export async function runParity(runtime) {
  const data = { starts: 0, notices: [] };
  const steps = [
    { id: "lab", type: "get_state" },
    { id: "commands", type: "get_commands" },
    { id: "invoke", type: "prompt", message: "/lab-id probe" },
    { id: "level", type: "set_thinking_level", level: "high" },
    { id: "configured", type: "get_state" },
    { id: "reset", type: "new_session" },
    { id: "fresh", type: "get_state" },
    { id: "sync", type: "get_state" },
  ];
  let fresh, synced = false;
  const complete = () => fresh && synced && data.starts >= 2 &&
    data.notices.some((notice) => notice.message === "command:probe");
  for await (const { event, send } of rpc(runtime, { label: "parity" })) {
    if (event.type === "extension_ui_request" && event.method === "notify") {
      data.notices.push({ message: event.message, notifyType: event.notifyType });
      if (event.message === "started") data.starts++;
      if (complete()) return { ...data, fresh };
    }
    if (event.type !== "response") continue;
    const expected = steps.shift();
    if (!expected || event.id !== expected.id || event.command !== expected.type || !event.success) {
      throw new Error(`unexpected response for ${expected?.id ?? event.id}`);
    }
    if (event.id === "lab") data.initial = event.data;
    if (event.id === "commands") data.commands = event.data.commands;
    if (event.id === "configured") data.configured = event.data;
    if (event.id === "fresh") {
      fresh = event.data;
      send(steps[0]);
      continue;
    }
    if (event.id === "sync") {
      synced = true;
      if (complete()) return { ...data, fresh };
      continue;
    }
    send(steps[0]);
  }
}

export async function runContext(runtime, dir) {
  const deltas = [];
  const steps = [
    { id: "lab", type: "get_state" },
    { id: "commands", type: "get_commands" },
    { id: "context", type: "prompt", message: "context" },
  ];
  let commands;
  for await (const { event, send } of rpc(runtime, { label: "context", dir })) {
    if (event.type === "message_update" && event.assistantMessageEvent?.type === "text_delta") {
      deltas.push(event.assistantMessageEvent.delta);
    }
    if (event.type === "message_end" && event.message.stopReason === "error") {
      throw new Error(event.message.errorMessage);
    }
    if (event.type === "agent_settled") {
      if (steps.length) throw new Error(`${runtime}: settled before expected RPC responses`);
      return { commands, deltas };
    }
    if (event.type !== "response") continue;
    const expected = steps.shift();
    if (!expected || event.id !== expected.id || event.command !== expected.type || !event.success) {
      throw new Error(`unexpected response for ${expected?.id ?? event.id}`);
    }
    if (event.id === "lab") send(steps[0]);
    if (event.id === "commands") {
      commands = event.data.commands;
      send(steps[0]);
    }
  }
}

export async function runProbe(runtime) {
  const start = performance.now();
  let inventory, state;
  for await (const { event } of rpc(runtime)) {
    if (event.type === "extension_ui_request" && event.method === "notify") {
      inventory = JSON.parse(event.message);
    }
    if (event.id === "lab" && event.command === "get_state" && event.success) {
      state = event.data;
    }
    if (inventory && state) {
      return { runtime, ...inventory, messages: state.messageCount,
        startMs: Math.round(performance.now() - start) };
    }
  }
}

export async function runTurn(runtime, experiment) {
  const start = performance.now();
  const tools = [], deltas = [];
  const starts = new Map(), toolMs = [];
  let cpuMs, startupMs, firstResponseMs, rssBytes;
  for await (const { event, send } of rpc(runtime, experiment)) {
    const now = performance.now();
    if (event.id === "lab") {
      startupMs = now - start;
      send(experiment.label === "reopen"
        ? { type: "get_messages", id: "history" }
        : { type: "prompt", message: experiment.label });
    }
    if (event.id === "history") return event.data;
    if (event.type === "tool_execution_update" && experiment.label === "crash"
      && JSON.stringify(event.partialResult).includes("effect-written")) return "interrupted";
    if (event.type === "message_end" && event.message.role === "assistant") {
      firstResponseMs ??= now - start - startupMs;
    }
    if (event.type === "tool_execution_start") starts.set(event.toolCallId, now);
    if (event.type === "tool_execution_end") {
      tools.push(event);
      toolMs.push(now - starts.get(event.toolCallId));
      starts.delete(event.toolCallId);
    }
    if (event.assistantMessageEvent?.type === "text_delta") deltas.push(event.assistantMessageEvent.delta);
    if (event.type === "message_end" && event.message.stopReason === "error") {
      throw new Error(event.message.errorMessage);
    }
    if (event.method === "notify" && event.message.startsWith("cpu:")) cpuMs = Number(event.message.slice(4));
    if (event.method === "notify" && event.message.startsWith("rss:")) rssBytes = Number(event.message.slice(4));
    if (event.type === "agent_settled") {
      return { tools, deltas, cpuMs, startupMs, firstResponseMs, rssBytes, toolMs,
        elapsedMs: Math.round(now - start) };
    }
  }
}

export async function runCheckpoint(dir, id) {
  for await (const { event } of rpc("bolt", { label: "checkpoint", dir, id })) {
    if (event.method === "notify") {
      if (event.notifyType === "error") throw new Error(event.message);
      return JSON.parse(event.message);
    }
  }
}

export async function runBridge(dir, apply, interrupt = false) {
  let receipt;
  for await (const { event, send } of rpc("bolt", { label: "bridge", dir })) {
    if (event.id === "lab") send({ type: "prompt", message: "bridge" });
    if (event.method === "confirm" && event.title === "lab_effect") {
      const { call, taskId } = JSON.parse(event.message);
      const decision = apply(call, taskId);
      if (interrupt || decision === "denied") return { decision, taskId };
      receipt = { decision, taskId };
      send({ type: "extension_ui_response", id: event.id, confirmed: true });
    }
    if (event.type === "tool_execution_end") {
      if (event.isError) throw new Error(JSON.stringify(event.result));
      return { ...receipt, result: event.result.content[0].text };
    }
  }
}
