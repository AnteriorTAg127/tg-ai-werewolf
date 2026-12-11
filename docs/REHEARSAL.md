# 联调排练脚本（真机首局用）

> 目标：15 分钟内完成「2 个真人 + AI 补位」一局，验证禁言/发言权/私聊身份/投票/播报/面板全链路。
> 只看这篇就能操作；出问题按最后一节排查。

## 0. 开局前检查（1 分钟）

| 检查 | 怎么看 | 期望 |
|---|---|---|
| Bot 在线 | `pgrep -af werewolf-app` | 进程在 |
| privacy mode | BotFather `/mybots` → Bot Settings → Group Privacy | **Turned off** |
| Bot 是群管理员 | 群设置 → 管理员 | Bot 有「封禁用户」权限 |
| 机器人在群里 | 群成员列表 | `@ai_werewolf_bot` 在 |
| 配置 | `config.toml`：`[telegram] api_base`（直连留空）、`[ai] enabled=true` | — |
| 环境变量 | 启动脚本里 `TG_BOT_TOKEN`、`LLM_API_KEY` | 都设置 |

启动（本机）：
```bash
TG_BOT_TOKEN=... LLM_API_KEY=... RUST_LOG=info \
  ./target/release/werewolf-app --config config.toml
```
面板：`http://127.0.0.1:8787/?token=<monitor.token>`

## 1. 开一局（5 分钟）

1. 群里发 `/join 1`、`/join 2`（两个真人）；`/start`（任一真人，AI 自动补到 6 人）。
2. 每个人私聊收到「你是 N 号，身份：…」；没收到 = Bot 私聊被挡（先私聊发一句 `/start`）。
3. 夜里按私聊提示行动：狼 `/kill 座位`、预言家 `/check 座位`、女巫 `/save` 或 `/poison 座位`。
4. 白天按顺序自动解禁当前发言者：其他人发言会被秒删 + 私聊提醒（这是设计行为）。
5. 发言者 `/end` 或 60s 超时自动换人；一轮结束开投票 Poll。
6. 投票点 Poll 选项；`/end`（管理员）可提前关票。
7. 局终：所有人被解禁、群内播报胜负、面板出现 `finished`。

## 2. 必查清单（结束后对照）

- [ ] 只有当前发言者能发消息（其他人消息被删且收到提醒）
- [ ] 夜里狼/神/民都被禁言，无「夜里乱说话」
- [ ] 私聊身份卡只到本人，群里无身份泄漏（看状态板/播报）
- [ ] Poll 票型与出局一致；平票按配置进 PK 或 no_exile
- [ ] 终局 `VoiceEngine` 全员解禁（群友能立刻正常聊天）
- [ ] 面板：事件流、AI Trace、倒计时都正常

## 3. 故障速查

| 现象 | 原因 | 处理 |
|---|---|---|
| Bot 收不到普通发言 | privacy mode 没关 | BotFather 关闭后**重新拉群** |
| 禁言失败 `not enough rights` | Bot 不是管理员/无封禁权限 | 群设置给 Bot 管理员 |
| `can't remove chat owner` | 群主无法被禁言 | 预期行为；`admin_player_policy=allow` 的已豁免 |
| 私聊发不出 | 用户没先私聊过 Bot | 让玩家先 `/start` 一次 |
| `/start` 说人数不足 | 未开 AI 补位 | `ai.enabled=true` 且 `fill_empty_seats=true` |
| 整局不动 | 进程/网络停 | 看日志 `tail -f /tmp/werewolf.log` |
| `getUpdates` 403/超时 | 网络或反代 | 检查 `[telegram] api_base`，或换直连 |
