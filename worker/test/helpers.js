import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { execFileSync, spawn } from "node:child_process";
import { isDeepStrictEqual } from "node:util";

export const WORKER_ROOT = path.resolve(import.meta.dirname, "..");
export const TMP_ROOT = "/tmp/opencode";

export function makeTempDir(prefix = "worker-test-") {
  fs.mkdirSync(TMP_ROOT, { recursive: true });
  return fs.mkdtempSync(path.join(TMP_ROOT, prefix));
}

export function git(args, { cwd, env } = {}) {
  if (cwd && process.getuid() === 0) args = ["-c", `safe.directory=${cwd}`, ...args];
  return execFileSync("git", args, {
    cwd,
    env: {
      ...process.env,
      GIT_TERMINAL_PROMPT: "0",
      GIT_CONFIG_NOSYSTEM: "1",
      ...env,
    },
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  }).trim();
}

export function createSourceRepo(dir) {
  fs.mkdirSync(dir, { recursive: true });
  git(["init"], { cwd: dir });
  git(["symbolic-ref", "HEAD", "refs/heads/main"], { cwd: dir });
  fs.writeFileSync(path.join(dir, "README.md"), "# Test repo\n", "utf8");
  fs.writeFileSync(path.join(dir, "AGENTS.md"), "# Instructions\n", "utf8");
  git(["add", "-A"], { cwd: dir });
  git(
    [
      "-c",
      "user.name=Test",
      "-c",
      "user.email=test@example.com",
      "commit",
      "-m",
      "initial state",
    ],
    { cwd: dir },
  );
  return dir;
}

export function readJsonLines(text) {
  const entries = [];
  for (const line of String(text ?? "").split("\n")) {
    const trimmed = line.trim();
    if (!trimmed.startsWith("{")) continue;
    try {
      entries.push(JSON.parse(trimmed));
    } catch {
      // non-JSON line (e.g. runtime warning)
    }
  }
  return entries;
}

export async function waitFor(predicate, {
  timeoutMs = 20_000,
  intervalMs = 40,
  label = "condition",
} = {}) {
  const start = Date.now();
  while (true) {
    let value;
    try {
      value = await predicate();
    } catch {
      value = false;
    }
    if (value) return value;
    if (Date.now() - start > timeoutMs) {
      throw new Error(`timeout waiting for ${label}`);
    }
    await new Promise((resolve) => setTimeout(resolve, intervalMs));
  }
}

function isoNow() {
  return new Date().toISOString();
}

function clone(value) {
  return JSON.parse(JSON.stringify(value));
}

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

class MockToolFailure extends Error {
  constructor(code, message) {
    super(message);
    this.code = code;
  }
}

export function makeTicket(overrides = {}) {
  const now = isoNow();
  return {
    project_id: "default",
    ticket_id: "T-1",
    title: "Implement hello world",
    description: "Create hello.txt with a greeting.",
    type: "feature",
    priority: "medium",
    difficulty: "normal",
    status: "ready",
    target_files: [],
    contracts: {},
    acceptance_criteria: [],
    depends_on: [],
    attempts: 0,
    assignee: null,
    created_at: now,
    updated_at: now,
    ...overrides,
  };
}

/**
 * Mock MCP server with the essential semantics of the Rust orchestrator:
 * claim/renew/release, open_pr, list_prs, get_tickets, list_projects, post_chat.
 */
