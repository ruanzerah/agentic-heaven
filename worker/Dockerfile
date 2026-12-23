# syntax=docker/dockerfile:1
FROM rust:1.100-bookworm AS supervisor
WORKDIR /build
COPY --from=native Cargo.toml Cargo.lock ./
COPY --from=native src ./src
RUN --mount=type=cache,id=infra-cargo-registry,sharing=locked,target=/usr/local/cargo/registry \
    --mount=type=cache,id=infra-cargo-target,sharing=locked,target=/build/target \
    cargo build --locked --release --bin worker && cp target/release/worker /worker

FROM node:26-bookworm-slim

# Worker runner (Pi Durable) without credentials: receives only the worker-scoped
# token and MODEL_PROXY_URL. The image includes the basics to clone/edit and
# validate the Exodus checkout (git, bash, C/C++ toolchain, cmake, lua5.1).
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
      bash build-essential ca-certificates cmake git lua5.1 pkg-config util-linux ripgrep fd-find \
      curl dbus fonts-dejavu-core python3 scrot x11-utils xfwm4 xdotool xvfb mariadb-client \
      libboost-system-dev libboost-filesystem-dev libboost-thread-dev libboost-regex-dev \
      libboost-iostreams-dev libmariadb-dev-compat libluajit-5.1-dev libpugixml-dev \
      libfmt-dev libssl-dev libcrypto++-dev libgmp-dev libglew-dev libopenal-dev \
      libvorbis-dev libphysfs-dev libzip-dev libprotobuf-dev protobuf-compiler \
      libglu1-mesa-dev libgl1-mesa-dri libxrandr-dev libxtst-dev libpng-dev \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 infra \
    && useradd --create-home --uid 10001 --gid infra --shell /bin/bash infra \
    && mkdir -p /workspace /data /data/agent /app \
    && chown root:infra /workspace /data \
    && chmod 0770 /workspace \
    && chmod 0750 /data \
    && chown 10001:10001 /data/agent \
    && chmod 0700 /data/agent

WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --omit=dev --ignore-scripts --no-audit --no-fund
# Only the Pi child and the modules it imports. The legacy supervisor
# remains as a reference for compatibility tests outside the image.
COPY src/agent-child.js src/checkout.js src/codemode.js src/config.js \
    src/durable.js src/errors.js src/git.js src/job-context.js src/log.js src/models.js \
    src/pr.js src/prompt.js src/tools.js ./src/
COPY bolt ./bolt/
COPY --from=supervisor /worker /usr/local/bin/worker
COPY --chmod=755 entrypoint.sh /usr/local/bin/worker-start

ENV NODE_ENV=production \
    WORKER_WORKSPACE_ROOT=/workspace \
    WORKER_DATA_DIR=/data

# The supervisor runs as root with only SETUID/SETGID (and KILL in compose to
# cancel a process under another UID) to start the agent process as uid/gid
# 10001 (infra), without the worker token in the environment/memory of the
# process that runs commands/model.
# /data is 0750 root:infra (state.json root 0600) and /data/agent belongs
# to uid/gid 10001 (0700), where durable.sqlite and the agent HOME live.
USER root
ENTRYPOINT ["worker-start"]
