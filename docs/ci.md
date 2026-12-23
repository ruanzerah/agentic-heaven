# CI for a phase

1. Open the PR as a draft. Run the local suites during implementation.
   The PR workflow considers only the `main` base. In draft the nine
   jobs are skipped, without allocating runners. Chained PRs must wait
   in draft until the previous phase is integrated and the base changes to `main`.
2. After local tests and independent review, mark the PR as
   ready for review. This triggers the full suite. Each new push
   on this ready PR cancels the previous `CI` run and tests the new
   commit. Returning to draft cancels the in-progress `CI` run;
   `security` has no `converted_to_draft` trigger and no concurrency
   cancellation. To test a new base without a new commit, return to draft
   and mark the PR as ready.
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
jobs of `CI` run on ready PRs to `main`, on pushes to `main` and
weekly on `main` (Mondays at 03:37 UTC); `CI` can also be dispatched
manually through **Actions → Run workflow**. The `security` check runs on
non-draft PRs opened, reopened, synchronized or marked ready for review, on
pushes to `main`, and weekly on `main` (Mondays at 06:16 UTC), but only when
the repository is public; it has no manual dispatch. In the public target,
the live `main` ruleset requires ten status contexts: the nine functional jobs
(including `integration`) plus `security`.

The helper resolves the latest signed stable Pi-Bolt release
dynamically without a pinned version or hash, so the scheduled `CI`
run detects upstream Pi-Bolt releases that break the worker or E2E tests even
without a new commit. No local runner, API registration or administration
token is required. The local verifier checks the nine functional jobs; also
check `security` and the independent approval in the `main` rules.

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

## Dependabot review

`.github/dependabot.yml` configures weekly version updates for Cargo, npm,
Docker and Compose images and GitHub Actions, with security updates handled
separately. Compatible minor and patch updates are grouped; Pi packages under
`@earendil-works/*` are updated together because they share exact lockstep
versions, and major base-image or general dependency updates open separate PRs.
Every Dependabot PR runs the same required CI and audit checks before review;
workflow-file updates from the `github-actions` ecosystem are outside the
automatic workflow allowlist and still require manual review. Pi-Bolt has no
package manifest in this repository: `e2e/bolt-runtime.sh`
resolves the latest signed release dynamically and the scheduled `CI` run
validates it on `main`.

GitHub checks versions on Mondays (08:00–10:00 UTC-3) and handles
security alerts separately. The **Dependency review** workflow runs on `main`
every three hours or via **Actions → Run workflow**, without OpenCode. It
processes at most one eligible PR per run. The provider may bill per call.
Disable the workflow to stop new calls.

In **Settings → Environments → dependency-review**, restrict the environment to
the `main` branch with a deployment branch policy and register as
**Environment secrets**:

| Name | Content |
| --- | --- |
| `REVIEW_BASE_URL` | HTTPS URL reachable by the runner, including the API prefix, for example `https://api.example.org/v1`. The client appends `/chat/completions`. |
| `REVIEW_API_KEY` | Dedicated model key, with a spending limit. |
| `REVIEW_MODEL` | Model ID at the OpenAI Chat Completions-compatible provider. |
| `REVIEW_APP_CLIENT_ID` | Client ID of `app-agentic-heaven-bot`. |
| `REVIEW_APP_PRIVATE_KEY` | App PEM key. Revoke and replace if exposed. |

Do not register these values as repository secrets: repository secrets are
available to all jobs. The environment must not require manual approvers,
because the workflow runs on schedule; the branch restriction is enough.

Analysis runs in the `prepare` job with the `dependency-review` environment,
without the App secret in the step that calls the model and without a write
credential. Only the three model secrets are mapped into the analysis step, and
only the public diff is sent to the provider. The publication job runs on another
runner, in the same environment, and does not receive the model secrets in the
publication step: it maps only the App credentials. It downloads the review,
re-reads the PR and diff, checks the digest, revalidates the format and only
then publishes through the App. A tampered review or one pinned to another SHA
is rejected.

Because both jobs use the same environment, workflow changes can alter secret
mapping. Therefore any change under `.github/workflows/` is outside the
automatic allowlist and requires manual review; the App token receives
`contents: write` and `pull-requests: write`, not workflow write permission.

Do not save values in Git, PR descriptions or logs. The App key allows creating
tokens for its installations: carefully review any workflow with access to the
environment.

The review requires a Dependabot PR from the origin, commits with author
`dependabot[bot]` and valid verification (GitHub may use `web-flow` as
committer), ten green checks, an up-to-date base and that CI and audit were
triggered by Dependabot itself (`triggering_actor`). The audit must prove
checkout of the current test merge. Before approving, the workflow checks the
aggregate decision and discussions: with requested changes or a pending
discussion, an APPROVE becomes a COMMENT. After publishing and revalidating
everything, it merges immediately with the verified SHA; it does not schedule a
later merge. If protection requires extra approval for the change, the merge is
rejected and the PR is left to the owner. A review already published for the same
SHA avoids a new model call: if it is APPROVE, the workflow only revalidates and
retries the merge when the aggregate decision is APPROVED and discussions are resolved.
Unreviewed PRs take priority. Retries rotate by workflow run number. Both jobs
ignore dismissed reviews. If the latest active review is COMMENT or REQUEST_CHANGES, it waits for a new commit
or manual intervention. No AI result replaces GitHub protections.

Use manual review for large diffs (more than 60 thousand serialized characters),
incomplete diffs, new files or files outside the allowlist, including any
change under `.github/workflows/`. Dependabot updates to Actions require review
and merging by the owner; the token used in this workflow does not receive
workflow write permission. If the provider fails, check the secrets of the
`dependency-review` environment and support for `finish_reason: stop`, then run
again.
