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
  waitFor,
  workerEnv,
} from "./helpers.js";

async function setup({ tickets, handler }) {
  const tmp = makeTempDir("worker-recovery-");
  const sourceRepo = createSourceRepo(path.join(tmp, "source"));
  const workspaceRoot = path.join(tmp, "workspace");
  const dataDir = path.join(tmp, "data");
  const mcp = await startMcpServer({
    repoPath: sourceRepo,
    workspaceRoot,
    tickets,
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
    checkoutDir: path.join(
      workspaceRoot,
      "worktrees",
      "default",
      "agent-agent-1",
    ),
    async cleanup() {
      await mcp.close();
      await model.close();
      fs.rmSync(tmp, { recursive: true, force: true });
    },
  };
}

function readState(dataDir) {
  return JSON.parse(fs.readFileSync(path.join(dataDir, "state.json"), "utf8"));
}

function counterLines(counterPath) {
  if (!fs.existsSync(counterPath)) return 0;
  return fs
    .readFileSync(counterPath, "utf8")
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean).length;
}

function staleJob(ticketId, overrides = {}) {
  const now = new Date().toISOString();
  const durableTaskId = `default/${ticketId}/attempt-1`;
  return {
    project_id: "default",
    worker_id: "worker-1",
    agent_id: "agent-1",
    ticket_id: ticketId,
    ticket: makeTicket({ ticket_id: ticketId, status: "in_review", attempts: 1 }),
    branch: `feat/${ticketId}-attempt-1`,
    attempt: 1,
    durable_task_id: durableTaskId,
    run_id: "RUN-0001",
    lease: {
      project_id: "default",
      ticket_id: ticketId,
      worker_id: "worker-1",
      agent_id: "agent-1",
      attempt: 1,
      durable_task_id: durableTaskId,
      acquired_at: now,
      renewed_at: now,
      expires_at: now,
    },
    lease_expires_at: now,
    model_alias: "worker-fast",
    effort: "high",
    request_id: `worker:${durableTaskId}:initial`,
    conversation_id: 2,
    active_kind: "input",
    active_request_id: `worker:${durableTaskId}:initial`,
    continues: 0,
    pr_id: "PR-0001",
    created_at: now,
    updated_at: now,
    ...overrides,
  };
}

function writeStaleState(dataDir, job) {
  fs.mkdirSync(dataDir, { recursive: true, mode: 0o700 });
  fs.writeFileSync(
    path.join(dataDir, "state.json"),
    `${JSON.stringify({ version: 1, job }, null, 2)}\n`,
    { mode: 0o600 },
  );
}

function killTree(pid) {
  let children = [];
  try {
    children = fs
      .readFileSync(`/proc/${pid}/task/${pid}/children`, "utf8")
      .trim()
      .split(/\s+/)
      .filter(Boolean)
      .map(Number);
  } catch {
    // process already gone
  }
  for (const child of children) killTree(child);
  try {
    process.kill(pid, "SIGKILL");
  } catch {
    // process already gone
  }
}

