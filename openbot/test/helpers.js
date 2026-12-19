import http from "node:http";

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
        reject(new Error("body muito grande"));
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
    projectId: options.projectId ?? "exodus",
    expectedToken: options.token ?? null,
    calls: [],
    chat: [],
    nextChatId: 1,
    approvals: options.approvals ?? [
      {
        approval_id: "AP-1",
        project_id: "exodus",
        pr_id: 12,
        head_sha: "abcdef1234567890",
        kind: "pr_merge",
        summary: "PR #12 pronta",
        status: "pending",
        created_at: "2026-12-19T00:00:00Z",
      },
    ],
    decisions: [],
    tickets: options.tickets ?? [
      {
        ticket_id: "T-0001",
        title: "Ticket em backlog",
        description: "desc",
        status: "backlog",
        priority: "medium",
        depends_on: [],
        attempts: 0,
      },
      {
        ticket_id: "T-0002",
        title: "Ticket pronto",
        description: "desc",
        status: "ready",
        priority: "high",
        depends_on: [],
        attempts: 0,
      },
    ],
    promoted: [],
    toolError: options.toolError ?? null,
    rpcAuthError: options.rpcAuthError === true,
  };
  const server = http.createServer(async (req, res) => {
    if (req.method !== "POST") {
      res.writeHead(405).end();
      return;
    }
    if (state.expectedToken && req.headers.authorization !== `Bearer ${state.expectedToken}`) {
      if (state.rpcAuthError) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            jsonrpc: "2.0",
            id: null,
            error: {
              code: -32001,
              message: "token invalido",
              data: { code: "unauthorized", message: "token invalido" },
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
    if (state.toolError) {
      send(toolError(state.toolError.code, state.toolError.message));
      return;
    }
    if (name === "get_tickets") {
      let tickets = state.tickets;
      if (args.filter?.status) tickets = tickets.filter((t) => t.status === args.filter.status);
      if (args.filter?.id) tickets = tickets.filter((t) => t.ticket_id === args.filter.id);
      send(toolOk(tickets));
      return;
    }
    if (name === "list_prs") {
      send(
        toolOk([
          { pr_id: 12, pr_number: 12, title: "PR 12", status: "open", head_sha: "abc" },
          { pr_id: 11, pr_number: 11, title: "PR 11", status: "merged", head_sha: "def" },
        ]),
      );
      return;
    }
    if (name === "list_approvals") {
      let approvals = state.approvals;
      if (args.status) approvals = approvals.filter((a) => a.status === args.status);
      send(toolOk(approvals));
      return;
    }
    if (name === "read_chat") {
      const since = Number(args.since_id ?? 0);
      send(toolOk(state.chat.filter((m) => m.message_id > since)));
      return;
    }
    if (name === "post_chat") {
      const message = {
        project_id: state.projectId,
        message_id: state.nextChatId++,
        sender: args.sender,
        message: args.message,
        created_at: "2026-12-19T00:00:00Z",
      };
      state.chat.push(message);
      send(toolOk(message));
      return;
    }
    if (name === "decide_approval") {
      const applied = [];
      for (const approval of state.approvals) {
        if (!args.approval_ids.includes(approval.approval_id)) continue;
        if (approval.status !== "pending") {
          send(toolError("invalid_state", "aprovacao nao esta pendente"));
          return;
        }
        if (approval.head_sha && args.decision === "approve" && approval.stale) {
          send(toolError("conflict", "aprovacao obsoleta"));
          return;
        }
        approval.status = args.decision === "approve" ? "approved" : "rejected";
        approval.note = args.note;
        state.decisions.push(clone(args));
        applied.push(clone(approval));
      }
      send(toolOk({ decided: applied }));
      return;
    }
    if (name === "update_ticket_status") {
      const ticket = state.tickets.find((t) => t.ticket_id === args.ticket_id);
      if (!ticket) {
        send(toolError("not_found", "ticket nao encontrado"));
        return;
      }
      ticket.status = args.status;
      state.promoted.push(clone(args));
      send(toolOk(ticket));
      return;
    }
    if (
      ["list_validations", "list_review_tasks", "list_merge_queue", "list_decisions"].includes(name)
    ) {
      send(toolOk([]));
      return;
    }
    if (name === "list_artifacts") {
      send(
        toolOk([
          {
            artifact_id: "ART-1",
            kind: "screenshot",
            mime: "image/png",
            path: "visual/00-initial.png",
            size_bytes: 4,
            ticket_id: "T-0001",
            pr_id: null,
            created_at: "2026-12-19T00:00:00Z",
          },
          {
            artifact_id: "ART-2",
            kind: "log",
            mime: "text/plain",
            path: "logs/test.log",
            size_bytes: 9,
            ticket_id: "T-0001",
            pr_id: null,
            created_at: "2026-12-19T00:00:00Z",
          },
        ]),
      );
      return;
    }
    if (name === "read_artifact") {
      if (args.artifact_id === "ART-1") {
        send(
          toolOk({
            artifact_id: "ART-1",
            kind: "screenshot",
            mime: "image/png",
            encoding: "base64",
            content: Buffer.from([0x89, 0x50, 0x4e, 0x47]).toString("base64"),
          }),
        );
        return;
      }
      if (args.artifact_id === "ART-2") {
        send(
          toolOk({
            artifact_id: "ART-2",
            kind: "log",
            mime: "text/plain",
            encoding: "utf8",
            content: "linha 01\n",
          }),
        );
        return;
      }
      send(toolError("not_found", "artefato nao encontrado"));
      return;
    }
    if (name === "get_pr_diff") {
      send(toolOk({ pr_id: args.pr_id, diff: "diff --git a/x b/x\n+ok\n" }));
      return;
    }
    send(toolError("unknown_tool", `ferramenta desconhecida: ${name}`));
  });
  await new Promise((resolve) => server.listen(options.port ?? 0, "127.0.0.1", resolve));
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

export async function startOpenBot({ mcpUrl, token = "owner_secret_123", accessToken, projectId = "exodus" } = {}) {
  if (process.env.OPENBOT_BIN) {
    const { spawn } = await import("node:child_process");
    const { once } = await import("node:events");
    const child = spawn(process.env.OPENBOT_BIN, [], {
      env: { ORCHESTRATOR_MCP_URL: mcpUrl, OWNER_TOKEN: token,
        OPENBOT_BIND: "127.0.0.1", OPENBOT_PORT: "0", OPENBOT_PROJECT_ID: projectId,
        OPENBOT_ACCESS_TOKEN: accessToken, OPENBOT_INDEX: `${process.cwd()}/public/index.html` },
      stdio: ["ignore", "pipe", "inherit"],
    });
    const exit = once(child, "exit");
    const baseUrl = await Promise.race([
      once(child.stdout, "data").then(([data]) => data.toString().trim()),
      exit.then(() => { throw Error("OpenBot saiu antes de escutar"); }),
    ]);
    return { baseUrl, async close() { child.kill(); await exit; } };
  }
  const { loadConfig } = await import("../src/config.js");
  const { createLogger } = await import("../src/log.js");
  const { McpClient, OwnerMcpClient } = await import("../src/mcp.js");
  const { createOpenBotAdapter } = await import("../src/adapter.js");
  const { createOpenBotServer } = await import("../src/server.js");
  const config = loadConfig({
    ORCHESTRATOR_MCP_URL: mcpUrl,
    OWNER_TOKEN: token,
    OPENBOT_PROJECT_ID: projectId,
    OPENBOT_ACCESS_TOKEN: accessToken,
    OPENBOT_LOG_LEVEL: "error",
  });
  const rawClient = new McpClient({
    url: config.mcpUrl,
    token: config.ownerToken,
    timeoutMs: config.mcpTimeoutMs,
  });
  const ownerClient = new OwnerMcpClient({ client: rawClient });
  try {
    await ownerClient.initialize();
  } catch {
    // Control plane indisponivel no boot: o OpenBot segue servindo UI/health
    // e tenta inicializar de novo na proxima chamada.
  }
  const adapter = createOpenBotAdapter({
    mcpClient: ownerClient,
    projectId: config.projectId,
    agentId: config.agentId,
  });
  const logger = createLogger({ level: "error" });
  const server = createOpenBotServer({
    adapter,
    accessToken: config.accessToken,
    logger,
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const baseUrl = `http://127.0.0.1:${port}`;
  return {
    baseUrl,
    token,
    close() {
      return new Promise((resolve) => server.close(resolve));
    },
  };
}

export async function getJson(baseUrl, path, { method = "GET", token, body } = {}) {
  const headers = { accept: "application/json" };
  if (token) headers.authorization = `Bearer ${token}`;
  if (body !== undefined) headers["content-type"] = "application/json";
  const response = await fetch(`${baseUrl}${path}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  let data = null;
  try {
    data = JSON.parse(text);
  } catch {
    data = text;
  }
  return { status: response.status, data, headers: response.headers };
}
