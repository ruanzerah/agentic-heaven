# Project-owned worker stacks (Phase U.4f)

Each active project repository may supply its own worker container stack at the
repository root. The orchestrator discovers and validates that stack
read-only, stores a normalized descriptor in SQLite and exposes it with project
and claim responses. Project repositories declare the stack; the platform still
owns the deterministic validator (Xvfb/XFCE/scrot phases), the agents and the
control plane.

## Discovery

Discovery runs when a project is registered, when `update_project` changes
`repo_path` (rejected with conflict if tickets or PRs exist) and on an explicit
`update_project` call with `refresh_stack: true`; ordinary project updates keep
the stored descriptor. The host CLI declares optional repository stack files in
`[setup]` of `project.toml` (`dockerfile`, `compose_file`, `manifest`) and
validates they are regular files without symlinks inside `repo_path` before
bootstrap; the orchestrator still performs its own read-only discovery.

- **Dockerfile:** an optional regular file named `Dockerfile` at the repository
  root (maximum 256 KiB).
- **Compose candidate:** at most one regular file at the repository root among
  `docker-compose.yml`, `docker-compose.yaml`, `compose.yml` and `compose.yaml`
  (maximum 1 MiB). Providing more than one candidate is a `validation_error`.
- **Manifest:** an optional regular file at `.agentic-heaven/stack.json`
  (maximum 64 KiB, JSON). A manifest without a root `Dockerfile` or compose file
  is rejected.
- **Generic fallback:** projects with no stack files, missing repository
  directories (for example test fixtures) and legacy rows with an empty
  `stack_json` receive the neutral generic descriptor. Removing all stack files
  and refreshing returns to the generic descriptor.

Discovery never executes repository code. A symlinked repository root, symlinks
in any relative path component of a stack file or the stack file itself,
non-regular files and oversized files are rejected fail-closed. Discovery opens
the root and walks relative components with `openat`/`O_NOFOLLOW`, so a
component swap cannot escape the repository between validation and read. Invalid
UTF-8, invalid JSON or inconsistent stack declarations return
`validation_error`.

### Defaults without a manifest

- Compose only: every discovered compose service is listed with role `other`
  and `endpoints` is empty.
- Dockerfile only: one service `{"name": "app", "role": "other"}` and empty
  `endpoints`.
- Manifest present: services, roles and endpoints come from the validated
  manifest.

## Manifest version 1

`.agentic-heaven/stack.json` is a JSON object with exactly three fields:

| Field | Type | Contract |
|---|---|---|
| `version` | integer | Must be `1`. |
| `services` | array | 1..64 objects with only `name` and `role`. |
| `endpoints` | array | 0..128 objects with only `service`, `host_env`, `port_env` and `port`. |

- Service `name` is 1..64 characters, starts with an ASCII alphanumeric
  character and continues with ASCII alphanumeric, `.`, `_` or `-`. Names must
  be unique.
- Service `role` is one of `server`, `client`, `database` or `other`.
- Endpoint `service` must refer to a service declared in the manifest.
- `host_env` and `port_env` are uppercase environment variable names
  (`[A-Z][A-Z0-9_]{0,63}`), must differ from each other and must be unique
  across all endpoints.
- Endpoint `port` is an integer between 1 and 65535.
- Endpoints declare variable **names** and the numeric port; they never carry
  host names, passwords, tokens or other credential values.
- With a compose file, the manifest service names must match the compose service
  names exactly (as a set). With Dockerfile only, the manifest must declare
  exactly one service.
- Unknown top-level, service or endpoint fields are rejected, as are duplicate
  or conflicting declarations.

Manifest endpoints must not use sensitive or platform-reserved names:

- Sensitive markers rejected anywhere in the name: `PASSWORD`, `PASSWD`,
  `SECRET`, `TOKEN`, `CREDENTIAL`, `API_KEY`, `PRIVATE_KEY`.
- Reserved prefixes rejected: `ORCHESTRATOR_`, `MODEL_PROXY_`, `GITHUB_`,
  `VALIDATOR_`, `CONSOLE_`, `REVIEWER_`.
- Reserved keys rejected: `PATH`, `HOME`, `DISPLAY`, `PROJECT_ID`, `WORKER_ID`,
  `AGENT_ID`, `NODE_ENV`, `NODE_OPTIONS`, `LD_PRELOAD`, `LD_LIBRARY_PATH`.