for (const tool of ["bash", "codemode"]) {
test(`recovery: SIGKILL in the middle of ${tool} resumes conversation without repeating effect`, async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-10" })],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: tool,
              arguments: tool === "codemode" ? {
                code: `await tools.bash({command:"echo tick >> counter.log"}); await tools.bash({command:"sleep 10",timeout:30})`,
              } : {
                command: "echo tick >> counter.log; sleep 10",
                timeout: 30,
              },
            },
          ],
        };
      }
      return { text: "Resumed after crash without duplicating command." };
    },
  });
  try {
    const counterPath = path.join(ctx.checkoutDir, "counter.log");
    const env = { ...ctx.env, WORKER_ONCE: "0" };
    const first = spawnWorker(env);
    await waitFor(
      async () => {
        if (counterLines(counterPath) < 1) return false;
        const statePath = path.join(ctx.dataDir, "state.json");
        if (!fs.existsSync(statePath)) return false;
        const state = JSON.parse(fs.readFileSync(statePath, "utf8"));
        return state.job?.conversation_id !== null && state.job?.conversation_id !== undefined;
      },
      { label: "bash effect + durable state" },
    );
    assert.equal(counterLines(counterPath), 1);
    const jobBeforeKill = readState(ctx.dataDir).job;
    first.kill("SIGKILL");
    const firstExit = await first.exited;
    assert.equal(firstExit.signal, "SIGKILL");

    const second = spawnWorker({ ...ctx.env, WORKER_ONCE: "1" });
    const secondExit = await second.exited;
    assert.equal(secondExit.code, 0, second.stderr);

    assert.equal(counterLines(counterPath), 1, "interrupted bash must not run again");
    assert.equal(ctx.model.requests.length, 2);
    assert.equal(messagesHaveToolResult(ctx.model.requests[0].body), false);
    assert.equal(messagesHaveToolResult(ctx.model.requests[1].body), true);
    assert.ok(toolResultContents(ctx.model.requests[1].body).length >= 1);

    const ticket = ctx.mcp.state.tickets.get("T-10");
    assert.equal(ticket.status, "in_review");
    assert.equal(ticket.attempts, 1);
    assert.equal(ctx.mcp.state.leases.size, 0);
    assert.equal(ctx.mcp.state.prs.length, 1);
    assert.equal(ctx.mcp.state.prs[0].branch, "feat/T-10-attempt-1");
    assert.equal(ctx.mcp.state.runs.length, 1);
    assert.equal(ctx.mcp.state.runs[0].status, "completed");

    const secondLogs = second.logs();
    assert.ok(secondLogs.some((entry) => /durable conversation reopened/.test(entry.msg ?? "")));
    const reopened = secondLogs.find((entry) => /durable conversation reopened/.test(entry.msg ?? ""));
    assert.equal(reopened.conversation_id, jobBeforeKill.conversation_id);
    assert.equal(readState(ctx.dataDir).job, null);
  } finally {
    await ctx.cleanup();
  }
});

}

if (process.env.WORKER_BIN) test("recovery: crash during Q post_chat replays without duplicate chat", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-30" })],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            { id: "call_chat_replay", name: "post_chat", arguments: { message: "hi" } },
          ],
        };
      }
      return { text: "Resumed after chat replay." };
    },
  });
  try {
    const env = { ...ctx.env, WORKER_ONCE: "0" };
    const first = spawnWorker(env);
    ctx.mcp.state.postChatHook = () => {
      ctx.mcp.state.postChatHook = null;
      // Simulate the whole worker container dying: both the Rust supervisor
      // and its agent child are killed without graceful durable abort.
      killTree(first.child.pid);
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 50);
    };
    const firstExit = await first.exited;
    assert.equal(firstExit.signal, "SIGKILL", first.stderr);
    assert.equal(ctx.mcp.state.chats.length, 1);
    const [lost] = ctx.mcp.calls("post_chat");
    assert.match(lost.args.request_id, /^q-chat:[0-9a-f]{64}$/);
    assert.equal(lost.args.sender, "agent-1");
    assert.equal(lost.args.expected_run_id, ctx.mcp.state.runs[0].run_id);

    const second = spawnWorker({ ...ctx.env, WORKER_ONCE: "1" });
    const secondExit = await second.exited;
    assert.equal(secondExit.code, 0, second.stderr);
    const calls = ctx.mcp.calls("post_chat");
    assert.equal(
      calls.length,
      2,
      JSON.stringify({
        calls: ctx.mcp.calls().map((call) => call.name),
        modelRequests: ctx.model.requests.length,
        stderr: second.stderr,
        firstStderr: first.stderr,
      }),
    );
    assert.deepEqual(calls[1].args, calls[0].args);
    assert.equal(calls[0].error, null);
    assert.equal(calls[1].error, null);
    assert.equal(ctx.mcp.state.chats.length, 1);
    assert.equal(ctx.model.requests.length, 2);
    assert.match(toolResultContents(ctx.model.requests[1].body).join(" "), /MSG-0001/);
    const ticket = ctx.mcp.state.tickets.get("T-30");
    assert.equal(ticket.status, "in_review");
    assert.equal(ctx.mcp.state.leases.size, 0);
    assert.equal(ctx.mcp.state.runs.length, 1);
    assert.equal(ctx.mcp.state.runs[0].status, "completed");
  } finally {
    await ctx.cleanup();
  }
});

test("recovery: lease expired during crash performs explicit re-claim preserving task/branch", () => recoverExpiredLease(false));

