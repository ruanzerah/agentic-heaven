import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";

const TEST_DIR = path.dirname(fileURLToPath(import.meta.url));
export const REVIEWER_ROOT = path.resolve(TEST_DIR, "..");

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
    expectedToken: options.token ?? null,
    claims: (options.claims ?? []).map(clone),
    reviewError: options.reviewError ?? null,
    releaseError: options.releaseError ?? null,
    calls: [],
    reviewArgs: [],
    releaseArgs: [],
    authHeaders: [],
    unauthorized: false,
  };
  const server = http.createServer(async (req, res) => {
    if (req.method !== "POST") {
      res.writeHead(405).end();
      return;
    }
    state.authHeaders.push(req.headers.authorization ?? "");
    if (state.expectedToken && req.headers.authorization !== `Bearer ${state.expectedToken}`) {
      state.unauthorized = true;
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
    if (name === "claim_review") {
      const next = state.claims.shift();
      if (next) send(toolOk(next));
      else send(toolOk({ project_id: state.projectId, claimed: false, task: null }));
      return;
    }
    if (name === "review_pr") {
      state.reviewArgs.push(clone(args));
      if (state.reviewError) {
        send(toolError(state.reviewError.code, state.reviewError.message));
        return;
      }
      send(
        toolOk({
          review_id: 1,
          pr_id: args.pr_id,
          reviewer_id: args.reviewer_id,
          decision: args.decision,
          comments: args.comments ?? [],
        }),
      );
      return;
    }
    if (name === "release_review") {
      state.releaseArgs.push(clone(args));
      if (state.releaseError) {
        send(toolError(state.releaseError.code, state.releaseError.message));
        return;
      }
      send(toolOk({ review_task_id: args.review_task_id, status: args.status }));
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

export function makeClaim(overrides = {}) {
  const taskId = overrides.taskId ?? "RT-0001";
  const prId = overrides.prId ?? "PR-0001";
  const headSha = overrides.headSha ?? "abcdef1234567890abcdef1234567890abcdef12";
  const attempt = overrides.attempt ?? 1;
  const modelAlias = overrides.modelAlias ?? "reviewer";
  const effort = overrides.effort ?? "high";
  const diff =
    overrides.diff ??
    "diff --git a/server/src/app.cpp b/server/src/app.cpp\n--- a/server/src/app.cpp\n+++ b/server/src/app.cpp\n@@ -1,2 +1,3 @@\n+int answer = 42;\n";
  const claim = {
    project_id: overrides.projectId ?? "default",
    claimed: true,
    resumed: overrides.resumed ?? false,
    task: {
      project_id: overrides.projectId ?? "default",
      review_task_id: taskId,
      pr_id: prId,
      ticket_id: "T-1",
      head_sha: headSha,
      status: "claimed",
      attempt,
      claimed_by: "reviewer-1",
      run_id: "RUN-0001",
    },
    pr: {
      project_id: overrides.projectId ?? "default",
      pr_id: prId,
      ticket_id: "T-1",
      title: "Implements response",
      description: "Test PR",
      branch: "feat/t1",
      author_agent_id: "worker-1",
      status: "open",
      ci_status: "pass",
      head_sha: headSha,
      diff,
    },
    ticket: {
      ticket_id: "T-1",
      type: "feature",
      title: "Response 42",
      description: "Must respond 42",
      acceptance_criteria: ["responds 42"],
      difficulty: "normal",
      priority: "medium",
      status: "in_review",
      target_files: ["server/src/app.cpp"],
    },
    head_sha: headSha,
    pr_head_sha: headSha,
    diff,
    ci: {
      ci_id: "CI-0001",
      pr_id: prId,
      head_sha: headSha,
      status: "pass",
      logs_text: "build ok\nlua ok\n",
      started_at: "2026-12-19T00:00:00Z",
      finished_at: "2026-12-19T00:01:00Z",
    },
    validations: [
      {
        validation_id: "VAL-0001",
        pr_id: prId,
        head_sha: headSha,
        status: "pass",
        summary: "validation ok",
        phases: [{ name: "build", kind: "build", status: "pass" }],
      },
    ],
    artifacts: [
      {
        artifact_id: 1,
        ticket_id: "T-1",
        validation_id: "VAL-0001",
        kind: "log",
        path: "/artifacts/build.log",
      },
    ],
    model_decision: {
      decision_id: 1,
      role: "reviewer",
      stage: "review",
      model_alias: modelAlias,
      effort,
      reason: "baseline",
    },
    effective_profile: overrides.effectiveProfile ?? null,
  };
  if (overrides.mutate) overrides.mutate(claim);
  return claim;
}

export function makeWorkDir() {
  return fs.mkdtempSync(path.join(os.tmpdir(), "reviewer-test-"));
}

export function approvalContent(overrides = {}) {
  return JSON.stringify({
    decision: "approve",
    summary: overrides.summary ?? "diff correct and tested",
    comments: overrides.comments ?? [],
  });
}

export function spawnReviewer(env, { timeoutMs = 45_000 } = {}) {
  const native = process.env.REVIEWER_BIN;
  const child = spawn(native ? process.env.REVIEWER_BIN : process.execPath, native ? [] : ["src/main.js"], {
    cwd: REVIEWER_ROOT,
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
      reject(new Error("timeout waiting for reviewer"));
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
