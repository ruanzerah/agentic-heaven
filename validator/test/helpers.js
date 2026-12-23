import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { spawn, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const TEST_DIR = path.dirname(fileURLToPath(import.meta.url));
export const VALIDATOR_ROOT = path.resolve(TEST_DIR, "..");

class MockToolFailure extends Error {
  constructor(code, message) {
    super(message);
    this.code = code;
  }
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

function clone(value) {
  return JSON.parse(JSON.stringify(value));
}

export async function startMockMcp(options = {}) {
  const state = {
    projectId: options.projectId ?? "default",
    agentId: options.agentId ?? "validator-1",
    validations: new Map(),
    claims: [],
    records: [],
    artifacts: [],
    calls: [],
    seq: 0,
    failRegisterArtifactWith: null,
  };
  for (const validation of options.validations ?? []) {
    state.validations.set(validation.validation_id, clone(validation));
  }

  function nextArtifactId() {
    state.seq += 1;
    return `ART-${String(state.seq).padStart(4, "0")}`;
  }

  function callTool(name, args) {
    if (name === "claim_validation") {
      const requested = args.validation_id;
      let found;
      let resumed = false;
      if (requested) {
        found = state.validations.get(requested);
        if (!found) throw new MockToolFailure("not_found", "validation does not exist");
        if (found.status === "running" && found.claimed_by === state.agentId) {
          resumed = true;
        } else if (found.status === "pending") {
          // claim
        } else {
          throw new MockToolFailure("invalid_state", "validation is not pending");
        }
      } else {
        const ownRunning = [...state.validations.values()].find(
          (v) => v.status === "running" && v.claimed_by === state.agentId,
        );
        if (ownRunning) {
          found = ownRunning;
          resumed = true;
        } else {
          found = [...state.validations.values()]
            .filter((v) => v.status === "pending")
            .sort((a, b) => a.validation_id.localeCompare(b.validation_id))[0];
        }
      }
      if (!found) {
        return { project_id: state.projectId, claimed: false, validation: null };
      }
      const now = new Date().toISOString();
      if (!resumed) {
        found.status = "running";
        found.started_at = now;
        found.claimed_by = state.agentId;
        found.claimed_at = now;
      }
      state.claims.push({ validation_id: found.validation_id, resumed, at: now });
      return {
        project_id: state.projectId,
        claimed: true,
        resumed,
        validation: clone(found),
        repo_path: options.repoPath,
        checkout_source: options.checkoutSource ?? options.repoPath,
        checkout_source_relative: options.checkoutSourceRelative ?? false,
        branch: options.branch ?? "feat/t1",
        base_branch: "main",
        head_sha: found.head_sha,
        pr_head_sha: found.head_sha,
        validation_config: clone(
          options.claimValidationConfig ??
            found.validation_config ??
            options.validationConfig ??
            {},
        ),
        ...(options.claimStack ? { stack: clone(options.claimStack) } : {}),
      };
    }
    if (name === "record_validation") {
      const found = state.validations.get(args.validation_id);
      if (!found) throw new MockToolFailure("not_found", "validation does not exist");
      if (found.claimed_by !== state.agentId) {
        throw new MockToolFailure("forbidden", "validation belongs to another validator");
      }
      if (found.status === "pass" || found.status === "fail") {
        throw new MockToolFailure("invalid_state", "validation already finished");
      }
      const now = new Date().toISOString();
      found.status = args.status;
      found.phases = clone(args.phases ?? found.phases);
      found.summary = args.summary ?? found.summary ?? "";
      if (args.status === "pass" || args.status === "fail") found.finished_at = now;
      state.records.push(clone(args));
      return clone(found);
    }
    if (name === "register_artifact") {
      if (state.failRegisterArtifactWith) {
        throw new MockToolFailure(
          state.failRegisterArtifactWith.code,
          state.failRegisterArtifactWith.message,
        );
      }
      const record = {
        project_id: args.project_id,
        artifact_id: nextArtifactId(),
        ticket_id: args.ticket_id,
        pr_id: args.pr_id ?? "",
        validation_id: args.validation_id ?? "",
        kind: args.kind,
        path: args.path,
        mime: args.mime ?? "",
        metadata: clone(args.metadata ?? {}),
        created_at: new Date().toISOString(),
      };
      state.artifacts.push(record);
      return clone(record);
    }
    throw new MockToolFailure("unknown_tool", `unknown tool: ${name}`);
  }

  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", (chunk) => chunks.push(chunk));
    req.on("end", () => {
      if (req.headers.authorization !== `Bearer ${options.token ?? "val_test"}`) {
        res.writeHead(401, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: "unauthorized" }));
        return;
      }
      const payload = JSON.parse(Buffer.concat(chunks).toString("utf8") || "{}");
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
            error: { code: -32601, message: "unknown method" },
          }),
        );
        return;
      }
      const name = payload.params?.name;
      const args = payload.params?.arguments ?? {};
      state.calls.push({ name, args: clone(args), at: Date.now() });
      try {
        const value = callTool(name, args);
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ jsonrpc: "2.0", id: payload.id, result: toolOk(value) }));
      } catch (error) {
        const code = error instanceof MockToolFailure ? error.code : "internal_error";
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            jsonrpc: "2.0",
            id: payload.id,
            result: toolError(code, error?.message ?? String(error)),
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
    calls(name) {
      return name ? state.calls.filter((call) => call.name === name) : state.calls;
    },
    close() {
      return new Promise((resolve) => server.close(resolve));
    },
  };
}

