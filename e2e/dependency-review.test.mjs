import test from "node:test";
import assert from "node:assert/strict";
import { reviewAction, selectCandidate, eligible, checkFiles, parseReview, ask, protectedMain, trustedPush, trustedCommits, botReview, alreadyMerged, aggregate, digest } from "./dependency-review.mjs";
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
const verdict = { event: "APPROVE", body: "The change only updates the package version and preserves the runtime.", comments: [] };

test("requires protection and the ten Actions checks", () => {
  const { rules } = JSON.parse(readFileSync(new URL("../.github/main.ruleset.json", import.meta.url)));
  assert.equal(protectedMain(rules), true);
  rules.find(r => r.type === "required_status_checks").parameters.required_status_checks.pop();
  assert.equal(protectedMain(rules), false);
  const original = JSON.parse(readFileSync(new URL("../.github/main.ruleset.json", import.meta.url)));
  original.rules.find(r => r.type === "pull_request").parameters.allowed_merge_methods = ["squash"];
  assert.equal(protectedMain(original.rules), false);
});

test("requires real author, repository, branch, base and ready PR", () => {
  assert.ok(eligible(pr));
  for (const change of [{ draft: true }, { state: "closed" }, { user: { ...pr.user, id: 9 } },
    { head: { ...pr.head, repo: { id: 9 } } }, { base: { ...pr.base, ref: "dev" } }])
    assert.equal(eligible({ ...pr, ...change }), false);
});

test("requires a Dependabot push and an aggregate decision without blockers", () => {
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
    { state: "CHANGES_REQUESTED", submitted_at: "2026-01-01T00:00:00Z", user: { id: 2, login: "app-agentic-heaven-bot[bot]" } }
  ] }), "ok");
});

test("accepts Dependabot commits signed by GitHub and rejects unknown committers", () => {
  const commit = { sha: head, author: { id: 49699333, login: "dependabot[bot]" },
    committer: { id: 19864447, login: "web-flow" },
    commit: { verification: { verified: true, reason: "valid" } } };
  assert.equal(trustedCommits([commit], 1, head), true);
  assert.equal(trustedCommits([{ ...commit, committer: { id: 49699333, login: "dependabot[bot]" } }], 1, head), true);
  for (const change of [{ author: { id: 1 } }, { committer: { id: 1 } },
    { commit: { verification: { verified: false, reason: "valid" } } },
    { commit: { verification: { verified: true, reason: "unsigned" } } },
    { sha: "b".repeat(40) }])
    assert.equal(trustedCommits([{ ...commit, ...change }], 1, head), false);
  assert.equal(trustedCommits([], 0, head), false);
  assert.equal(trustedCommits([commit], 2, head), false);
});

test("does not repeat a published review for the same SHA", () => {
  const approved = { id: 1, commit_id: head, state: "APPROVED", user: { login: "app-agentic-heaven-bot[bot]" } };
  const commented = { id: 2, commit_id: head, state: "COMMENTED", user: { login: "app-agentic-heaven-bot[bot]" } };
  assert.equal(botReview({ reviews: [approved] }, head).id, 1);
  assert.equal(botReview({ reviews: [commented] }, head).id, 2);
  assert.equal(botReview({ reviews: [approved, commented] }, head).id, 2);
  assert.equal(botReview({ reviews: [{ ...approved, commit_id: "b".repeat(40) }] }, head), undefined);
  assert.equal(botReview({ reviews: [{ ...approved, state: "DISMISSED" }] }, head), undefined);
  assert.equal(botReview({ reviews: [{ ...approved, user: { login: "ruanzerah" } }] }, head), undefined);
});

test("a completed merge is only accepted for the reviewed head", () => {
  assert.equal(alreadyMerged({ merged: true, head: { sha: head } }, head), true);
  assert.equal(alreadyMerged({ merged: true, head: { sha: "b".repeat(40) } }, head), false);
  assert.equal(alreadyMerged({ merged: false, head: { sha: head } }, head), false);
});

test("digest tracks the reviewed diff exactly", () => {
  const copy = structuredClone(files);
  assert.equal(digest(files), digest(copy));
  copy[0].patch = "@@ -9 +9 @@\n-old\n+other";
  assert.notEqual(digest(files), digest(copy));
});

test("rejects partial inventories, truncated patches and out-of-scope changes", () => {
  checkFiles(pr, files);
  assert.throws(() => checkFiles(pr, []));
  for (const change of [{ patch: null }, { additions: 3 }, { filename: ".github/workflows/dependency-review.yml" },
    { filename: "e2e/dependency-review.mjs" }, { status: "renamed" }])
    assert.throws(() => checkFiles(pr, [{ ...files[0], ...change }]));
  assert.throws(() => checkFiles(pr, [{
    filename: ".github/workflows/security.yml", status: "modified", additions: 1, deletions: 1,
    patch: "@@ -1 +1 @@\n-      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262\n+      - uses: actions/checkout@0000000000000000000000000000000000000000"
  }]));
});

test("review is pinned to the commit and line; instructions to the bot are not accepted", () => {
  const parse = data => parseReview(JSON.stringify(data), head, files);
  const parsed = parse(verdict);
  assert.equal(parsed.commit_id, head);
  assert.deepEqual(parsed.comments, []);
  const stored = { event: parsed.event, body: parsed.body, comments: parsed.comments };
  assert.equal(parseReview(JSON.stringify(stored), head, files).commit_id, head);
  const comment = { path: files[0].filename, line: 9, side: "RIGHT", body: "Incompatible change: restore the version and test the installation." };
  const reject = { ...verdict, event: "REQUEST_CHANGES", comments: [comment] };
  assert.equal(parse(reject).comments.length, 1);
  for (const change of [{ event: "MERGE" }, { body: "@dependabot merge" }, { commit_id: "other" },
    { event: "REQUEST_CHANGES" }, { comments: [comment] }, { event: "COMMENT", comments: [{ ...comment, line: 10 }] }])
    assert.throws(() => parse({ ...verdict, ...change }));
});

test("HTTPS only, without redirecting credentials or including the GitHub token in the prompt", async () => {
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

test("skip blocked retries and prioritize unreviewed PRs over previous approvals", async () => {
  const approval = { id: 11, commit_id: "head", state: "APPROVED", user: { login: "app-agentic-heaven-bot[bot]" } };
  const state = { reviews: [approval], reviewDecision: "APPROVED" };
  assert.equal(reviewAction(state, "head"), "retry");
  assert.equal(reviewAction({ ...state, threads: [{ isResolved: false }] }, "head"), "wait");
  assert.equal(reviewAction({ ...state, reviewDecision: "REVIEW_REQUIRED" }, "head"), "wait");
  assert.equal(reviewAction({ reviews: [{ ...approval, state: "DISMISSED" }] }, "head"), "analyze");
  async function* candidates() {
    yield { number: 1, prior: approval };
    yield { number: 2 };
  }
  assert.equal((await selectCandidate(candidates())).number, 2);
});
