#!/usr/bin/env bash
# 一键自检：质量门 + 配置校验 + 运行态健康检查。
# 用法：./scripts/selftest.sh [config.toml]
# 退出码：0 全部通过；1 有失败项。
set -u
cd "$(dirname "$0")/.." || exit 1
CONFIG="${1:-config.toml}"
fail=0
ok()   { printf '  \033[32m✓\033[0m %s\n' "$1"; }
bad()  { printf '  \033[31m✗\033[0m %s\n' "$1"; fail=1; }
step() { printf '\n== %s ==\n' "$1"; }

step "格式"
cargo fmt --all -- --check >/dev/null 2>&1 && ok "cargo fmt" || bad "cargo fmt"

step "Clippy"
cargo clippy --offline --workspace --all-targets -- -D warnings >/dev/null 2>&1 \
  && ok "clippy -D warnings" || bad "clippy -D warnings"

step "测试"
out=$(cargo test --offline --workspace -q 2>&1)
passed=$(printf '%s\n' "$out" | awk '/test result/ {s+=$4} END {print s+0}')
failed=$(printf '%s\n' "$out" | awk '/test result/ {s+=$6} END {print s+0}')
[ "$failed" -eq 0 ] && ok "测试 ${passed} 例全部通过" || bad "测试失败 ${failed} 例"

step "文档"
RUSTDOCFLAGS="-D warnings" cargo doc --offline --workspace --no-deps -q >/dev/null 2>&1 \
  && ok "rustdoc -D warnings" || bad "rustdoc -D warnings"

step "配置"
./target/release/werewolf-app --check "$CONFIG" >/tmp/selftest-check.log 2>&1 \
  && ok "--check $(grep -o 'board=.*' /tmp/selftest-check.log | head -1)" || bad "--check $CONFIG"

step "运行态"
if curl -fsS --max-time 3 --noproxy '*' "http://127.0.0.1:8787/healthz" >/tmp/selftest-health.json 2>/dev/null; then
  ok "/healthz $(head -c 120 /tmp/selftest-health.json)"
else
  bad "/healthz（面板未启动？）"
fi
if curl -fsS --max-time 3 --noproxy '*' "http://127.0.0.1:8787/" 2>/dev/null | grep -q '复制复盘'; then
  ok "面板 UI（时间线/复制复盘在页）"
else
  bad "面板 UI 缺内容"
fi
code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 3 --noproxy '*' "http://127.0.0.1:8787/api/games" 2>/dev/null)
[ "$code" = "401" ] && ok "API 鉴权（无 token → 401）" || bad "API 鉴权异常（$code）"
if [ -f werewolf.pid ] && kill -0 "$(cat werewolf.pid)" 2>/dev/null; then
  ok "进程存活 PID $(cat werewolf.pid)"
else
  bad "进程未运行（werewolf.pid）"
fi

printf '\n== 结果 ==\n'
[ "$fail" -eq 0 ] && { printf '\033[32m全部通过\033[0m\n'; exit 0; } || { printf '\033[31m存在失败项\033[0m\n'; exit 1; }
