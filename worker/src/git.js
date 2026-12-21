import fs from "node:fs";
import path from "node:path";
import { spawn } from "node:child_process";

const SAFE_PROJECT_ID = /^[a-z0-9][a-z0-9._-]{0,62}$/;
const SAFE_AGENT_ID = /^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$/;
const VALID_BRANCH = /^feat\/[A-Za-z0-9._/-]+$/;

export function validateBranch(branch) {
  if (
    typeof branch !== "string" ||
    !VALID_BRANCH.test(branch) ||
    branch.includes("..") ||
    branch.endsWith("/")
  ) {
    throw new Error(`invalid branch: ${branch}`);
  }
  return branch;
}

export function buildBranchName(ticketId, attempt) {
  let slug = String(ticketId ?? "")
    .replace(/[^A-Za-z0-9._-]+/g, "-")
    .replace(/-+/g, "-")
    .replace(/^[.-]+|[.-]+$/g, "");
  if (!slug) slug = "ticket";
  slug = slug.slice(0, 48).replace(/[.-]+$/g, "") || "ticket";
  const branch = `feat/${slug}-attempt-${attempt}`;
  validateBranch(branch);
  return branch;
}

export function worktreePath(workspaceRoot, projectId, agentId) {
  if (!SAFE_PROJECT_ID.test(projectId)) {
    throw new Error(`invalid project_id: ${projectId}`);
  }
  if (!SAFE_AGENT_ID.test(agentId)) {
    throw new Error(`invalid agent_id: ${agentId}`);
  }
  return path.join(workspaceRoot, "worktrees", projectId, `agent-${agentId}`);
}

export function gitEnv(home) {
  return {
    PATH: process.env.PATH || "/usr/local/bin:/usr/bin:/bin",
    HOME: home,
    GIT_TERMINAL_PROMPT: "0",
    GIT_CONFIG_NOSYSTEM: "1",
    GIT_CONFIG_COUNT: "2",
    GIT_CONFIG_KEY_0: "safe.directory",
    GIT_CONFIG_VALUE_0: "*",
    // Shared by group (infra gid): the orchestrator (supplementary group
    // 10001) reads/imports objects and refs created by the worker without DAC_OVERRIDE.
    GIT_CONFIG_KEY_1: "core.sharedRepository",
    GIT_CONFIG_VALUE_1: "group",
    LC_ALL: "C",
  };
}

export function encodeBranchComponent(branch) {
  validateBranch(branch);
  let out = "";
  for (const byte of Buffer.from(branch, "utf8")) {
    const ch = String.fromCharCode(byte);
    if (/[A-Za-z0-9._-]/.test(ch)) out += ch;
    else out += `%${byte.toString(16).toUpperCase().padStart(2, "0")}`;
  }
  return out;
}

export function branchBundlePath(workspaceRoot, projectId, branch) {
  if (!SAFE_PROJECT_ID.test(projectId)) {
    throw new Error(`invalid project_id: ${projectId}`);
  }
  return path.join(
    workspaceRoot,
    "incoming",
    projectId,
    `${encodeBranchComponent(branch)}.bundle`,
  );
}

function runGit(args, { cwd, home, timeoutMs = 120_000 }) {
  return new Promise((resolve, reject) => {
    const child = spawn("git", args, {
      cwd,
      env: gitEnv(home),
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    let settled = false;
    const timer = setTimeout(() => {
      if (settled) return;
      child.kill("SIGKILL");
      settled = true;
      reject(new Error(`git timeout: git ${args.join(" ")}`));
    }, timeoutMs);
    child.stdout.on("data", (chunk) => {
      stdout += chunk;
    });
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
    });
    child.on("error", (error) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      reject(new Error(`failed to execute git: ${error.message}`));
    });
    child.on("close", (code) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve({
        ok: code === 0,
        code,
        stdout: stdout.trim(),
        stderr: stderr.trim(),
      });
    });
  });
}

export async function checkoutIsUsable(dest, home) {
  if (!dest || !fs.existsSync(dest)) return false;
  if (!fs.existsSync(path.join(dest, ".git"))) return false;
  try {
    if (!fs.statSync(path.join(dest, ".git")).isDirectory()) return false;
    const result = await runGit(["rev-parse", "--is-inside-work-tree"], {
      cwd: dest,
      home,
      timeoutMs: 15_000,
    });
    return result.ok && result.stdout === "true";
  } catch {
    return false;
  }
}

