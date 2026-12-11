#!/usr/bin/env bash
# 备份 SQLite（WAL 模式下必须用 .backup / VACUUM INTO，不能直接 cp）。
# 用法：./scripts/backup.sh [config.toml] [backup_dir]
set -euo pipefail
cfg="${1:-config.toml}"
out_dir="${2:-backups}"
db=$(sed -n 's/^path *= *"\(.*\)".*/\1/p' "$cfg" | head -1)
db="${db:-data/werewolf.db}"
[ -f "$db" ] || { echo "找不到数据库：$db" >&2; exit 1; }
mkdir -p -m 700 "$out_dir"
stamp=$(date +%Y%m%d-%H%M%S)
target="$out_dir/$(basename "${db%.db}")-$stamp.db"
if command -v sqlite3 >/dev/null 2>&1; then
  sqlite3 "$db" ".backup '$target'"
elif command -v python3 >/dev/null 2>&1; then
  python3 - "$db" "$target" <<'PY'
import sqlite3, sys
src, dst = sys.argv[1], sys.argv[2]
con = sqlite3.connect(f"file:{src}?mode=ro", uri=True)
con.execute("VACUUM INTO ?", (dst,))
con.close()
PY
else
  echo "需要 sqlite3 或 python3 才能热备份" >&2
  exit 1
fi
chmod 600 "$target"
echo "已备份 $db → $target（$(du -h "$target" | cut -f1)）"
