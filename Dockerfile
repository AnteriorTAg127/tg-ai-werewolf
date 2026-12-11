# syntax=docker/dockerfile:1
# 构建：docker build -t tg-ai-werewolf .
# 健康检查：--check 只加载配置 + 建库后退出（不连 Telegram，不需要 token）。

FROM rust:1.100-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p werewolf-app --offline || cargo build --release -p werewolf-app

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home /data werewolf \
    && mkdir -p /data /etc/werewolf && chown werewolf:werewolf /data
COPY --from=build /src/target/release/werewolf-app /usr/local/bin/tg-ai-werewolf
COPY deploy/docker-config.toml /etc/werewolf/config.toml
COPY deploy/healthcheck.sh /usr/local/bin/werewolf-healthcheck
RUN chmod +x /usr/local/bin/werewolf-healthcheck
USER werewolf
WORKDIR /data
ENV WEREWOLF_LOG=info,werewolf=debug
EXPOSE 8787
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
  CMD ["/usr/local/bin/werewolf-healthcheck"]
ENTRYPOINT ["/usr/local/bin/tg-ai-werewolf"]
CMD ["--config", "/etc/werewolf/config.toml"]
