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
  toolResultContents,
  workerEnv,
} from "./helpers.js";

async function setup({ tickets, handler, modelDecision, splitRoot = true } = {}) {
  const tmp = makeTempDir("worker-e2e-");
  const sourceRepo = createSourceRepo(path.join(tmp, "source"));
  const workspaceRoot = path.join(tmp, "workspace");
  const sharedRoot = splitRoot ? path.join(tmp, "shared") : workspaceRoot;
  const dataDir = path.join(tmp, "data");
  const mcp = await startMcpServer({
    repoPath: sourceRepo,
    workspaceRoot,
    sharedRoot,
    tickets: tickets ?? [makeTicket()],
    ...(modelDecision ? { modelDecision } : {}),
  });
  const model = await startModelServer({ handler });
  const env = workerEnv({
    mcpUrl: mcp.url,
    modelUrl: model.url,
    workspaceRoot,
    sharedRoot,
    dataDir,
  });
  return {
    tmp,
    sourceRepo,
    workspaceRoot,
    sharedRoot,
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

test("Code Mode combines tools inside the durable conversation", async () => {
  const ctx = await setup({
    handler(body) {
      if (messagesHaveToolResult(body)) return { text: "done" };
      return { toolCalls: [{name: "codemode", arguments: {
        code: `await tools.write({path:"mode.txt",content:"durable-ok"}); return await tools.read({path:"mode.txt"})`,
      }}] };
    },
  });
  try {
    const worker = spawnWorker(ctx.env);
    assert.equal((await worker.exited).code, 0, worker.stderr);
    assert.ok(ctx.model.requests[0].body.tools.some(t => t.function.name === "codemode"));
    assert.match(toolResultContents(ctx.model.requests[1].body).join(" "), /durable-ok/);
    assert.equal(ctx.mcp.state.prs.length, 1);
  } finally { await ctx.cleanup(); }
});

test("e2e: implements with write, opens PR automatically and releases completed", async () => {
  const ctx = await setup({
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: "write",
              arguments: { path: "hello.txt", content: "Hello from worker\n" },
            },
          ],
        };
      }
      return { text: "Implemented hello.txt and validated the content." };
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
    assert.match(pr.description, /Worker result:/);
    assert.match(pr.description, /Implemented hello\.txt/);
    assert.match(pr.head_sha, /^[0-9a-f]{40}$/);

    const checkout = path.join(
      ctx.workspaceRoot,
      "worktrees",
      "exodus",
      "agent-agent-1",
    );
    assert.equal(
      fs.readFileSync(path.join(checkout, "hello.txt"), "utf8"),
      "Hello from worker\n",
    );
    // Phase H: worktree stays on the worker's private volume; bundle and shared
    // cache live in sharedRoot, never in the private workspaceRoot.
    assert.equal(fs.existsSync(path.join(ctx.workspaceRoot, "incoming")), false);
    const sharedBundle = path.join(
      ctx.sharedRoot,
      "incoming",
      "exodus",
      "feat%2FT-1-attempt-1.bundle",
    );
    assert.equal(fs.lstatSync(sharedBundle).isFile(), true);
    assert.equal(fs.existsSync(path.join(ctx.workspaceRoot, "repos")), false);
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
    assert.equal(fs.existsSync(path.join(ctx.dataDir, "durable.sqlite")), false);
    assert.ok(fs.existsSync(path.join(ctx.dataDir, "agent", "durable.sqlite")));
    const gitconfig = fs.readFileSync(
      path.join(ctx.dataDir, "agent", "home", ".gitconfig"),
      "utf8",
    );
    assert.match(gitconfig, /directory = \*/);
    assert.match(gitconfig, /sharedRepository = group/);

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
    assert.match(systemText, /implementation worker/);
    assert.match(systemText, /T-1/);
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: explicit open_pr commits, post_chat uses agent sender and finalizer does not duplicate PR", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-2", title: "Ticket two" })],
    modelDecision: () => ({
      decision_id: "DEC-2",
      role: "worker",
      stage: "implement",
      model_alias: "worker-deep",
      effort: "medium",
      rationale: "test",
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
            { name: "post_chat", arguments: { message: "implementing src.txt" } },
          ],
        };
      }
      if (toolCount === 2) {
        return {
          toolCalls: [
            {
              name: "open_pr",
              arguments: {
                title: "Custom title",
                description: "Custom description",
              },
            },
          ],
        };
      }
      return { text: "Work completed." };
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
    assert.equal(pr.title, "Custom title");
    assert.equal(pr.description, "Custom description");
    assert.equal(pr.branch, "feat/T-2-attempt-1");
    assert.match(pr.head_sha, /^[0-9a-f]{40}$/);
    assert.equal(ctx.mcp.calls("open_pr").length, 1);

    assert.equal(ctx.mcp.state.chats.length, 1);
    assert.equal(ctx.mcp.state.chats[0].sender, "agent-1");
    assert.equal(ctx.mcp.state.chats[0].message, "implementing src.txt");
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
      "Implement T-2: Ticket two",
    );
    assert.equal(ctx.mcp.state.tickets.get("T-2").status, "in_review");
    assert.equal(ctx.mcp.state.runs.at(-1).status, "completed");
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: turn_limit releases failed and returns ticket to ready", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-3" })],
    modelDecision: () => ({
      decision_id: "DEC-3",
      role: "worker",
      stage: "implement",
      model_alias: "worker-fast",
      effort: "low",
      rationale: "test",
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
    assert.match(releases[0].args.note, /result=turn_limit/);

    assert.equal(ctx.model.requests.length, 1);
    assert.equal(ctx.model.requests[0].body.reasoning_effort, "low");
    assert.equal(JSON.parse(fs.readFileSync(path.join(ctx.dataDir, "state.json"), "utf8")).job, null);
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: no ready ticket in WORKER_ONCE exits 0 without state", async () => {
  const ctx = await setup({
    tickets: [],
    handler() {
      return { text: "should not call model" };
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
    assert.ok(logs.some((entry) => /no ready ticket/.test(entry.msg ?? "")));
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: renews lease during long execution", async () => {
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
      return { text: "Done after sleep." };
    },
  });
  try {
    ctx.env.WORKER_RENEW_INTERVAL_MS = "100";
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);

    const renews = ctx.mcp.calls("renew_lease");
    assert.ok(renews.length >= 1, `expected renewals, got ${renews.length}`);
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

test("e2e: lease loss aborts execution and preserves local state", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-5" })],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: "bash",
              arguments: {
                command: "sleep 5; echo never > no.txt",
                timeout: 20,
              },
            },
          ],
        };
      }
      return { text: "should not complete" };
    },
  });
  try {
    ctx.env.WORKER_RENEW_INTERVAL_MS = "100";
    ctx.mcp.state.renewFailWith = {
      code: "forbidden",
      message: "lease belongs to another worker/agent",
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
    assert.ok(logs.some((entry) => /lease lost/.test(entry.msg ?? "")));
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: invalid configuration exits with code 2", async () => {
  const worker = spawnWorker({
    PROJECT_ID: "Invalid",
    WORKER_ID: "worker-1",
    AGENT_ID: "agent-1",
    ORCHESTRATOR_TOKEN: "wrk_test",
  });
  const exit = await worker.exited;
  assert.equal(exit.code, 2);
  assert.match(worker.stderr, /invalid configuration/);
});

