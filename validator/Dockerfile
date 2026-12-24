# syntax=docker/dockerfile:1
FROM rust:1.100-bookworm AS supervisor
WORKDIR /build
COPY --from=native Cargo.toml Cargo.lock ./
COPY --from=native src ./src
RUN cargo build --locked --release --bin validator && cp target/release/validator /validator

FROM debian:bookworm-slim

# Deterministic validation runner (outside the project repository). The supervisor
# runs as root (only SETUID/SETGID in compose) holding the MCP token; git,
# phases and the visual harness run dropped to uid/gid 10001 (infra) via
# setpriv, with an explicit environment without token/credentials. The image includes the
# basics for build/C++/Lua/server-side/smoke and the virtual display Xvfb + lightweight
# XFCE (xfwm4) + scrot for visual scenarios.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
      bash build-essential ca-certificates cmake dbus fonts-dejavu-core git \
      lua5.1 pkg-config python3 scrot util-linux x11-utils xfwm4 xdotool xvfb \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 infra \
    && useradd --create-home --uid 10001 --gid infra --shell /bin/bash infra \
    && mkdir -p /app /work /artifacts /workspace-src \
    && chown 10001:10001 /app /work /artifacts \
    && chmod 0755 /work /artifacts \
    && chown root:root /workspace-src \
    && chmod 0555 /workspace-src \
    && for d in /usr/share/doc/*/; do for f in "$d"* "$d".[!.]*; do [ "${f##*/}" = copyright ] || rm -rf -- "$f"; done; done \
    && rm -rf /usr/share/gtk-doc

WORKDIR /app
COPY --from=supervisor /validator /usr/local/bin/validator
COPY --from=repo LICENSE /usr/share/licenses/agentic-heaven/LICENSE
COPY bin ./bin
RUN chmod 0755 /app/bin/visual-harness.sh /app/bin/validator-screenshot
RUN git config --file /etc/validator.gitconfig safe.directory '*'

ENV VALIDATOR_PROJECT_ID=default \
    VALIDATOR_AGENT_ID=validator-1 \
    VALIDATOR_SOURCE_ROOT=/workspace-src \
    VALIDATOR_WORK_DIR=/work \
    VALIDATOR_ARTIFACTS_DIR=/artifacts \
    VALIDATOR_PHASE_PATH=/app/bin:/opt/validator/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
    VALIDATOR_CHILD_UID=10001 \
    VALIDATOR_CHILD_GID=10001

ENTRYPOINT ["validator"]
