import fs from "node:fs";
import { prepareCheckoutForJob } from "../src/checkout.js";
import { worktreePath } from "../src/git.js";
import { commitForPullRequest } from "../src/pr.js";

process.umask(0o007);
let input = "";
for await (const chunk of process.stdin) input += chunk;
const { config, job, project, action } = JSON.parse(input);
const home = process.env.HOME;
if (action === "prepare") {
  fs.mkdirSync(home, { recursive: true, mode: 0o700 });
  await prepareCheckoutForJob(job, { fresh: true, config, project, home });
} else if (action === "bundle") {
  await commitForPullRequest({
    job, home, sharedRoot: config.sharedRoot,
    checkoutDir: worktreePath(config.workspaceRoot, config.projectId, config.agentId),
  });
} else throw new Error("unknown git action");