- Package and agent paths are also reserved: `NODE_PATH`, `NPM_CONFIG_CACHE`,
  `NPM_CONFIG_PREFIX`, `NPM_CONFIG_USERCONFIG`, `NPM_CONFIG_GLOBALCONFIG`,
  `PI_CODING_AGENT_DIR`, `XDG_CACHE_HOME`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`,
  `XDG_STATE_HOME`. A host or port declaration must not import the operator's
  package search paths, cache or Pi configuration into the child environment.

Before upgrading, check stored descriptors as well as repository manifests.
Rename any endpoint using these keys to a project-specific name such as
`PROJECT_DB_HOST` and update the corresponding service environment. Refresh
the descriptor before upgrading: stored endpoints are validated on read.
These rules apply to endpoint forwarding. Project code can still set its own
environment and read mounted paths. Use private volumes and restrict mounts.

Minimal valid manifest:

```json
{
  "version": 1,
  "services": [
    {"name": "db", "role": "database"},
    {"name": "web", "role": "server"}
  ],
  "endpoints": [
    {"service": "db", "host_env": "PROJECT_DB_HOST", "port_env": "PROJECT_DB_PORT", "port": 5432}
  ]
}
```

Matching safe compose example (strict block-style YAML subset):

```yaml
services:
  db:
    image: postgres:16
    environment:
      POSTGRES_DB: example
    volumes:
      - db-data:/var/lib/postgresql/data
    healthcheck:
      test:
        - CMD-SHELL
        - pg_isready -U postgres
  web:
    build:
      context: .
      dockerfile: Dockerfile
    depends_on:
      - db
    networks:
      - backend
networks:
  backend:
volumes:
  db-data:
```

## Fail-closed security validation

All stack input is data, never trusted configuration. The parser accepts only a
strict block-style YAML subset for compose and rejects unsafe or ambiguous
constructs with `validation_error`.

### Filesystem and paths

- Symlink components (including a symlinked repository root), non-regular files
  and files over the discovery limits are rejected. The root and relative
  components are opened with `openat`/`O_NOFOLLOW` and file metadata is checked
  on the opened descriptor.
- Paths referenced by compose (`build`, `context`, `dockerfile`, `env_file`,
  `file`, `path`, and path list items) are syntactically confined to relative
  in-repository paths: absolute paths, `~`, `$`, backslashes, `:`, `..` and
  escaping forms are rejected. The deployment layer must still resolve any
  in-repository path and reject escaping symlinks before reading it.
- Host bind mounts and external volume sources are rejected, including
  absolute, relative, parent, `~`, `$` and long-syntax `type: bind` mounts.
  Scalar volumes may use a named volume or an anonymous container path.
- Any reference to the Docker socket (`docker.sock`, `/var/run/docker`,
  `/run/docker`) is rejected.

### Compose syntax subset

- Only block-style YAML mappings and sequences are accepted. Flow collections
  (`{}`/`[]`), anchors/aliases (`&`/`*`), merge keys (`<<`), tags (`!`),
  explicit complex keys (`?`), double-quoted escapes, block scalars and tab
  indentation are rejected.
- Top-level keys are limited to `services`, `networks`, `volumes`, `version`
  and `x-*` extension keys. Inline mappings/definitions are not supported.
- `services` must be a non-empty mapping with unique valid service names.
- Data contexts (`environment`, `labels`, `command`, `entrypoint`,
  `depends_on`, `links`, build `args`, healthcheck `test` and `x-*` values)
  are treated as literal data; extension and data mappings still cannot
  reintroduce merge keys or unsupported YAML syntax.

### Disallowed service and build features

- `privileged` truthy or empty; `network_mode` other than omitted or `none`
  (host, container and service networks are rejected).
- Host or cross-container namespaces: `pid`, `ipc`, `uts`, `userns`,
  `userns_mode`, `cgroup`/`cgroup_parent` and `utsns` allow only omitted,
  `private` or `none`; `external_links` is rejected.
- Host port publishing: any `ports` mapping is rejected, including loopback
  short syntax (`127.0.0.1:8080:80`), host-wide short syntax (`8080:80`,
  `0.0.0.0:5432:5432`, `[::]:8080:80`), ranges and long syntax. Services are
  reached internally through declared stack endpoints.
- Docker socket access and host/bind mounts; `external: true` (or empty) on
  networks and volumes; explicit network or volume `name`; host/container/service
  `network` values.
- `extends`, `include`, `container_name`, `volumes_from`, `devices`,
  `driver_opts`, `cap_add`, `secrets`, `configs`, `extra_hosts`, `runtime`,
  `gpus`, `storage_opt`, `device_cgroup_rules`, `sysctls`,
  `additional_contexts`, `dockerfile_inline`, `entitlements`, `ssh`,
  `credential_spec` and equivalent disallowed service/build features.
- `security_opt`, `seccomp` and `apparmor` profiles: only
  `no-new-privileges:true` is permitted (scalar or single list item);
  `unconfined` and custom security profiles are rejected.

### Manifest and compose consistency

- Service declarations, endpoint references, roles, env names, ports and
  duplicates are validated as described above.
- Manifest and compose service name sets must match exactly; Dockerfile-only
  manifests must contain exactly one service.
- Any invalid discovery, refresh or stored descriptor fails closed rather than
  falling back to an unvalidated stack.

The parser intentionally accepts a strict safe subset, not full Compose
semantics. The deployment layer must still enforce the validated descriptor
independently and never execute untrusted project compose files with host
privilege, host mounts or a Docker socket.

## Persistence and API

`projects.stack_json` is an additive `TEXT NOT NULL DEFAULT ''` column added
with `add_column_if_missing` for existing databases. Empty rows (legacy or
manually cleared) read as the generic stack. Non-empty stored descriptors are
validated again on every read; corrupted, truncated or inconsistent rows fail
closed with `internal_error` (HTTP 500). This includes the no-manifest defaults:
descriptors with `manifest_present: false` must have empty `endpoints`, all
services with role `other`, and (for `dockerfile` mode) the single service named
`app`.

The normalized descriptor has this exact shape:

```json
{
  "mode": "compose",
  "dockerfile": "Dockerfile",
  "compose_file": "docker-compose.yml",
  "manifest_present": true,
  "services": [
    {"name": "db", "role": "database"},
    {"name": "web", "role": "server"}
  ],
  "endpoints": [
    {"service": "db", "host_env": "PROJECT_DB_HOST", "port_env": "PROJECT_DB_PORT", "port": 5432}
  ]
}
```

- `mode` is `generic`, `dockerfile` or `compose`.
- `dockerfile` is `"Dockerfile"` or `null`; `compose_file` is one of the four
  compose candidate names or `null`; `manifest_present` is a boolean.
- The generic descriptor has `mode: "generic"`, null file fields, empty
  `services` and `endpoints` and `manifest_present: false`.

The descriptor is returned as `stack` in project registration, get, list and
update responses, on successful worker `claim_ticket` responses (including
idempotent replay/resume), and in reviewer `claim_review` and validator
`claim_validation` responses (including `claimed: false`). A `claim_ticket`
call with no eligible ticket returns the existing HTTP 404 `no_ready_ticket`
error. The PM reads the same project-scoped `stack` through project responses.
`register_project` performs discovery once; `update_project` accepts
`repo_path` (re-discovers when it changes, blocked once tickets or PRs exist)
and `refresh_stack: true` to rescan the repository explicitly. A failed refresh
returns `validation_error` and leaves the previously stored descriptor
unchanged. Console workspace mode exposes the same `repo_path` and
`refresh_stack` project edit fields without requiring host Docker or secret
access.

## Runtime consumption

- **Worker prompt:** when the stack is non-generic, the system prompt lists the
  stack mode, declared services with roles and endpoint variables (which
  variable carries the host name and which carries the port number), and
  restates that the repository supplies the stack while the platform owns the
  validator, agents and control plane. It instructs the agent never to invent or
  embed stack credentials or secrets.
- **Worker child environment:** the agent child receives a closed environment,
  not the supervisor's full environment. Declared endpoint `host_env`/`port_env`
  variable names are added only when they pass the same safe-key checks and have
  a non-empty string value in the worker process environment. Secrets,
  platform-reserved names and undeclared variables are excluded.
- **Validator phase environment:** validator claims carry `stack`; the native
  validator binary (`native/src/bin/validator.rs`) copies only declared, safe
  endpoint `host_env`/`port_env` values from its own process environment into
  phase environments. It never forwards credentials, platform-reserved
  variables or undeclared variables.
- **Platform ownership:** the platform still defines and runs the deterministic
  validator phases, agents, profiles and control plane. The manifest contains
  no secrets and never supplies credentials or service values.

## Limits and deployment responsibility

- The control plane does not receive a Docker socket or host privilege, and the
  stack descriptor is not executed by the orchestrator or agent child.
- This repository discovers, validates, stores and propagates the stack
  descriptor and declared endpoint env metadata/env names only.
- Actual container lifecycle and isolation are deployment-layer
  responsibilities and must enforce the validated descriptor: per-project
  networks and volumes (no host port publishing), healthchecks, image
  build/start/stop, resource limits and isolation from the host, other projects
  and platform credentials.
- Compose support is an intentionally strict subset, not full Compose
  semantics; unsupported or ambiguous syntax fails closed.
- ZeroClaw is an unrelated future optional exploratory-only evaluation for phase
  U.4g ([docs/zeroclaw-evaluation.md](zeroclaw-evaluation.md)); it is not part
  of the project stack contract.
