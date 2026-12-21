import test from "node:test";
import assert from "node:assert/strict";
import { repository, verify } from "./verify-pr-ci.mjs";
import { openDraft } from "./open-draft.mjs";

test("cria só rascunho com template da main e reaproveita PR aberta", () => {
  const args = ["org/repo", "feat/test", "Título"];
  let created;
  const api = (path, data) => {
    if (path.includes("?state=open")) return created ? [created] : [];
    if (path.endsWith("?ref=main"))
      return { encoding: "base64", content: Buffer.from("## Testes").toString("base64") };
    assert.equal(path, "repos/org/repo/pulls");
    assert.equal(created, undefined);
    assert.deepEqual(data, { draft: true, title: "Título", body: "## Testes", head: "feat/test", base: "main" });
    return created = { html_url: "url" };
  };
  assert.equal(openDraft(...args, api), "url");
  assert.equal(openDraft(...args, api), "url");
  assert.throws(() => openDraft("org/repo", "main", "Título", api), /Uso/);
});

test("usa o repositório atual ou um destino explícito sem caminho arbitrário", () => {
  assert.equal(repository({}), "{owner}/{repo}");
  assert.equal(repository({ GH_REPO: "org/agentic-heaven" }), "org/agentic-heaven");
  assert.equal(repository({ GITHUB_REPOSITORY: "org/project" }), "org/project");
  for (const slug of ["../foo", "org/..", "org/project?x", "org/project/other"])
    assert.throws(() => repository({ GH_REPO: slug }));
});

const pr = { number: 2, state: "open", draft: false, merge_commit_sha: "merge", head: { sha: "new" }, base: { ref: "main", sha: "base" } };
const run = { event: "pull_request", head_sha: "new", conclusion: "success",
  pull_requests: [{ number: 2, base: pr.base, head: pr.head }] };
const jobs = ["native", "phase-h", "orchestrator", "model-proxy", "worker", "validator", "reviewer", "pm", "openbot"]
  .map(name => ({ name, conclusion: "success", steps: [{ name: "Checkout merge", conclusion: "success" }] }));

test("exige os nove jobs executados na revisão atual da PR para main", () => {
  assert.equal(verify(pr, run, jobs), "new");
  for (const change of [{ draft: true }, { state: "closed" }, { head: { sha: "old" } }, { merge_commit_sha: "old" },
    { base: { ref: "main", sha: "changed" } }, { base: { ref: "feat/s", sha: "base" } }]) {
    assert.throws(() => verify({ ...pr, ...change }, run, jobs));
  }
  for (const change of [{ event: "push" }, { conclusion: null }, { conclusion: "cancelled" },
    { pull_requests: [] }, { head_sha: "old" }]) {
    assert.throws(() => verify(pr, { ...run, ...change }, jobs));
  }
  assert.throws(() => verify(pr, run, jobs.slice(1)));
  for (const change of [{ conclusion: "skipped" }, { conclusion: "failure" }, { steps: [] },
    { steps: [{ conclusion: "skipped" }] }, { name: "worker" }]) {
    assert.throws(() => verify(pr, run, [{ ...jobs[0], ...change }, ...jobs.slice(1)]));
  }
});
