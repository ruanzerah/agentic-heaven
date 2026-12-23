# Versioned project profiles (Phase U.4a)

Profiles separate project-specific configuration from the orchestrator core.
The core works with an empty Linux repository and no game configuration: when
a project has no selected profile, the built-in `core` v1 profile supplies
generic prompts, no validation phases, no database requirement and no extra
permissions.

## Storage and approval

Profiles are stored per project in the `profiles` table keyed by
`(project_id, profile_id, version)`. A registered version starts as `pending`
and is immutable:

- Registering the same version with identical content is idempotent.
- Registering the same version with different content returns `conflict`.
- Only an operator (`admin`) can register, list, get, approve, select or
  archive a profile. Worker, reviewer, PM, validator and workspace operator
  tokens receive `forbidden`; the `workspace_operator` role is limited to
  project lifecycle and owner-scoped workspace tools.

Selecting a profile requires an `approved` version. The selection copies the
approved profile body into the project snapshot (`projects.profile_id`,
`projects.profile_version`, `projects.profile_json`) and is recorded in the
audit log. Commands, prompts, validation phases, database requirements and
permission lists in a PR, a repository file or an ordinary project update are
never treated as an approved profile; only the operator-approved stored
version can become effective.

Stored profile rows and selected project snapshots are validated fail-closed
when read: the body must satisfy the profile schema and role baselines, the
recomputed `content_hash` must match, snapshot metadata must match the project
columns and the approved stored profile row must agree with the snapshot.
Corrupted or tampered rows or snapshots return `internal_error` and are not
used to execute commands or validation phases. Malformed permission shapes
(for example a role mapped to a string instead of a tool list) are rejected at
registration and selection. Role-exclusive tools still return the fatal
`forbidden` error for the wrong role even when a restricted profile omits
them; `profile_forbidden` is reserved for tools the caller's role is allowed
to use.

## MCP tools

- `register_profile` — admin registers `{profile_id, version, profile}` as
  `pending` and stores a `content_hash`.
- `list_profiles` — admin lists profiles, optionally filtered by `profile_id`
  and `status` (`pending`, `approved`, `archived`).
- `get_profile` — admin returns one version, including `content_hash` and
  approval metadata.
- `approve_profile` — admin approves a `pending` version. Re-approving an
  `approved` version is idempotent.
- `select_project_profile` — admin selects an `approved` version as the
  project's effective snapshot.
- `archive_profile` — admin retires a version that is not currently selected
  by the project. Archived versions cannot be approved, selected or
  re-registered; archiving an already archived version is idempotent.

Every claim result (including `claimed: false` from `claim_review` and
`claim_validation`) and `list_projects` returns the project's
`effective_profile` object. The object below shows the response metadata;
its profile fields (`prompts`, `commands`, `database`, `validation`,
`permissions`) form a valid profile body when the metadata keys are omitted.

```json
{
  "profile_id": "sample",
  "version": 1,
  "status": "approved",
  "source": "snapshot",
  "content_hash": "<sha256>",
  "display_name": "Sample Project",
  "prompts": {"worker": "...", "reviewer": "...", "pm": "..."},
  "commands": {"build": "...", "test": ["..."], "ci": "...", "smoke": "..."},
  "database": {"required": true, "engine": "mariadb", "env": ["WORKER_DB_HOST"]},
  "validation": {
    "required": true,
    "phases": [{"name": "build", "kind": "build", "cmd": "make build"}]
  },
  "permissions": {
    "worker": [
      "list_projects", "claim_ticket", "get_tickets", "renew_lease",
      "release_lease", "open_pr", "list_prs", "wait_for_ci", "post_chat"
    ]
  }
}
```

Without a selected profile, `effective_profile` has `profile_id: "core"`,
`version: 1`, `source: "builtin"` and generic prompts. Legacy project
`validation_config`, `ci_config` and `smoke_test_cmd` continue to apply when no
profile is selected. Once a profile is selected, its approved snapshot is
authoritative: effective validation phases come from `profile.validation`, the
CI command comes only from `profile.commands.ci`, and the CLI `smoke-run`
command comes only from `profile.commands.smoke`. When the selected profile has
no CI command, no legacy `ci_config` command runs; when it has no smoke
command, legacy `smoke_test_cmd` does not run. `request_validation` and
`claim_validation` reject a selected profile without validation phases with
`validation_error` instead of dispatching an empty validation to the
validator.

