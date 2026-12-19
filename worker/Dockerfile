# syntax=docker/dockerfile:1
FROM node:22-bookworm-slim

# Runner do worker (Pi Durable) sem credenciais: recebe somente token escopado
# do worker e MODEL_PROXY_URL. A imagem inclui o basico para clonar/editar e
# validar o checkout do Exodus (git, bash, toolchain C/C++, cmake, lua5.1).
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
      bash build-essential ca-certificates cmake git lua5.1 pkg-config util-linux \
      curl dbus fonts-dejavu-core python3 scrot x11-utils xfwm4 xdotool xvfb mariadb-client \
      libboost-system-dev libboost-filesystem-dev libboost-thread-dev libboost-regex-dev \
      libboost-iostreams-dev libmariadb-dev-compat libluajit-5.1-dev libpugixml-dev \
      libfmt-dev libssl-dev libcrypto++-dev libgmp-dev libglew-dev libopenal-dev \
      libvorbis-dev libphysfs-dev libzip-dev libprotobuf-dev protobuf-compiler \
      libglu1-mesa-dev libgl1-mesa-dri libxrandr-dev libxtst-dev libpng-dev \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 infra \
    && useradd --create-home --uid 10001 --gid infra --shell /bin/bash infra \
    && mkdir -p /workspace /data /data/agent /app \
    && chown root:infra /workspace /data \
    && chmod 0770 /workspace \
    && chmod 0750 /data \
    && chown 10001:10001 /data/agent \
    && chmod 0700 /data/agent

WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --omit=dev --ignore-scripts --no-audit --no-fund
COPY src ./src
COPY --chmod=755 entrypoint.sh /usr/local/bin/worker-start

ENV NODE_ENV=production \
    WORKER_WORKSPACE_ROOT=/workspace \
    WORKER_DATA_DIR=/data

# O supervisor roda como root com apenas SETUID/SETGID (compose) para
# iniciar o processo do agente como uid/gid 10001 (infra), sem o token do
# worker no ambiente/memoria do processo que executa comandos/modelo.
# /data fica 0750 root:infra (state.json root 0600) e /data/agent pertence
# ao uid/gid 10001 (0700), onde vivem durable.sqlite e HOME do agente.
USER root
ENTRYPOINT ["worker-start"]