export async function startMcpServer(options = {}) {
  const opts = {
    token: "wrk_test",
    projectId: "default",
    workerId: "worker-1",
    agentId: "agent-1",
    repoPath: "",
    workspaceRoot: "",
    sharedRoot: options.sharedRoot ?? options.workspaceRoot,
    tickets: [],
    modelDecision: () => ({
      decision_id: "DEC-1",
      role: "worker",
      stage: "implement",
      model_alias: "worker-fast",
      effort: "high",
      rationale: "test",
    }),
    ...options,
  };

  const state = {
    projectId: opts.projectId,
    repoPath: opts.repoPath,
    tickets: new Map(),
    leases: new Map(),
    runs: [],
    prs: [],
    chats: [],
    calls: [],
    runSeq: 0,
    prSeq: 0,
    chatSeq: 0,
    renewFailWith: null,
    openPrFailWith: null,
    releaseFailWith: null,
    claimFailWith: null,
    renewHook: null,
    openPrHook: null,
    skipLocalHeadCheck: false,
    releaseHook: null,
    postChatHook: null,
    mutationRequests: new Map(),
    dropNextReleaseResponse: false,
    claimRequests: new Map(),
    dropNextClaimResponse: false,
    ciStatus: null,
    ciResponses: [],
    dropNextWaitCiResponse: false,
  };
  for (const ticket of opts.tickets) {
    state.tickets.set(ticket.ticket_id, clone(ticket));
  }

  function nextRunId() {
    state.runSeq += 1;
    return `RUN-${String(state.runSeq).padStart(4, "0")}`;
  }

  // Mimics the orchestrator: resolves the branch by importing the bundle exported
  // by the worker in incoming/<project>/<encoded>.bundle; never reads git from inside
  // the agent-writable worktree.
  function resolveHead(branch) {
    const bundleRoot = opts.sharedRoot || opts.workspaceRoot;
    if (!bundleRoot) return "unknown";
    let bundle;
    try {
      let component = "";
      for (const byte of Buffer.from(branch, "utf8")) {
        const ch = String.fromCharCode(byte);
        if (/[A-Za-z0-9._-]/.test(ch)) component += ch;
        else component += `%${byte.toString(16).toUpperCase().padStart(2, "0")}`;
      }
      bundle = path.join(
        bundleRoot,
        "incoming",
        state.projectId,
        `${component}.bundle`,
      );
    } catch {
      return "unknown";
    }
    let stat;
    try {
      stat = fs.lstatSync(bundle);
    } catch {
      return "unknown";
    }
    if (stat.isSymbolicLink() || !stat.isFile()) return "unknown";
    if (stat.size <= 0 || stat.size > 512 * 1024 * 1024) return "unknown";
    try {
      const out = git(["bundle", "list-heads", bundle], { cwd: bundleRoot });
      for (const line of out.split("\n")) {
        const [sha, ref] = line.trim().split(/\s+/);
        if (ref === `refs/heads/${branch}` && /^[0-9a-f]{40}$/.test(sha)) return sha;
        if (ref === `refs/heads/${branch}` && /^[0-9a-f]{64}$/.test(sha)) return sha;
      }
    } catch {
      // invalid/missing bundle
    }
    return "unknown";
  }

  function cleanupExpiredLeases() {
    const now = isoNow();
    for (const [ticketId, lease] of [...state.leases.entries()]) {
      if (lease.expires_at <= now) {
        for (const run of state.runs) {
          if (
            run.project_id === state.projectId &&
            run.ticket_id === ticketId &&
            run.durable_task_id === lease.durable_task_id &&
            run.status === "running"
          ) {
            run.status = "abandoned";
            run.updated_at = now;
            run.finished_at = now;
          }
        }
        state.leases.delete(ticketId);
        for (const [key, request] of [...state.claimRequests.entries()]) {
          if (request.ticketId === ticketId) state.claimRequests.delete(key);
        }
      }
    }
  }

  function claimTicket(args) {
    state.claimHook?.(args);
    if (state.claimFailWith) {
      throw new MockToolFailure(state.claimFailWith.code, state.claimFailWith.message);
    }
    const claimKey =
      typeof args.claim_key === "string" && args.claim_key !== "" ? args.claim_key : undefined;
    if (claimKey) {
      const saved = state.claimRequests.get(claimKey);
      if (saved) {
        if (!isDeepStrictEqual(args, saved.args)) {
          throw new MockToolFailure("checkpoint_mismatch", "claim arguments changed");
        }
        const lease = state.leases.get(saved.ticketId);
        const run = state.runs.find((item) => item.run_id === saved.runId);
        if (
          lease &&
          lease.expires_at > isoNow() &&
          lease.worker_id === opts.workerId &&
          lease.agent_id === opts.agentId &&
          run &&
          run.attempt === lease.attempt &&
          run.status === "running"
        ) {
          return {
            ticket: clone(state.tickets.get(saved.ticketId)),
            lease: clone(lease),
            run: clone(run),
            model_decision: clone(saved.decision),
          };
        }
      }
    }
    if (args.expected_previous_attempt !== undefined &&
        (!Number.isInteger(args.expected_previous_attempt) || !args.ticket_id ||
         state.tickets.get(args.ticket_id)?.attempts !== args.expected_previous_attempt)) {
      throw new MockToolFailure("checkpoint_mismatch", "previous attempt changed");
    }
    cleanupExpiredLeases();
    const leaseSeconds = Number(args.lease_seconds ?? 300);
    const requested = typeof args.ticket_id === "string" && args.ticket_id !== ""
      ? args.ticket_id
      : undefined;
    const explicitDurable =
      typeof args.durable_task_id === "string" && args.durable_task_id !== ""
        ? args.durable_task_id
        : undefined;
    let selected;
    if (requested) {
      selected = state.tickets.get(requested);
      if (!selected) throw new MockToolFailure("not_found", `ticket ${requested} does not exist`);
      if (!["ready", "in_progress", "changes_requested"].includes(selected.status)) {
        throw new MockToolFailure(
          "invalid_state",
          `ticket ${requested} cannot be claimed in state ${selected.status}`,
        );
      }
      if (state.leases.has(requested)) {
        throw new MockToolFailure("lease_active", `ticket ${requested} already has an active lease`);
      }
    } else {
      selected = [...state.tickets.values()]
        .filter((ticket) => ["ready", "in_progress"].includes(ticket.status))
        .filter((ticket) => !state.leases.has(ticket.ticket_id))
        .sort((a, b) => a.ticket_id.localeCompare(b.ticket_id))[0];
      if (!selected) throw new MockToolFailure("no_ready_ticket", "no eligible ticket");
    }
    const ticketId = selected.ticket_id;
    const attempt = selected.attempts + 1;
    const durableTaskId = explicitDurable ?? `${state.projectId}/${ticketId}/attempt-${attempt}`;
    const now = isoNow();
    const expiresAt = new Date(Date.now() + leaseSeconds * 1000).toISOString();
    for (const run of state.runs) {
      if (
        run.project_id === state.projectId &&
        run.ticket_id === ticketId &&
        run.status === "running"
      ) {
        run.status = "abandoned";
        run.updated_at = now;
        run.finished_at = now;
      }
    }
    const lease = {
      project_id: state.projectId,
      ticket_id: ticketId,
      worker_id: opts.workerId,
      agent_id: opts.agentId,
      attempt,
      durable_task_id: durableTaskId,
      acquired_at: now,
      renewed_at: now,
      expires_at: expiresAt,
    };
    state.leases.set(ticketId, lease);
    const run = {
      project_id: state.projectId,
      run_id: nextRunId(),
      ticket_id: ticketId,
      role: "worker",
      agent_id: opts.agentId,
      worker_id: opts.workerId,
      attempt,
      durable_task_id: durableTaskId,
      status: "running",
      started_at: now,
      updated_at: now,
      finished_at: null,
    };
    state.runs.push(run);
    selected.status = "in_progress";
    selected.assignee = opts.agentId;
    selected.attempts = attempt;
    selected.updated_at = now;
    const decision = opts.modelDecision({ ticket: clone(selected), attempt });
    if (claimKey) {
      state.claimRequests.set(claimKey, {
        args: clone(args),
        workerId: opts.workerId,
        agentId: opts.agentId,
        ticketId,
        runId: run.run_id,
        decision: clone(decision),
      });
    }
    return {
      ticket: clone(selected),
      lease: clone(lease),
      run: clone(run),
      model_decision: clone(decision),
      effective_profile: opts.effectiveProfile ?? null,
    };
  }

  function checkAttempt(args, lease) {
    const run = state.runs.find(item => item.ticket_id === args.ticket_id &&
      item.status === "running" && item.attempt === lease?.attempt &&
      item.durable_task_id === lease.durable_task_id);
    if (args.expected_attempt !== undefined && args.expected_attempt !== lease?.attempt) {
      throw new MockToolFailure("checkpoint_mismatch", "attempt mismatch");
    }
    if (args.expected_run_id !== undefined && args.expected_run_id !== run?.run_id) {
      throw new MockToolFailure("lease_expired", "lease run inactive");
    }
    return run;
  }

  function requireLeaseFences(args, lease) {
    if (!Number.isInteger(args.expected_attempt) || args.expected_attempt !== lease?.attempt) {
      throw new MockToolFailure("checkpoint_mismatch", "attempt mismatch");
    }
    const run = state.runs.find(item => item.ticket_id === args.ticket_id &&
      item.status === "running" && item.attempt === lease.attempt &&
      item.durable_task_id === lease.durable_task_id);
    if (typeof args.expected_run_id !== "string" || !args.expected_run_id ||
        args.expected_run_id !== run?.run_id) {
      throw new MockToolFailure("lease_expired", "lease run inactive");
    }
    return run;
  }

  function renewLease(args) {
    if (opts.workspaceRoot === "throw-transport") {
      // reserved test hook
    }
    if (state.renewFailWith) {
      throw new MockToolFailure(state.renewFailWith.code, state.renewFailWith.message);
    }
    if (state.renewHook) {
      const outcome = state.renewHook(args);
      if (outcome?.toolError) {
        throw new MockToolFailure(outcome.toolError.code, outcome.toolError.message);
      }
    }
    const lease = state.leases.get(args.ticket_id);
    if (!lease) throw new MockToolFailure("not_found", `lease missing for ${args.ticket_id}`);
    if (lease.worker_id !== opts.workerId || lease.agent_id !== opts.agentId) {
      throw new MockToolFailure("forbidden", "lease belongs to another worker/agent");
    }
    const now = isoNow();
    if (lease.expires_at <= now) {
      throw new MockToolFailure("lease_expired", "lease expired; claim again");
    }
    requireLeaseFences(args, lease);
    const leaseSeconds = Number(args.lease_seconds ?? 300);
    lease.renewed_at = now;
    lease.expires_at = new Date(Date.now() + leaseSeconds * 1000).toISOString();
    for (const run of state.runs) {
      if (
        run.project_id === state.projectId &&
        run.ticket_id === args.ticket_id &&
        run.durable_task_id === lease.durable_task_id &&
        run.status === "running"
      ) {
        run.updated_at = now;
      }
    }
    return state.renewResponseHook?.(clone(lease)) ?? clone(lease);
  }

  function releaseLease(args) {
    state.releaseHook?.(args);
    if (state.releaseFailWith) {
      throw new MockToolFailure(state.releaseFailWith.code, state.releaseFailWith.message);
    }
    const lease = state.leases.get(args.ticket_id);
    if (!lease) throw new MockToolFailure("not_found", `lease missing for ${args.ticket_id}`);
    if (lease.worker_id !== opts.workerId || lease.agent_id !== opts.agentId) {
      throw new MockToolFailure("forbidden", "lease belongs to another worker/agent");
    }
    const run = requireLeaseFences(args, lease);
    if (lease.expires_at <= isoNow()) {
      throw new MockToolFailure("lease_expired", "lease run inactive");
    }
    const finalStatus = args.final_status ?? "completed";
    const now = isoNow();
    const ticket = state.tickets.get(args.ticket_id);
    if (finalStatus === "failed" && ticket && ticket.status === "in_progress") {
      ticket.status = "ready";
      ticket.assignee = null;
      ticket.updated_at = now;
    }
    let updatedRuns = 0;
    for (const run of state.runs) {
      if (
        run.project_id === state.projectId &&
        run.ticket_id === args.ticket_id &&
        run.durable_task_id === lease.durable_task_id &&
        run.status === "running"
      ) {
        run.status = finalStatus;
        run.updated_at = now;
        run.finished_at = now;
        updatedRuns += 1;
      }
    }
    state.leases.delete(args.ticket_id);
    for (const [key, request] of [...state.claimRequests.entries()]) {
      if (request.ticketId === args.ticket_id) state.claimRequests.delete(key);
    }
    return {
      project_id: state.projectId,
      ticket_id: args.ticket_id,
      released: true,
      run_id: run?.run_id,
      attempt: lease.attempt,
      final_status: finalStatus,
      ticket_status: ticket?.status ?? null,
      runs_updated: updatedRuns,
    };
  }

  function openPr(args) {
    state.openPrHook?.(args);
    if (state.openPrFailWith) {
      throw new MockToolFailure(state.openPrFailWith.code, state.openPrFailWith.message);
    }
    if (
      !Number.isInteger(args.expected_attempt) ||
      typeof args.expected_run_id !== "string" ||
      args.expected_run_id === ""
    ) {
      throw new MockToolFailure(
        "checkpoint_mismatch",
        "open_pr requires expected_attempt and expected_run_id",
      );
    }
    const ticket = state.tickets.get(args.ticket_id);
    if (!ticket) throw new MockToolFailure("not_found", `ticket ${args.ticket_id} does not exist`);
    if (!["in_progress", "changes_requested"].includes(ticket.status)) {
      throw new MockToolFailure(
        "invalid_state",
        `ticket ${args.ticket_id} cannot open PR in state ${ticket.status}`,
      );
    }
    checkAttempt(args, state.leases.get(args.ticket_id));
    const existing = state.prs.find(
      (pr) =>
        pr.project_id === state.projectId &&
        pr.branch === args.branch &&
        pr.status === "open",
    );
    if (existing) throw new MockToolFailure("conflict", "an open PR already exists for the branch");
    const head = resolveHead(args.branch);
    if (
      !state.skipLocalHeadCheck &&
      args.expected_local_head !== undefined &&
      args.expected_local_head !== head
    ) {
      throw new MockToolFailure("checkpoint_mismatch", "local checkpoint diverged");
    }
    const now = isoNow();
    state.prSeq += 1;
    const pr = {
      project_id: state.projectId,
      pr_id: `PR-${String(state.prSeq).padStart(4, "0")}`,
      ticket_id: args.ticket_id,
      branch: args.branch,
      title: args.title,
      description: args.description,
      head_sha: head,
      author_agent_id: opts.agentId,
      status: "open",
      github_pr_url: null,
      github_pr_number: null,
      created_at: now,
      updated_at: now,
    };
    state.prs.push(pr);
    ticket.status = "in_review";
    ticket.updated_at = now;
    return clone(pr);
  }

  function listPrs(args) {
    if (state.listPrsFailWith) throw new MockToolFailure("internal_error", "query unavailable");
    return state.prs
      .filter((pr) => pr.project_id === state.projectId)
      .filter((pr) => !args.status || pr.status === args.status)
      .map(clone);
  }

  function getTickets(args) {
    const filter = args.filter ?? {};
    return [...state.tickets.values()]
      .filter((ticket) => ticket.project_id === state.projectId)
      .filter((ticket) => !filter.status || ticket.status === filter.status)
      .filter((ticket) => !filter.assignee || ticket.assignee === filter.assignee)
      .filter((ticket) => !filter.id || ticket.ticket_id === filter.id)
      .sort((a, b) => a.ticket_id.localeCompare(b.ticket_id))
      .map(clone);
  }

  function postChat(args) {
    if (args.sender !== opts.agentId) {
      throw new MockToolFailure("forbidden", "invalid run sender");
    }
    if (typeof args.expected_run_id !== "string" || !args.expected_run_id) {
      throw new MockToolFailure("lease_expired", "chat run inactive");
    }
    const now = isoNow();
    const run = state.runs.find(
      (item) =>
        item.project_id === state.projectId &&
        item.run_id === args.expected_run_id &&
        item.status === "running",
    );
    const lease = run ? state.leases.get(run.ticket_id) : undefined;
    if (
      !run ||
      !lease ||
      lease.worker_id !== opts.workerId ||
      lease.agent_id !== opts.agentId ||
      lease.durable_task_id !== run.durable_task_id ||
      lease.attempt !== run.attempt ||
      lease.expires_at <= now
    ) {
      throw new MockToolFailure("lease_expired", "chat run inactive");
    }
    state.chatSeq += 1;
    const message = {
      project_id: state.projectId,
      message_id: `MSG-${String(state.chatSeq).padStart(4, "0")}`,
      sender: args.sender,
      message: args.message,
      created_at: isoNow(),
    };
    state.chats.push(message);
    state.postChatHook?.(args, clone(message));
    return message;
  }

  function callTool(name, args = {}) {
    if (!args.request_id || !["release_lease", "post_chat"].includes(name)) {
      return dispatch(name, args);
    }
    const saved = state.mutationRequests.get(args.request_id);
    if (saved) {
      if (saved.name !== name || !isDeepStrictEqual(saved.args, args)) {
        throw new MockToolFailure("conflict", "request_id reused with different arguments");
      }
      return clone(saved.result);
    }
    const result = dispatch(name, args);
    state.mutationRequests.set(args.request_id, clone({ name, args, result }));
    return result;
  }

  function dispatch(name, args) {
    switch (name) {
      case "list_projects":
        return [
          {
            project_id: state.projectId,
            name: state.projectId,
            repo_path: state.repoPath,
            ticket_ready_mode: "auto",
            human_approval_required: true,
            model_policy: {},
            github_repo: "",
            effective_profile: opts.effectiveProfile ?? null,
          },
        ];
      case "claim_ticket":
        return claimTicket(args);
      case "renew_lease":
        return renewLease(args);
      case "release_lease":
        return releaseLease(args);
      case "open_pr":
        return openPr(args);
      case "list_prs":
        return listPrs(args);
      case "wait_for_ci": {
        const pr = state.prs.find(p => p.pr_id === args.pr_id);
        if (!pr) throw new MockToolFailure("not_found", "PR not found");
        const next = state.ciResponses.length > 0 ? state.ciResponses.shift() : null;
        return { project_id: state.projectId, pr_id: pr.pr_id, head_sha: pr.head_sha,
          status: state.ciStatus ?? "pending", ...(next ?? {}) };
      }
      case "get_tickets":
        return getTickets(args);
      case "post_chat":
        return postChat(args);
      default:
        throw new MockToolFailure("unknown_tool", `tool not supported in mock: ${name}`);
    }
  }
  state.callTool = callTool;

  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", (chunk) => chunks.push(chunk));
    req.on("end", () => {
      const raw = Buffer.concat(chunks).toString("utf8");
      let payload;
      try {
        payload = JSON.parse(raw || "{}");
      } catch {
        res.writeHead(400, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: "invalid json" }));
        return;
      }
      const auth = req.headers.authorization ?? "";
      if (auth !== `Bearer ${opts.token}`) {
        if (payload.id === undefined) {
          res.writeHead(202);
          res.end();
          return;
        }
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            jsonrpc: "2.0",
            id: payload.id,
            error: { code: -32001, message: "invalid token" },
          }),
        );
        return;
      }
      if (payload.id === undefined) {
        res.writeHead(202);
        res.end();
        return;
      }
      if (payload.method === "initialize") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            jsonrpc: "2.0",
            id: payload.id,
            result: {
              protocolVersion: "2025-03-26",
              capabilities: { tools: {} },
              serverInfo: { name: "mock-orchestrator", version: "0.1.0" },
            },
          }),
        );
        return;
      }
      if (payload.method !== "tools/call") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            jsonrpc: "2.0",
            id: payload.id,
            error: { code: -32601, message: `unknown method: ${payload.method}` },
          }),
        );
        return;
      }
      const name = payload.params?.name;
      const args = payload.params?.arguments ?? {};
      const call = { name, args: clone(args), at: Date.now() };
      state.calls.push(call);
      try {
        const value = callTool(name, args);
        if ((name === "claim_ticket" && state.dropNextClaimResponse) ||
            (name === "release_lease" && state.dropNextReleaseResponse) ||
            (name === "wait_for_ci" && state.dropNextWaitCiResponse)) {
          if (name === "claim_ticket") state.dropNextClaimResponse = false;
          else if (name === "release_lease") state.dropNextReleaseResponse = false;
          else state.dropNextWaitCiResponse = false;
          call.error = { code: "dropped_response", message: "response dropped in test" };
          res.destroy();
          return;
        }
        call.error = null;
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            jsonrpc: "2.0",
            id: payload.id,
            result: toolOk(value),
          }),
        );
      } catch (error) {
        const code = error instanceof MockToolFailure ? error.code : "internal_error";
        const message = error?.message ?? String(error);
        call.error = { code, message };
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            jsonrpc: "2.0",
            id: payload.id,
            result: toolError(code, message),
          }),
        );
      }
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = server.address().port;
  return {
    url: `http://127.0.0.1:${port}/mcp`,
    state,
    opts,
    calls(name) {
      return name ? state.calls.filter((call) => call.name === name) : state.calls;
    },
    close() {
      return new Promise((resolve) => server.close(resolve));
    },
  };
}

