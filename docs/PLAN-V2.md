# v2 功能提案（待审批，未实现）

> 本文件只是**提案**，不改任何现有规则与默认值。你在群里说「批准哪几项」，我再按项排期实现；
> 未批准的项保持现状。现有 v1.3.0 行为不受影响。

## 提案 1：警长指定发言顺序（规则变更）

**现状**：白天发言固定从 1 号位起按座位轮转（`RULES.md §4` 已注明本版不含警长指定顺序）。

**提案**：第 1 天警长出结果后，警长可用 `/werewolf order 3,5,7,2` 指定从某位开始、或完整顺序；未指定则沿用座位序。

- 配置：`[sheriff].day1_order = "seat" | "chief"`（默认 `seat`，保持兼容）
- 命令：`/werewolf order 5`（从 5 号起顺延）/ `/werewolf order clear`；仅当局警长可用
- 边界：警长已死/无警长 → 忽略并提示；顺序里含死人/重复/越界 → 拒绝并列出合法座位；超时不指定 → 自动按座位序
- 测试：`order` 生效/拒绝/超时回退/警长死后失效，各一条 e2e
- 影响面：`werewolf-core`（发言次序）、`werewolf-tg`（命令）、`RULES.md`、`CHEATSHEET.md`
- 工作量：约半天（含测试与文档）

## 提案 2：Webhook 接入（部署形态）

**现状**：仅长轮询（`docs/DEPLOY.md` 已写明）。反代后长轮询可用但延迟略高。

**提案**：新增 `[telegram].mode = "poll" | "webhook"`（默认 `poll`），webhook 模式：

- 配置：`[webhook] url = "https://bot.example.com/tg/<secret>"`、`listen = "127.0.0.1:8788"`、`secret_token = "…"`
- 启动：`setWebhook(url, secret_token, allowed_updates)`；退出时 `deleteWebhook`（可配 `drop_pending`）
- 路由：axum `POST /tg/<secret>`，校验 `X-Telegram-Bot-Api-Secret-Token`，只接受 `message`/`callback_query`/`poll_answer`
- 兼容：`mode=poll` 行为完全不变；`proxy_url` 仍作用于出站 API
- 测试：路由签名校验（对/错/缺失）、重复投递幂等（按 `update_id` 去重）、两种模式切换冒烟
- 影响面：`werewolf-app`（组网）、`docs/DEPLOY.md`
- 风险：需要公网 HTTPS 与证书；不上公网则保持 poll，不影响现有部署
- 工作量：约 1 天

## 提案 3：i18n（中/英）

**现状**：`[bot].language` 字段预留但未生效，文案硬编码中文。

**提案**：文案抽到 `locales/zh.toml` / `locales/en.toml`，`language` 选择；缺 key 回退中文并记 `warn`。

- 范围：群内播报、私聊卡片、命令回执、帮助、按钮文字；**不改**规则逻辑
- 测试：两语言快照测试（同一动作输出稳定）、缺 key 回退、非法语言拒绝启动并提示
- 影响面：几乎全部 `werewolf-tg` 文案、`werewolf-ai` 的 persona 模板（可选）
- 工作量：约 1–2 天（文案量大于代码）
- 备注：如果你只做中文局，这项可以永久不做

## 提案 4：新板子

**现状**：`six` / `nine` / `twelve` / `twelve_guard`。

**提案 A（低风险）**：`ten` = 3 狼 3 民 预言家 女巫 猎人 守卫（10 人，屠边）
- 只需板子配比 + 胜负/技能测试；规则与现有角色完全一致

**提案 B（中风险）**：`twelve_wolfking` = 4 狼（含狼王）4 民 预女猎白，狼王被投/被刀可带走一人
- 新增「狼王开枪」与猎人开枪的结算顺序（同夜双死）、面板/私聊提示
- 需要明确争议规则：狼王被毒能否开枪（建议：能，与猎人一致）、被自爆带走是否触发（建议：不触发）

**提案 C（高风险，先不做）**：狼美人/骑士等主动技能角色

- 建议先只批 A；B 在 A 稳定一周后再评估
- 工作量：A 约 2–3 小时；B 约 1 天

## 审批方式

回复格式随意，例如：

```
批准 1、4A
2 暂缓，3 不做
```

我收到后：先在 `docs/PLAN.md` 记一行变更 → 实现 → 测试 → CI → 发版 tag，全程按现有流程走。