async function recoverExpiredLease(lost, failRefresh = false) {
  let atInference;
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-11" })],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: "bash",
              arguments: {
                command: "echo tick >> counter.log; sleep 10",
                timeout: 30,
              },
            },
          ],
        };
      }
      atInference = readState(ctx.dataDir).job;
      return { text: "Resumed after expired lease." };
    },
  });
  try {
    const counterPath = path.join(ctx.checkoutDir, "counter.log");
    const env = { ...ctx.env, WORKER_ONCE: "0" };
    const first = spawnWorker(env);
    await waitFor(
      async () => {
        if (counterLines(counterPath) < 1) return false;
        const statePath = path.join(ctx.dataDir, "state.json");
        if (!fs.existsSync(statePath)) return false;
        const state = JSON.parse(fs.readFileSync(statePath, "utf8"));
        return state.job?.conversation_id !== null && state.job?.conversation_id !== undefined;
      },
      { label: "bash effect + durable state" },
    );
    first.kill("SIGKILL");
    await first.exited;

    const lease = ctx.mcp.state.leases.get("T-11");
    assert.ok(lease);
    lease.expires_at = new Date(Date.now() - 5000).toISOString();

    const original = readState(ctx.dataDir).job;
    if (lost) {
      let beforeClaim;
      ctx.mcp.state.claimHook = () => { beforeClaim = readState(ctx.dataDir).job; };
      ctx.mcp.state.dropNextClaimResponse = true;
      const interrupted = spawnWorker(ctx.env);
      assert.equal((await interrupted.exited).code, 1, interrupted.stderr);
      const claim = ctx.mcp.calls("claim_ticket")[1];
      assert.equal(claim.error.code, "dropped_response");
      assert.deepEqual(readState(ctx.dataDir).job, beforeClaim);
      assert.ok(beforeClaim.reclaim_intent?.claim_key);
      assert.equal(beforeClaim.reclaim_intent.claim_key, claim.args.claim_key);
      assert.equal(claim.args.expected_previous_attempt, 1);
      assert.equal(ctx.mcp.state.runs.length, 2);
      ctx.env.WORKER_LEASE_SECONDS = "90";
      ctx.mcp.state.leases.get("T-11").expires_at = new Date(Date.now() + 3000).toISOString();
      if (failRefresh) {
        ctx.mcp.state.renewFailWith = { code: "unavailable", message: "temporary outage" };
        const failed = spawnWorker(ctx.env);
        assert.equal((await failed.exited).code, 1, failed.stderr);
        assert.equal(ctx.model.requests.length, 1);
        assert.equal(ctx.mcp.calls("open_pr").length, 0);
        assert.equal(ctx.mcp.calls("release_lease").length, 0);
        const saved = readState(ctx.dataDir).job;
        assert.equal(saved.run_id, ctx.mcp.state.runs[1].run_id);
        assert.equal(saved.lease.attempt, 2);
        assert.equal(saved.conversation_id, original.conversation_id);
        ctx.mcp.state.renewFailWith = null;
      }
    }

    const second = spawnWorker({ ...ctx.env, WORKER_ONCE: "1" });
    const secondExit = await second.exited;
    assert.equal(secondExit.code, 0, second.stderr);

    const claims = ctx.mcp.calls("claim_ticket");
    assert.equal(claims.length, lost ? 3 : 2);
    assert.equal(claims[1].args.ticket_id, "T-11");
    assert.equal(claims[1].args.durable_task_id, "default/T-11/attempt-1");
    if (lost) assert.deepEqual(claims[2].args, claims[1].args);
    assert.equal(claims.at(-1).error, null);

    const renews = ctx.mcp.calls("renew_lease");
    assert.ok(renews.length >= 1);
    assert.equal(renews[0].error.code, "lease_expired");
    if (lost) {
      const refresh = renews[1];
      assert.equal(refresh?.args.expected_attempt, 2);
      assert.equal(refresh.args.expected_run_id, ctx.mcp.state.runs[1].run_id);
      assert.equal(refresh.args.lease_seconds, 90);
      assert.equal(atInference.lease_expires_at, atInference.lease.expires_at);
      assert.ok(Date.parse(atInference.lease.expires_at) > refresh.at + 80000);
    }

    const ticket = ctx.mcp.state.tickets.get("T-11");
    assert.equal(ticket.status, "in_review");
    assert.equal(ticket.attempts, 2);
    assert.equal(ctx.mcp.state.prs.length, 1);
    assert.equal(ctx.mcp.state.prs[0].branch, "feat/T-11-attempt-1");
    assert.equal(counterLines(counterPath), 1);
    assert.equal(ctx.mcp.state.leases.size, 0);

    const runs = ctx.mcp.state.runs;
    assert.equal(runs.length, 2);
    assert.equal(runs[0].status, "abandoned");
    assert.equal(runs[1].status, "completed");
    assert.equal(runs[1].durable_task_id, "default/T-11/attempt-1");

    const logs = second.logs();
    if (!failRefresh) assert.ok(logs.some((entry) => /lease reacquired/.test(entry.msg ?? "")));
    const reopened = logs.find(entry => /durable conversation reopened/.test(entry.msg));
    assert.ok(reopened);
    assert.equal(reopened.conversation_id, original.conversation_id);
    assert.equal(readState(ctx.dataDir).job, null);
  } finally {
    await ctx.cleanup();
  }
}