function writeSse(res, chunks) {
  if (res.destroyed || res.writableEnded) return;
  res.writeHead(200, {
    "content-type": "text/event-stream",
    "cache-control": "no-cache",
    connection: "close",
  });
  for (const chunk of chunks) {
    res.write(`data: ${JSON.stringify(chunk)}\n\n`);
  }
  res.write("data: [DONE]\n\n");
  res.end();
}

/**
 * OpenAI-compatible streaming model server. `handler(body, requestIndex)`
 * returns `{ text }`, `{ toolCalls: [{ name, arguments }] }`, `{ delayMs, ... }`
 * or `{ httpError: { status, body } }`.
 */
export async function startModelServer({ handler }) {
  const requests = [];
  let seq = 0;
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", (chunk) => chunks.push(chunk));
    req.on("end", async () => {
      if (req.url === "/v1/models") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            object: "list",
            data: [{ id: "worker-fast", object: "model" }],
          }),
        );
        return;
      }
      if (req.url !== "/v1/chat/completions" || req.method !== "POST") {
        res.writeHead(404, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: "not found" }));
        return;
      }
      let body;
      try {
        body = JSON.parse(Buffer.concat(chunks).toString("utf8") || "{}");
      } catch {
        res.writeHead(400, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: "invalid json" }));
        return;
      }
      seq += 1;
      const requestIndex = seq;
      requests.push({ index: requestIndex, body, at: Date.now(), auth: req.headers.authorization });
      let spec;
      try {
        spec = await handler(body, requestIndex);
      } catch (error) {
        res.writeHead(500, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: error?.message ?? String(error) }));
        return;
      }
      if (spec?.delayMs) {
        await new Promise((resolve) => setTimeout(resolve, spec.delayMs));
      }
      if (res.destroyed || res.writableEnded) return;
      if (spec?.httpError) {
        res.writeHead(spec.httpError.status ?? 500, {
          "content-type": "application/json",
        });
        res.end(JSON.stringify(spec.httpError.body ?? { error: "simulated failure" }));
        return;
      }
      const base = {
        id: `chatcmpl-${requestIndex}`,
        object: "chat.completion.chunk",
        created: Math.floor(Date.now() / 1000),
        model: body.model,
      };
      const chunksOut = [
        {
          ...base,
          choices: [{ index: 0, delta: { role: "assistant" }, finish_reason: null }],
        },
      ];
      if (Array.isArray(spec?.toolCalls) && spec.toolCalls.length > 0) {
        spec.toolCalls.forEach((toolCall, index) => {
          chunksOut.push({
            ...base,
            choices: [
              {
                index: 0,
                delta: {
                  tool_calls: [
                    {
                      index,
                      id: toolCall.id ?? `call_${requestIndex}_${index}`,
                      type: "function",
                      function: {
                        name: toolCall.name,
                        arguments: JSON.stringify(toolCall.arguments ?? {}),
                      },
                    },
                  ],
                },
                finish_reason: null,
              },
            ],
          });
        });
        chunksOut.push({
          ...base,
          choices: [{ index: 0, delta: {}, finish_reason: "tool_calls" }],
        });
      } else {
        const text = String(spec?.text ?? "");
        if (text) {
          chunksOut.push({
            ...base,
            choices: [
              {
                index: 0,
                delta: { content: text },
                finish_reason: null,
              },
            ],
          });
        }
        chunksOut.push({
          ...base,
          choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
        });
      }
      chunksOut.push({
        ...base,
        choices: [],
        usage: { prompt_tokens: 20, completion_tokens: 8, total_tokens: 28 },
      });
      writeSse(res, chunksOut);
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = server.address().port;
  return {
    url: `http://127.0.0.1:${port}/v1`,
    requests,
    close() {
      return new Promise((resolve) => server.close(resolve));
    },
  };
}

