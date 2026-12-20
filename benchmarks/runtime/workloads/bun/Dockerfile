FROM oven/bun:1@sha256:3aa040e5445efa09d75bb428a64ba50db13e2b3ac9b6b0c7f145615f62b2ee18 AS build
WORKDIR /build
COPY package.json bun.lock ./
RUN bun install --frozen-lockfile --ignore-scripts
COPY *.ts ./
ARG APP=minimal
RUN bun build --compile --bytecode --format=esm --target=bun --no-install --no-compile-autoload-dotenv --no-compile-autoload-bunfig "$APP.ts" --outfile /bun-http

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c
COPY --from=build /bun-http /bun-http
EXPOSE 3000
ENTRYPOINT ["/bun-http"]
