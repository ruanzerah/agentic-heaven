# syntax=docker/dockerfile:1
FROM node:22-bookworm-slim

# Runner do worker (Pi Durable) sem credenciais: recebe somente token escopado
# do worker e MODEL_PROXY_URL. A imagem inclui o basico para clonar/editar e
# validar o checkout do Exodus (git, bash, toolchain C/C++, cmake, lua5.1).
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
      bash build-essential ca-certificates cmake git lua5.1 pkg-config \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 infra \
    && useradd --create-home --uid 10001 --gid infra --shell /bin/bash infra \
    && mkdir -p /workspace /data /app \
    && chown root:infra /workspace /data \
    && chmod 0770 /workspace /data

WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --omit=dev --ignore-scripts --no-audit --no-fund
COPY src ./src

ENV NODE_ENV=production \
    WORKER_WORKSPACE_ROOT=/workspace \
    WORKER_DATA_DIR=/data

USER infra
ENTRYPOINT ["node", "src/main.js"]
