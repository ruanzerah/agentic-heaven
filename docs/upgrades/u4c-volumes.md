# U.4c: private volumes for new installations

Use `deploy/project-volumes.yml` **only before the first start** of a new
installation. It changes Docker volume names. It cannot adopt or migrate
existing data. Applying it to a running stack could leave the orchestrator
with active leases while workers start with empty recovery state.

1. Choose a unique, stable Compose project name (`-p`) on the Docker host.
   Set `WORKER1_PROJECT_ID`, `WORKER2_PROJECT_ID`, `VALIDATOR_PROJECT_ID`,
   `REVIEWER_PROJECT_ID` and `PM_PROJECT_ID` from trusted operator configuration.
   Use registered IDs and matching scoped credentials. Empty or unset IDs
   resolve to `exodus`. Use distinct worker agent IDs even for the same project.
2. Example from the repository root (replace `my-stack` throughout):

   ```sh
   dc() { docker compose -p my-stack -f deploy/docker-compose.yml -f deploy/project-volumes.yml "$@"; }
   dc --profile second config --quiet
   dc --profile second config --format json | jq -r '.volumes[].name'
   ```

   Compare names against `docker volume ls -q`. Stop if any already exist
   before initial provisioning. Compose can reuse an existing named volume.
   Check both worker assignments even in single-worker mode: the orchestrator
   always mounts both inboxes. Omit `--profile second` for single-worker use.
   Preserve the same namespace and file list for every operation, including
   backups. Inventory actual Docker names instead of assuming legacy names.
3. Verify the mounts before accepting work. For example, worker 1 assigned
   to `alpha` uses `my-stack.worker-1-data.alpha` for `/data` (including
   Durable sessions), plus separate `db`, `workspace` and `inbox` volumes.
   Worker 2 has its own set even for `alpha`. Validator work and artifacts,
   reviewer work, and PM work and state follow their respective assignments.
   The orchestrator retains both inboxes and read-only access to the current
   validator artifacts. Its database, source cache and proxy storage retain
   their original names. Add the [cache](u4c-cache.md) and [network](u4c-networks.md)
   overrides separately and follow their prerequisites for multi-project use.

## Reassignment and rollback

Changing a project ID selects different storage. Old inboxes and artifacts
can become inaccessible to the control plane. Returning to a previous ID
can reopen stale state. Changing an agent ID alone keeps the slot's storage.
Do not rotate live assignments. Drain all jobs, stop affected services including
the orchestrator, and verify a consistent backup of every volume and the
assignment map before planning any change. Reconcile pending claims, leases,
external effects, artifacts and inbox deliveries before resuming. Keep historical
volumes; never use `down -v`. No automated reassignment is provided.

For rollback, keep services stopped and restore the last consistent images,
configuration (including this override), assignments and matching data together.
Removing this file selects different storage and is safe only if discarding
an unused installation. Never start two stacks against the same state.