function git(cwd, args) {
  const out = spawnSync("git", args, {
    cwd,
    encoding: "utf8",
    env: {
      PATH: process.env.PATH,
      HOME: cwd,
      GIT_CONFIG_NOSYSTEM: "1",
      GIT_CONFIG_GLOBAL: "/dev/null",
      GIT_CONFIG_SYSTEM: "/dev/null",
      GIT_TERMINAL_PROMPT: "0",
      LC_ALL: "C",
    },
  });
  if (out.status !== 0) {
    throw new Error(`git ${args.join(" ")} failed: ${out.stderr ?? out.error}`);
  }
  return out.stdout.trim();
}

export function createGitRepo(baseDir) {
  const repo = path.join(baseDir, "source-repo");
  fs.mkdirSync(repo, { recursive: true });
  git(repo, ["init", "-b", "main"]);
  git(repo, ["config", "user.name", "Test"]);
  git(repo, ["config", "user.email", "test@example.com"]);
  fs.writeFileSync(path.join(repo, "app.txt"), "v1\n");
  git(repo, ["add", "."]);
  git(repo, ["commit", "-m", "init"]);
  const firstSha = git(repo, ["rev-parse", "HEAD"]);
  git(repo, ["checkout", "-b", "feat/t1"]);
  fs.writeFileSync(path.join(repo, "app.txt"), "v2\n");
  git(repo, ["commit", "-am", "second"]);
  const secondSha = git(repo, ["rev-parse", "HEAD"]);
  return { repo, firstSha, secondSha, branch: "feat/t1" };
}

export function makeValidation({
  validationId = "VAL-0001",
  projectId = "default",
  ticketId = "T-1",
  prId = "PR-1",
  headSha,
  validationConfig = {},
} = {}) {
  return {
    project_id: projectId,
    validation_id: validationId,
    ticket_id: ticketId,
    pr_id: prId,
    head_sha: headSha,
    status: "pending",
    phases: [],
    summary: "",
    requested_at: new Date().toISOString(),
    started_at: null,
    finished_at: null,
    claimed_by: "",
    claimed_at: null,
    validation_config: clone(validationConfig),
  };
}

export function spawnValidator(env, { timeoutMs = 45_000 } = {}) {
  const native = process.env.VALIDATOR_BIN;
  const child = spawn(native || process.execPath, native ? [] : ["src/main.js"], {
    cwd: VALIDATOR_ROOT,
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
      reject(new Error("timeout waiting for validator"));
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

export function pngHeader(width, height) {
  const buffer = Buffer.alloc(33);
  Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]).copy(buffer, 0);
  buffer.writeUInt32BE(13, 8);
  buffer.write("IHDR", 12, "ascii");
  buffer.writeUInt32BE(width, 16);
  buffer.writeUInt32BE(height, 20);
  return buffer;
}
