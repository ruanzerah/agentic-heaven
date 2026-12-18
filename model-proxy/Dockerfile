FROM node:22-bookworm-slim

ENV NODE_ENV=production \
    MODEL_PROXY_PORT=4000 \
    MODEL_PROXY_BIND=0.0.0.0 \
    MODEL_PROXY_DATA_DIR=/data

WORKDIR /app
COPY package.json server.js translate.js ./
RUN mkdir -p /data && chown -R node:node /data

USER node
EXPOSE 4000
VOLUME ["/data"]

HEALTHCHECK --interval=10s --timeout=3s --start-period=5s --retries=5 \
  CMD node -e "fetch('http://127.0.0.1:'+(process.env.MODEL_PROXY_PORT||4000)+'/health').then(r=>process.exit(r.ok?0:1)).catch(()=>process.exit(1))"

CMD ["node", "server.js"]