test("e2e: model commands do not inherit orchestrator token or supervisor secrets", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-8" })],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: "bash",
              arguments: {
                command:
                  "env; echo TOKEN_MARKER=${ORCHESTRATOR_TOKEN:-missing}; echo ADMIN_MARKER=${MODEL_PROXY_ADMIN_TOKEN:-missing}; echo GITHUB_MARKER=${GITHUB_APP_PRIVATE_KEY:-missing}; echo DISPLAY_MARKER=${DISPLAY:-missing}; echo DB_MARKER=${WORKER_DB_HOST:-missing}/${WORKER_DB_NAME:-missing}; id -u",
                timeout: 10,
              },
            },
          ],
        };
      }
      return { text: "Environment checked." };
    },
  });
  try {
    ctx.env.MODEL_PROXY_ADMIN_TOKEN = "admin_secret";
    ctx.env.GITHUB_APP_PRIVATE_KEY = "gh_secret";
    ctx.env.DISPLAY = ":97";
    ctx.env.WORKER_DB_HOST = "worker-1-db";
    ctx.env.WORKER_DB_PORT = "3306";
    ctx.env.WORKER_DB_NAME = "exodus";
    ctx.env.WORKER_DB_USER = "exodus";
    ctx.env.WORKER_DB_PASSWORD = "dev-db-only";
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);
    assert.equal(ctx.model.requests.length, 2);
    const toolOutput = toolResultContents(ctx.model.requests[1].body).join("\n");
    assert.doesNotMatch(toolOutput, /wrk_test/);
    assert.doesNotMatch(toolOutput, /admin_secret/);
    assert.doesNotMatch(toolOutput, /gh_secret/);
    assert.match(toolOutput, /TOKEN_MARKER=missing/);
    assert.match(toolOutput, /ADMIN_MARKER=missing/);
    assert.match(toolOutput, /GITHUB_MARKER=missing/);
    assert.match(toolOutput, /DISPLAY_MARKER=:97/);
    assert.match(toolOutput, /DB_MARKER=worker-1-db\/exodus/);
    assert.match(toolOutput, /WORKER_DB_PASSWORD=dev-db-only/);
    if (process.getuid() === 0) assert.match(toolOutput, /^10001$/m);
    assert.doesNotMatch(toolOutput, /wrk_test|admin_secret|gh_secret/);
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: claim with lost response reuses persisted claim_key without duplicating ticket", async () => {
  const ctx = await setup({
    tickets: [
      makeTicket({ ticket_id: "T-6" }),
      makeTicket({ ticket_id: "T-7" }),
    ],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            { name: "write", arguments: { path: "claim.txt", content: "ok\n" } },
          ],
        };
      }
      return { text: "Work completed after claim retry." };
    },
  });
  try {
    ctx.mcp.state.dropNextClaimResponse = true;
    const first = spawnWorker(ctx.env);
    const firstExit = await first.exited;
    assert.equal(firstExit.code, 1, first.stderr);

    const pendingState = JSON.parse(
      fs.readFileSync(path.join(ctx.dataDir, "state.json"), "utf8"),
    );
    assert.equal(pendingState.job, null);
    assert.ok(pendingState.pending_claim);
    const claimKey = pendingState.pending_claim.key;
    assert.match(claimKey, /^[A-Za-z0-9._:-]{8,200}$/);
    assert.equal(ctx.mcp.calls("claim_ticket").length, 1);
    assert.equal(ctx.mcp.calls("claim_ticket")[0].args.claim_key, claimKey);
    assert.equal(ctx.mcp.state.tickets.get("T-6").status, "in_progress");
    assert.equal(ctx.mcp.state.tickets.get("T-7").status, "ready");

    const second = spawnWorker(ctx.env);
    const secondExit = await second.exited;
    assert.equal(secondExit.code, 0, second.stderr);

    const claims = ctx.mcp.calls("claim_ticket");
    assert.equal(claims.length, 2);
    assert.equal(claims[1].args.claim_key, claimKey);
    assert.equal(claims[1].error, null);
    assert.equal(ctx.mcp.state.tickets.get("T-6").attempts, 1);
    assert.equal(ctx.mcp.state.tickets.get("T-6").status, "in_review");
    assert.equal(ctx.mcp.state.tickets.get("T-7").attempts, 0);
    assert.equal(ctx.mcp.state.tickets.get("T-7").status, "ready");
    assert.equal(ctx.mcp.state.prs.length, 1);
    assert.equal(ctx.mcp.state.prs[0].branch, "feat/T-6-attempt-1");
    const finalState = JSON.parse(
      fs.readFileSync(path.join(ctx.dataDir, "state.json"), "utf8"),
    );
    assert.equal(finalState.job, null);
    assert.equal(finalState.pending_claim, null);
    assert.ok(second.logs().some((entry) => /pending claim/.test(entry.msg ?? "")));
  } finally {
    await ctx.cleanup();
  }
});
