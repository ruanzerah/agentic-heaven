import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";

import {
  createSourceRepo,
  git,
  makeTempDir,
  makeTicket,
  messagesHaveToolResult,
  spawnWorker,
  startMcpServer,
  startModelServer,
  workerEnv,
} from "./helpers.js";

async function setup({ tickets, handler, modelDecision } = {}) {
  const tmp = makeTempDir("worker-e2e-");
  const sourceRepo = createSourceRepo(path.join(tmp, "source"));
  const workspaceRoot = path.join(tmp, "workspace");
  const dataDir = path.join(tmp, "data");
  const mcp = await startMcpServer({
    repoPath: sourceRepo,
    workspaceRoot,
    tickets: tickets ?? [makeTicket()],
    ...(modelDecision ? { modelDecision } : {}),
  });
  const model = await startModelServer({ handler });
  const env = workerEnv({
    mcpUrl: mcp.url,
    modelUrl: model.url,
    workspaceRoot,
    dataDir,
  });
  return {
    tmp,
    sourceRepo,
    workspaceRoot,
    dataDir,
    mcp,
    model,
    env,
    async cleanup() {
      await mcp.close();
      await model.close();
      fs.rmSync(tmp, { recursive: true, force: true });
    },
  };
}

test("e2e: implementa com write, abre PR automaticamente e libera completed", async () => {
  const ctx = await setup({
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: "write",
              arguments: { path: "hello.txt", content: "Ola do worker\n" },
            },
          ],
        };
      }
      return { text: "Implementei hello.txt e validei o conteudo." };
    },
  });
  try {
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);
    assert.equal(exit.signal, null);

    const ticket = ctx.mcp.state.tickets.get("T-1");
    assert.equal(ticket.status, "in_review");
    assert.equal(ticket.assignee, "agent-1");
    assert.equal(ticket.attempts, 1);
    assert.equal(ctx.mcp.state.leases.size, 0);

    assert.equal(ctx.mcp.state.prs.length, 1);
    const pr = ctx.mcp.state.prs[0];
    assert.equal(pr.branch, "feat/T-1-attempt-1");
    assert.equal(pr.title, ticket.title);
    assert.match(pr.description, /Resultado do worker:/);
    assert.match(pr.description, /Implementei hello\.txt/);
    assert.match(pr.head_sha, /^[0-9a-f]{40}$/);

    const checkout = path.join(
      ctx.workspaceRoot,
      "worktrees",
      "exodus",
      "agent-agent-1",
    );
    assert.equal(
      fs.readFileSync(path.join(checkout, "hello.txt"), "utf8"),
      "Ola do worker\n",
    );
    assert.equal(git(["rev-parse", "HEAD"], { cwd: checkout }), pr.head_sha);
    assert.equal(
      git(["log", "-1", "--pretty=%s"], { cwd: checkout }),
      `Implement T-1: ${ticket.title}`,
    );

    const runs = ctx.mcp.state.runs.filter((run) => run.ticket_id === "T-1");
    assert.equal(runs.length, 1);
    assert.equal(runs[0].status, "completed");
    assert.equal(runs[0].durable_task_id, "exodus/T-1/attempt-1");

    const releaseCalls = ctx.mcp.calls("release_lease");
    assert.equal(releaseCalls.length, 1);
    assert.equal(releaseCalls[0].args.final_status, "completed");
    assert.equal(releaseCalls[0].error, null);

    const statePath = path.join(ctx.dataDir, "state.json");
    assert.equal(JSON.parse(fs.readFileSync(statePath, "utf8")).job, null);

    assert.equal(ctx.model.requests.length, 2);
    const firstBody = ctx.model.requests[0].body;
    assert.equal(firstBody.model, "worker-fast");
    assert.equal(firstBody.reasoning_effort, "high");
    const toolNames = (firstBody.tools ?? []).map((tool) => tool.function?.name ?? tool.name);
    assert.ok(toolNames.includes("open_pr"));
    assert.ok(toolNames.includes("post_chat"));
    const systemText = (firstBody.messages ?? [])
      .filter((message) => message.role === "system")
      .map((message) => (typeof message.content === "string" ? message.content : JSON.stringify(message.content)))
      .join("\n");
    assert.match(systemText, /worker de implementacao/);
    assert.match(systemText, /T-1/);
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: open_pr explicito commita, post_chat usa sender do agente e finalizer nao duplica PR", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-2", title: "Ticket dois" })],
    modelDecision: () => ({
      decision_id: "DEC-2",
      role: "worker",
      stage: "implement",
      model_alias: "worker-deep",
      effort: "medium",
      rationale: "teste",
    }),
    handler(body) {
      const toolCount = (body.messages ?? []).filter((message) => message.role === "tool").length;
      if (toolCount === 0) {
        return {
          toolCalls: [
            { name: "write", arguments: { path: "src.txt", content: "abc\n" } },
          ],
        };
      }
      if (toolCount === 1) {
        return {
          toolCalls: [
            { name: "post_chat", arguments: { message: "implementando src.txt" } },
          ],
        };
      }
      if (toolCount === 2) {
        return {
          toolCalls: [
            {
              name: "open_pr",
              arguments: {
                title: "Titulo custom",
                description: "Descricao custom",
              },
            },
          ],
        };
      }
      return { text: "Trabalho concluido." };
    },
  });
  try {
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);

    assert.equal(ctx.model.requests.length, 4);
    assert.equal(ctx.model.requests[0].body.model, "worker-deep");
    assert.equal(ctx.model.requests[0].body.reasoning_effort, "medium");

    assert.equal(ctx.mcp.state.prs.length, 1);
    const pr = ctx.mcp.state.prs[0];
    assert.equal(pr.title, "Titulo custom");
    assert.equal(pr.description, "Descricao custom");
    assert.equal(pr.branch, "feat/T-2-attempt-1");
    assert.match(pr.head_sha, /^[0-9a-f]{40}$/);
    assert.equal(ctx.mcp.calls("open_pr").length, 1);

    assert.equal(ctx.mcp.state.chats.length, 1);
    assert.equal(ctx.mcp.state.chats[0].sender, "agent-1");
    assert.equal(ctx.mcp.state.chats[0].message, "implementando src.txt");
    assert.equal(ctx.mcp.calls("post_chat")[0].args.sender, "agent-1");

    const checkout = path.join(
      ctx.workspaceRoot,
      "worktrees",
      "exodus",
      "agent-agent-1",
    );
    assert.equal(fs.readFileSync(path.join(checkout, "src.txt"), "utf8"), "abc\n");
    assert.equal(
      git(["log", "-1", "--pretty=%s"], { cwd: checkout }),
      "Implement T-2: Ticket dois",
    );
    assert.equal(ctx.mcp.state.tickets.get("T-2").status, "in_review");
    assert.equal(ctx.mcp.state.runs.at(-1).status, "completed");
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: turn_limit libera failed e devolve ticket para ready", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-3" })],
    modelDecision: () => ({
      decision_id: "DEC-3",
      role: "worker",
      stage: "implement",
      model_alias: "worker-fast",
      effort: "low",
      rationale: "teste",
    }),
    handler() {
      return {
        toolCalls: [
          { name: "write", arguments: { path: "loop.txt", content: "x\n" } },
        ],
      };
    },
  });
  try {
    ctx.env.WORKER_MAX_TURNS = "1";
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);

    const ticket = ctx.mcp.state.tickets.get("T-3");
    assert.equal(ticket.status, "ready");
    assert.equal(ticket.assignee, null);
    assert.equal(ticket.attempts, 1);
    assert.equal(ctx.mcp.state.leases.size, 0);
    assert.equal(ctx.mcp.state.prs.length, 0);
    assert.equal(ctx.mcp.state.runs.at(-1).status, "failed");

    const releases = ctx.mcp.calls("release_lease");
    assert.equal(releases.length, 1);
    assert.equal(releases[0].args.final_status, "failed");
    assert.match(releases[0].args.note, /resultado=turn_limit/);

    assert.equal(ctx.model.requests.length, 1);
    assert.equal(ctx.model.requests[0].body.reasoning_effort, "low");
    assert.equal(JSON.parse(fs.readFileSync(path.join(ctx.dataDir, "state.json"), "utf8")).job, null);
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: sem ticket pronto em WORKER_ONCE sai 0 sem estado", async () => {
  const ctx = await setup({
    tickets: [],
    handler() {
      return { text: "nao deveria chamar modelo" };
    },
  });
  try {
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);
    assert.equal(ctx.mcp.calls("claim_ticket").length, 1);
    assert.equal(
      ctx.mcp.calls("claim_ticket")[0].error.code,
      "no_ready_ticket",
    );
    assert.equal(ctx.model.requests.length, 0);
    assert.equal(ctx.mcp.state.prs.length, 0);
    const statePath = path.join(ctx.dataDir, "state.json");
    assert.equal(fs.existsSync(statePath), false);
    const logs = worker.logs();
    assert.ok(logs.some((entry) => /nenhum ticket pronto/.test(entry.msg ?? "")));
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: renova lease durante execucao longa", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-4" })],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: "bash",
              arguments: {
                command: "sleep 0.7; echo ok > done.txt",
                timeout: 10,
              },
            },
          ],
        };
      }
      return { text: "Feito apos sleep." };
    },
  });
  try {
    ctx.env.WORKER_RENEW_INTERVAL_MS = "100";
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);

    const renews = ctx.mcp.calls("renew_lease");
    assert.ok(renews.length >= 1, `esperava renovacoes, recebeu ${renews.length}`);
    for (const call of renews) {
      assert.equal(call.error, null);
    }
    assert.equal(ctx.mcp.state.prs.length, 1);
    assert.equal(ctx.mcp.state.tickets.get("T-4").status, "in_review");
    assert.equal(ctx.mcp.state.leases.size, 0);
    assert.equal(ctx.mcp.state.runs.at(-1).status, "completed");
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: perda de lease aborta execucao e preserva estado local", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-5" })],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: "bash",
              arguments: {
                command: "sleep 5; echo nunca > nao.txt",
                timeout: 20,
              },
            },
          ],
        };
      }
      return { text: "nao deveria completar" };
    },
  });
  try {
    ctx.env.WORKER_RENEW_INTERVAL_MS = "100";
    ctx.mcp.state.renewFailWith = {
      code: "forbidden",
      message: "lease pertence a outro worker/agente",
    };
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 1, worker.stderr);
    assert.equal(ctx.mcp.calls("open_pr").length, 0);
    assert.equal(ctx.mcp.calls("release_lease").length, 0);
    assert.equal(ctx.mcp.state.prs.length, 0);
    const state = JSON.parse(
      fs.readFileSync(path.join(ctx.dataDir, "state.json"), "utf8"),
    );
    assert.equal(state.job.ticket_id, "T-5");
    assert.ok(state.job.conversation_id !== null);
    const logs = worker.logs();
    assert.ok(logs.some((entry) => /lease perdido/.test(entry.msg ?? "")));
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: configuracao invalida sai com codigo 2", async () => {
  const worker = spawnWorker({
    PROJECT_ID: "Invalido",
    WORKER_ID: "worker-1",
    AGENT_ID: "agent-1",
    ORCHESTRATOR_TOKEN: "wrk_test",
  });
  const exit = await worker.exited;
  assert.equal(exit.code, 2);
  assert.match(worker.stderr, /configuracao invalida/);
});
