# 常见问题（FAQ）

> 与 SMOKE / DEPLOY 互补：这里只回答“为什么”和“怎么绕”。

## 1. 为什么入座后我没法说话？

这是设计：所有人进局默认禁言，只在**你这一轮发言窗口**里解禁。窗口按座位轮转，Bot 会在群里报“轮到 X 发言”。
窗口结束自动重新禁言；超时静默再过 15 秒给你一次补发机会（`last_words` 同款，默认 75% 计时），然后换人。

## 2. 机器人不响应我的命令 / 收不到群消息？

按顺序排查：

1. `/werewolf doctor`（私聊）逐项看红叉；
2. 机器人必须**关闭 BotFather privacy mode**（否则拿不到群内普通消息，`getUpdates` 里看不到发言）；
3. 机器人必须是**超级群管理员**且含 `can_restrict_members`；
4. 没有 token / 网络不走代理：启动 `--check` 会直接报出哪一步失败（`Probe failed` 精确到子项）；
5. 群里命令前缀写 `/werewolf@你的机器人名` 也支持。

## 3. 为什么“设置失败/权限不足”？

逐人禁言需要 Bot 有群管理员权限。普通群不支持个体权限，请把群升级为超级群。
`/werewolf unlock-all` 可一键把全座位的个体限制回填为群默认（幂等，可重复执行）。

## 4. Bot 重启后对局丢了吗？

进行中的对局每 750ms 写快照（`werewolf.db`），重启后自动恢复（面板与命令继续可用）。
**已结束**的对局不恢复（快照会被清理）。注意：进程 fork/exec 场景（如 systemd）建议 `Restart=always` 即可。

## 5. 为什么重启后群权限没恢复？

Telegram 不支持“清除个体限制”，只能**回填**：`restore.mode=snapshot` 按开局快照回填（更准），
`chat_default` 按群默认权限回填（更安全）。推荐 `snapshot`。

## 6. 我想让 AI 参与对局

配置 `[ai].enabled=true`、`provider=openai`、`base_url` 选 OpenAI 兼容端点、`api_key` 填 key、`fill=true` 自动补位。
没有 key 时启动会明确提示“AI 配置不完整”，机器人照常可用（只是没有 AI 玩家）。

## 7. 面板打不开 / 401

面板默认 `0.0.0.0:8787`，首次启动会生成随机 token（见 `/run/werewolf.token`）。带上 `?token=` 访问；
ip=127.0.0.1 免 token。公网请务必配置反向代理与 HTTPS，并把面板视为机密（含狼队现场与 AI prompt）。

## 8. 命令没反应，但其它命令正常

所有命令可带 `/werewolf` 前缀，也可以直接 `/werewolf@机器人名`。群内普通发言默认按“当前发言座位”判定，
轮不到你时消息会被删除（防剧透），这是预期行为。

## 9. 如何升级二进制

1. `scripts/selftest.sh` 全绿 → 2. `cargo build --release` → 3. 停进程 → 4. 替换二进制 →
5. `./target/release/tg-ai-werewolf --check config.toml` → 6. 启动。SQLite 快照向后兼容，无需迁移。

## 10. 开发时“测试全过但真机不行”怎么办

先看 `/werewolf doctor` 与 `/healthz`；再看日志里 `A Telegram error has occurred` 的具体 method（通常 400/403 精确说明缺什么权限）；
最后对照 Acceptance 文档第 9 条（明确的未实现清单）确认不是把 v2 功能当成了 bug。