export function spawnWorker(env, { cwd = WORKER_ROOT } = {}) {
  const native = process.env.WORKER_BIN;
  if (!native) {
    throw new Error("WORKER_BIN is required to run worker tests (set it to the Rust worker binary)");
  }
  const child = spawn(native, [], {
    cwd,
    env: { ...process.env, ...env },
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
  const exited = new Promise((resolve) => {
    child.on("exit", (code, signal) => resolve({ code, signal }));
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
    logs() {
      return readJsonLines(stderr);
    },
    kill(signal = "SIGTERM") {
      child.kill(signal);
    },
  };
}

export function workerEnv({
  mcpUrl,
  modelUrl,
  workspaceRoot,
  sharedRoot,
  dataDir,
  overrides = {},
}) {
  if (process.getuid() === 0) {
    fs.chmodSync(path.dirname(dataDir), 0o711);
    fs.mkdirSync(dataDir, { recursive: true, mode: 0o750 });
    fs.chownSync(dataDir, 0, 10001);
    for (const dir of new Set([workspaceRoot, sharedRoot || workspaceRoot, path.join(dataDir, "agent")])) {
      fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
      fs.chownSync(dir, 10001, 10001);
    }
  }
  return {
    PROJECT_ID: "default",
    WORKER_ID: "worker-1",
    AGENT_ID: "agent-1",
    ORCHESTRATOR_TOKEN: "wrk_test",
    ORCHESTRATOR_MCP_URL: mcpUrl,
    MODEL_PROXY_URL: modelUrl,
    WORKER_WORKSPACE_ROOT: workspaceRoot,
    ...(sharedRoot ? { WORKER_SHARED_ROOT: sharedRoot } : {}),
    WORKER_DATA_DIR: dataDir,
    WORKER_ONCE: "1",
    WORKER_IDLE_POLL_MS: "20",
    WORKER_LEASE_SECONDS: "30",
    WORKER_RENEW_INTERVAL_MS: "5000",
    WORKER_MCP_TIMEOUT_MS: "5000",
    WORKER_MAX_TURNS: "20",
    ...overrides,
  };
}

export function messagesHaveToolResult(body) {
  return (body.messages ?? []).some((message) => message.role === "tool");
}

export function toolResultContents(body) {
  return (body.messages ?? [])
    .filter((message) => message.role === "tool")
    .map((message) =>
      typeof message.content === "string"
        ? message.content
        : JSON.stringify(message.content),
    );
}
