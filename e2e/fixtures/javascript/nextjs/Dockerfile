FROM node:24-bookworm-slim
WORKDIR /app
COPY package.json tako-sdk.tgz ./
RUN npm install --include=dev --no-audit --no-fund
COPY . .
RUN npm run build \
  && mkdir -p .next/standalone/.next/static .next/standalone/public \
  && cp -R .next/static/. .next/standalone/.next/static/ \
  && cp -R public/. .next/standalone/public/
CMD ["node", "node_modules/tako.sh/dist/entrypoints/node-server.mjs", ".next/tako-entry.mjs"]
