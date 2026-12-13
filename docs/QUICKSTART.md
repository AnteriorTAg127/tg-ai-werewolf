# 10 分钟跑起来

> 前置：一台 Linux（x86_64）、一个 Bot Token（@BotFather）、Telegram 你所在群的群 ID（如 `-1001234567890`）。

## 1. 装与自检

```bash
tar xzf tg-ai-werewolf-vX.Y.Z-linux-x86_64.tar.gz
cp config.example.toml config.toml     # 填 token / allowed_chats / 管理员
./tg-ai-werewolf --check -c config.toml   # 建议先跑自检；白名单为空会明确报错
```

Docker / systemd / 反代见 [DEPLOY.md](DEPLOY.md)。

## 2. 权限与隐私

- 关掉 Bot 的 **Privacy Mode**（否则机器人在群里读不到普通消息）
- 把 Bot **设为群管理员**，勾选「删除消息」「封禁用户」
- 群内 `/addchatuser` 类教程略；本项目用 `allowed_chats` 白名单

## 3. 入座

> 夜间流程：守卫 → 狼人 → 预言家 → 女巫（解药）→ 女巫（毒药），逐段私聊提示、逐段限时；
> 每段默认 60 秒，错过即放弃（不能补操作）。

- 私聊 Bot `/start` 拿入座深链；或直接点群里别人分享的 `https://t.me/<bot>?start=join_<群id>`
- 玩家自己 `/join`；管理 `/start` 满员开打（开局前群里是安静的）

## 4. 一份小配置

```toml
[telegram]
token = "123:ABC"
allowed_chats = [-1001234567890]
admin_users = [111111111]

[board]
default = "nine"

[monitor]
enabled = true
bind = "0.0.0.0:8787"
token = "换成随机串"
allow_admin = true
```

## 4.5 玩家会用到的命令

> 管理员在大厅可用 `/addai [座位]` 补一个 AI、`/kickai 座位` 移出 AI（对应 ASTR 插件的「小咪加入/踢出AI」）。

| 想做的事 | 命令 |
|---|---|
| 入座 / 离座 | `/join [座位]` · `/leave` |
| 这是什么板子 | `/rules`（阵容+胜负） |
| 我现在该做什么 | 私聊 `/my`（身份卡 + 本阶段可做动作） |
| 投票 / 弃票 | `/vote 座位` · `/vote` |
| 看进度 | `/status` |
| 看以前战绩 | `/history`（私聊回最近 8 局） |
| 主持控场 | `/werewolf extend 60`、`/pause`、`/resume`、`/kick 座位` |

开局后所有提醒都走私聊，群里只出现播报和状态板，不会刷屏。

## 5. 第一时间该验什么

1. `/werewolf 状态` 有回复
2. `/join` 收到私聊回执（已入座 N 号）
3. `/start` 后状态板出现、身份卡私聊到达
4. 面板 `http://<ip>:8787/?token=...` 能看到这局

更多： [REHEARSAL.md](REHEARSAL.md) 联调清单、[ACCEPTANCE.md](ACCEPTANCE.md) 验收标准、[CHEATSHEET.md](CHEATSHEET.md) 一页纸。

### 玩家自己开局（不用管理员）

每个座位上的玩家都能在**私聊**里发 `/start`：机器人会把空位补成 AI 后直接开局。
群里开局仍保留给管理员；两条路径走同一套补位逻辑。
