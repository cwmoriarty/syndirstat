# Stage 1: Build Web UI
FROM node:20-alpine AS web-builder
WORKDIR /src/web
COPY web/package.json web/package-lock.json ./
RUN npm ci
COPY web/ ./
RUN npm run build

# Stage 2: Build static musl Rust daemon + CLI
FROM rust:1-alpine AS rust-builder
RUN apk add --no-cache musl-dev build-base
WORKDIR /src
COPY Cargo.toml Cargo.lock deny.toml ./
COPY crates/ ./crates/
COPY --from=web-builder /src/web/dist ./web/dist
RUN cargo build --release --locked -p syndirstatd -p syndirstat-tui

# Stage 3: Minimal runtime image
FROM alpine:3.20
RUN apk add --no-cache ca-certificates tzdata ffmpeg \
    && mkdir -p /data/index /volume1
COPY --from=rust-builder /src/target/release/syndirstatd /usr/local/bin/syndirstatd
COPY --from=rust-builder /src/target/release/syndirstat-tui /usr/local/bin/syndirstat-tui

EXPOSE 8742
VOLUME ["/data/index"]
ENTRYPOINT ["/usr/local/bin/syndirstatd"]
CMD ["--host", "0.0.0.0", "--port", "8742", "--data-dir", "/data/index"]
