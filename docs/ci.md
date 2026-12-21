# CI for a phase

1. Open the PR as a draft. Run the local suites during implementation.
   The PR workflow considers only the `main` base. In draft the nine
   jobs are skipped, without allocating runners. Chained PRs must wait
   in draft until the previous phase is integrated and the base changes to `main`.
2. After local tests and independent review, mark the PR as
   ready for review. This triggers the full suite. Each new push
   on this ready PR cancels the previous run and tests the new commit.
   Returning to draft cancels the run in progress. To test a new
   base without a new commit, return to draft and mark the PR as ready.
3. Before merging, in a trusted copy with `gh` authenticated for
   reading PRs and Actions, run `node e2e/verify-pr-ci.mjs NUMBER`.
   Require zero exit status and use the printed SHA as the merge condition
   (`--match-head-commit` in the GitHub CLI). Also check the independent
   review on the same commit. Stop on failure, lack of
   entitlement or base change. A skipped run does not approve the delivery.
4. After the merge, the suite runs on `main`. These pushes do not cancel
   other tests. Update the base of the next PR before deleting the
   previous branch and confirm that the new base was incorporated.

The verifier queries the nine jobs and compares the test checkout SHA
with the current GitHub merge. It does not merge or grant permissions.
It is an operator check; other clients and the GitHub interface
depend on the protection rules configured on the server.

## GitHub Actions

The target uses exclusively GitHub-hosted `ubuntu-24.04`. The nine
jobs of `infra-ci` and the `security` check run on ready PRs to `main` and
on pushes to `main`. The security audit also runs weekly.
No local runner, API registration or administration token is required.
The local verifier checks the nine functional jobs; also check `security`
and the independent approval in the `main` rules.

To open a draft from a published branch, use
`node e2e/open-draft.mjs ruanzerah/agentic-heaven feat/example "Title"`.
Fill in the template before releasing the review. See [publication](publication.md).

## Technical review

The operator requests the independent review of the diff between the base and head
of the PR. GitHub Actions runs the checks; the agent review is started
separately. Record both SHAs and indicate which tests were run,
with links to the corresponding run. Separate historical evidence from
results obtained on the reviewed version.

For each problem, comment on the changed line or include a permalink
to `file:line` at the reviewed SHA. Describe:

- the input or event sequence that triggers the problem;
- the behavior observed in the code, the expected result and the impact;
- the severity, whether it blocks the merge and why;
- the proposed fix and a test that would fail before it.

Identify hypotheses and analysis limitations. If there are no findings, record
the verified behaviors and coverage gaps. Avoid recommendations
based only on file names or description titles.

Use `REQUEST_CHANGES` for blocking failures, `COMMENT` when evidence is missing
to decide and `APPROVE` only with a favorable review and confirmed checks.
If the base or head changes, revalidate the diff before publishing through the GitHub App.
