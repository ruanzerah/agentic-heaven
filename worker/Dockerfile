# syntax=docker/dockerfile:1
FROM rust:1.100-bookworm AS supervisor
WORKDIR /build
COPY --from=native Cargo.toml Cargo.lock ./
COPY --from=native src ./src
RUN cargo build --locked --release --bin worker && cp target/release/worker /worker

# Install production dependencies in a build stage so package-lock and dev
# metadata never enter the release layer. Remove docs/tests/mocks/fixtures
# shipped inside production packages.
FROM node:26-bookworm-slim AS deps
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --omit=dev --ignore-scripts --no-audit --no-fund \
    && rm -f package-lock.json node_modules/.package-lock.json \
    && rm -rf \
      node_modules/@earendil-works/chord/docs \
      node_modules/@anthropic-ai/sdk/.github \
      node_modules/bignumber.js/doc \
      node_modules/buffer-equal-constant-time/test.js \
      node_modules/gaxios/build/cjs/browser-test \
      node_modules/gaxios/build/cjs/system-test \
      node_modules/gaxios/build/cjs/test \
      node_modules/gaxios/build/esm/browser-test \
      node_modules/gaxios/build/esm/system-test \
      node_modules/gaxios/build/esm/test \
      node_modules/protobufjs/ext/descriptor/test.js \
      node_modules/retry/example \
      node_modules/@types/node/test \
      node_modules/@types/node/test.d.ts \
      node_modules/undici-types/mock-*.d.ts \
      node_modules/@protobufjs/*/tests \
    && find node_modules -type d -name .history -prune -exec rm -rf -- {} +

FROM node:26-bookworm-slim

# Worker runner (Pi Durable) without credentials: receives only the worker-scoped
# token and MODEL_PROXY_URL. The image includes the basics to clone/edit and
# validate a project checkout (git, bash, C/C++ toolchain, cmake, lua5.1).
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
      bash build-essential ca-certificates cmake git lua5.1 pkg-config util-linux ripgrep fd-find \
      dbus fonts-dejavu-core python3 scrot x11-utils xfwm4 xdotool xvfb mariadb-client \
      libboost-system-dev libboost-filesystem-dev libboost-thread-dev libboost-regex-dev \
      libboost-iostreams-dev libmariadb-dev-compat libluajit-5.1-dev libpugixml-dev \
      libfmt-dev libssl-dev libcrypto++-dev libgmp-dev libglew-dev libopenal-dev \
      libvorbis-dev libphysfs-dev libzip-dev libprotobuf-dev protobuf-compiler \
      libglu1-mesa-dev libgl1-mesa-dri libxrandr-dev libxtst-dev libpng-dev \
    && rm -rf /var/lib/apt/lists/* \
    && rm -rf /usr/local/bin/npm /usr/local/bin/npx /usr/local/bin/yarn /usr/local/bin/corepack \
      /usr/local/bin/docker-entrypoint.sh /usr/local/lib/node_modules /root/.npm \
      /usr/local/include/node /usr/local/share/doc /usr/local/share/man \
      /usr/local/CHANGELOG.md /usr/local/README.md \
      /usr/share/bash-completion /etc/bash_completion.d /usr/share/gtk-doc \
    && for d in /usr/share/doc/*/; do for f in "$d"* "$d".[!.]*; do [ "${f##*/}" = copyright ] || rm -rf -- "$f"; done; done \
    && groupadd --gid 10001 infra \
    && useradd --create-home --uid 10001 --gid infra --shell /bin/bash infra \
    && mkdir -p /workspace /data /data/agent /app \
    && chown root:infra /workspace /data \
    && chmod 0770 /workspace \
    && chmod 0750 /data \
    && chown 10001:10001 /data/agent \
    && chmod 0700 /data/agent

WORKDIR /app
COPY package.json ./
COPY --from=deps /app/node_modules ./node_modules
# Only the Pi child and the modules it imports.
COPY src/agent-child.js src/checkout.js src/codemode.js src/config.js \
    src/durable.js src/errors.js src/git.js src/job-context.js src/log.js src/models.js \
    src/pr.js src/prompt.js src/tools.js ./src/
COPY bolt ./bolt/
COPY --from=supervisor /worker /usr/local/bin/worker
COPY --chmod=755 entrypoint.sh /usr/local/bin/worker-start
COPY --from=repo LICENSE /usr/share/licenses/agentic-heaven/LICENSE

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
