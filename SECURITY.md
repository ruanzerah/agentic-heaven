# Security

To report a problem, use **Security → Report a vulnerability** when
available or contact the maintainer privately. Do not publish credentials,
raw logs, ticket data or reproductions with real data in issues.
Include the version, component, impact and how to confirm the fix in an
isolated environment. Revoke exposed credentials immediately.

This software assumes a trusted operator on Linux. Keep MCP, Console and
model-proxy on private networks. Use distinct tokens per role, project and
environment, and a separate model-proxy project token per project. Workspace
operator tokens and role/project tokens are stored as hashes, but a token
still grants access to every operation allowed to its role and project;
rotate or revoke them when leaked, and never put them in URLs, logs or
committed files. The model-proxy admin token and project provider keys live
only in the proxy environment or its `0600` state; the orchestrator owns
GitHub App credentials. Do not pass provider or GitHub App credentials to
agents.

The agent process executes project code and receives access to the
development database. Use disposable data. Do not give the agent host
access, the Docker socket, GitHub App keys, provider keys or production
secrets. The orchestrator has no Docker socket and validates project stacks
fail-closed without executing repository code, but it does not build,
start or isolate stack containers; deployment must enforce the validated
descriptor without exposing the host. The baseline Compose shares the
read-only source cache between agents and validator. A read-only mount still
allows reading; use the optional project cache override only where its
pre-seeded subpath layout and Engine/Compose support are in place. Read-only
container roots, dropped capabilities, internal networks and log labels
reduce risk but are not a boundary between mutually untrusted projects.

For projects from different owners, use separate installations, credentials,
networks, volumes and caches. Do not use the stack as a public service for
multiple clients.

SQLite backups and manifests can contain tickets, tokens as hashes, private
notes, audit data and project state. Restrict access to backup files and verify
their provenance before restoring. `verify-backup`
and `simulate-restore` never open the live database, and restore apply takes
the same advisory lock as `serve`; the Compose helper additionally requires
the orchestrator container to be stopped. Volume replacement is destructive
and legacy-only, requires all confirmation flags and does not verify archive
provenance. Never use `docker compose down -v` to clean up.

The CI sandbox runs inside the orchestrator container with Bubblewrap
namespaces, the seccomp profile in `deploy/`, rlimits and quota tmpfs, and
currently depends on a delegated host cgroup v2 (`deploy/setup-ci-cgroup.sh`);
CI fails closed without it. A container-contained sandbox that requires no
host cgroup delegation or AppArmor profile is the target of a separate slice
and is not active.

The U.4 code described in [README.md](README.md) has local tests only unless
GitHub shows passing checks and an independent review for the exact head SHA.
Do not assume hosted CI, external approval or production Pi-Bolt support from
this document. Q remains the default worker runtime.

External contributions must run only on disposable hosted runners, without
secrets, and use the contributor's own identity; do not install keys in the
checkout or expose the broker to contribution code. Keep the
review-publication credential out of the environment that analyzes the diff
or executes PR code. Before publishing, confirm the reviewed base and head
and link the review to the SHA with `commit_id`.
