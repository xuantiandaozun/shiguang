# 多阶段构建极低内存 Linux 静态拾光服务端（内置 Web 控制台）
FROM node:22-alpine AS web-builder
WORKDIR /app
COPY package.json package-lock.json vite.web.config.ts ./
RUN npm ci --ignore-scripts
COPY server/web ./server/web
RUN npx vite build --config vite.web.config.ts

FROM rust:1.92-alpine AS rust-builder
RUN apk add --no-cache musl-dev pkgconfig
WORKDIR /app/server
COPY server/Cargo.toml server/Cargo.lock* ./
COPY server/shiguang-protocol ./shiguang-protocol
COPY server/shiguang-server ./shiguang-server
COPY --from=web-builder /app/server/shiguang-server/web-dist ./shiguang-server/web-dist
RUN cargo build --release --bin shiguang-server

FROM alpine:3.21
RUN apk add --no-cache ca-certificates bash curl tar tzdata
ENV TZ=Asia/Shanghai \
    SHIGUANG_BIND=0.0.0.0:18790 \
    SHIGUANG_DATA_DIR=/data \
    SHIGUANG_WORKERS=2
VOLUME ["/data"]
EXPOSE 18790
COPY --from=rust-builder /app/server/target/release/shiguang-server /usr/local/bin/shiguang-server
ENTRYPOINT ["/usr/local/bin/shiguang-server"]
