#!/bin/sh
# 容器健康探针：优先 HTTP /healthz（免 token，验证进程真的在跑）；
# 面板关闭/端口不通时回退到 --check（只验证配置与库可读）。
if curl -fsS --max-time 3 "http://127.0.0.1:${PANEL_PORT:-8787}/healthz" >/dev/null 2>&1; then
  exit 0
fi
exec /usr/local/bin/tg-ai-werewolf --check -c /etc/werewolf/config.toml >/dev/null 2>&1