if (process.env.WORKER_BIN) {
  test("recovery: lost reclaim response replays the persisted request on restart", () => recoverExpiredLease(true));
  test("recovery: failed replay renewal blocks inference until restart", () => recoverExpiredLease(true, true));

  test("recovery: invalid replay renewal blocks delivery and retains the new run", async () => {
    const ticket_id = "T-22";
    const ctx = await setup({ tickets: [makeTicket({ ticket_id })], handler: () => ({ text: "unexpected" }) });
    try {
      const state = ctx.mcp.state;
      const initial = state.callTool("claim_ticket", { ticket_id });
      state.leases.get(ticket_id).expires_at = new Date(Date.now() - 5000).toISOString();
      writeStaleState(ctx.dataDir, staleJob(ticket_id, {
        executor: "q", pr_id: null, run_id: initial.run.run_id, lease: initial.lease,
        delivery: { status: "failed", settled: { reason: "turn_limit" } },
      }));
      state.dropNextClaimResponse = true;
      const lost = spawnWorker(ctx.env);
      assert.equal((await lost.exited).code, 1, lost.stderr);
      assert.equal(state.runs.length, 2);
      state.leases.get(ticket_id).expires_at = new Date(Date.now() + 3000).toISOString();
      state.renewResponseHook = lease => ({ ...lease, attempt: 1 });
      const replay = spawnWorker(ctx.env);
      assert.equal((await replay.exited).code, 1, replay.stderr);
      assert.match(replay.stderr, /reconciliation required/);
      assert.equal(ctx.mcp.calls("release_lease").length, 0);
      assert.equal(ctx.mcp.calls("open_pr").length, 0);
      assert.equal(readState(ctx.dataDir).job.lease.attempt, 2);
      state.renewResponseHook = lease => ({ ...lease, expires_at: new Date(Date.now() + 1000).toISOString() });
      const short = spawnWorker(ctx.env);
      assert.equal((await short.exited).code, 1, short.stderr);
      assert.equal(ctx.mcp.calls("release_lease").length, 0);
      state.renewResponseHook = null;
      let atDelivery;
      state.releaseHook = () => { atDelivery = readState(ctx.dataDir).job; };
      const retry = spawnWorker(ctx.env);
      assert.equal((await retry.exited).code, 0, retry.stderr);
      assert.equal(atDelivery.run_id, state.runs[1].run_id);
      assert.equal(atDelivery.lease_expires_at, atDelivery.lease.expires_at);
      assert.equal(state.runs.length, 2);
      assert.equal(ctx.model.requests.length, 0);
      assert.equal(state.leases.size, 0);
    } finally {
      await ctx.cleanup();
    }
  });

  test("recovery: initial claim replay retains pending state if renewal fails", async () => {
    const ctx = await setup({ tickets: [makeTicket({ ticket_id: "T-23" })], handler: () => ({ text: "unexpected" }) });
    try {
      ctx.mcp.state.dropNextClaimResponse = true;
      const first = spawnWorker(ctx.env);
      assert.equal((await first.exited).code, 1, first.stderr);
      const saved = readState(ctx.dataDir);
      ctx.mcp.state.renewFailWith = { code: "unavailable", message: "outage" };
      const retry = spawnWorker({ ...ctx.env, WORKER_LEASE_SECONDS: "90" });
      assert.equal((await retry.exited).code, 1, retry.stderr);
      const claims = ctx.mcp.calls("claim_ticket");
      assert.deepEqual(claims[1].args, claims[0].args);
      assert.equal(ctx.mcp.calls("renew_lease")[0].args.expected_run_id, ctx.mcp.state.runs[0].run_id);
      assert.deepEqual(readState(ctx.dataDir), saved);
      assert.equal(ctx.model.requests.length, 0);
      assert.equal(ctx.mcp.calls("open_pr").length, 0);
    } finally {
      await ctx.cleanup();
    }
  });

  test("recovery: Q reclaim stops after an intervening claim and failed release", async () => {
    const ticket_id = "T-21";
    const ctx = await setup({ tickets: [makeTicket({ ticket_id })], handler: () => ({ text: "unexpected" }) });
    try {
      const state = ctx.mcp.state;
      const initial = state.callTool("claim_ticket", { ticket_id });
      state.callTool("release_lease", {
        ticket_id,
        final_status: "failed",
        expected_attempt: initial.lease.attempt,
        expected_run_id: initial.run.run_id,
      });
      const job = staleJob(ticket_id, { executor: "q", pr_id: null });
      writeStaleState(ctx.dataDir, job);
      let afterRelease;
      state.claimHook = () => {
        state.claimHook = null;
        const again = state.callTool("claim_ticket", { ticket_id });
        state.callTool("release_lease", {
          ticket_id,
          final_status: "failed",
          expected_attempt: again.lease.attempt,
          expected_run_id: again.run.run_id,
        });
        afterRelease = structuredClone(state.tickets.get(ticket_id));
      };
      const worker = spawnWorker(ctx.env);
      assert.equal((await worker.exited).code, 1, worker.stderr);
      assert.equal(state.leases.size, 0);
      assert.equal(state.runs.length, 2);
      assert.equal(afterRelease.status, "ready");
      assert.equal(afterRelease.attempts, 2);
      assert.deepEqual(state.tickets.get(ticket_id), afterRelease);
      assert.match(worker.stderr, /reconciliation required/);
      const [claim] = ctx.mcp.calls("claim_ticket");
      assert.equal(claim.args.expected_previous_attempt, 1);
      assert.equal(claim.error.code, "checkpoint_mismatch");
      const pending = readState(ctx.dataDir).job;
      assert.equal(pending.reclaim_intent.claim_key, claim.args.claim_key);
      for (const key of ["project_id", "agent_id", "worker_id", "ticket_id", "durable_task_id", "previous_run_id", "expected_previous_attempt"]) {
        const changed = structuredClone(pending);
        changed.reclaim_intent[key] = key === "expected_previous_attempt" ? 2 : "other";
        writeStaleState(ctx.dataDir, changed);
        const retry = spawnWorker(ctx.env);
        assert.equal((await retry.exited).code, 1, key);
        assert.match(retry.stderr, /reconciliation required/);
        assert.deepEqual(readState(ctx.dataDir).job, changed);
      }
      assert.equal(ctx.mcp.calls("claim_ticket").length, 1);
      assert.equal(ctx.mcp.calls("renew_lease").length, 1);
      assert.equal(ctx.mcp.calls("release_lease").length, 0);
      assert.equal(ctx.model.requests.length, 0);
    } finally {
      await ctx.cleanup();
    }
  });

  test("recovery: accepts whole-second server expiry with 30s lease and 29999ms interval", async () => {
    const ticket_id = "T-30";
    const ctx = await setup({ tickets: [makeTicket({ ticket_id })], handler: () => ({ text: "unexpected" }) });
    try {
      const state = ctx.mcp.state;
      const initial = state.callTool("claim_ticket", { ticket_id, lease_seconds: 30 });
      writeStaleState(ctx.dataDir, staleJob(ticket_id, {
        executor: "q", pr_id: null, run_id: initial.run.run_id, lease: initial.lease,
        delivery: { status: "failed", settled: { reason: "turn_limit" } },
      }));
      let renewalAt;
      let renewedExpiry;
      state.renewResponseHook = (lease) => {
        renewalAt = Date.now();
        renewedExpiry = new Date(Math.floor(Date.now() / 1000) * 1000 + 30_000)
          .toISOString().replace(/\.\d{3}Z$/, "Z");
        return { ...lease, expires_at: renewedExpiry };
      };
      await waitFor(() => {
        const fraction = Date.now() % 1000;
        return fraction >= 200 && fraction <= 400;
      }, { intervalMs: 10, label: "mid-second renewal" });
      let atRelease;
      state.releaseHook = () => { atRelease = readState(ctx.dataDir).job; };
      const worker = spawnWorker({
        ...ctx.env,
        WORKER_LEASE_SECONDS: "30",
        WORKER_RENEW_INTERVAL_MS: "29999",
        WORKER_ONCE: "1",
      });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      assert.ok(renewedExpiry && !renewedExpiry.includes("."));
      assert.ok(Date.parse(renewedExpiry) - renewalAt < 29999);
      assert.ok(Date.parse(renewedExpiry) - renewalAt > 25000);
      assert.equal(atRelease.lease_expires_at, renewedExpiry);
      assert.equal(atRelease.lease.expires_at, renewedExpiry);
      assert.equal(ctx.mcp.calls("renew_lease").length, 1);
      assert.equal(ctx.mcp.calls("release_lease").length, 1);
      assert.equal(state.leases.size, 0);
      assert.equal(readState(ctx.dataDir).job, null);
      assert.equal(ctx.model.requests.length, 0);
    } finally {
      await ctx.cleanup();
    }
  });

  test("recovery: rejects insufficient whole-second renewal with 30s lease and 29999ms interval", async () => {
    const ticket_id = "T-31";
    const ctx = await setup({ tickets: [makeTicket({ ticket_id })], handler: () => ({ text: "unexpected" }) });
    try {
      const state = ctx.mcp.state;
      const initial = state.callTool("claim_ticket", { ticket_id, lease_seconds: 30 });
      const job = staleJob(ticket_id, {
        executor: "q", pr_id: null, run_id: initial.run.run_id, lease: initial.lease,
        delivery: { status: "failed", settled: { reason: "turn_limit" } },
      });
      writeStaleState(ctx.dataDir, job);
      state.renewResponseHook = (lease) => ({
        ...lease,
        expires_at: new Date(Math.floor(Date.now() / 1000) * 1000 + 20_000)
          .toISOString().replace(/\.\d{3}Z$/, "Z"),
      });
      const worker = spawnWorker({
        ...ctx.env,
        WORKER_LEASE_SECONDS: "30",
        WORKER_RENEW_INTERVAL_MS: "29999",
        WORKER_ONCE: "1",
      });
      assert.equal((await worker.exited).code, 1, worker.stderr);
      assert.match(worker.stderr, /reconciliation required/);
      assert.equal(ctx.mcp.calls("renew_lease").length, 1);
      assert.equal(ctx.mcp.calls("release_lease").length, 0);
      assert.equal(state.leases.size, 1);
      assert.deepEqual(readState(ctx.dataDir).job, job);
      assert.equal(ctx.model.requests.length, 0);
    } finally {
      await ctx.cleanup();
    }
  });

  for (const [attempt, expired] of [[2, false], [1, false], [2, true]]) {
    test(`recovery: stale Q delivery stops before touching another run (attempt ${attempt}, expired ${expired})`, async () => {
      const ticket = makeTicket({ ticket_id: "T-20", status: "in_progress", attempts: attempt, assignee: "agent-1" });
      const ctx = await setup({ tickets: [ticket], handler: () => ({ text: "unexpected" }) });
      try {
        const job = staleJob(ticket.ticket_id, {
          executor: "q", pr_id: null, delivery: { status: "failed", settled: { reason: "turn_limit" } },
        });
        writeStaleState(ctx.dataDir, job);
        const lease = { ...job.lease, attempt,
          expires_at: new Date(Date.now() + (expired ? -5000 : 120000)).toISOString() };
        const run = { ...lease, role: "worker", run_id: "RUN-0002", status: "running" };
        ctx.mcp.state.leases.set(ticket.ticket_id, { ...lease });
        ctx.mcp.state.runs.push({ ...run });

        const worker = spawnWorker(ctx.env);
        const exit = await worker.exited;
        assert.deepEqual(ctx.mcp.state.leases.get(ticket.ticket_id), lease);
        assert.deepEqual(ctx.mcp.state.runs, [run]);
        assert.equal(exit.code, 1, worker.stderr);
        assert.match(worker.stderr, /reconciliation required/);
        assert.deepEqual(readState(ctx.dataDir).job, job);
        assert.equal(ctx.model.requests.length, 0);
        for (const name of ["claim_ticket", "open_pr", "release_lease"]) {
          assert.equal(ctx.mcp.calls(name).length, 0, name);
        }
        const [renew] = ctx.mcp.calls("renew_lease");
        assert.equal(renew.args.expected_attempt, 1);
        assert.equal(renew.args.expected_run_id, job.run_id);
      } finally {
        await ctx.cleanup();
      }
    });
  }
}

