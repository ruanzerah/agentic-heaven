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
  `reviewer`, `reviewer-deep`, `validator`, `budget`, plus operator aliases)
  have ordered targets with fallback; the deterministic rule engine in the
  orchestrator chooses alias/effort and records the decision.
- Per-provider/per-project RPM, concurrency and bounded FIFO queue
  (`MODEL_PROXY_MAX_QUEUE`, `MODEL_PROXY_MAX_QUEUE_BYTES`). Budget is tracked
  per project; models without pricing fail with `402 pricing_missing` when a
  budget is active; exhausted budget allows only the budget alias (default
  `budget`).
- Project maps use JSON, for example
  `MODEL_PROXY_PROJECT_TOKENS='{"alpha":"<random-alpha>"}'` and
  `MODEL_PROXY_PROJECTS='{"alpha":{"budget_usd":25,"rate_limit_rpm":10,"max_concurrent":2}}'`.
  The admin token and `local` are reserved. A token must be unique per
  project; usage files are `usage-<project_id>.json`.
- Legacy access (unset or `0`): anonymous requests use a separate default
  budget; invalid credentials return 401. For authenticated installations,
  add `-f deploy/project-proxy.yml` to Compose or set
  `MODEL_PROXY_REQUIRE_PROJECT_TOKEN=1` directly on the proxy. The proxy
  refuses to start in that mode without a project configuration and rejects
  mode values other than `0` or `1`. All `/v1/*` routes, including model
  discovery, require a project bearer token; health stays public and admin
  still requires the admin token. The bearer token selects the project.
- **Opt-in 5xx behavior:** with `MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX=1`, a
  provider HTTP 500–599 on a chat or responses POST (including streaming
  before a successful stream starts) stops both retry and fallback. The proxy
  records the estimated usage once, releases the reservation and returns the
  original status with `error.type=upstream_ambiguous`, omitting the provider
  body and `Retry-After`. The provider may already have accepted the request;
  disable automatic client retries for this error and reconcile provider
  usage before resubmitting. The estimate does not establish actual billing.
  Unset or `0` keeps the previous retry/fallback behavior; any value other
  than `0` or `1` fails startup. `deploy/docker-compose.yml` defaults it to
  `0`.

Admin API example (from a trusted operator shell):

```bash
ADMIN_TOKEN=$MODEL_PROXY_ADMIN_TOKEN
curl -s -H "Authorization: Bearer $ADMIN_TOKEN" http://127.0.0.1:4000/admin/status
curl -s -X POST -H "Authorization: Bearer $ADMIN_TOKEN" -H 'content-type: application/json' \
  http://127.0.0.1:4000/admin/providers \
  -d '{"id":"my-provider","base_url":"https://api.example.com/v1","wire":"chat","api_key_env":"MY_PROVIDER_API_KEY"}'
curl -s -X PUT -H "Authorization: Bearer $ADMIN_TOKEN" -H 'content-type: application/json' \
  http://127.0.0.1:4000/admin/aliases/worker-fast \
  -d '{"targets":[{"provider":"my-provider","model":"cheap-model","effort":"low"}]}'
curl -s -X POST -H "Authorization: Bearer $ADMIN_TOKEN" http://127.0.0.1:4000/admin/sync-catalog
```

The orchestrator reads `/admin/status` with the admin credential to evaluate
availability/budget; if the proxy is unavailable the rule engine records the
check as unverified and continues deterministically. `claim_ticket` selects
and records the worker decision; operators can override per role via
`update_project` (`model_policy`) or `select_model` with an admin token.
