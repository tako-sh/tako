FROM node:24-bookworm-slim AS dependencies
WORKDIR /app
COPY package.json package-lock.json ./
COPY tako-sdk ./tako-sdk
RUN npm ci --install-links --omit=dev --no-audit --no-fund

FROM node:24-bookworm-slim
WORKDIR /app
ENV NODE_ENV=production
COPY --from=dependencies /app/node_modules ./node_modules
COPY package.json index.ts ./
CMD ["node", "node_modules/tako.sh/dist/entrypoints/node-server.mjs", "index.ts"]
