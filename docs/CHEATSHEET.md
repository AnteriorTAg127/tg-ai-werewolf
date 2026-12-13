# 命令速查表（手机一屏版）

> 所有回复默认**私聊**，群里只出现「状态板」和按钮。管理员 = `[bot].admins` 或群管理员（`[admin].allow_group_admins`）。

## 板子

| 配置 `[board].name` | 人数 | 角色 | 屠边 |
|---|---|---|---|
| `nine` | 9 | 3 狼 · 3 民 · 预言家 · 女巫 · 猎人 | 狼人胜：神/民任一边全灭 |
| `twelve` | 12 | 4 狼 · 4 民 · 预言家 · 女巫 · 猎人 · 白痴 | 同上 |
| `six` | 6 | 2 狼 · 2 民 · 预言家 · 女巫 | 狼人全灭但仍有其他存活 → **平局**（特殊规则，见 RULES §9） |

## 报名阶段

| 命令 | 谁 | 作用 |
|---|---|---|
| `/join [座位]` | 所有人 | 自动分配/指定座位（**入座即禁言**） |
| `/leave` | 已入座 | 退出（私聊也行） |
| `/start` | 管理员 / 私聊任一已入座玩家 | 开局发牌；AI 补位时补满空位 |
| `/status` | 所有人 | 阶段、天数、全部座位、警长、存活人数 |
| `/my` | 所有人 | 私聊重复自己的身份 |
| `/help` | 所有人 | 命令列表 |

## 发言阶段（白天辩论/上警发言/遗言/警长发言）

- 只有**当前发言者**不会被禁言，其余全员禁言；发言者发 `/end` 结束。
- 超时 = 自动 `end`；到点前 `[vote].announce_countdown_at` 秒会群里提醒一次「⏳ 还剩 N 秒」；发言者 1 条消息计入「发言条数」，超过 `[speech].max_messages_per_turn` 会被**删消息**（这是唯一会删你消息的地方；`[speech].enforce_delete=false` 时只私聊提醒、不删）。
- 管理员在发言阶段发 `/end` = 提前结束该发言。
- **狼人自爆**：白天发言/PK/投票阶段发 `/explode`（别名 `/自爆`）→ 自爆者出局、本日流程立即中止、直接入夜；警长自爆先走警徽移交再入夜（`wolf.self_explode_enabled=false` 时禁用）。

## 夜间（只有对应角色私聊/群命令有效，其余人 `PermissionDenied`）

| 角色 | 命令 |
|---|---|
| 狼人 | `/kill 座位`（最后一次登记为准；`/kill 空` = 空刀） |
| 预言家 | `/check 座位`（结果只私聊你） |
| 女巫 | `/save` 救今晚刀口；`/poison 座位` 毒人（各一次，`same_guard_and_save=die` 时同守同救会死） |
| 守卫 | `/guard 座位`（可守自己；不能连续两晚守同一人） |
| 其他 | `/pass` 放弃本阶段 |

## 投票

- **≤10 名候选人**：群命令 `/vote 座位`（`/vote` = 弃票；不能投自己；可改票）。
- **>10 名候选人**：自动发起**非匿名按钮投票**（每人一票，点按钮改票；弃票不点）。
- 平票按 `[vote].pk_tie_result`；警长票按 `[sheriff].vote_weight`（默认 1.5 票，`twelve` 板与普票同权）。

## 警长（`[sheriff].enabled = true` 时）

| 命令 | 阶段 | 作用 |
|---|---|---|
| `/sheriff` | 第 1 天报名阶段 | 上警 |
| `/sheriff`（再来一次） | 同上 | 退水 |
| `/badge 座位` / `/badge 0` | 你死亡时（遗言/黎明/开枪窗口） | 移交警徽 / 撕毁 |

- 警长竞选：上警 → 依次发言 → 全体投票 → 得票最高者（可并列 → 见 `[sheriff]` 配置）当选；无人上警则本局无警长。
- 警长死亡即进入交徽窗口（超时按 `[sheriff].badge_on_death`：`transfer` 随机移交给存活玩家 / `destroy` 撕毁）。
- 警长被放逐时：先交徽，再遗言。

## 死亡结算

- 猎人被刀/被放逐/被毒 → 夜间或遗言窗口可 `/shoot 座位`（也可 `/shoot` 空 = 放弃）；狼刀+女巫毒同时死两人时两名猎人依次开枪。
- 白痴被放逐 → **翻牌免死**，失去投票权；不吃刀的规则按 RULES §4。
- 屠边达成或狼人全灭即终局，Bot 汇总私聊各角色。

## 管理员

| 命令 | 作用 |
|---|---|
| `/start` | 开局 |
| `/kick 座位` | 踢人 |
| `/result` | 提前结算/公布结果 |
| `/unlock-all` | 解除全员禁言（只用一次；命令别名 `/unmute`） |
| `/doctor` | 权限自检（读取 Bot 权限/群设置/工具版本） |
| `/end` | 发言结束；投票阶段 = 提前关票 |

## 配置开关（`config.toml`，种子见 `config.example.toml`）

| 节 | 关键项 |
|---|---|
| `[board]` | `name`（nine/twelve/six）、`allow_duplicate_roles` 等见 RULES §8 |
| `[ai]` | `enabled`、`fill`（AI 补位）、`base`/`model`/`api_key_env`、`timeout_sec` |
| `[bot]` | `token_env`、`admins`、`api_base`（自定义 Bot API 网关时必须配 `proxy`） |
| `[sheriff]` | `enabled`、`vote_weight`、`badge_on_death` |
| `[speech]` | `duration_sec`、`max_messages_per_turn`、`unmute_scope` |
| `[night]`/`[vote]`/`[last_words]` | 各阶段时长、平票规则、遗言开关 |
| `[monitor]` | `enabled`、`bind`、`public_url`、`token_env` |
| `[admin]` | `allow_group_admins`、`player_policy`（`ignore`/`reject`/`fatal`）、`delete_off_turn_messages` |
| `[storage]` | `path`（默认 `data/werewolf.db`，WAL） |

## 常见故障

| 症状 | 处理 |
|---|---|
| Bot 收不到普通发言 | BotFather 里**关闭 privacy mode**（见 `docs/SMOKE.md` §0），再重启 |
| 启动报「privacy mode 未关闭」 | 默认 `require_privacy_mode_off=true` 会拒绝启动：去 BotFather 关掉 privacy，或临时把该键设为 `false`（代价：Bot 看不到自由发言，删消息/条数限制退化） |
| 日志刷 `Conflict: terminated by other getUpdates` | 有旧实例/旧机器还在轮询：`pkill -f werewolf-app`；或 `curl -F "" https://api.telegram.org/bot<TOKEN>/deleteWebhook` |
| 登录/拉取全挂 | 走代理：`[bot].proxy = "http://127.0.0.1:17890"`（本机实测需要）；或直接换 `[bot].api_base` 自建网关 |
| 看不到投票按钮 | 候选人 >10 才会走按钮；≤10 请用 `/vote 座位` |
| 面板打不开 | 检查 `[monitor].bind`、防火墙与 Bearer token（`smoke` 种子 token 仅示例） |