test("recovery: transferred lease stays intact and worker handles another ticket", async () => {
  const ctx = await setup({
    tickets: [
      makeTicket({ ticket_id: "T-18", status: "in_progress", assignee: "agent-2" }),
      makeTicket({ ticket_id: "T-19", status: "ready" }),
    ],
    handler() { return { text: "done" }; },
  });
  try {
    const job = staleJob("T-18");
    writeStaleState(ctx.dataDir, job);
    const other = { ...job.lease, worker_id: "worker-2", agent_id: "agent-2",
      expires_at: new Date(Date.now() + 120000).toISOString() };
    ctx.mcp.state.leases.set("T-18", { ...other });
    const first = spawnWorker(ctx.env);
    await first.exited;
    assert.equal(ctx.mcp.calls("renew_lease")[0].error.code, "forbidden");
    assert.equal(readState(ctx.dataDir).job, null);
    assert.equal(ctx.mcp.calls("release_lease").length, 0);
    const second = spawnWorker(ctx.env);
    assert.equal((await second.exited).code, 0, second.stderr);
    assert.equal(ctx.mcp.state.runs.at(-1).ticket_id, "T-19");
    assert.deepEqual(ctx.mcp.state.leases.get("T-18"), other);
  } finally {
    await ctx.cleanup();
  }
});

