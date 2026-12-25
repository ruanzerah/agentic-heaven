# Security

To report a problem, use **Security → Report a vulnerability** when
available or contact the maintainer privately. Do not publish credentials,
raw logs, ticket data or reproductions with real data in issues.
Include the version, component, impact and how to confirm the fix in an
isolated environment. Revoke exposed credentials immediately.

This summary points to the canonical guarantees in
[docs/rules.md](docs/rules.md); those invariants take precedence.

## Trust model summary

- **Scope and secrets (I1, I2):** assume a trusted operator on Linux and keep
  MCP, Console and model-proxy on private networks. Use distinct tokens per
  role, project and environment and a separate model-proxy project token per
  project. Worker role tokens and workspace-operator tokens are stored as
  hashes, but a token grants every operation allowed to its role and project;
  rotate or revoke leaked tokens promptly. Workspace-operator tokens rotate
  and revoke by `operator_id`; worker role tokens rotate by reissuing the same
  `(project_id, worker_id)` and are revoked for all workers when a project is
  archived (per-worker revocation is not exposed). Never put tokens in URLs,
  logs or committed files. The model-proxy admin token and provider keys live
  only in the proxy environment or its `0600` state; the orchestrator owns
  GitHub App credentials. Never pass admin, provider or GitHub App credentials
  to agents. Console receives only its scoped orchestrator token
  (workspace-operator or legacy fixed-project owner token); its browser UI
  keeps the access token in memory and sends it only in headers.
- **Project separation (I1):** projects from different owners require separate
  installations, credentials, networks, volumes and caches. Do not use the
  stack as a public service for multiple clients.
- **Agent execution (I2, I3, I8):** the agent executes project code and
  receives access to the development database; use disposable data. Agents
  receive a sanitized environment, no host access, no Docker socket, no
  GitHub App or provider keys and no production secrets; only the supervisor
  holds the worker's scoped MCP token, and the agent runs as UID/GID `10001`.
  The orchestrator validates project stacks fail-closed without executing
  repository code, but does not build, start or isolate stack containers;
  deployment must enforce the validated descriptor without exposing the host.
  The baseline Compose shares the read-only source cache between agents and
  validator; a read-only mount is still readable. Use the optional
  [project cache](docs/upgrades/u4c-cache.md) override only where its
  pre-seeded `repos/<project_id>` subpath layout and Engine/Compose support
  for volume subpaths and `!override` are in place. Read-only roots, dropped
  capabilities, internal networks and log labels reduce risk but are not a
  boundary between mutually untrusted projects.
- **Validation and CI (I6, I8):** validation is deterministic, independent of
  agents and bound to the exact reviewed `head_sha`; terminal results are
  immutable. The CI sandbox uses Bubblewrap
  namespaces, the seccomp profile in `deploy/` and process/rlimit/container
  controls, and fails closed if required isolation is unavailable. The current
  backend requires a delegated cgroup v2 and the documented AppArmor setup on
  hosts that restrict unprivileged user namespaces.
- **Backup and restore (I9):** SQLite backups and manifests can contain
  tickets, hashed tokens, private notes, audit data and project state. Restrict
  access and verify provenance before restoring. `verify-backup` and
  `simulate-restore` never open the live database; restore apply acquires the
  same non-blocking advisory lock on `<db>.lock` as `serve` and fails while
  the service or another restore runs, holds an exclusive SQLite lock on an
  existing target, preserves a pre-restore copy and uses atomic replacement
  with WAL/sidecar cleanup; the Compose helper additionally requires the
  orchestrator container to be stopped. Volume replacement is
  destructive, legacy-only, requires all confirmation flags and does not
  verify archive provenance. Never use `docker compose down -v`. Local backup
  and restore are required; copying backups off-host is optional.
- **Delivery governance (I12):** external contributions must run only on
  disposable hosted runners, without secrets, using the contributor's own
  identity; do not install keys in the checkout or expose the broker to
  contribution code. Keep the review-publication credential out of the
  environment that analyzes the diff or executes PR code. Before publishing,
  confirm the reviewed base and head, link the review to the exact head SHA
  with `commit_id`, and require independent review plus all ten required
  checks on that SHA.

This document describes guarantees, not hosted CI status. Verify GitHub checks
and an independent review for the exact head SHA before relying on a branch.
Real-deployment runs are optional validation; Q remains the default worker
runtime and Pi-Bolt is opt-in.
