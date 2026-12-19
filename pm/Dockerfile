# syntax=docker/dockerfile:1
FROM node:22-bookworm-slim

# PM/Brainstormer (Fase G). Supervisor root segura PM_TOKEN e fala apenas a
# superficie fechada do papel pm no MCP; o filho que chama o model-proxy roda
# como uid/gid 10001 (infra) via setpriv --clear-groups, sem token/credenciais.
# O estado do cursor/turno fica em /state (root 0700), fora do alcance do filho.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates util-linux \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 infra \
    && useradd --create-home --uid 10001 --gid infra --shell /bin/bash infra \
    && mkdir -p /app /work /state \
    && chown root:root /app \
    && chmod 0555 /app \
    && chown root:root /state \
    && chmod 0700 /state \
    && chown 10001:10001 /work \
    && chmod 0750 /work

WORKDIR /app
COPY package.json ./
COPY src ./src
RUN chmod -R a+rX /app

ENV NODE_ENV=production \
    PM_PROJECT_ID=exodus \
    PM_AGENT_ID=pm-exodus \
    PM_WORK_DIR=/work \
    PM_STATE_DIR=/state \
    PM_CHILD_UID=10001 \
    PM_CHILD_GID=10001

ENTRYPOINT ["node", "src/main.js"]
