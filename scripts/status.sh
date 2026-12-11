#!/usr/bin/env bash
# 一次看清：bot 进程活着吗、面板/库健康吗、现在重启会发生什么。
set -u
cd "$(dirname "$0")/.."

BIN="./target/release/werewolf-app"
if [[ ! -x "$BIN" ]]; then
  BIN="./target/debug/werewolf-app"
fi

echo "== 进程 =="
if [[ -f werewolf.pid ]] && kill -0 "$(cat werewolf.pid)" 2>/dev/null; then
  ps -p "$(cat werewolf.pid)" -o pid=,etime=,comm=
  echo "PID $(cat werewolf.pid) 存活"
else
  echo "未运行（werewolf.pid 缺失或进程已退出）"
fi

echo
echo "== 最近 20 行日志 =="
tail -n 20 werewolf.log 2>/dev/null || echo "（无日志）"

echo
echo "== 恢复体检 + 配置校验 =="
if [[ -x "$BIN" ]]; then
  "$BIN" --check config.toml 2>/dev/null | tail -n 5
else
  echo "（未编译：先 cargo build --release）"
fi
