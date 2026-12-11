# 真机冒烟清单（SMOKE）

> 手机操作对照：[`docs/CHEATSHEET.md`](CHEATSHEET.md)（各阶段命令一屏速查）。

> 目标：在**真实 Telegram 测试群**里验证「默认禁言、轮到谁才解禁谁」的完整一局。
> 这是唯一无法在本仓库内自动化的步骤；其余 154 项测试与 CI 已覆盖逻辑层。

## 0. 前置（约 5 分钟）

1. BotFather：`/newbot` 拿 token；`/setprivacy` → **Disable**（必须，否则收不到普通发言）。
2. 建一个测试**超级群**（普通群不支持逐人限制），把 Bot 拉进群 → 设为管理员，勾选：
   - 限制成员（can_restrict_members）**必须**
   - 删除消息（can_delete_messages）、置顶（can_pin_messages）建议
3. 至少再拉 **5 个小号/朋友**（六人局），或者准备用 `/werewolf demo` 让 AI 补位。

## 1. 启动

```bash
cp docs/config.example.toml config.toml
# 改三处：allowed_chats = [测试群 id]、monitor.bind、ai.enabled=false（先不接 LLM）
export TG_BOT_TOKEN='...'
export https_proxy='http://127.0.0.1:17890'   # 按需
./target/release/werewolf-app --check    # 先确认配置与库 OK
WEREWOLF_LOG=info,werewolf=debug ./target/release/werewolf-app --config config.toml
```

群 id 获取：把 Bot 拉进群后随便发一句，日志里会打印 `chat=-100...`；或 `@userinfobot`。

## 2. 自检（验收点 A）

群里发 `/werewolf doctor`（管理员）：

- [ ] 私聊收到四行结果，前三行 ✅（发消息+撤回 / 禁言解禁往返 / 投票创建关闭）
- [ ] 群里只出现「自检探针（即将撤回）」并**已被撤回**
- [ ] 若 Bot 不是管理员：`restrictChatMember` 报 `not enough rights`，日志可见

## 3. 一局六人（验收点 B）

| 步骤 | 期望 |
|---|---|
| 6 人依次 `/werewolf join` | 每人私聊「已入座 N 号」；群里状态板更新 |
| 任一玩家 `/werewolf start` | 群里出现「游戏开始」公告；**除发言者外全员被禁言** |
| 轮到某玩家发言 | 仅该玩家能发文字；发满 3 条或超时后自动禁言 → 下一位解禁 |
| 非发言玩家发消息 | 消息被删除（或 Bot 提示），且不打断流程 |
| 白天 `/werewolf vote 3` | 消息被处理并私聊确认；公开 Poll 出现（≤10 人） |
| 投完 / 超时 | Poll 自动关闭，票数写进状态板 |
| 任意时刻 `/werewolf status` | 返回当前天数/阶段/存活 |

## 3.1 12 人局（>10 候选 → 按钮投票）

| 步骤 | 期望 |
|---|---|
| 12 人 `/join`，`[sheriff] enabled=true`，`/start` | 首夜结束进入「上警报名」 |
| 11 人 `/sheriff` | 群消息提示「候选 11 人，超过原生 Poll 上限，改用按钮」 |
| 唯一非候选人点按钮 | 私聊「已记录你的票：N 号」；再点别人 = 改票；关票后群里出现「投票结果：…」 |
| 警长被放逐/刀死 | 进入 `/badge` 窗口：`/badge 座位` 移交、`/badge 0` 撕毁；超时自动撕毁 |
| 全阶段只超时（没人操作） | 12 人局也能在 400 次推进内正常分出胜负，赛末全员解禁 |

## 3.2 猎人开枪窗口

| 步骤 | 期望 |
|---|---|
| 猎人被刀/被放逐 | 之后 `/shoot 座位` 开枪；`/shoot`（空参）或 `/pass` 放弃开枪 |
| 开枪窗口里 `/end` | 提示「N 号猎人还没开枪：先用 /shoot…」而不是无声卡住 |

## 4. 监看（验收点 C）

- [ ] `curl -s http://127.0.0.1:8787/healthz` 返回 `"status":"ok"` + 当前群摘要（免 token）
- [ ] 日志里打印面板 token；浏览器打开 `http://127.0.0.1:8787/?token=<token>` 能看到实时事件
- [ ] 顶部倒计时每秒跳动（`tick` 事件）
- [ ] 详情页 `vis` 切到 `judge` 能看到狼队身份与 AI prompt；切回 `public` 只剩公开信息
- [ ] 局结束后用「回放到此」拖动序号能回看任意时刻

## 5. 崩溃恢复（验收点 D）

- [ ] 白天发言中途 `kill -9` 进程 → 重启
- [ ] 日志出现「恢复未完成对局」；**没有重放旧播报**
- [ ] 全员权限被重新对齐：该禁言的仍禁言、当前发言者已解禁
- [ ] 状态板被重新贴出（可能需要重新置顶）

## 6. 收尾检查

- [ ] 局结束（或 `/werewolf stop`）后**所有玩家都能正常发言**（无残留禁言）
- [ ] 直接 Ctrl-C 再重启，也不会有人被卡住（停机自动解禁）

## 7. privacy 关闭后的再验证（2026-12-12 实测补充）

启动自检会打印 `Bot 在本群是管理员` / `无法访问白名单群` / privacy 拒绝启动。privacy mode 开着时**命令仍可用**，但 Bot 收不到普通发言，以下功能会退化：条数限制、非发言者提醒/删消息、`/status` 之外的“谁在说话”判断。

关掉 privacy（BotFather → Bot Settings → Group Privacy → Turn off）后，按顺序验证：

1. `require_privacy_mode_off = true` 启动**不再报错**。
2. 群里发一句普通文本（非命令）：日志出现该消息被路由到房间/被删除的 warn，而不是静默丢弃。
3. 开局后非发言者发一句 → 收到私聊提醒，群消息被撤回（需删消息权限）。
4. 发言者第 4 条消息（`max_messages_per_turn=3`）被撤回 + 私聊提醒。
5. 把 `enforce_delete=false` 重启再试：只提醒不撤回，行为符合配置。

## 8. 出问题时要抓的材料

```bash
WEREWOLF_LOG=debug,werewolf=trace ./target/release/werewolf-app --config config.toml 2>&1 | tee smoke.log
sqlite3 data/werewolf.db "select chat,phase,day from games;"
sqlite3 data/werewolf.db "select * from events order by rowid desc limit 20;"
```

日志里 `restrict`/`unrestrict`/`delete` 失败会带 Telegram 的 `description`（例如 `not enough rights`、`message to delete not found`），贴这几行就能定位。
