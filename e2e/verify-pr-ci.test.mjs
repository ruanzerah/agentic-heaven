import test from "node:test";
import assert from "node:assert/strict";
import { repository, verify } from "./verify-pr-ci.mjs";
import { openDraft } from "./open-draft.mjs";

test("creates only a draft with the main template and reuses an open PR", () => {
  const args = ["org/repo", "feat/test", "Title"];
  let created;
  const api = (path, data) => {
    if (path.includes("?state=open")) return created ? [created] : [];
    if (path.endsWith("?ref=main"))
      return { encoding: "base64", content: Buffer.from("## Tests").toString("base64") };
    assert.equal(path, "repos/org/repo/pulls");
    assert.equal(created, undefined);
    assert.deepEqual(data, { draft: true, title: "Title", body: "## Tests", head: "feat/test", base: "main" });
    return created = { html_url: "url" };
  };
  assert.equal(openDraft(...args, api), "url");
  assert.equal(openDraft(...args, api), "url");
  assert.throws(() => openDraft("org/repo", "main", "Title", api), /Usage/);
});

test("uses the current repository or an explicit target without an arbitrary path", () => {
  assert.equal(repository({}), "{owner}/{repo}");
  assert.equal(repository({ GH_REPO: "org/agentic-heaven" }), "org/agentic-heaven");
  assert.equal(repository({ GITHUB_REPOSITORY: "org/project" }), "org/project");
  for (const slug of ["../foo", "org/..", "org/project?x", "org/project/other"])
    assert.throws(() => repository({ GH_REPO: slug }));
});

const pr = { number: 2, state: "open", draft: false, merge_commit_sha: "merge", head: { sha: "new" }, base: { ref: "main", sha: "base" } };
const run = { event: "pull_request", head_sha: "new", conclusion: "success",
  pull_requests: [{ number: 2, base: pr.base, head: pr.head }] };
const jobs = ["native", "integration", "orchestrator", "model-proxy", "worker", "validator", "reviewer", "pm", "console"]
  .map(name => ({ name, conclusion: "success", steps: [{ name: "Checkout merge", conclusion: "success" }] }));

test("requires the nine jobs run on the current PR review for main", () => {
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
