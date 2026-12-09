FROM node:24-bookworm-slim
WORKDIR /app
COPY package.json tako-sdk.tgz ./
RUN npm install --include=dev --no-audit --no-fund
COPY . .
RUN npm run build
CMD ["node", "node_modules/tako.sh/dist/entrypoints/node-server.mjs", ".next/tako-entry.mjs"]