// The Rust supervisor persists delivery to repeat only finalization.
if (process.env.WORKER_BIN) test("recovery: release without lease preserves conversation while ticket is in_progress", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-17" })],
    handler() {
      return { toolCalls: [{ name: "write", arguments: { path: "loop.txt", content: "x" } }] };
    },
  });
  try {
    ctx.env.WORKER_MAX_TURNS = "1";
    ctx.mcp.state.releaseFailWith = { code: "not_found", message: "lease removed" };
    const first = spawnWorker(ctx.env);
    await first.exited;
    assert.equal(ctx.mcp.calls("release_lease")[0].error.code, "not_found");
    assert.equal(ctx.mcp.state.tickets.get("T-17").status, "in_progress");
    const job = readState(ctx.dataDir).job;
    assert.ok(job?.conversation_id);
    assert.ok(job.durable_task_id);
    assert.equal(job.delivery.status, "failed");
    ctx.mcp.state.leases.clear();
    const second = spawnWorker(ctx.env);
    assert.equal((await second.exited).code, 1, second.stderr);
    assert.equal(ctx.mcp.calls("claim_ticket").at(-1).args.durable_task_id, job.durable_task_id);
    const reclaimed = readState(ctx.dataDir).job;
    assert.equal(reclaimed.reclaim_intent, undefined);
    assert.equal(reclaimed.attempt, job.attempt);
    assert.equal(reclaimed.lease.attempt, 2);
    assert.notEqual(reclaimed.run_id, job.run_id);
    ctx.mcp.state.releaseFailWith = null;
    const third = spawnWorker(ctx.env);
    assert.equal((await third.exited).code, 0, third.stderr);
    for (const name of ["renew_lease", "release_lease"]) {
      const { args } = ctx.mcp.calls(name).at(-1);
      assert.equal(args.expected_attempt, 2);
      assert.equal(args.expected_run_id, reclaimed.run_id);
    }
    assert.equal(ctx.mcp.state.tickets.get("T-17").status, "ready");
    assert.equal(ctx.model.requests.length, 1);
    assert.equal(readState(ctx.dataDir).job, null);
  } finally {
    await ctx.cleanup();
  }
});

