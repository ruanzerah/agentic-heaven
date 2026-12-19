# syntax=docker/dockerfile:1
FROM node:22-bookworm-slim

# OpenBot (Fase G): container proprio, apenas cliente/UI mobile do operador.
# Fala com o control plane via MCP com token owner escopado (aprovacoes, gate
# manual de ready, chat como owner, leitura de status/artefatos). Nao guarda
# estado de dominio, nao implementa/revisa e nao e necessario para tickets,
# git ou control plane funcionarem.
RUN groupadd --gid 10001 infra \
    && useradd --create-home --uid 10001 --gid infra --shell /usr/sbin/nologin infra \
    && mkdir -p /app /home/infra \
    && chown root:root /app \
    && chmod 0555 /app

WORKDIR /app
COPY package.json ./
COPY src ./src
COPY public ./public
RUN chmod -R a+rX /app

ENV NODE_ENV=production \
    OPENBOT_PROJECT_ID=exodus \
    OPENBOT_BIND=0.0.0.0 \
    OPENBOT_PORT=8080

USER 10001:10001
EXPOSE 8080
ENTRYPOINT ["node", "src/main.js"]
