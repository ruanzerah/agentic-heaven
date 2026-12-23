import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";

const TEST_DIR = path.dirname(fileURLToPath(import.meta.url));
export const PM_ROOT = path.resolve(TEST_DIR, "..");

function toolOk(payload) {
  return {
    content: [{ type: "text", text: JSON.stringify(payload) }],
    structuredContent: payload,
    isError: false,
  };
}

function toolError(code, message) {
  return {
    content: [{ type: "text", text: JSON.stringify({ code, message }) }],
    isError: true,
  };
}

function clone(value) {
  return JSON.parse(JSON.stringify(value));
}

function readJsonBody(req, limit = 8 * 1024 * 1024) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let size = 0;
    req.on("data", (chunk) => {
      size += chunk.length;
      if (size > limit) {
        reject(new Error("body too large"));
        req.destroy();
        return;
      }
      chunks.push(chunk);
    });
    req.on("end", () => resolve(JSON.parse(Buffer.concat(chunks).toString("utf8") || "{}")));
    req.on("error", reject);
  });
}

export async function startMockMcp(options = {}) {
  const state = {
    projectId: options.projectId ?? "default",
    effectiveProfile: options.effectiveProfile ?? null,
    expectedToken: options.token ?? null,
    chat: (options.chat ?? []).map(clone),
    calls: [],
    postArgs: [],
    mutationArgs: [],
    selectModelArgs: [],
    nextChatId:
      (options.chat ?? []).reduce((max, m) => Math.max(max, m.message_id ?? 0), 0) + 1,
    unauthorized: false,
    tickets: options.tickets ?? [
      {
        ticket_id: "T-0001",
        type: "feature",
        title: "Response 42",
        description: "Must respond 42",
        acceptance_criteria: ["responds 42"],
        depends_on: [],
        target_files: ["server/src/app.cpp"],
        difficulty: "normal",
        priority: "medium",
        status: "backlog",
        assignee: null,
        attempts: 0,
      },
    ],
    actionErrors: options.actionErrors ?? {},
    rpcAuthError: options.rpcAuthError === true,
  };
  const server = http.createServer(async (req, res) => {
    if (req.method !== "POST") {
      res.writeHead(405).end();
      return;
    }
    if (state.expectedToken && req.headers.authorization !== `Bearer ${state.expectedToken}`) {
      state.unauthorized = true;
      if (state.rpcAuthError) {
        // Real orchestrator format: HTTP 200 + JSON-RPC error -32001.
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            jsonrpc: "2.0",
            id: null,
            error: {
              code: -32001,
              message: "invalid token",
              data: { code: "unauthorized", message: "invalid token" },
            },
          }),
        );
        return;
      }
      res.writeHead(401, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: { code: -32001, message: "unauthorized" } }));
      return;
    }
    let payload;
    try {
      payload = await readJsonBody(req);
    } catch {
      res.writeHead(400).end();
      return;
    }
    if (payload.method === "notifications/initialized") {
      res.writeHead(202).end();
      return;
    }
    const send = (result) => {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ jsonrpc: "2.0", id: payload.id, result }));
    };
    if (payload.method === "initialize") {
      send({ protocolVersion: "2025-03-26", capabilities: {}, serverInfo: { name: "mock" } });
      return;
    }
    if (payload.method !== "tools/call") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          jsonrpc: "2.0",
          id: payload.id,
          error: { code: -32601, message: "method not found" },
        }),
      );
      return;
    }
    const name = payload.params?.name;
    const args = payload.params?.arguments ?? {};
    state.calls.push({ name, args: clone(args) });

    if (name === "list_projects") {
      send(
        toolOk([
          {
            project_id: state.projectId,
            effective_profile: state.effectiveProfile,
          },
        ]),
      );
      return;
    }
    if (name === "read_chat") {
      const since = Number(args.since_id ?? 0);
      send(toolOk(state.chat.filter((m) => m.message_id > since)));
      return;
    }
    if (name === "post_chat") {
      state.postArgs.push(clone(args));
      const existingReply = state.chat.find(
        (m) =>
          m.request_id &&
          args.request_id &&
          m.request_id === args.request_id &&
          m.sender === args.sender,
      );
      if (existingReply) {
        send(toolOk(existingReply));
        return;
      }
      const message = {
        project_id: state.projectId,
        message_id: state.nextChatId++,
        sender: args.sender,
        message: args.message,
        created_at: "2026-12-19T00:00:00Z",
        request_id: args.request_id,
      };
      state.chat.push(message);
      send(toolOk(message));
      return;
    }
    if (name === "select_model") {
      state.selectModelArgs.push(clone(args));
      const retry = Number(args.failures ?? 0) > 0 || Number(args.attempts ?? 0) > 1;
      send(
        toolOk({
          project_id: state.projectId,
          role: args.role,
          stage: args.stage ?? "plan",
          model_alias: "planner",
          effort: "high",
          rule_applied: retry ? "planner_retry" : "planner_baseline",
          reason: "baseline",
        }),
      );
      return;
    }
    if (name === "get_tickets") {
      send(toolOk(state.tickets));
      return;
    }
    if (
      ["list_prs", "list_approvals", "list_validations", "list_review_tasks", "list_merge_queue"].includes(
        name,
      )
    ) {
      send(toolOk([]));
      return;
    }
    if (name === "list_files") {
      send(toolOk({ path: args.path ?? "", entries: ["server/src/app.cpp", "README.md"] }));
      return;
    }
    if (name === "read_file") {
      send(toolOk({ path: args.path, content: "int answer = 42;\n" }));
      return;
    }
    if (name === "search_code") {
      send(toolOk({ matches: [{ path: "server/src/app.cpp", line: 1, text: "answer" }] }));
      return;
    }
    if (["create_ticket", "update_ticket", "update_ticket_status"].includes(name)) {
      if (state.actionErrors[name]) {
        send(toolError(state.actionErrors[name].code, state.actionErrors[name].message));
        return;
      }
      state.mutationArgs.push(clone(args));
      if (name === "create_ticket") {
        const ticket = {
          project_id: state.projectId,
          ticket_id: `T-${String(state.tickets.length + 1).padStart(4, "0")}`,
          ...args.payload,
        };
        state.tickets.push(ticket);
        send(toolOk(ticket));
        return;
      }
      if (name === "update_ticket") {
        const ticket = state.tickets.find((t) => t.ticket_id === args.ticket_id) ?? {
          ticket_id: args.ticket_id,
        };
        Object.assign(ticket, args.changes ?? {});
        send(toolOk(ticket));
        return;
      }
      const ticket = state.tickets.find((t) => t.ticket_id === args.ticket_id) ?? {
        ticket_id: args.ticket_id,
      };
      ticket.status = args.status;
      send(toolOk(ticket));
      return;
    }
    send(toolError("unknown_tool", `unknown tool: ${name}`));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  return {
    state,
    url: `http://127.0.0.1:${port}/mcp`,
    calls(name) {
      return name ? state.calls.filter((call) => call.name === name) : state.calls;
    },
    close() {
      return new Promise((resolve) => server.close(resolve));
    },
  };
}