export async function prepareCheckout({
  workspaceRoot,
  home,
  projectId,
  agentId,
  sourceRepo,
  branch,
  baseBranch = "main",
}) {
  validateBranch(branch);
  if (!sourceRepo) throw new Error("sourceRepo missing for prepareCheckout");
  if (!fs.existsSync(sourceRepo) || !fs.statSync(sourceRepo).isDirectory()) {
    throw new Error(`sourceRepo does not exist: ${sourceRepo}`);
  }
  const dest = worktreePath(workspaceRoot, projectId, agentId);
  fs.rmSync(dest, { recursive: true, force: true });
  fs.mkdirSync(path.dirname(dest), { recursive: true });
  const clone = await runGit(
    [
      "clone",
      "--no-hardlinks",
      "--branch",
      baseBranch,
      sourceRepo,
      dest,
    ],
    { cwd: workspaceRoot, home },
  );
  if (!clone.ok) {
    fs.rmSync(dest, { recursive: true, force: true });
    throw new Error(
      `failed to clone checkout ${projectId}/${agentId}: ${clone.stderr.slice(0, 1000)}`,
    );
  }
  if (!fs.existsSync(path.join(dest, ".git")) || !fs.statSync(path.join(dest, ".git")).isDirectory()) {
    fs.rmSync(dest, { recursive: true, force: true });
    throw new Error("checkout is not self-contained (external gitdir detected)");
  }
  const checkout = await runGit(["checkout", "-B", branch], {
    cwd: dest,
    home,
  });
  if (!checkout.ok) {
    fs.rmSync(dest, { recursive: true, force: true });
    throw new Error(
      `failed to create branch ${branch}: ${checkout.stderr.slice(0, 1000)}`,
    );
  }
  return dest;
}

export async function commitAll({ cwd, home, message }) {
  const maxLen = 200;
  const safeMessage =
    String(message ?? "").trim().slice(0, maxLen) || "Worker changes";
  const add = await runGit(["add", "-A"], { cwd, home });
  if (!add.ok) {
    throw new Error(`git add failed: ${add.stderr.slice(0, 1000)}`);
  }
  const commit = await runGit(
    [
      "-c",
      "user.name=OpenCode Orchestrator",
      "-c",
      "user.email=orchestrator@localhost",
      "commit",
      "--allow-empty",
      "-m",
      safeMessage,
    ],
    { cwd, home },
  );
  if (!commit.ok) {
    throw new Error(`git commit failed: ${commit.stderr.slice(0, 1000)}`);
  }
  const head = await runGit(["rev-parse", "HEAD"], { cwd, home, timeoutMs: 15_000 });
  if (!head.ok) {
    throw new Error(`could not get HEAD: ${head.stderr.slice(0, 1000)}`);
  }
  return head.stdout;
}

export async function headSha({ cwd, home }) {
  const result = await runGit(["rev-parse", "HEAD"], {
    cwd,
    home,
    timeoutMs: 15_000,
  });
  return result.ok ? result.stdout : "";
}

export async function currentBranch({ cwd, home }) {
  const result = await runGit(["rev-parse", "--abbrev-ref", "HEAD"], {
    cwd,
    home,
    timeoutMs: 15_000,
  });
  return result.ok ? result.stdout : "";
}


/**
 * Exports the worker checkout branch as an atomic git bundle in
 * incoming/<project>/<encoded-branch>.bundle. The orchestrator imports this
 * file (inert data) into the root-owned cache; it never runs git in the
 * checkout writable by the agent. The file name is a single component
 * (same %XX encoding as Rust) and replacement happens via atomic rename.
 */
export async function exportBranchBundle({
  workspaceRoot,
  sharedRoot = workspaceRoot,
  projectId,
  branch,
  cwd,
  home,
  expectedHead,
  timeoutMs = 120_000,
}) {
  if (!sharedRoot) throw new Error("sharedRoot missing to export bundle");
  if (!SAFE_PROJECT_ID.test(projectId)) {
    throw new Error(`invalid project_id: ${projectId}`);
  }
  const target = branchBundlePath(sharedRoot, projectId, branch);
  const dir = path.dirname(target);
  const component = path.basename(target, ".bundle");
  fs.mkdirSync(dir, { recursive: true });
  const tmp = path.join(
    dir,
    `.${component}.${process.pid}.${Date.now()}.${Math.random().toString(16).slice(2)}.tmp`,
  );
  try {
    const result = await runGit(["bundle", "create", tmp, `refs/heads/${branch}`], {
      cwd,
      home,
      timeoutMs,
    });
    if (!result.ok) {
      throw new Error(
        `git bundle create failed for ${branch}: ${result.stderr.slice(0, 1000)}`,
      );
    }
    if (expectedHead !== undefined) {
      const heads = await runGit(["bundle", "list-heads", tmp], { cwd, home, timeoutMs });
      if (!heads.ok || heads.stdout !== `${expectedHead} refs/heads/${branch}`) {
        throw new Error("bundle checkpoint mismatch");
      }
    }
    fs.chmodSync(tmp, 0o660);
    fs.renameSync(tmp, target);
    return target;
  } catch (error) {
    try {
      fs.rmSync(tmp, { force: true });
    } catch {
      // ignore
    }
    throw error;
  }
}
