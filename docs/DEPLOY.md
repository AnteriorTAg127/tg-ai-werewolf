# 部署与运维（DEPLOY）

本文是**部署设置**的说明，属于需要你审批的「设置」范围（对应 `docs/PLAN.md` §9 配置表与 §16 运维安全）。
所有命令与路径均为样例，实施时以 `docs/config.example.toml` 为准。

---

## 0. 数据与崩溃恢复

- 快照库默认 `data/werewolf.db`（`storage.path`，WAL 模式），存的是 **seed + 动作历史 + 座位映射**，不是完整内存镜像；恢复时引擎按历史回放，结果与崩溃前逐步一致。
- 启动时若某个 `allowed_chats` 里有**未结束**的局，机器人自动恢复：**不重放旧播报**，只按当前阶段重新对齐禁言（该禁的禁、该放开的放开），并重发一次状态板。
- 已结束（`finished`）的局不会被恢复。删库不删群：直接停机器人、备份/移走 `werewolf.db` 即可，权限还原走 `restore.mode`。
- 保留策略 `storage.retain_days` 默认 30 天；过期清理在 M3 之后的维护任务里做，当前手动删库即等于清理。

---

## 1. 前置条件清单（缺一不可）

| 项 | 要求 | 检查方式 |
|---|---|---|
| 群类型 | **超级群**（supergroup）。普通群不支持逐人权限限制 | 群设置里能看到「升级为超级群」已完成 |
| Bot 身份 | 群**管理员**，勾选「限制成员」(can_restrict_members) | `/werewolf doctor` 自检输出 |
| 删除消息 | 若要 `speech.enforce_delete=true`，需 can_delete_messages | 同上 |
| 置顶 | 状态板置顶需 can_pin_messages | 同上 |
| privacy mode | **必须关闭**（BotFather `/setprivacy` → Disable），否则收不到玩家自由发言 | `/werewolf doctor` 会实际抓一条群消息验证 |
| Bot token | 环境变量 `TG_BOT_TOKEN`，不写配置文件 | `curl https://api.telegram.org/bot$TG_BOT_TOKEN/getMe` |
| 网络 | 如需代理：`https_proxy` / `net.proxy_url` | `getMe` 返回 `"ok":true` |

> 自检命令 `/werewolf doctor` 会逐项输出：群类型、Bot 权限位、privacy mode、代理连通性、SQLite 可写性、面板端口占用。任何一项红叉都拒绝开局。

---

## 2. 最小运行配置

```bash
export TG_BOT_TOKEN='123456:ABC...'      # A1
export LLM_API_KEY='sk-...'              # A44
export https_proxy='http://127.0.0.1:17890'   # 按需
./tg-ai-werewolf --config /etc/tg-ai-werewolf/config.toml
```

```toml
# /etc/tg-ai-werewolf/config.toml（节选，全量见 docs/config.example.toml）
[telegram]
allowed_chats = [-1001234567890]         # A2：白名单，空数组=拒绝一切群
[perm]
admin_player_policy = "reject"           # A8
[monitor]
enabled = true
bind = "127.0.0.1:8787"                  # A53
```

---

## 3. systemd

```ini
# /etc/systemd/system/tg-ai-werewolf.service
[Unit]
Description=Telegram AI Werewolf
After=network-online.target

[Service]
Type=simple
User=werewolf
WorkingDirectory=/opt/tg-ai-werewolf
EnvironmentFile=/etc/tg-ai-werewolf/env        # 只放 TG_BOT_TOKEN / LLM_API_KEY / 代理
ExecStart=/opt/tg-ai-werewolf/tg-ai-werewolf --config /etc/tg-ai-werewolf/config.toml
Restart=always
RestartSec=3
# 受限沙箱
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ProtectHome=yes
ReadWritePaths=/var/lib/tg-ai-werewolf
StateDirectory=tg-ai-werewolf

[Install]
WantedBy=multi-user.target
```

`env` 文件权限 `chmod 600`，属主 `werewolf`；日志走 journald，`journalctl -u tg-ai-werewolf -f`。

---

## 4. 更新方式的两种选择（已实测均为 axum 0.8 单版本）

| 方式 | 适用 | 说明 |
|---|---|---|
| **长轮询**（默认推荐） | 内网/家宽/无公网 IP | 无需暴露端口，`getUpdates` 拉取；**监看面板仍可只监听 127.0.0.1** |
| **Webhook**（规划中，当前版本仅长轮询） | 有域名与 TLS | 设计为 `webhooks::axum_to_router()` 返回 `axum::Router` 与面板 `.merge()`；**当前没有任何 webhook 代码与配置键**（`[net]` 只有 `proxy_url`，见 PLAN §9.1） |

