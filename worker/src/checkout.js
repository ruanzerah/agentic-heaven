import fs from "node:fs";
import path from "node:path";
import { WorkerError } from "./errors.js";
import {
  checkoutIsUsable,
  currentBranch,
  prepareCheckout,
  worktreePath,
} from "./git.js";

export function isGitRepository(dir) {
  if (!dir || !fs.existsSync(dir)) return false;
  try {
    if (!fs.statSync(dir).isDirectory()) return false;
  } catch {
    return false;
  }
  const dotGit = path.join(dir, ".git");
  if (fs.existsSync(dotGit)) {
    try {
      if (fs.statSync(dotGit).isDirectory()) return true;
    } catch {
      return false;
    }
  }
  return (
    fs.existsSync(path.join(dir, "HEAD")) &&
    fs.existsSync(path.join(dir, "objects")) &&
    fs.existsSync(path.join(dir, "refs"))
  );
}

export function resolveSourceRepo(project, config) {
  const candidates = [];
  const sharedRoot = config.sharedRoot ?? config.workspaceRoot;
  if (config.sourceRepo) candidates.push(config.sourceRepo);
  candidates.push(path.join(sharedRoot, "repos", config.projectId));
  const repoPath = project?.repo_path;
  if (typeof repoPath === "string" && repoPath.trim() !== "") {
    candidates.push(repoPath);
    const orchestratorPrefix = "/data/workspace/";
    if (repoPath.startsWith(orchestratorPrefix)) {
      candidates.push(
        path.join(sharedRoot, repoPath.slice(orchestratorPrefix.length)),
      );
    }
  }
  for (const candidate of candidates) {
    if (isGitRepository(candidate)) return candidate;
  }
  throw new WorkerError(
    `repositorio fonte do projeto ${config.projectId} nao esta visivel ao worker ` +
      `(candidatos: ${candidates.join(", ") || "nenhum"})`,
    { fatal: true },
  );
}

export async function prepareCheckoutForJob(
  job,
  { fresh, config, project, home, logger },
) {
  if (!project) {
    throw new WorkerError("projeto ausente para preparar checkout", { fatal: true });
  }
  const sourceRepo = resolveSourceRepo(project, config);
  const dest = worktreePath(config.workspaceRoot, config.projectId, config.agentId);
  if (!fresh) {
    const usable = await checkoutIsUsable(dest, home);
    if (usable) {
      const branch = await currentBranch({ cwd: dest, home });
      if (branch === job.branch) {
        return { checkoutDir: dest, sourceRepo, reused: true };
      }
      logger?.warn("checkout retomado esta em branch diferente; recriando", {
        ticket_id: job.ticket_id,
        expected_branch: job.branch,
        current_branch: branch,
      });
    }
  }
  const checkoutDir = await prepareCheckout({
    workspaceRoot: config.workspaceRoot,
    home,
    projectId: config.projectId,
    agentId: config.agentId,
    sourceRepo,
    branch: job.branch,
    baseBranch: config.baseBranch,
  });
  return { checkoutDir, sourceRepo, reused: false };
}
