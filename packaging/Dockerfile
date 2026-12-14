# Stage 1: Build Web UI
FROM node:20-alpine AS web-builder
WORKDIR /src/web
COPY web/package.json web/package-lock.json ./
RUN npm ci
COPY web/ ./
RUN npm run build

# Stage 2: Build static musl Rust daemon + CLI and fetch ONNX model
FROM rust:1-alpine AS rust-builder
RUN apk add --no-cache musl-dev build-base bash curl
WORKDIR /src
COPY Cargo.toml Cargo.lock deny.toml ./
COPY crates/ ./crates/
COPY scripts/fetch-onnx-model.sh ./scripts/fetch-onnx-model.sh
COPY --from=web-builder /src/web/dist ./web/dist
RUN chmod +x ./scripts/fetch-onnx-model.sh && ./scripts/fetch-onnx-model.sh
RUN cargo build --release --locked -p syndirstatd && cargo build --release --locked -p syndirstat-tui

# Stage 3: Minimal runtime image
FROM alpine:3.20
RUN apk add --no-cache ca-certificates tzdata ffmpeg \
    && mkdir -p /data/index /volume1 /usr/local/share/syndirstat/models
COPY --from=rust-builder /src/target/release/syndirstatd /usr/local/bin/syndirstatd
COPY --from=rust-builder /src/target/release/syndirstat-tui /usr/local/bin/syndirstat-tui
COPY --from=rust-builder /src/build/models/mobilenetv3.onnx /usr/local/share/syndirstat/models/mobilenetv3.onnx

ENV SYNDIRSTAT_ONNX_MODEL=/usr/local/share/syndirstat/models/mobilenetv3.onnx
EXPOSE 8742
VOLUME ["/data/index"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD wget -q -O /dev/null http://127.0.0.1:8742/api/health || exit 1
ENTRYPOINT ["/usr/local/bin/syndirstatd"]
CMD ["--host", "0.0.0.0", "--port", "8742", "--data-dir", "/data/index"]