export async function startMockModelProxy(options = {}) {
  const responses = [...(options.responses ?? [])];
  const state = { requests: [], authHeaders: [] };
  const server = http.createServer(async (req, res) => {
    state.authHeaders.push(req.headers.authorization ?? "");
    if (req.method !== "POST" || req.url !== "/v1/chat/completions") {
      res.writeHead(404, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: { message: "not found" } }));
      return;
    }
    let body;
    try {
      body = await readJsonBody(req);
    } catch {
      res.writeHead(400).end();
      return;
    }
    state.requests.push(body);
    let next;
    if (responses.length > 0) next = responses.shift();
    else if (typeof options.handler === "function") next = options.handler(body, state.requests.length);
    else next = { content: options.content ?? "{}" };
    if (typeof next === "string") next = { content: next };
    if (next.httpStatus && next.httpStatus !== 200) {
      res.writeHead(next.httpStatus, { "content-type": "application/json" });
      res.end(JSON.stringify(next.body ?? { error: { message: next.error ?? "error" } }));
      return;
    }
    res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify({
        id: "chatcmpl-test",
        choices: [{ message: { role: "assistant", content: next.content } }],
      }),
    );
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  return {
    state,
    baseUrl: `http://127.0.0.1:${port}/v1`,
    close() {
      return new Promise((resolve) => server.close(resolve));
    },
  };
}

export function ownerMessage(overrides = {}) {
  return {
    project_id: overrides.projectId ?? "default",
    message_id: overrides.messageId ?? 1,
    sender: overrides.sender ?? "owner",
    message: overrides.message ?? "Create a ticket to respond 42",
    created_at: "2026-12-19T00:00:00Z",
  };
}

export function makeWorkDir() {
  return fs.mkdtempSync(path.join(os.tmpdir(), "pm-test-"));
}

export function replyContent(overrides = {}) {
  return JSON.stringify({
    reply: overrides.reply ?? "Done.",
    actions: overrides.actions ?? [],
  });
}

export function spawnPm(env, { timeoutMs = 45_000 } = {}) {
  const native = process.env.PM_BIN;
  const child = spawn(native ? process.env.PM_BIN : process.execPath, native ? [] : ["src/main.js"], {
    cwd: PM_ROOT,
    env: { PATH: process.env.PATH, ...env },
    stdio: ["ignore", "pipe", "pipe"],
  });
  let stdout = "";
  let stderr = "";
  child.stdout.on("data", (chunk) => {
    stdout += chunk.toString("utf8");
  });
  child.stderr.on("data", (chunk) => {
    stderr += chunk.toString("utf8");
  });
  const exited = new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      child.kill("SIGKILL");
      reject(new Error("timeout waiting for pm"));
    }, timeoutMs);
    child.on("exit", (code, signal) => {
      clearTimeout(timer);
      resolve({ code, signal });
    });
  });
  return {
    child,
    exited,
    get stdout() {
      return stdout;
    },
    get stderr() {
      return stderr;
    },
  };
}
