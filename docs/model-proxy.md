# Model proxy

The model proxy is the single gateway for OpenAI-compatible provider traffic
and aliases. Compose setup is described in [Local operations](operations.md#docker-compose).

It runs as a separate container (`native/src/bin/model-proxy.rs`, seed in
`model-proxy/config.example.json`). Agents receive
`MODEL_PROXY_URL` and optionally one project `MODEL_PROXY_TOKEN`; provider
keys live only in the proxy environment or `0600` state in `model-proxy-data`.

- Routes: `/v1/chat/completions`, `/v1/responses`, `/v1/models`, `/health`
  and admin `/admin/*` protected by `MODEL_PROXY_ADMIN_TOKEN`. Streaming,
  tools, `reasoning_effort` injection and OpenAI Responses/Chat translation
  are supported.
- Aliases (`planner`, `worker-fast`, `worker-standard`, `worker-deep`,
  `reviewer`, `reviewer-deep`, `validator`, plus operator aliases) have
  ordered targets with fallback; the deterministic rule engine in the
  orchestrator chooses alias/effort and records the decision.
- Per-provider/per-project RPM, concurrency and bounded FIFO queue
  (`MODEL_PROXY_MAX_QUEUE`, `MODEL_PROXY_MAX_QUEUE_BYTES`). Usage is counted
  per project and exposed by `/admin/usage` and `/admin/status` as
  `requests`, `input_tokens`, `output_tokens`, `by_provider` and `by_alias`.
- Project maps use JSON, for example
  `MODEL_PROXY_PROJECT_TOKENS='{"alpha":"<random-alpha>"}'` and
  `MODEL_PROXY_PROJECTS='{"alpha":{"rate_limit_rpm":10,"max_concurrent":2}}'`.
  The admin token, the legacy `local` token and duplicate values cannot be
  used as project tokens. A token must be unique per project; usage files are
  `usage-<project_id>.json` (the legacy anonymous scope uses `usage.json`).
  When project tokens are configured, `/admin/usage` and `/admin/status` accept
  `x-model-project: <project_id>` to select one project and otherwise return
  the default scope plus a `projects` map. Unscoped `/admin/status` puts shared
  provider, alias and catalog metadata at the top level and returns only
  `{ "usage": ... }` per project. Scoped status includes the full view.
- Legacy access (unset or `0`): anonymous requests use a separate default
  scope; invalid credentials return 401. For authenticated installations,
  add `-f deploy/project-proxy.yml` to Compose or set
  `MODEL_PROXY_REQUIRE_PROJECT_TOKEN=1` directly on the proxy. The proxy
  refuses to start in that mode without a project configuration and rejects
  mode values other than `0` or `1`. All `/v1/*` routes, including model
  discovery, require a project bearer token; health stays public and admin
  still requires the admin token. The bearer token selects the project.
- **Opt-in 5xx behavior:** with `MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX=1`, a
  provider HTTP 500–599 on a chat or responses POST (including streaming
  before a successful stream starts) stops both retry and fallback. The proxy
  records the request once and returns the original status with
  `error.type=upstream_ambiguous`, omitting the provider body and
  `Retry-After`. The provider may already have accepted the request; disable
  automatic client retries for this error. Unset or `0` keeps the previous
  retry/fallback behavior; any value other than `0` or `1` fails startup.
  `deploy/docker-compose.yml` defaults it to `0`.

## Upgrade and rollback from releases with project budgets

1. Drain proxy traffic, stop `model-proxy` (for example, `docker compose …
   stop model-proxy` with your usual project name and Compose files), and keep
   the previous image or binary. With the proxy stopped, take a complete
   snapshot of `model-proxy-data` (or `MODEL_PROXY_DATA_DIR`), including
   `providers.json`, `aliases.json`, `catalog.json` and all `usage*.json` files
   that exist. Back up the deployment configuration, environment and seed file
   separately. Preserve file ownership and permissions. These backups can
   contain credentials: keep them in restricted storage, out of shell tracing,
   logs and version control.
2. Leave `MODEL_PROXY_PROJECT_TOKENS`, any inline project `token`,
   `MODEL_PROXY_REQUIRE_PROJECT_TOKEN`, `rate_limit_rpm` and `max_concurrent`
   unchanged. Remove only `budget_usd` from each entry in
   `MODEL_PROXY_PROJECTS` and drop the retired environment settings
   `MODEL_PROXY_BUDGET_USD`, `MODEL_PROXY_BUDGET_ALIAS` and
   `MODEL_PROXY_BUDGET_DEFAULT_OUTPUT_TOKENS`. The new proxy also accepts and
   ignores a lingering `budget_usd`, including zero. Budget enforcement and
   budget-driven alias selection no longer apply.
3. Start the new proxy on the same state and verify health, project access and
   the ordinary request/token counters in `/admin/status` before resuming
   traffic. Legacy cost and unpriced counters are dropped on load; each usage
   file is written in the new format when its scope next records usage. Cached
   models keep their capability metadata, but stale pricing is removed from
   the catalog on startup even when no provider can refresh it.

To roll back, drain and stop the new proxy and save its state separately if you
need its usage or admin changes. Restore the **complete pre-upgrade snapshot**
into an empty data directory or replacement volume, retaining ownership and
permissions; do not overlay it on the newer state. Restore the previous
deployment settings and start the previous binary or image on the restored
state. Verify health, project access and the pre-upgrade counters before
resuming traffic. The old proxy requires `cost_usd` in persisted usage and
refuses to start on usage files rewritten by the new proxy. Restoring the
snapshot restores counters and admin configuration as of the snapshot;
changes recorded after it are not carried over.

Admin API example (from a trusted operator shell):

```bash
ADMIN_TOKEN=$MODEL_PROXY_ADMIN_TOKEN
curl -s -H "Authorization: Bearer $ADMIN_TOKEN" http://127.0.0.1:4000/admin/status
curl -s -H "Authorization: Bearer $ADMIN_TOKEN" http://127.0.0.1:4000/admin/usage
curl -s -X POST -H "Authorization: Bearer $ADMIN_TOKEN" -H 'content-type: application/json' \
  http://127.0.0.1:4000/admin/providers \
  -d '{"id":"my-provider","base_url":"https://api.example.com/v1","wire":"chat","api_key_env":"MY_PROVIDER_API_KEY"}'
curl -s -X PUT -H "Authorization: Bearer $ADMIN_TOKEN" -H 'content-type: application/json' \
  http://127.0.0.1:4000/admin/aliases/worker-fast \
  -d '{"targets":[{"provider":"my-provider","model":"cheap-model","effort":"low"}]}'
curl -s -X POST -H "Authorization: Bearer $ADMIN_TOKEN" http://127.0.0.1:4000/admin/sync-catalog
```

The orchestrator reads `/admin/status` with the admin credential to evaluate
alias availability; if the proxy is unavailable the rule engine records the
check as unverified and continues deterministically. `claim_ticket` selects
and records the worker decision; operators can override per role via
`update_project` (`model_policy`) or `select_model` with an admin token.