Webhook 反向代理样例（**规划中，当前版本无 webhook 端点，照抄不会生效**；用长轮询时只需给面板做反向代理/内网访问）：

```nginx
location /tg/webhook {
    proxy_pass http://127.0.0.1:8787;      # 与面板同端口，路径区分
    proxy_set_header X-Forwarded-For $remote_addr;
    client_max_body_size 1m;
}
location /panel/ {                          # 面板建议再加一层 Basic Auth 或只允许内网
    proxy_pass http://127.0.0.1:8787;
    # allow 192.168.0.0/16; deny all;
}
```

---

## 4.5 容器与自检（已内置）

```bash
# 二进制自检：加载配置 → 建库 → 打印板子/时长 → 退出（不连 Telegram）
./tg-ai-werewolf --check -c /etc/tg-ai-werewolf/config.toml

# 容器
docker compose up -d --build
docker compose ps                       # healthcheck：先 curl /healthz，失败再回退 --check
curl -s "http://127.0.0.1:8787/api/games?token=$PANEL_TOKEN"

# systemd 单元语法
systemd-analyze verify deploy/tg-ai-werewolf.service
```

- `deploy/docker-config.toml` 是容器内兜底配置；真实部署用 `./config.toml` 挂载覆盖。
- 容器以 uid 10001 运行，SQLite 在 `/data` 卷；面板默认映射到 `127.0.0.1:8787`。
- 本地已验证：`--check docs/config.example.toml` 会因 `telegram.allowed_chats` 为空而**明确报错**（安全默认，防止误起）；把白名单群 id 填进去后输出 `config check ok：board=nine（9 人）`。`systemd-analyze verify` 仅因本机无 `/usr/local/bin/tg-ai-werewolf` 报不可执行（语法通过）。

---

## 5. 面板安全（A52–A55）

1. 默认 `bind=127.0.0.1:8787`，**不要**直接 `0.0.0.0` 暴露公网。
2. 首次启动生成随机 token 打印到日志；访问需 `Authorization: Bearer <token>`（或 `?token=` 一次性换 cookie）。
3. 面板含 god view（狼队身份、AI prompt），等同管理员权限，按机密对待。
4. 只读：仅 GET + SSE，无写操作；跨域默认关闭。
5. 健康探针：`GET /healthz`（免 token）返回进程 uptime 与各群摘要，适合容器/反代探活；容器内 `deploy/healthcheck.sh` 会先试 `/healthz`，失败再退回 `--check`。

---

## 5.9 停服与信号

`SIGINT` 与 `SIGTERM` 都会触发优雅退出（解禁全员、落最后快照）；只有 `SIGKILL`/`kill -9`、OOM 才会跳过收尾。systemd 默认 `SIGTERM` 即可，无需 `ExecStop`。

## 6. 禁言残留清理（最重要的运维动作）

Bot 崩溃/被踢/网络抖动的极端情况下，可能出现「玩家仍被限制」的状态。三层兜底：

| 层 | 机制 |
|---|---|
| 自动 | 启动自检：读取本局所有入座玩家的 `getChatMember` 实际权限，与 §6 矩阵比对，不一致则纠正（写审计） |
| 手动（群内） | `/werewolf unlock-all`（仅管理员）：逐个座位解除个体限制、回填群默认权限；无人在禁言时不重复调用（幂等） |
| 停机自动 | 房间线程退出（Ctrl-C / 收到 Close / 通道断开）时 `Room::shutdown` 自动解禁全员并落最后快照 |
| 手动（应急） | 群里 `@admin` → 群设置 → 权限 → 对被卡住的成员点「恢复权限」；或移除后重新邀请（会清空个体限制） |

> 语义提醒：Telegram 没有「清除个体权限」的 API，所有恢复都是**回填**；`perm.restore_mode=snapshot` 时按开局快照回填（更准），`chat_default` 时按群默认权限回填（更安全）。

---

## 6.9 日志与轮转

- 日志默认打到 stdout（systemd 下由 journald 收集，无需轮转）。
- 自管日志文件（如 `nohup ./tg-ai-werewolf >> werewolf.log`）请配 logrotate：

```conf
# /etc/logrotate.d/tg-ai-werewolf
/home/werewolf/werewolf.log {
    daily
    rotate 14
    compress
    delaycompress
    missingok
    notifempty
    copytruncate
}
```

