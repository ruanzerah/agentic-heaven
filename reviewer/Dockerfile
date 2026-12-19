# syntax=docker/dockerfile:1
FROM node:22-bookworm-slim

# Reviewer independente (Fase F). Supervisor root segura o token MCP
# (REVIEWER_TOKEN) e fala apenas claim_review/review_pr/release_review; o
# processo filho que chama o model-proxy roda como uid/gid 10001 (infra) via
# setpriv --clear-groups, sem token/credenciais no ambiente. Sem chaves de
# provider, token admin ou token GitHub App na imagem/container.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates util-linux \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 infra \
    && useradd --create-home --uid 10001 --gid infra --shell /bin/bash infra \
    && mkdir -p /app /work \
    && chown root:root /app \
    && chmod 0555 /app \
    && chown 10001:10001 /work \
    && chmod 0750 /work

WORKDIR /app
COPY package.json ./
COPY src ./src
RUN chmod -R a+rX /app

ENV NODE_ENV=production \
    REVIEWER_PROJECT_ID=exodus \
    REVIEWER_AGENT_ID=reviewer-1 \
    REVIEWER_WORK_DIR=/work \
    REVIEWER_CHILD_UID=10001 \
    REVIEWER_CHILD_GID=10001

ENTRYPOINT ["node", "src/main.js"]
