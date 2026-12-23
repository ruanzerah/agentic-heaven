import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import {
  makeTempDir, makeTicket, spawnWorker, startMcpServer, startModelServer, workerEnv,
} from "./helpers.js";

// The native supervisor persists delivery before opening the automatic PR.
const commitHead = "a".repeat(40);
const known = "PR-0001";
const explicitHead = "c".repeat(40);
for (const [scenario, options] of [
  ["reuse matching PR", { accept: true }],
  ["reuse known PR alongside unrelated work", { accept: true, id: known, unrelated: true }],
  ["stop on different SHA", { pr: { head_sha: "b".repeat(40) } }],
  ["stop on different author", { pr: { author_agent_id: "agent-2" } }],
  ["stop on different ticket", { pr: { ticket_id: "T-42" } }],
  ["stop on different branch", { pr: { branch: "feat/T-41-attempt-2" } }],
  ["stop on different known ID", { id: "PR-0002" }],
  ["reject different SHA even with known ID", { id: known, pr: { head_sha: explicitHead } }],
  ["reuse explicit receipt despite later commit", {
    accept: true, id: known, explicitHead, pr: { head_sha: explicitHead },
  }],
  ["reject replaced explicit head even if final commit matches", { id: known, explicitHead }],
  ["stop on empty ID", { pr: { pr_id: " " } }],
  ["do not replace missing known PR", { id: known, absent: true }],
  ["do not publish without commitHead", { head: undefined, absent: true }],
  ["do not publish the null object ID", { head: "0".repeat(40), absent: true }],
  ["do not publish a non-hex head", { head: "z".repeat(40), absent: true }],
  ["reject matching invalid heads", { head: "pending", pr: { head_sha: "pending" } }],
  ["stop on ambiguous candidates", { duplicate: true }],
  ["recheck after conflict", { conflict: true, accept: true }],
  ["stop on unresolved conflict", { conflict: true, absent: true }],
  ["reject changed author after conflict", { conflict: true, pr: { author_agent_id: "agent-2" } }],
  ["recheck after in_review race", { invalidState: true, accept: true }],
  ["stop on divergent SHA after in_review race", {
    invalidState: true, pr: { head_sha: "b".repeat(40) },
  }],
  ["stop on divergent author after in_review race", {
    invalidState: true, pr: { author_agent_id: "agent-2" },
  }],
  ["stop when in_review race leaves no matching PR", { invalidState: true, absent: true }],
  ["reject unexpected SHA returned by open_pr", { absent: true, publish: true }],
]) {
  if (!process.env.WORKER_BIN) continue;
  test(`Q automatic delivery recovery: ${scenario}`, async (t) => {
    const tmp = makeTempDir("q-delivery-");
    t.after(() => fs.rmSync(tmp, { recursive: true, force: true }));
    const dataDir = path.join(tmp, "data");
    const workspaceRoot = path.join(tmp, "workspace");
    const ticket_id = "T-41";
    const mcp = await startMcpServer({ workspaceRoot, tickets: [makeTicket({ ticket_id })] });
    t.after(() => mcp.close());
    const model = await startModelServer({ handler: () => ({ text: "Unexpected inference" }) });
    t.after(() => model.close());
    const env = workerEnv({ dataDir, workspaceRoot, mcpUrl: mcp.url, modelUrl: model.url });
    const { ticket, lease, run } = mcp.state.callTool("claim_ticket", { ticket_id });
    const job = {
      ...lease, lease, ticket, run_id: run.run_id, executor: "q",
      branch: `feat/${ticket_id}-attempt-1`, pr_id: options.id ?? null, conversation_id: 2,
      delivery: { status: "done", answer: "Ready", commitHead },
    };
    if ("head" in options) {
      if (options.head === undefined) delete job.delivery.commitHead;
      else job.delivery.commitHead = options.head;
    }
    if (options.explicitHead) job.q_opened_head = options.explicitHead;
    fs.mkdirSync(dataDir, { recursive: true });
    const file = path.join(dataDir, "state.json");
    fs.writeFileSync(file, JSON.stringify({ version: 1, job, pending_claim: null }), { mode: 0o600 });

    // Model the server state after PR creation but before the worker got the reply.
    const pr = {
      project_id: job.project_id, ticket_id, branch: job.branch, status: "open",
      pr_id: known, head_sha: commitHead, author_agent_id: job.agent_id, ...options.pr,
    };
    if (options.conflict && options.absent) {
      mcp.state.openPrFailWith = { code: "conflict", message: "Branch conflict" };
    } else if (options.conflict) {
      mcp.state.openPrHook = () => mcp.state.prs.push(pr);
    } else if (options.invalidState) {
      // Another process opens the PR first: open_pr rejects the ticket state
      // before it checks for an existing PR on the branch.
      mcp.state.openPrHook = () => {
        mcp.state.tickets.get(ticket_id).status = "in_review";
        if (!options.absent) mcp.state.prs.push(pr);
      };
    } else if (!options.absent) {
      mcp.state.tickets.get(ticket_id).status = "in_review";
      mcp.state.prs.push(pr);
    }
    if (options.publish) {
      // Let open_pr create the synthetic PR with an unresolvable head so the
      // worker must reject the unexpected SHA returned in the reply.
      mcp.state.skipLocalHeadCheck = true;
    }
    if (options.duplicate) mcp.state.prs.push({ ...pr, pr_id: "PR-0002" });
    if (options.unrelated) {
      mcp.state.prs.unshift({ ...pr, ticket_id: "T-42", branch: "other", pr_id: "PR-0003" });
    }
    const worker = spawnWorker(env);
    const { code, signal } = await worker.exited;
    const saved = JSON.parse(fs.readFileSync(file, "utf8")).job;
    const releases = mcp.calls("release_lease").map(({ args }) => args.final_status);
    const outcome = {
      code, signal, releases, run: mcp.state.runs[0].status,
      leased: mcp.state.leases.has(ticket_id), jobSaved: saved !== null,
    };
    const recheck = options.conflict || options.invalidState;
    const expectedLists = "head" in options ? 0 : recheck ? 2 : 1;
    assert.equal(mcp.calls("list_prs").length, expectedLists, worker.stderr);
    assert.equal(model.requests.length, 0);
    assert.equal(mcp.calls("open_pr").length, recheck || options.publish ? 1 : 0);
    if (options.publish) assert.equal(mcp.state.prs[0].head_sha, "unknown");
    if (!options.accept) {
      assert.deepEqual(outcome, {
        code: 1, signal: null, releases: [], run: "running", leased: true, jobSaved: true,
      });
      assert.match(worker.stderr, /reconciliation required/i);
      assert.equal(saved.run_id, run.run_id);
      assert.equal(saved.attempt, job.attempt);
      assert.deepEqual(saved.delivery, job.delivery);
      assert.equal(saved.pr_id, job.pr_id);
    } else {
      assert.deepEqual(outcome, {
        code: 0, signal: null, releases: ["completed"], run: "completed", leased: false, jobSaved: false,
      });
      assert.match(mcp.calls("release_lease")[0].args.note, /pr=PR-0001\b/);
    }
  });
}
