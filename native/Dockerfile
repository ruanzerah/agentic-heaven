# syntax=docker/dockerfile:1
FROM rust:1.100-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,id=infra-cargo-registry,sharing=locked,target=/usr/local/cargo/registry \
    --mount=type=cache,id=infra-cargo-target,sharing=locked,target=/build/target \
    cargo build --bins --locked --release && mkdir /out && \
    find target/release -maxdepth 1 -type f -executable -exec cp {} /out/ \;

FROM debian:bookworm-slim AS base
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates util-linux \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 infra && useradd --uid 10001 --gid infra infra \
    && install -d -o 10001 -g 10001 -m 0750 /work
FROM base AS reviewer
COPY --from=builder /out/reviewer /usr/local/bin/
ENTRYPOINT ["reviewer"]

FROM base AS pm
RUN install -d -m 0700 /state
COPY --from=builder /out/pm /usr/local/bin/
ENTRYPOINT ["pm"]

FROM base AS openbot
COPY --from=builder /out/openbot /usr/local/bin/
COPY --from=ui / /app/public/
USER 10001:10001
ENTRYPOINT ["openbot"]

FROM base AS proxy
RUN install -d -o 1000 -g 1000 -m 0700 /data
COPY --from=builder /out/model-proxy /usr/local/bin/
USER 1000:1000
ENTRYPOINT ["model-proxy"]
