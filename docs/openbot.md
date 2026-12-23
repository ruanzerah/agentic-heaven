# OpenBot UI

OpenBot is a stateless operator adapter in its own container (frontend in
`openbot/public/`, backend in `native/src/bin/openbot.rs`). It stores no
domain state; stopping it does not affect the control plane, tickets or git.

- **Modes:** workspace mode (`OPENBOT_WORKSPACE_TOKEN`, `wop_` prefix) takes
  precedence over fixed-project mode. In workspace mode each request carries
  an explicit `project_id`; domain routes return HTTP 400 when it is missing
  and mutations return `X-OpenBot-Project`. Legacy mode uses `OWNER_TOKEN`
  and `OPENBOT_PROJECT_ID`; a token for one fixed project is rejected with
  401 by another fixed-project instance.
- **UI behavior:** the Workspace UI selects, creates, edits and archives
  projects, shows a persistent active-project banner, uses native `<dialog>`
  confirmations for ticket promotion, approval decisions and project
  mutations, and keeps archived projects read-only. Switching projects
  synchronously clears tickets, status/PRs, counters, approvals, artifacts,
  chat/editor drafts and unsent selections; pending or failed responses for
  the previous selection cannot render old data. Project creation
  auto-selects the new project, while a manual selection made during a
  post-create list refresh is preserved. Project editing can update
  `repo_path` (rejected with 409 once tickets or PRs exist) and request
  `refresh_stack` for read-only stack rediscovery; host config, `.env`,
  resource limits and Docker lifecycle remain in `deploy/ah` on the host.
  The browser stores only the selected `project_id` in `localStorage`; the
  access token stays in memory and is sent only in the `Authorization` header
  (the server also accepts `x-openbot-token` for existing clients), never in
  query strings.
- **API:** `GET /health`; `GET /api/status`; `GET/POST /api/chat`;
  `GET /api/approvals`; `POST /api/approvals/decide`;
  `GET /api/tickets`; `POST /api/tickets/:id/ready`; `GET /api/prs`;
  `GET /api/prs/:id/diff`; `GET /api/artifacts` and
  `GET /api/artifacts/:id[/content]` (safe image mime, decoded base64,
  `nosniff` and sandbox CSP); project lifecycle routes
  `GET /api/projects`, `GET /api/project?project_id=...`,
  `POST /api/projects`, `PATCH /api/projects/:id`,
  `POST /api/projects/:id/archive`. Errors map to 400/401/403/404/409/502
  without taking OpenBot down; `/health` and the UI still serve when the
  control plane is down at boot.
- **Rendered UI test:** [openbot/test/rendered/README.md](../openbot/test/rendered/README.md)
  documents the optional test, run separately from the Rust integration suite
  (`cargo test --locked --manifest-path native/Cargo.toml --test openbot`):
  `OPENBOT_BIN="$PWD/native/target/debug/openbot" sh openbot/test/rendered/run.sh`.
  It needs Bubblewrap, Xvfb, xauth, Mesa, `electron44` and unprivileged user
  and network namespaces; the renderer is sandboxed with loopback-only access
  and the test fails if namespaces or the sandbox are unavailable. It
  verifies fixed-project cross-token 401, workspace switching with held
  responses, clearing of old views/drafts, cleared state on network failure
  and retry, and preserved manual selection during post-create refresh. It
  uses a local MCP fixture: it does not by itself prove orchestrator
  authorization or ticket mutation behavior, which are covered by the
  OpenBot unit/HTTP tests and Rust tests.
