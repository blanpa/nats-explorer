# Build from the repository root: docker build -f rust-server/Dockerfile .

# Stage 1: Build client (Bun installs the workspace and runs the build scripts)
FROM oven/bun:1-alpine AS client-builder

WORKDIR /app

COPY package.json bun.lock ./
COPY shared/package.json shared/
COPY client/package.json client/
COPY dev/package.json dev/
COPY e2e/package.json e2e/

RUN bun install --frozen-lockfile

COPY tsconfig.base.json ./
COPY shared/ shared/
COPY client/ client/

RUN bun run --filter shared build
RUN bun run --filter client build

# Stage 2: Build the Rust server
FROM rust:1-alpine AS rust-builder

# The C compiler builds the bundled SQLite.
RUN apk add --no-cache musl-dev

WORKDIR /app/rust-server

COPY rust-server/ ./
# The UI is built into the binary (embed-ui), so the image needs no copy of it.
COPY --from=client-builder /app/client/dist /app/client/dist
ARG VERSION=dev
ARG COMMIT=
RUN NE_VERSION=${VERSION} NE_COMMIT=${COMMIT} cargo build --release --locked --features embed-ui

# Stage 3: Production
FROM alpine:3.20

WORKDIR /app

COPY --from=rust-builder /app/rust-server/target/release/nats-explorer .

ENV PORT=3002

EXPOSE 3002

CMD ["./nats-explorer"]
