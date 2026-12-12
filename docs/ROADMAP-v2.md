# 后续路线（v2 候选，等你拍板）

> 原则不变：凡是**改动对局规则**或**新增默认行为**的，先写在本文档里等你点头；纯 UX/文档/测试随时可做。

## A. 警长 v2（规则项，需批准）

现状（v1，已上线且默认 `sheriff.enabled = false`）：

- 第 1 天白天前有「上警报名 → 依次发言 → 全员投票」；得票最高者当选
- 警长 1.5 票、决定平票发言顺序、死亡可移交/撕毁
- **未做**：警长指定发言顺序（警左/警右）、警徽流、上警退水后的发言时长差异

候选实现（选一个或组合）：

| 方案 | 内容 | 影响面 |
|---|---|---|
| A1 警左/警右 | 警长当选后发 `/order left\|right`，白天从该方向轮转；默认按座位升序 | core 发言顺序 + 面板/提醒文本 + 测试 |
| A2 警徽流 | 警长可预设「我死后警徽给 X」；死亡时自动走 `pending_badge` | core 状态 + 命令 + 测试 |
| A3 上警退水 | `/sheriff off` 后不再进入警长投票 | 命令 + 测试（小） |

建议：先 A1（最常被问「从谁开始」），A2 次之。**回复「A1」「A1+A2」即可开工。**

## B. AI 实局（需要 key，无规则变更）

- 配置已就绪：`[ai] enabled=true`、`[llm] base_url/model/api_key_env`
- 只要环境里有 `LLM_API_KEY`，重启即生效；没 key 时 AI 补位自动关闭（不会卡局）
- 可选：`ai.fill_empty_seats=true` 时用 AI 补满空位；`ai.demo_mode=true` 允许 `/werewolf demo`

## C. Webhook 模式（部署项）

- 配置字段已留：`telegram.webhook_enabled` / `webhook_addr` / `webhook_url` / `webhook_secret`
- 需要公网 HTTPS 证书；当前轮询模式已稳定，建议**暂不切换**，除非你要多实例扩容

## D. 12 人局 / 更多板子

- `twelve`、`twelve_guard` 已在代码与测试里；只差 12 个真人跑一局
- 若要「狼美人/白狼王/骑士」等新角色，属于规则扩展，先出设计再实现

## E. 国际化（i18n）

- 当前全中文；若要做英文/繁中，建议先抽 `messages.rs` 词条表，再按 locale 选表
- 工作量中等，优先级低于 A/B

## F. 待清理的小项（随时可做）

- `/status` 里「当前发言」已加；下一步可加「剩余秒数」（需要房间层把 deadline 传给 Table）
- 面板：事件搜索、按座位过滤（纯前端）

## 设计草案（待批准后实施）

### A1 警左/警右发言顺序

- 状态：`GameState.speech_order: SpeechOrder { Clockwise, WolfLeft, WolfRight, SheriffLeft, SheriffRight }`（配置 `speech.order`，默认 `clockwise`）。
- 警长产生且选项为 `sheriff_left/right` 时，白天发言从警长座位起按方向枚举存活座位，跳过警长本人（若双警徽则按当前持有者）。
- 首日未产生警长时回退 `clockwise`，日志 `phase=speaking reason=order_fallback`。
- 现有 `next_speaker` 已有"跳过 sheriff 位"逻辑，改造点是把「谁先手」从固定 `snapshot.day` 顺序改为显式起点。
- 测试：警长在 3 号、顺序 sheriff_right 时，发言序列应为 4,5,6,7,8,9,1,2；无警长时回退为 1,2,...。

### A2 警徽流

- 警长白天发言时可用 `/badgeflow 4 7` 登记「警徽流」；数据存 `GameState.badge_flow: Vec<Seat>`（只公开到监看/复盘，不公开到群）。
- 警长死亡（夜间被刀/被放逐/猎人带走）时，`begin_badge` 已有移交窗口：
  - 若警长已登记 `badge_flow` 且首位在世 → 自动按警徽流移交，群内发「🎖 警徽按警徽流移交给 N 号」，跳过手动窗口；
  - 若警徽流全灭 → 按 `badge_on_death`（destory=撕毁）。
- 撕毁/移交均写 `Event::Badge`，复盘可见「警徽流 4→7，最终移交 7」。
- 测试：夜间刀警长 + 警徽流 4（在世）→ 白天无 `Phase::Badge`，直接公告移交 4；警徽流 4/7 都不在世 → 公告撕毁。

### A3 退水

- `Phase::SheriffRun` 期间，上警玩家可 `/quit`：从 `sheriff_candidates` 移除，广播「N 号退水」，若退到 0 人则跳过竞选直接 `Night`。
- AI 上警者同样可退水（决策条件：发言被踩/警徽流冲突）。
- 测试：3 人上警、1 人退水 → 剩余 2 人进 `SheriffVoting`；全员退水 → 次日直接 `Night`。

### A4 12 人局验证

- `twelve_guard` 已内置（4 狼 + 预/女/猎/守 + 4 民），需补 e2e：12 人满员开局、首夜、首日投票、胜负判定（屠边/屠城），断言 `table.voices` 无重复可发言。

### 验收标准

- 每个特性：单测 + 一条 e2e + 面板复盘可见 + `docs/ACCEPTANCE.md` 增补；
- 默认配置保持 `speech.order = clockwise`、`sheriff.badge_on_death = transfer`，A1/A2/A3 走 opt-in 配置，不改变现有局体感。

