import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { spawnSync } from "node:child_process";
import test from "node:test";
import { createSourceRepo, makeTempDir, WORKER_ROOT } from "./helpers.js";

// Regressao do Compose: o repo fonte pertence ao orchestrator (outro uid) e o
// clone do Bolt precisa de safe.directory em config protegida (global), nao em
// GIT_CONFIG_*. O git-upload-pack valida o gitdir (repo/.git), entao a lista
// protegida inclui o repo fonte e o seu .git. Sem isso o git recusa com
// "detected dubious ownership".
const foreign = process.env.BOLT_FOREIGN_UID ?? "65534:65534";

function chown(dir) {
  for (const cmd of [["chown"], ["sudo", "-n", "chown"]]) {
    const run = spawnSync(cmd[0], [...cmd.slice(1), "-R", foreign, dir], {
      encoding: "utf8",
    });
    if (run.status === 0) return true;
  }
  return false;
}

function remove(dir) {
  for (const cmd of [["rm"], ["sudo", "-n", "rm"]]) {
    const run = spawnSync(cmd[0], [...cmd.slice(1), "-rf", "--", dir]);
    if (run.status === 0) return;
  }
}

test("bolt/git.js prepara checkout de repo pertencente a outro uid", async t => {
  const tmp = makeTempDir("bolt-git-uid-");
  t.after(() => remove(tmp));
  const source = createSourceRepo(path.join(tmp, "source"));
  if (!chown(source)) {
    t.skip("sem permissao para simular outro dono do repo fonte");
    return;
  }
  const home = path.join(tmp, "home");
  const workspace = path.join(tmp, "workspace");
  fs.mkdirSync(home);
  fs.mkdirSync(workspace);
  const job = {
    action: "prepare",
    job: { branch: "feat/T-1-attempt-1" },
    project: { project_id: "exodus", repo_path: source },
    config: { workspaceRoot: workspace, projectId: "exodus", agentId: "agent-1" },
  };
  const run = spawnSync(process.execPath, [path.join(WORKER_ROOT, "bolt/git.js")], {
    cwd: WORKER_ROOT,
    input: JSON.stringify(job),
    encoding: "utf8",
    env: { PATH: process.env.PATH, HOME: home },
  });
  assert.equal(run.status, 0, run.stderr);
  const dest = path.join(workspace, "worktrees", "exodus", "agent-agent-1");
  assert.equal(fs.existsSync(path.join(dest, ".git")), true);
  const gitconfig = path.join(home, ".gitconfig");
  const readConfig = args =>
    spawnSync("git", ["config", "--file", gitconfig, ...args], { encoding: "utf8" });
  const dirs = readConfig(["--get-all", "safe.directory"]);
  assert.equal(dirs.status, 0, dirs.stderr);
  assert.deepEqual(dirs.stdout.trimEnd().split("\n"), [source, path.join(source, ".git")]);
  assert.equal(readConfig(["--get", "core.sharedRepository"]).stdout.trim(), "group");
  assert.equal(fs.statSync(gitconfig).mode & 0o777, 0o600);

  // Simula o git do Compose sem GIT_CONFIG_COUNT/KEY/VALUE (e isolado da
  // config de sistema do host): so a config protegida do HOME pode autorizar
  // o clone do repo fonte de outro uid.
  const cloneDest = path.join(tmp, "clone-protected-only");
  const clone = spawnSync(
    "git",
    ["clone", "--no-hardlinks", "--branch", "main", source, cloneDest],
    {
      encoding: "utf8",
      env: {
        PATH: process.env.PATH,
        HOME: home,
        GIT_TERMINAL_PROMPT: "0",
        GIT_CONFIG_NOSYSTEM: "1",
      },
    },
  );
  assert.equal(clone.status, 0, clone.stderr);
  assert.equal(fs.existsSync(path.join(cloneDest, ".git")), true);
});

test("bolt/git.js usa o caminho montado do repo fonte no safe.directory", async t => {
  const tmp = makeTempDir("bolt-git-mount-");
  t.after(() => remove(tmp));
  const source = createSourceRepo(path.join(tmp, "source"));
  if (!chown(source)) {
    t.skip("sem permissao para simular outro dono do repo fonte");
    return;
  }
  const home = path.join(tmp, "home");
  const workspace = path.join(tmp, "workspace");
  fs.mkdirSync(home);
  fs.mkdirSync(workspace);
  const job = {
    action: "prepare",
    job: { branch: "feat/T-2-attempt-1" },
    // O control plane registra o caminho do container dele; o worker acessa o
    // volume montado em sourceRepo.
    project: { project_id: "exodus", repo_path: "/data/workspace/repos/exodus" },
    config: {
      workspaceRoot: workspace,
      projectId: "exodus",
      agentId: "agent-1",
      sourceRepo: source,
    },
  };
  const run = spawnSync(process.execPath, [path.join(WORKER_ROOT, "bolt/git.js")], {
    cwd: WORKER_ROOT,
    input: JSON.stringify(job),
    encoding: "utf8",
    env: { PATH: process.env.PATH, HOME: home },
  });
  assert.equal(run.status, 0, run.stderr);
  const dest = path.join(workspace, "worktrees", "exodus", "agent-agent-1");
  assert.equal(fs.existsSync(path.join(dest, ".git")), true);
  const gitconfig = path.join(home, ".gitconfig");
  const dirs = spawnSync(
    "git",
    ["config", "--file", gitconfig, "--get-all", "safe.directory"],
    { encoding: "utf8" },
  );
  assert.equal(dirs.status, 0, dirs.stderr);
  assert.deepEqual(dirs.stdout.trimEnd().split("\n"), [source, path.join(source, ".git")]);
});
