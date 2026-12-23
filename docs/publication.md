# Publication evaluation — 2026-12-21

**Public target:** [Agentic Heaven](https://github.com/ruanzerah/agentic-heaven).
The new repository preserves the Git history and development branches.
Migrated PRs require a new review. Our own code uses the MIT license;
dependencies and binaries keep their licenses. Check notices and redistribution
obligations before publishing images or packaging Pi-Bolt.

## Evidence and limits

- Base `9dfbb9a`. Gitleaks 8.30.1, 142 reachable commits in the local
  references, messages and 706 unique blobs. Five occurrences in versions of
  two tests: synthetic key from `github.rs` and repetition identifier
  from `phase_a.rs`. Tests now generate the key in memory with `openssl`
  and use a distinct identifier. No confirmed operational credential.
  Repeat `gitleaks git --log-opts="--all --full-history" --redact=100 .`
  and `gitleaks dir --redact=100 .` before each release. The first scan
  still points to the old versions. Check each alert.
- `npm audit` on the worker npm lockfile: zero alerts (the validator is
  Rust-only). RustSec:
  `RUSTSEC-2026-0459` fixed with `libsqlite3-sys` 0.39.1 via `rusqlite`
  0.41.1. `chrono` 0.4.46 in native is unmaintained
  (`RUSTSEC-2026-0543`); no corrective update indicated. Evaluate migration
  and compatibility of persisted dates by 2027-01-21 or before release.
- Review focused on configuration, CI, authorization boundaries and isolation.
  Remaining: line-by-line review, system dependencies of images,
  external binaries, logs, caches, issues, PRs, releases, remote references
  missing from this clone and account settings. A clean scan does not
  certify the absence of secrets or flaws.

## Publication and maintenance controls

1. Use a GitHub App installation limited to the project. Separate the authoring
   identity from the reviewer and administration. Do not copy keys to the new repo.
   Disconnect own runners and disable the local controller before
   any visibility change of the origin. A runner label does not
   control access. Review integrations, webhooks, variables and secrets.
2. Isolate projects per deployment. Versioned project profiles are implemented
   (operator-registered, approved and selected versions with `core` fallback and
   the sample preset; [profiles](profiles.md)), and project-owned worker stacks
   are declared and validated fail-closed ([stacks](stacks.md)). The base Compose
   stack still shares the default network and source cache and keeps the legacy
   single-worker default layout; optional U.4c overrides provide project volumes
   (new installations only), internal networks, per-project cache subpaths and
   log rotation, but local tests are not evidence of a deployed multi-project
   isolation. To share an installation, require proven isolation of checkouts,
   volumes, artifacts, Durable sessions, database, budget and MCP; test that
   project B does not read or change A's data, including after recovery, and
   complete the U.4e acceptance.
3. Enable private vulnerability reporting, secret scanning and push
   protection. In Actions, require approval for external contributions and keep
   the default token read-only. GitHub offers free minutes on standard
   runners for public repositories; storage and larger runners have
   their own policies. Do not expose the service to the Internet to open source the code.
4. With workflows on public `main`, validate a test PR, including from a
   fork. Check the ten checks. Import `.github/main.ruleset.json` into
   **Settings → Rules → Rulesets** at the target, checking existing rules.
   The file alone does not activate protection. Confirm blocking of direct push,
   deletion, force push, stale review and merge with incomplete CI.
   Enable **Allow auto-merge** only after testing the blocks.
5. For a branch already published at the target, run from a trusted copy
   `node e2e/open-draft.mjs ruanzerah/agentic-heaven feat/example "PR title"`.
   With `gh` authenticated, it returns the open PR or creates a draft with the
   `main` template. Fill in the description. After `gh pr ready`, check
   the checks and follow the [review procedure](ci.md#technical-review). An
   independent reviewer with write permission must check the diff and tests,
   approve the last push and resolve discussions. With an author bot, the owner can
   review. If the owner is also the only reviewer and author, the rule will block
   the merge. To queue the merge conditioned on the rules, use
   `gh pr merge NUMBER --auto --merge --match-head-commit REVIEWED_SHA`
   per the [App procedure](../AGENTS.md#ci-and-integration).

References: [Actions billing](https://docs.github.com/en/billing/concepts/product-billing/github-actions),
[rulesets](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/about-rulesets),
[Actions security](https://docs.github.com/en/actions/reference/security/secure-use).
