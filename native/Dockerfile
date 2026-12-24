# syntax=docker/dockerfile:1
# Shared native sources and builders. No BuildKit cache mounts: they keep
# large Cargo target/registry layers outside the image and grow without bound
# on small hosts. The release profile strips symbols (see Cargo.toml).
FROM rust:1.100-bookworm AS source
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src

# Shared builder for binaries that do not need the UI build context.
FROM source AS builder
RUN rm src/bin/console.rs \
    && cargo build --bins --locked --release \
    && mkdir /out \
    && find target/release -maxdepth 1 -type f -executable -exec cp {} /out/ \;

# Console embeds console/public/index.html at compile time via `include_str!`;
# the `ui` named build context supplies that single source asset. No UI files
# are copied into the runtime image.
FROM source AS console-builder
COPY --from=ui index.html /console/public/index.html
RUN cargo build --bin console --locked --release \
    && mkdir /out \
    && cp target/release/console /out/

# Shared runtime identity and repository license. Runtime packages are
# selected per target: console and model-proxy purge bash and util-linux,
# reviewer and pm purge bash but keep util-linux for setpriv, and
# orchestrator/worker/validator retain the bash/git/util-linux/ca-certificates
# combinations their runtime needs. Development files are purged everywhere
# except distro package copyrights.
FROM debian:bookworm-slim AS base
RUN groupadd --gid 10001 infra \
    && useradd --uid 10001 --gid infra infra \
    && install -d -o 10001 -g 10001 -m 0750 /work
COPY --from=repo LICENSE /usr/share/licenses/agentic-heaven/LICENSE

FROM base AS reviewer
RUN DEBIAN_FRONTEND=noninteractive apt-get purge -y --allow-remove-essential bash \
    && rm -rf /usr/share/bash-completion /etc/bash_completion.d /etc/skel/.bash* \
    && for d in /usr/share/doc/*/; do for f in "$d"* "$d".[!.]*; do [ "${f##*/}" = copyright ] || rm -rf -- "$f"; done; done
COPY --from=builder /out/reviewer /usr/local/bin/
ENTRYPOINT ["reviewer"]

FROM base AS pm
RUN DEBIAN_FRONTEND=noninteractive apt-get purge -y --allow-remove-essential bash \
    && rm -rf /usr/share/bash-completion /etc/bash_completion.d /etc/skel/.bash* \
    && for d in /usr/share/doc/*/; do for f in "$d"* "$d".[!.]*; do [ "${f##*/}" = copyright ] || rm -rf -- "$f"; done; done \
    && install -d -m 0700 /state
COPY --from=builder /out/pm /usr/local/bin/
ENTRYPOINT ["pm"]

FROM base AS console
RUN DEBIAN_FRONTEND=noninteractive apt-get purge -y --allow-remove-essential bash util-linux util-linux-extra \
    && rm -rf /usr/share/bash-completion /etc/bash_completion.d /etc/skel/.bash* \
    && for d in /usr/share/doc/*/; do for f in "$d"* "$d".[!.]*; do [ "${f##*/}" = copyright ] || rm -rf -- "$f"; done; done
COPY --from=console-builder /out/console /usr/local/bin/
USER 10001:10001
ENTRYPOINT ["console"]

FROM base AS proxy
RUN DEBIAN_FRONTEND=noninteractive apt-get purge -y --allow-remove-essential bash util-linux util-linux-extra \
    && rm -rf /usr/share/bash-completion /etc/bash_completion.d /etc/skel/.bash* \
    && for d in /usr/share/doc/*/; do for f in "$d"* "$d".[!.]*; do [ "${f##*/}" = copyright ] || rm -rf -- "$f"; done; done \
    && install -d -o 1000 -g 1000 -m 0700 /data
COPY --from=builder /out/model-proxy /usr/local/bin/
USER 1000:1000
ENTRYPOINT ["model-proxy"]

FROM base AS fixture
COPY --from=builder /out/e2e-fixture /usr/local/bin/
ENTRYPOINT ["e2e-fixture"]
