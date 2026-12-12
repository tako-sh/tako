FROM oven/bun:1@sha256:3aa040e5445efa09d75bb428a64ba50db13e2b3ac9b6b0c7f145615f62b2ee18 AS build
WORKDIR /build
COPY package.json bun.lock ./
RUN bun install --frozen-lockfile --ignore-scripts
COPY *.ts ./
ARG APP=minimal
RUN bun build --compile --bytecode --format=esm --target=bun --no-install --no-compile-autoload-dotenv --no-compile-autoload-bunfig "$APP.ts" --outfile /bun-http

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
COPY --from=build /bun-http /bun-http
EXPOSE 3000
ENTRYPOINT ["/bun-http"]
