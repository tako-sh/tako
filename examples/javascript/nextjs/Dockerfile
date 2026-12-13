FROM node:24-bookworm-slim@sha256:115c0283a4266dd3efe6c0cd3841738842d8fd66fb8b4fd2eebbaee2ff7d27b8 AS build
WORKDIR /app
ENV NEXT_TELEMETRY_DISABLED=1
COPY package.json package-lock.json ./
RUN npm ci --include=dev --no-audit --no-fund
COPY next.config.mjs tsconfig.json ./
COPY app ./app
COPY public ./public
RUN npm run build

# Standalone Next already contains its dependencies. Keep the SDK and its
# dependencies beside the adapter without a second copy of the framework.
RUN npm pkg delete dependencies.next dependencies.react dependencies.react-dom \
    && npm ci --offline --omit=dev --no-audit --no-fund

FROM node:24-bookworm-slim@sha256:115c0283a4266dd3efe6c0cd3841738842d8fd66fb8b4fd2eebbaee2ff7d27b8
WORKDIR /app
ENV NODE_ENV=production NEXT_TELEMETRY_DISABLED=1
COPY --from=build /app/node_modules ./node_modules
COPY --from=build /app/.next/tako-entry.mjs ./.next/tako-entry.mjs
COPY --from=build /app/.next/standalone ./.next/standalone
COPY --from=build /app/.next/static ./.next/standalone/.next/static
COPY --from=build /app/public ./.next/standalone/public
CMD ["node", "node_modules/tako.sh/dist/entrypoints/node-server.mjs", ".next/tako-entry.mjs"]
