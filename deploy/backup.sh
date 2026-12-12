#!/usr/bin/env bash
# 快照库在线备份：sqlite 在线备份 API（WAL 模式下也安全），保留最近 N 份。
#
#   bash deploy/backup.sh [数据目录] [保留份数]
#   默认：./data 3 份；备份落在 <数据目录>/backups/werewolf-<UTC时间>.db
set -euo pipefail
DIR="${1:-./data}"
KEEP="${2:-3}"
DB="$DIR/werewolf.db"
[ -f "$DB" ] || { echo "找不到 $DB（先跑起 Bot 再备份）" >&2; exit 1; }
mkdir -p "$DIR/backups"
OUT="$DIR/backups/werewolf-$(date -u +%Y%m%dT%H%M%SZ).db"
python3 - "$DB" "$OUT" <<'PY'
import sqlite3, sys
src, dst = sys.argv[1], sys.argv[2]
s = sqlite3.connect(src)
d = sqlite3.connect(dst)
s.backup(d)
d.execute("PRAGMA wal_checkpoint(TRUNCATE)")
d.close(); s.close()
PY
ls -1t "$DIR"/backups/werewolf-*.db | tail -n "+$((KEEP+1))" | xargs -r rm -f
echo "已备份 → $OUT（保留最近 $KEEP 份）"
ls -lh "$DIR/backups" | tail -n +2
