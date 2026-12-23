# U.4c: project-specific source cache mounts

`deploy/project-cache.yml` is an optional Compose override for installations
with a pre-seeded Git cache. Each worker and the validator mount just their
own `repos/<project_id>` directory read-only at `/workspace-src/repos/<project_id>`.
The orchestrator keeps its complete workspace. The override replaces the
worker source setting even if the legacy `WORKER_SOURCE_REPO` is set.

## Before starting consumers

1. Drain active jobs and take a [verified backup](u4b.md). Keep the Compose
   project name and volume inventory unchanged. Keep each existing worker slot
   and validator assigned to its original project. Private data, database,
   inbox, checkout and artifact volumes still follow service names. Never
   repurpose them for another project. Network isolation is separate.
2. Use trusted operator configuration only. Set `WORKER1_PROJECT_ID`,
   `WORKER2_PROJECT_ID` (when using the second worker) and `VALIDATOR_PROJECT_ID`
   to the exact registered IDs matching their scoped tokens. Unset or empty
   values default to `exodus`. Never interpolate paths or values supplied by
   project code. Use Docker Engine and Compose versions supporting volume
   subpaths and `!override` (tested with Engine 29.10.2 and Compose 5.8.1).
3. With consumers stopped, seed each repository in the control plane using
   [sync-repo](../../README.md) with `--direction pull` and workspace root
   `/data/workspace`. Check that `repos/<project_id>` is an existing, real Git
   directory with the expected origin and base commit. The subpath must exist
   before container creation. An empty directory or a worker-only source path
   cannot bootstrap this layout. Recreate consumers if a cache directory is
   replaced or restored.
4. From the repository root, validate the merged configuration without printing
   secrets. Keep both files in order for all subsequent Compose operations:

   ```bash
   dc() { docker compose -f deploy/docker-compose.yml -f deploy/project-cache.yml "$@"; }
   dc --profile second config --quiet
   ```

5. Before processing tickets, check the mount as the agent UID. For example,
   with worker 1 assigned to `alpha` and another cache named `beta`:

   ```bash
   dc run --rm --no-deps --user 10001:10001 --entrypoint /bin/sh worker-1 -ec '
     test "$PROJECT_ID" = alpha
     test "$WORKER_SOURCE_REPO" = /workspace-src/repos/alpha
     git -c safe.directory=/workspace-src/repos/alpha -C "$WORKER_SOURCE_REPO" rev-parse --git-dir >/dev/null
     test ! -e /workspace-src/repos/beta
     test ! -e /workspace-src/ci-logs
   '
   ```

   Adjust the IDs for each active service; for the validator, check
   `VALIDATOR_PROJECT_ID`, `VALIDATOR_SOURCE_ROOT=/workspace-src`, and the
   mounted `/workspace-src/repos/<id>` subpath. Confirm Docker reports the
   selected subpath and a read-only mount. Stop if any check fails. Once
   confirmed, use `dc up -d` or `dc --profile second up -d` as applicable.

## Rollback

Stop consumers first. Keep the named volumes and data intact. Removing the
override and recreating consumers restores visibility of the entire cache.
Only do this on a trusted single-project installation. Otherwise leave
consumers stopped and correct the cache provisioning or Docker version.