test("recovery: stale post-release state is closed idempotently", async () => {
  const ctx = await setup({
    tickets: [
      makeTicket({
        ticket_id: "T-12",
        status: "in_review",
        attempts: 1,
        assignee: "agent-1",
      }),
    ],
    handler() {
      return { text: "model should not be called" };
    },
  });
  try {
    writeStaleState(ctx.dataDir, staleJob("T-12"));
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);

    assert.equal(ctx.mcp.calls("claim_ticket").length, 0);
    assert.equal(ctx.mcp.calls("open_pr").length, 0);
    assert.equal(ctx.model.requests.length, 0);
    const releases = ctx.mcp.calls("release_lease");
    assert.equal(releases.length, 1);
    assert.equal(releases[0].args.final_status, "completed");
    assert.equal(releases[0].error.code, "not_found");
    assert.equal(ctx.mcp.state.tickets.get("T-12").status, "in_review");
    assert.equal(readState(ctx.dataDir).job, null);
  } finally {
    await ctx.cleanup();
  }
});

test("recovery: expired lease with PR already open treats ticket state as released and clears state", async () => {
  const ctx = await setup({
    tickets: [
      makeTicket({
        ticket_id: "T-13",
        status: "in_review",
        attempts: 1,
        assignee: "agent-1",
      }),
    ],
    handler() {
      return { text: "model should not be called" };
    },
  });
  try {
    const expired = new Date(Date.now() - 5000).toISOString();
    const lease = {
      project_id: "default",
      ticket_id: "T-13",
      worker_id: "worker-1",
      agent_id: "agent-1",
      attempt: 1,
      durable_task_id: "default/T-13/attempt-1",
      acquired_at: expired,
      renewed_at: expired,
      expires_at: expired,
    };
    ctx.mcp.state.leases.set("T-13", lease);
    ctx.mcp.state.runs.push({
      project_id: "default",
      run_id: "RUN-0001",
      ticket_id: "T-13",
      role: "worker",
      agent_id: "agent-1",
      worker_id: "worker-1",
      attempt: 1,
      durable_task_id: "default/T-13/attempt-1",
      status: "running",
      started_at: expired,
      updated_at: expired,
      finished_at: null,
    });
    writeStaleState(
      ctx.dataDir,
      staleJob("T-13", { lease, lease_expires_at: expired }),
    );
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);

    assert.equal(ctx.mcp.calls("claim_ticket").length, 0);
    assert.equal(ctx.mcp.calls("open_pr").length, 0);
    assert.equal(ctx.model.requests.length, 0);
    const releases = ctx.mcp.calls("release_lease");
    assert.equal(releases.length, 1);
    assert.equal(releases[0].args.expected_attempt, 1);
    assert.equal(releases[0].args.expected_run_id, "RUN-0001");
    assert.equal(releases[0].error.code, "lease_expired");
    assert.equal(ctx.mcp.state.leases.size, 1);
    assert.equal(ctx.mcp.state.runs[0].status, "running");
    assert.equal(ctx.mcp.state.tickets.get("T-13").status, "in_review");
    assert.equal(readState(ctx.dataDir).job, null);
  } finally {
    await ctx.cleanup();
  }
});