- 级别用环境变量 `WEREWOLF_LOG` 控制（`info,wolf=debug` 这种 `tracing` 语法）；排查问题临时调 `debug`，事后调回 `info`。

---

## 7. 数据与备份

| 项 | 位置 | 备份 |
|---|---|---|
| SQLite | `data/werewolf.db`（默认） | `./scripts/backup.sh config.toml backups/`（自动选 `sqlite3 .backup` 或 python `VACUUM INTO`；WAL 下**不要直接 `cp`**。已实测：92K 可读） |
| 迁移 | 启动时自动跑 `migrations/*.sql` | 迁移前自动留 `.bak` |
| 保留 | `storage.retain_days=30` 自动清理 prompt 日志 | 对局事件长期保留（体积小） |

恢复：停服 → 放回 `werewolf.db` → 启动（自动校验 schema 版本，不兼容则拒绝启动并提示）。

---

## 8. 故障排查

| 症状 | 原因 | 处理 |
|---|---|---|
| Bot 收不到玩家发言 | privacy mode 未关 | BotFather `/setprivacy` → Disable → 把 Bot 移出群再拉回（必须） |
| `restrictChatMember` 报 400 `not enough rights` | Bot 不是管理员或缺 can_restrict_members | 补权限 |
| 报 `CHAT_ADMIN_REQUIRED` / `USER_ADMIN_INVALID` | 目标是管理员/群主 | 按 `perm.admin_player_policy` 处理 |
| Poll 发不出去（12 人局） | 选项 >10 | 已自动回退按钮（`vote.mode=auto`） |
| 502 / 超时 | 代理未配置或不可用 | 检查 `net.proxy_url` |
| 面板 401 | token 不对 | `journalctl` 里找首次生成的 token，或用 `monitor.token` 固定 |
| 重启后玩家还禁言着 | 上一进程被强杀 | `/werewolf unlock-all`（已实现，管理员即可），或等启动自检自动纠正 |
| 报 `429 Too Many Requests` | 触发限流 | 看 `retry_after`，Bot 自带令牌桶会退避；若频发则调大 `bot.state_board_edit_interval_ms` |

---

## 9. 升级与回滚

1. 升级前备份：`./scripts/backup.sh config.toml backups/`。建议 cron：`17 4 * * * cd /opt/tg-ai-werewolf && ./scripts/backup.sh config.toml backups/`，并定期把 `backups/` 同步到异地。
2. **重启前自检**：`./scripts/status.sh` 或直接 `tg-ai-werewolf --check -c config.toml`。
   输出里会有两条关键信息：
   - `config check ok：板子 …（N 人），SQLite …`——配置与库都可读；
   - `恢复体检 chat=…：…`——重启后的行为，四选一：
     `无快照（新局）` / `将恢复：phase 第 N 天（M 个动作）` / `空报名残留 → 启动时忽略` / `已结束 → 不恢复`。
     想“重启后一定从干净新局开始”，先确认体检不是「将恢复」。
3. 二进制替换 + `systemctl restart`；启动日志会打印 schema 版本与自检结果。
4. 回滚：换回旧二进制 + 还原备份库。
5. 版本兼容策略：数据库迁移**只增不删**，旧版本读新库会被拒绝启动（避免半迁移损坏）。

## 10. HTTPS / 局域网可信证书（手机装 PWA 需要）

浏览器只在 **HTTPS 或 localhost** 下注册 Service Worker 与「添加到主屏幕」。内网直连 `http://<IP>:8787` 能看面板但不能安装。最小方案：本机跑一个 Caddy 反代（不装系统包、不改防火墙策略，按需手动执行）：

```caddyfile
# Caddyfile
bot.lan {
    reverse_proxy 127.0.0.1:8787
    tls internal
}
```

```bash
caddy run --config Caddyfile        # 或 caddy start
# 根证书（自签）位置：
#   Linux/macOS: ~/.local/share/caddy/pki/authorities/local/root.crt
# 手机安装并信任该证书后，访问 https://bot.lan/?token=… 即可「添加到主屏幕」。
```

要点：

- SSE（`/api/games/{id}/stream`）走反代时需要关闭缓冲：Caddy 默认对 `text/event-stream` 已是 flush 行为；nginx 需 `proxy_buffering off;`。
- 证书域名要和手机访问的域名一致（`bot.lan`），把 hosts/DNS 指到内网 IP。
- 不想折腾证书就继续用 http——面板功能完整，只是不能装主屏、没有离线壳。