## Profile body

- `display_name` (required): human-facing project profile name.
- `prompts`: optional `worker`, `reviewer` and `pm` strings. Consumers fall back
  to generic project prompts when a key is missing.
- `commands`: optional `build`, `test`, `lint`, `smoke` and `ci` entries. Each
  entry is a non-empty shell string or an argv array of non-empty strings.
- `database`: `required` boolean, `engine` name and `env` restricted to
  `WORKER_DB_HOST`, `WORKER_DB_PORT`, `WORKER_DB_NAME`, `WORKER_DB_USER` and
  `WORKER_DB_PASSWORD`.
- `validation`: same shape as the project validation configuration; phases are
  validated by kind (`build`, `lua`, `server`, `visual`, `smoke`).
- `permissions`: optional per-role tool-name lists (`worker`, `reviewer`, `pm`,
  `validator`, `owner`). When present for the caller's role, a project-scoped
  call (including project-less tools such as `list_projects`, checked against
  the caller token's project) must be in the intersection of the static role
  surface and the approved profile list. Absent roles keep the static role
  surface. A profile permission denial returns `profile_forbidden`, a
  non-fatal tool error distinct from the role/scope `forbidden` error.

  Registration rejects a permission list that omits any tool the role needs at
  runtime (`validation_error`):
  - `worker`: `list_projects`, `claim_ticket`, `get_tickets`, `renew_lease`,
    `release_lease`, `open_pr`, `list_prs`, `wait_for_ci`, `post_chat`.
  - `reviewer`: `claim_review`, `review_pr`, `release_review`.
  - `validator`: `claim_validation`, `register_artifact`, `record_validation`.
  - `pm`: `list_projects`, `create_ticket`, `get_tickets`, `update_ticket`,
    `update_ticket_status`, `read_chat`, `post_chat`, `list_prs`,
    `get_pr_diff`, `wait_for_ci`, `list_approvals`, `list_validations`,
    `list_review_tasks`, `list_merge_queue`, `list_artifacts`, `read_artifact`,
    `log_private_note`, `list_decisions`, `select_model`, `list_files`,
    `read_file`, `search_code`.
  - `owner`: `list_projects`, `get_tickets`, `list_prs`, `get_pr_diff`,
    `wait_for_ci`, `list_approvals`, `decide_approval`,
    `update_ticket_status`, `list_validations`, `list_review_tasks`,
    `list_merge_queue`, `list_artifacts`, `read_artifact`, `list_decisions`,
    `read_chat`, `post_chat`.

## Presets and operator flow

- [`profiles/core/1.json`](../profiles/core/1.json) — generic Linux profile;
  its body matches `builtin_core_profile()` and is covered by a parity test.
- [`profiles/sample/1.json`](../profiles/sample/1.json) — sample prompts,
  commands, MariaDB environment requirements and build/Lua/server/visual/smoke
  validation phases matching the Rust E2E fixture (`e2e-fixture check`).

Register, approve and select a preset as the operator:

1. `register_profile` with `profile_id`, `version: 1` and the preset JSON as
   `profile`.
2. Review `get_profile` / `list_profiles` and check `content_hash`.
3. `approve_profile` for that exact version.
4. `select_project_profile` for that exact version.

Profiles are immutable per version; publish changes as a new version and
select it after approval. This keeps a rollback to the previous approved
version explicit and auditable.

The host CLI `deploy/ah up` automates this flow for the profile named in the
project TOML (`core` or `sample`): bootstrap registers version 1, approves it
and selects it for the project without echoing tokens or overwriting secret
values. Selecting a profile in the CLI does not bypass the orchestrator's
approval rules; the operator-owned admin token performs each step explicitly.

## Profiles versus project stacks

Approved operator profiles define prompts, commands, validation phases,
database env requirements and permissions. A project-owned stack is a separate
declaration in the repository (root `Dockerfile` and/or compose plus optional
`.agentic-heaven/stack.json`); see [`stacks.md`](stacks.md). Profiles do not
embed stack secrets, service values or container definitions, and the stack
manifest contains no credentials: it only declares service names/roles and
endpoint host/port environment variable names and ports, validated fail-closed
and propagated by the platform.
