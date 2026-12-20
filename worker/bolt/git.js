import fs from "node:fs";
import { execFileSync } from "node:child_process";
import { prepareCheckoutForJob } from "../src/checkout.js";
import { worktreePath } from "../src/git.js";
import { commitForPullRequest } from "../src/pr.js";

process.umask(0o007);
let input = "";
for await (const chunk of process.stdin) input += chunk;
const { config, job, project, action } = JSON.parse(input);
const home = process.env.HOME;
fs.mkdirSync(home, { recursive: true, mode: 0o700 });
// O repo fonte pode pertencer a outro uid (root/orchestrator) e o clone local
// usa git-upload-pack, que so aceita safe.directory vindo de config protegida
// (global). Variaveis GIT_CONFIG_* nao valem para essa checagem. Restrinja ao
// caminho do projeto: o HOME e exclusivo deste job.
const gitconfig = `${home}/.gitconfig`;
const gitConfig = args =>
  execFileSync("git", ["config", "--file", gitconfig, ...args], {
    env: { PATH: process.env.PATH },
    stdio: ["ignore", "ignore", "pipe"],
  });
gitConfig(["safe.directory", project.repo_path]);
gitConfig(["core.sharedRepository", "group"]);
fs.chmodSync(gitconfig, 0o600);
if (action === "prepare") {
  await prepareCheckoutForJob(job, { fresh: true, config, project, home });
} else if (action === "bundle") {
  await commitForPullRequest({
    job, home, sharedRoot: config.sharedRoot,
    checkoutDir: worktreePath(config.workspaceRoot, config.projectId, config.agentId),
  });
} else throw new Error("unknown git action");
