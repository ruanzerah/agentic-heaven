# syntax=docker/dockerfile:1
# No persistent Cargo cache mounts: the small-host budget favors a smaller
# builder footprint over cross-build cache reuse.
FROM rust:1.100-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends bash bubblewrap ca-certificates git util-linux \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 infra \
    && useradd --create-home --uid 10001 --gid infra infra \
    && mkdir -p /data /data/workspace \
    && chown root:infra /data /data/workspace \
    && chmod 0770 /data /data/workspace \
    && for d in /usr/share/doc/*/; do for f in "$d"* "$d".[!.]*; do [ "${f##*/}" = copyright ] || rm -rf -- "$f"; done; done
COPY --from=repo LICENSE /usr/share/licenses/agentic-heaven/LICENSE
COPY --from=builder /build/target/release/orchestrator /usr/local/bin/orchestrator
USER infra
ENV ORCHESTRATOR_DB=/data/orchestrator.db \
    ORCHESTRATOR_WORKSPACE_ROOT=/data/workspace
EXPOSE 8765
ENTRYPOINT ["orchestrator"]
CMD ["serve", "--host", "0.0.0.0", "--port", "8765"]
