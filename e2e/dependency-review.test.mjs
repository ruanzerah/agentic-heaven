import test from "node:test";
import assert from "node:assert/strict";
import { eligible, checkFiles, parseReview, ask, protectedMain, trustedPush, aggregate, digest } from "./dependency-review.mjs";
import { readFileSync } from "node:fs";

const head = "a".repeat(40);
const pr = {
  user: { login: "dependabot[bot]", id: 49699333 },
  base: { ref: "main", repo: { id: 1506064801 } },
  head: { ref: "dependabot/npm_and_yarn/worker/test", repo: { id: 1506064801 }, sha: head },
  state: "open", draft: false, changed_files: 1
};
const files = [{ filename: "worker/package.json", status: "modified", additions: 1, deletions: 1,
  patch: "@@ -9 +9 @@\n-old\n+new" }];
const verdict = { event: "APPROVE", body: "A mudança afeta apenas a versão do pacote e preserva o runtime.", comments: [] };

test("requer proteção e os dez checks de Actions", () => {
  const { rules } = JSON.parse(readFileSync(new URL("../.github/main.ruleset.json", import.meta.url)));
  assert.equal(protectedMain(rules), true);
  rules.find(r => r.type === "required_status_checks").parameters.required_status_checks.pop();
  assert.equal(protectedMain(rules), false);
  const original = JSON.parse(readFileSync(new URL("../.github/main.ruleset.json", import.meta.url)));
  original.rules.find(r => r.type === "pull_request").parameters.allowed_merge_methods = ["squash"];
  assert.equal(protectedMain(original.rules), false);
});

test("exige autor real, repositório, branch, base e PR pronta", () => {
  assert.ok(eligible(pr));
  for (const change of [{ draft: true }, { state: "closed" }, { user: { ...pr.user, id: 9 } },
    { head: { ...pr.head, repo: { id: 9 } } }, { base: { ...pr.base, ref: "dev" } }])
    assert.equal(eligible({ ...pr, ...change }), false);
});

test("exige push do Dependabot e decisão agregada sem bloqueios", () => {
  const run = { event: "pull_request", conclusion: "success", head_repository: { id: 1506064801 },
    triggering_actor: { id: 49699333, login: "dependabot[bot]" } };
  assert.equal(trustedPush(run), true);
  for (const change of [{ conclusion: "failure" }, { event: "push" },
    { head_repository: { id: 9 } }, { triggering_actor: { id: 1, login: "ruanzerah" } }])
    assert.equal(trustedPush({ ...run, ...change }), false);
  assert.equal(aggregate({ reviewDecision: "APPROVED", threads: [{ isResolved: true }] }), "ok");
  assert.equal(aggregate({ reviewDecision: null, threads: [] }), "ok");
  assert.equal(aggregate({ reviewDecision: "CHANGES_REQUESTED" }), "blocked");
  assert.equal(aggregate({ reviewDecision: "APPROVED", threads: [{ isResolved: false }] }), "blocked");
  assert.equal(aggregate({ reviewDecision: "APPROVED", reviews: [
    { state: "CHANGES_REQUESTED", submitted_at: "2026-01-01T00:00:00Z", user: { id: 1, login: "ruanzerah" } }
  ] }), "blocked");
  assert.equal(aggregate({ reviewDecision: "APPROVED", reviews: [
    { state: "CHANGES_REQUESTED", submitted_at: "2026-01-01T00:00:00Z", user: { id: 2, login: "app-exodus-bot[bot]" } }
  ] }), "ok");
});

test("digest acompanha exatamente o diff revisado", () => {
  const copy = structuredClone(files);
  assert.equal(digest(files), digest(copy));
  copy[0].patch = "@@ -9 +9 @@\n-old\n+other";
  assert.notEqual(digest(files), digest(copy));
});

test("recusa inventário parcial, patches truncados e mudanças fora do escopo", () => {
  checkFiles(pr, files);
  assert.throws(() => checkFiles(pr, []));
  for (const change of [{ patch: null }, { additions: 3 }, { filename: ".github/workflows/dependency-review.yml" },
    { filename: "e2e/dependency-review.mjs" }, { status: "renamed" }])
    assert.throws(() => checkFiles(pr, [{ ...files[0], ...change }]));
});

test("parecer fica preso ao commit e à linha; não aceita instruções ao bot", () => {
  const parse = data => parseReview(JSON.stringify(data), head, files);
  assert.equal(parse(verdict).commit_id, head);
  const comment = { path: files[0].filename, line: 9, side: "RIGHT", body: "Mudança incompatível: restaure a versão e teste a instalação." };
  const reject = { ...verdict, event: "REQUEST_CHANGES", comments: [comment] };
  assert.equal(parse(reject).comments.length, 1);
  for (const change of [{ event: "MERGE" }, { body: "@dependabot merge" }, { commit_id: "other" },
    { event: "REQUEST_CHANGES" }, { comments: [comment] }, { event: "COMMENT", comments: [{ ...comment, line: 10 }] }])
    assert.throws(() => parse({ ...verdict, ...change }));
});

test("somente HTTPS, sem redirecionar credenciais nem incluir token GitHub no prompt", async () => {
  const config = { REVIEW_BASE_URL: "https://example.org/v1/", REVIEW_API_KEY: "private", REVIEW_MODEL: "test", GH_TOKEN: "hidden-token" };
  const mock = async (url, init) => {
    assert.equal(String(url), "https://example.org/v1/chat/completions");
    assert.equal(init.redirect, "error");
    assert.equal(init.headers.authorization, "Bearer private");
    assert.doesNotMatch(init.body, /hidden-token|private/);
    return Response.json({ choices: [{ finish_reason: "stop", message: { content: JSON.stringify(verdict) } }] });
  };
  assert.equal(await ask(files, config, mock), JSON.stringify(verdict));
  await assert.rejects(ask(files, { ...config, REVIEW_BASE_URL: "http://example.org" }, mock));
  await assert.rejects(ask(files, config, async () => Response.json({ choices: [{ finish_reason: "length" }] })));
});
