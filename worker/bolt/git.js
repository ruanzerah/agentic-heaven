import fs from "node:fs";
import path from "node:path";
import { execFileSync } from "node:child_process";
import { prepareCheckoutForJob, resolveSourceRepo } from "../src/checkout.js";
import { commitAll, currentBranch, exportBranchBundle, headSha, worktreePath } from "../src/git.js";

process.umask(0o007);
let input = "";
for await (const chunk of process.stdin) input += chunk;
const { config, job, project, action } = JSON.parse(input);
const home = process.env.HOME;
fs.mkdirSync(home, { recursive: true, mode: 0o700 });
// upload-pack checks the mounted source and gitdir under a different UID.
// Only preparation needs this protected global configuration.
if (action === "prepare") {
  const sourceRepo = resolveSourceRepo(project, config);
  const sourceGitDir = path.join(sourceRepo, ".git");
  const gitconfig = `${home}/.gitconfig`;
  const gitConfig = args =>
    execFileSync("git", ["config", "--file", gitconfig, ...args], {
      env: { PATH: process.env.PATH },
      stdio: ["ignore", "ignore", "pipe"],
    });
  gitConfig(["--add", "safe.directory", sourceRepo]);
  if (fs.existsSync(sourceGitDir)) gitConfig(["--add", "safe.directory", sourceGitDir]);
  gitConfig(["core.sharedRepository", "group"]);
  fs.chmodSync(gitconfig, 0o600);
  await prepareCheckoutForJob(job, { fresh: true, config, project, home });
} else {
  const cwd = worktreePath(config.workspaceRoot, config.projectId, config.agentId);
  // The agent controls HOME and the disposable clone. Replace local options
  // (including filters, signing commands and fsmonitor) while writers are stopped.
  const dir = path.join(cwd, ".git");
  // Exit 42 tells the supervisor to stop retrying a divergent checkpoint.
  if (!fs.lstatSync(dir, { throwIfNoEntry: false })?.isDirectory() || fs.existsSync(path.join(dir, "commondir"))) {
    process.exit(42);
  }
  const clean = fs.mkdtempSync(path.join(dir, "publish-"));
  const configPath = path.join(clean, "config");
  fs.writeFileSync(configPath, "[core]\n\thooksPath = /dev/null\n[gc]\n\tauto = 0\n");
  fs.renameSync(configPath, path.join(dir, "config"));
  fs.rmdirSync(clean);
  const home = "/dev/null";
  if (await currentBranch({ cwd, home }) !== job.branch) process.exit(42);
  if (action === "commit") {
    const head = await commitAll({ cwd, home, message: `Implement ${job.ticket_id}: ${job.ticket.title}` });
    process.stdout.write(head);
  } else if (action === "bundle") {
    if (await headSha({ cwd, home }) !== job.bolt_commit.head) process.exit(42);
    await exportBranchBundle({ cwd, home, sharedRoot: config.sharedRoot,
      projectId: config.projectId, branch: job.branch, expectedHead: job.bolt_commit.head });
  } else throw new Error("unknown git action");
}
