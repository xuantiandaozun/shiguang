# 多阶段构建极速 Go 静态拾光服务端（内置 Web 控制台，零 CGO）
FROM node:22-alpine AS web-builder
WORKDIR /app
COPY package.json package-lock.json vite.web.config.ts ./
RUN npm ci --ignore-scripts
COPY server/web ./server/web
RUN npx vite build --config vite.web.config.ts

FROM golang:1.24-alpine AS go-builder
WORKDIR /app/server/go-server
COPY server/go-server/go.mod server/go-server/go.sum ./
RUN go mod download
COPY server/go-server ./
COPY --from=web-builder /app/server/shiguang-server/web-dist ./internal/webassets/dist
RUN CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build -trimpath -ldflags="-s -w" -o /out/shiguang-server ./cmd/shiguang-server

FROM alpine:3.21
RUN apk add --no-cache ca-certificates bash curl tar tzdata
ENV TZ=Asia/Shanghai \
    SHIGUANG_BIND=0.0.0.0:18790 \
    SHIGUANG_DATA_DIR=/data \
    SHIGUANG_WORKERS=2 \
    GOMEMLIMIT=128MiB \
    GOGC=50
VOLUME ["/data"]
EXPOSE 18790
COPY --from=go-builder /out/shiguang-server /usr/local/bin/shiguang-server
ENTRYPOINT ["/usr/local/bin/shiguang-server"]