test("recovery: changes_requested ticket with old state does not perform undue re-claim", async () => {
  const ctx = await setup({
    tickets: [
      makeTicket({
        ticket_id: "T-14",
        status: "changes_requested",
        attempts: 1,
        assignee: "agent-1",
      }),
    ],
    handler() {
      return { text: "model should not be called" };
    },
  });
  try {
    writeStaleState(ctx.dataDir, staleJob("T-14"));
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);
    assert.equal(ctx.mcp.calls("claim_ticket").length, 0);
    assert.equal(ctx.mcp.calls("open_pr").length, 0);
    assert.equal(ctx.model.requests.length, 0);
    assert.equal(ctx.mcp.state.tickets.get("T-14").status, "changes_requested");
    assert.equal(readState(ctx.dataDir).job, null);
  } finally {
    await ctx.cleanup();
  }
});

test("recovery: SIGTERM exits with state preserved to resume later", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-15" })],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: "bash",
              arguments: {
                command: "echo tick >> counter.log; sleep 5",
                timeout: 20,
              },
            },
          ],
        };
      }
      return { text: "should not complete here" };
    },
  });
  try {
    const counterPath = path.join(ctx.checkoutDir, "counter.log");
    const worker = spawnWorker({ ...ctx.env, WORKER_ONCE: "0" });
    await waitFor(() => counterLines(counterPath) >= 1, {
      label: "bash effect before SIGTERM",
    });
    worker.kill("SIGTERM");
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);
    assert.equal(ctx.mcp.calls("open_pr").length, 0);
    assert.equal(ctx.mcp.calls("release_lease").length, 0);
    const state = readState(ctx.dataDir);
    assert.equal(state.job.ticket_id, "T-15");
    assert.ok(state.job.conversation_id !== null);
    assert.equal(ctx.mcp.state.tickets.get("T-15").status, "in_progress");
  } finally {
    await ctx.cleanup();
  }
});
