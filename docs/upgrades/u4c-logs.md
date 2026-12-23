# U.4c: rotating container logs by project

Append `-f deploy/project-logs.yml` to the operator's existing Compose file
list. Keep the same stack name, profiles and other overrides. Without this
file the stack keeps its existing logging settings. Check first whether
switching to `json-file` would interrupt a required host logging pipeline.

Set `WORKER1_PROJECT_ID`, `WORKER2_PROJECT_ID`, `VALIDATOR_PROJECT_ID`,
`REVIEWER_PROJECT_ID` and `PM_PROJECT_ID` from trusted deployment configuration.
Verify each assignment against the registered project and scoped credentials;
empty or unset values select `exodus`. Each worker's database follows that
worker. The `second` profile enables the second pair. Workers assigned the
same project still have separate container logs.

From the repository root, verify the rendered model with synthetic fixtures:

```sh
node --test e2e/proxy-compose.test.mjs
```

The tests use `docker compose --env-file /dev/null ... config --format json`.
They check both profiles and combinations with cache, network, volume and
proxy overrides. They do not exercise Docker Engine rotation or delivery.

## Access and routing

**Labels are not ACLs.** Restrict Docker access, host log storage, collectors
and raw exports to trusted operators. Never give agents or tenants the Docker
socket or direct access to log files. Use Docker's log API with details enabled
to verify the project (`io.agentic-heaven.project`), stack
(`com.docker.compose.project`) and service (`com.docker.compose.service`).
Only trust metadata from an operator-controlled daemon and deployment. Match
the container ID and these attributes against the deployment inventory at
collection time. Ignore routing claims in message text. Quarantine missing,
unknown or conflicting metadata in an operator-only sink.

If forwarding, use separate project sinks with independent credentials, read
permissions and retention. Keep orchestrator, model-proxy and openbot logs in
a separate operator-only sink; this override leaves them unchanged. Review and
redact sensitive output before granting access to any export. Labels describe
the assigned container and cannot guarantee the contents of a message.

## Retention and rollback

Docker rotates stdout/stderr at `10m` and retains up to three files per
container, including the current file. Older records can disappear on rotation
or container removal. This provides no time guarantee. Application files,
artifacts, backups and forwarded copies require their own deletion policies.

Drain work, preserve required records under their original project and plan
for database downtime before changing settings or assignments. Recreate the
affected containers, including the matching databases; a restart keeps the
old settings. Verify the new container IDs, metadata and sink routing before
resuming. Never relabel historical logs using the current slot assignment.
Follow the [volume precautions](u4c-volumes.md) for any reassignment. To roll
back logging alone, remove only this override and repeat the drain, export,
recreation and verification steps with the prior logging configuration.
