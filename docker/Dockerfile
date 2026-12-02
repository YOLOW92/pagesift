# pagesift 服务镜像：支持单机模式（--mode standalone）与自适应集群模式（--mode server：gateway / worker / standby），自带 Lightpanda。
#
#   bash docker/build.sh -t pagesift:latest
#   docker run -d -p 3002:3002 -v pagesift-data:/data -e PAGESIFT_API_KEYS=change-me pagesift:latest
#
# 数据（缓存、任务、账本日志、配额记录）在 /data，挂卷后重启容器任务接着跑。
# 配置文件挂到 /etc/pagesift/pagesift.toml 并设 PAGESIFT_CONFIG，或者用环境变量和命令行参数。
# 需要 Chrome 时用 [browser] remote 连外部浏览器（镜像里不带 Chrome）。

ARG RUST_VERSION=1.99
ARG LIGHTPANDA_VERSION=1.0.1

FROM rust:${RUST_VERSION}-bookworm AS build
ARG JOBS=4
WORKDIR /workspace/pagesift
COPY . .
RUN if [ -d docker/.vendor/yolowdoc ]; then \
        mkdir -p /workspace/yolow && mv docker/.vendor/yolowdoc /workspace/yolow/yolowdoc; \
    elif grep -q '\.\./yolow/yolowdoc' Cargo.toml; then \
        echo "ERROR: Cargo.toml patches yolowdoc from ../yolow/yolowdoc; run bash docker/build.sh or publish yolowdoc 0.2.1" >&2; \
        exit 1; \
    fi
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/workspace/pagesift/target \
    CARGO_BUILD_JOBS=${JOBS} cargo build --release --locked -p pagesift \
    && cp target/release/pagesift /pagesift

FROM debian:bookworm-slim
ARG LIGHTPANDA_VERSION
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tini curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home-dir /data --shell /usr/sbin/nologin pagesift \
    && mkdir -p /data /etc/pagesift \
    && chown pagesift:pagesift /data
# Lightpanda 固定版本并校验哈希；升级时一起改版本号和哈希
ADD --chmod=755 \
    --checksum=sha256:551747e35c51ba107b5d5277eca4b48e077b2a3b40f09a047bf6670448bc35fd \
    https://github.com/lightpanda-io/browser/releases/download/${LIGHTPANDA_VERSION}/lightpanda-x86_64-linux \
    /usr/local/bin/lightpanda
COPY --from=build /pagesift /usr/local/bin/pagesift
COPY --chmod=755 docker/docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
COPY --chmod=755 docker/healthcheck.sh /usr/local/bin/healthcheck.sh
# 许可证和第三方署名随镜像走
COPY LICENSE NOTICE docs/COMMERCIAL.md /usr/share/doc/pagesift/
ENV PAGESIFT_DATA_DIR=/data \
    PAGESIFT_LOG=info \
    PAGESIFT_LOG_FORMAT=json \
    LIGHTPANDA_DISABLE_TELEMETRY=true
USER pagesift
VOLUME /data
EXPOSE 3002 7700
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD ["/usr/local/bin/healthcheck.sh"]
# tini 做 PID 1：转发 SIGTERM、回收浏览器子进程；entrypoint 支持 Docker Secrets (*_FILE)
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/docker-entrypoint.sh"]
CMD ["serve", "--host", "0.0.0.0", "--port", "3002"]
