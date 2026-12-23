# syntax=docker/dockerfile:1
# One builder for every native service. No BuildKit cache mounts: they keep
# large Cargo target/registry layers outside the image and grow without bound
# on small hosts. The release profile strips symbols (see Cargo.toml).
FROM rust:1.100-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --bins --locked --release \
    && mkdir /out \
    && find target/release -maxdepth 1 -type f -executable -exec cp {} /out/ \;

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

# The UI is supplied by Compose as the named build context `ui`
# (openbot/public) so this image context stays small.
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

FROM base AS fixture
COPY --from=builder /out/e2e-fixture /usr/local/bin/
ENTRYPOINT ["e2e-fixture"]
