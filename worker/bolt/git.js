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
// O repo fonte pode pertencer a outro uid (root/orchestrator) e aparecer
// montado em outro caminho dentro do worker (ex.: /workspace-src/repos/...).
// O clone local usa git-upload-pack, que so aceita safe.directory vindo de
// config protegida (global) para o caminho efetivamente acessado; variaveis
// GIT_CONFIG_* nao valem para essa checagem. O upload-pack valida o gitdir
// (repo/.git), nao so a raiz do checkout. Restrinja esses caminhos ao repo
// fonte resolvido para este job: o HOME e exclusivo deste job.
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
if (action === "prepare") {
  await prepareCheckoutForJob(job, { fresh: true, config, project, home });
} else {
  const cwd = worktreePath(config.workspaceRoot, config.projectId, config.agentId);
  if (await currentBranch({ cwd, home }) !== job.branch) throw new Error("branch divergente");
  if (action === "commit") {
    const head = await commitAll({ cwd, home, message: `Implement ${job.ticket_id}: ${job.ticket.title}` });
    process.stdout.write(head);
  } else if (action === "bundle") {
    if (await headSha({ cwd, home }) !== job.bolt_commit.head) throw new Error("HEAD divergente");
    await exportBranchBundle({ cwd, home, sharedRoot: config.sharedRoot,
      projectId: config.projectId, branch: job.branch });
  } else throw new Error("unknown git action");
}
