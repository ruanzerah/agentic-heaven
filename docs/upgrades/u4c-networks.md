# U.4c: internal networks for offline agents

`deploy/project-networks.yml` is optional. It gives each agent service a
separate internal Docker network, even when two services process the same
project. The worker database networks remain internal and separate.

| Service | Direct Compose peers |
| --- | --- |
| worker-1 | orchestrator, model-proxy, worker-1-db |
| worker-2 (second profile) | orchestrator, model-proxy, worker-2-db |
| validator | orchestrator |
| reviewer, pm (separate networks) | orchestrator, model-proxy |

OpenBot, the orchestrator and the model proxy retain the default network.
The orchestrator and proxy serve multiple networks. Keep project-scoped MCP
and proxy authentication enabled. Peers on a network can reach listening
ports in either direction. This layout does not restrict API methods, isolate
the host, filter DNS, or separate processes within one container.

## Compatibility and rollout

Agents have no external Docker network for direct internet access. Use this
layout only for offline builds and tests with dependencies already available.
Remote MCP servers, downloads and external validation targets may stop working.
Check host firewall policy separately. Keep existing service-to-project and
volume assignments; this override does not move or clear data.

1. Use Compose with `!override` support (2.24.4 or later). Drain jobs, back up
   the installation and retain the existing Compose project name. If using
   [project cache mounts](u4c-cache.md), keep that file before the network
   override and follow its provisioning instructions.
2. From the repository root, check the merged configuration. Use the same file
   order and active profiles for every command; omit `--profile second` for a
   single worker.

   ```sh
   dc() { docker compose -f deploy/docker-compose.yml -f deploy/project-networks.yml --profile second "$@"; }
   dc config --quiet
   ```

3. In a disposable installation, recreate services with `dc up -d --wait`.
   Check actual network membership against the table before assigning work:

   ```sh
   dc ps -q | xargs -r docker inspect --format '{{.Name}} {{range $name, $_ := .NetworkSettings.Networks}}{{$name}} {{end}}'
   ```

   Confirm each worker can process a fixture ticket with its own database,
   the proxy and MCP, and that validator, PM and reviewer can complete their
   offline tasks. Check both profiles before rollout. Stop on a mismatch.

## Rollback

Drain and stop the affected services. Removing the network override and
recreating services restores the shared default network and outbound access.
Only do this where that access is acceptable. Keep the other files, profiles,
project name and volumes unchanged. Otherwise leave services stopped while
correcting the configuration.
