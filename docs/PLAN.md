# TG-AI-Werewolf 实施计划（v0.1-draft，待审批）

> 版本：**v0.82**｜状态：**已获批准并持续执行**（审批记录见文末）。
> 目标仓库：`https://github.com/AnteriorTAg127/tg-ai-werewolf`（**已创建**，public / MIT / 默认分支 `main`）
> 文档日期：2026-12-11（v0.2 增补结算算法、调用预算、规则书与配置样例）

已随本文件交付的文档（均已本地落盘，待审批后随 M0 一起提交）：

| 文件 | 作用 |
|---|---|
| [`docs/PLAN.md`](PLAN.md) | 本文件：决策、状态机、禁言矩阵、配置表、里程碑 |
| [`docs/RULES.md`](RULES.md) | 面向玩家的规则书 + 20 条争议裁定（R1–R20） |
| [`docs/UPSTREAM.md`](UPSTREAM.md) | 借鉴映射：上游 `文件:行` → 本项目落点 → 差异 |
| [`docs/config.example.toml`](config.example.toml) | §9 全部 60 项配置的 TOML 样例（与 §9 键名逐项一致，已通过 `tomllib` 校验） |
| [`docs/TESTVECTORS.md`](TESTVECTORS.md) | M1 验收用的黄金用例：夜间结算 13 例、计票 10 例、狼刀 5 例、板子 12 例、胜负 7 例（已用参照实现跑通） |
| [`docs/DEPLOY.md`](DEPLOY.md) | 部署与运维：前置条件、systemd、长轮询/Webhook 取舍、面板安全、**禁言残留清理**、备份与排障 |
| [`NOTICE`](../NOTICE)、[`LICENSES/`](../LICENSES/) | 上游版权与 MIT 全文（合规要件） |
| [`README.md`](../README.md) | 项目首页，顶部含借鉴声明与 Telegram 硬限制说明 |

---

## 0. 一页速览

| 项 | 结论 |
|---|---|
| 语言/运行时 | Rust 2024 edition（本机 rustc 1.100.0），单二进制 |
| Telegram 框架 | `teloxide 0.17.0`（已在本机拉取源码核对 API 名与参数上限） |
| 群形态要求 | **超级群（supergroup）**，Bot 为管理员且具备 `can_restrict_members` |
| 禁言模型 | **只对入座玩家逐人 `restrictChatMember`，绝不改群默认权限**，普通群友正常聊天不受影响 |
| 私密通道 | 私聊 Bot + `t.me/<bot>?start=<nonce>` 深链，角色卡/夜间行动走私聊 |
| 白天投票 | 非匿名原生 Poll（存活 ≤10 人）；存活 >10 人自动切内联按钮计票（Poll 上限 10 选项，已核对源码注释 `2-10 answer options`） |
| 监看后台 | 本地 Web 面板：axum + SSE + 事件回放（可看 AI 内心独白与私聊全文） |
| AI | 补位 + 主持/法官 + 复盘 + 全 AI 演示局，四种全做 |
| 板子 | 6 人 / 9 人 / 12 人经典 / 12 人守卫 / 自定义配比 |
| 机制 | 夜间行动、发言、投票、PK、遗言、猎人开枪、狼自爆、白痴翻牌、守卫连守、警长竞选/警徽/归票、女巫与守卫结算细则（全量） |
| 许可证 | MIT，并在 README/NOTICE 明确标注对两个上游项目的借鉴 |

---

## 1. 目标与非目标

### 1.1 目标
1. 在 Telegram 上跑完整的文本狼人杀：真人入座、Bot 做法官、AI 补空位。
2. **用「默认禁言、轮到谁才解禁谁」实现发言权轮转**，且只作用于本局玩家，不影响群里其他人的正常聊天。
3. 有后台监看：任意时刻能看到全部状态、事件流、每个 AI 的输入与决策依据、并可回放整局。
4. MIT 开源，README 顶部显著标注借鉴来源与借鉴点；仓库公开可复现构建。
5. 所有设置项在本文件中列明、经你审批后才落地为代码默认值与配置结构。

### 1.2 非目标（一期不做）
- 语音房/实时语音（RTMP、语音识别）。发言以文本为主；语音留接口位（见 §12.6）。
- 视频/动画主持、AI 语音合成（TTS）。
- 跨实例分布式部署、Redis 集群、多机房。
- 与 QQ/AstrBot 的运行时兼容层（只借鉴思路，不做适配器）。

---

## 2. 借鉴声明与许可证（硬性要求）

两个上游均为 **MIT**（已核实：`libin99527/astrbot_plugin_werewolf` license=MIT，`guyu0327/ai-werewolf` license=MIT），因此借鉴与再分发均合法，只需保留版权与许可声明。

### 2.1 借鉴点清单（将写入 README 的「借鉴声明」与 `NOTICE`）

| 上游 | 借鉴内容 | 本项目落地形式 |
|---|---|---|
| [astrbot_plugin_werewolf](https://github.com/libin99527/astrbot_plugin_werewolf)（Python / AstrBot，MIT） | 板子与角色配比（9 人 3狼3民·预女猎；12 人 4狼4民·预女猎白）、`validate_board` 校验思路、阶段拆分（夜晚/白天/遗言/PK/投票）、「全员禁言 + 发言时临时解禁」的秩序思路、AI 补位与 AI 复盘的产品形态、各阶段超时配置 | 规则矩阵与板子校验直接对齐（Rust 重写，非翻译代码）；禁言改为 Telegram 逐人权限模型；配置项命名与默认值沿袭其语义 |
| [ai-werewolf](https://github.com/guyu0327/ai-werewolf)（Python + Electron，MIT） | 事件驱动的引擎分层（`GameEvent` → 渲染为玩家可见文本）、`private_ledger` / `grounding_facts` 等 prompt 分层方法、历史压缩策略（丢弃流程噪声、保留票型）、AI 决策种类划分（发言/投票/狼队提案/预言家查验/女巫双药/猎人开枪/守卫/自爆/警长）、SSE 事件总线做监看的形态 | 引擎侧 `Event` → `Render` 分层照此设计；prompt 分层与「事实锚定」策略按其思路重写；监看用 axum SSE 实现同类语义 |
| 其余 | 不复用任何上游代码 | 全部 Rust 原生实现 |

### 2.2 仓库合规文件（M0 产出）
- `LICENSE`：MIT，版权行 `Copyright (c) 2026 AnteriorTAg127`。
- `NOTICE`：列出两个上游仓库、其版权与 MIT 许可全文位置。
- `README.md` 顶部「借鉴声明」段：上游链接 + 借鉴点 + 「本项目为独立 Rust 实现，未复制上游源码；如发现归属遗漏请提 issue」。
- `docs/UPSTREAM.md`：逐条记录借鉴点与差异（便于日后审计）。
- 若将来确有代码片段取自上游：逐文件加 `// Ported from <repo> @ <commit>, MIT` 头，并把上游 LICENSE 全文放入 `LICENSES/`。

---

## 3. 关键设计决策（D1–D14）

### D1 禁言粒度：只锁玩家，不锁全群（你的明确要求）
- 做法：入座确认后对**每个玩家**调 `restrictChatMember(chat_id, user_id, permissions=全 false)`；完全不动 `setChatPermissions`，群默认权限保持原样。
- 结果：未入座的群友、围观者照常聊天；Bot 不需要群主，只要管理员 + `can_restrict_members`。
- 代价：12 人局开局 ~12 次限制调用 + 每次发言 2 次（解禁/回收）。用串行队列 + 令牌桶摊平（见 §7.3），实测每阶段 <3 s。
- 备选（不采用）：`setChatPermissions(全 false)` 一次锁全群 —— 会误伤普通群友，与你的要求冲突。

### D2 解禁语义与状态恢复
- 「解禁」= `restrictChatMember(perms = SEND_MESSAGES=true，其余 false)`：只允许发文字，仍禁媒体/贴纸/投票，防止用贴纸刷屏或借投票搞事。
- 「回收」= `restrictChatMember(perms = 全 false)`。
- 玩家原有权限快照：开局前 `getChatMember` 每人存一份（是 `ChatMemberRestricted` 则记 permissions + until_date；是普通成员则记「无个体权限」）。
- 局终恢复：个体权限无法「删除」，因此统一以**群默认权限**（`getChat().permissions`）作为还原值回填；若原先是被限言的玩家，则按快照原样回填（含 until_date）。此 Telegram 限制会在 README 的「已知限制」中写明。
- 崩溃后自愈：进程启动时按当前阶段重放禁言矩阵（§6），保证不会有「该禁没禁」的漏网。

### D3 管理员玩家策略（你选「1+2，由群管理员按设置调」）
Bot 无法限制群管理员/群主（Telegram 硬限制）。因此提供 `admin_player_policy`：
1. `reject`（默认）：入座时若检测到目标是管理员，提示「请先取消管理员或让房主改设置」。
2. `allow_unmuted`：允许入座，该玩家不受禁言约束，靠自觉（熟人局）。
3. `auto_demote`：Bot 若具备 `can_promote_members`（或本身是群主）则开局临时降权，局终恢复原管理员权限位。权限位快照同样来自 `getChatMember`。
群管理员可用 `/werewolf config set <key> <value>` 调整本群设置（白名单 + 范围校验 + 二次确认按钮 + 审计入库）。

### D4 私聊通道与深链
- Bot 只能在用户先 `/start` 后才可私聊。因此：玩家 `/join` 后立即收到 `https://t.me/<bot>?start=w<game>_<nonce>` 深链；点击并回跳私聊后才算**入座确认**。
- `nonce`：一次性、绑定 `(chat_id, user_id)`、默认 15 分钟过期、可重生。
- 私聊内一切操作走内联按钮（`callback_data` 带签名短 ID，避免超 64 字节与伪造）。
- 角色卡、队友名单、查验结果、药水状态、夜间行动、遗言模板、AI 复盘均走私聊；群内只出现公开信息。
- 群内 Bot 必须关闭 privacy mode（BotFather `/setprivacy → Disable`），否则收不到玩家自由发言文本，无法做「发言配额/超时判定」。

### D5 投票：原生非匿名 Poll + 超限回退按钮
- 存活 ≤10：`sendPoll{ is_anonymous=false, open_period=投票时长, type=regular }`，选项为存活座位号；票来自 `poll_answer` 更新（Bot 自己发的 poll 才能收到），改票以最后一次为准，`retracted` 视为弃票。
- 存活 >10（12 人局首日 12 选项，超过 Poll 上限 10）：自动切内联按钮（每人一格），Bot 自管倒计时，点击后 toast 确认、票型延迟公开。
- 两种模式都产出同一个 `VoteCast` 事件，引擎无感；`vote_mode = auto | poll | buttons`，默认 auto。
- 平票 → PK 轮（仅平票者入选项，再平票则本日无人出局，可配）。

### D6 状态板：单条置顶消息 + 节流编辑
- 每局一条置顶「状态板」：当前阶段、倒计时、存活/出局名单、当日票型摘要、警徽归属。
- 用 `editMessageText` 原地刷新，最小间隔 3 s（合并写入），避免刷屏与触发群消息频率限制。
- 历史流水另发轻量消息（阶段切换时 1 条），并 `pin` 状态板；局终归档后取消置顶。

### D7 引擎与 IO 彻底分离
- `werewolf-core`：纯函数式状态机 `State + Action -> Vec<Event>`，无 IO、无时钟、无随机源（RNG 由种子注入）。
- `werewolf-core` 的 `Render` 层把 `Event` 渲染为「某座位可见文本」；信息可见性由类型强制（`Perspective`），编译期防止把狼队聊天塞进公开文本。
- 好处：全流程可用 JSON 回放重跑（`tests/fixtures/*.jsonl`），AI 与 Telegram 都能用 mock 测。

### D8 AI 决策：结构化输出 + 强校验 + 回退
- 每次决策一次请求，输出 JSON（`serde` 严格解析，`deny_unknown_fields` 不必须），字段示例：`{"speech":"...","vote":3,"confidence":0.7}`。
- 失败路径：解析失败 → 带上「你上次输出不合法」重试 1 次 → 仍失败则走**规则启发式回退**（查表：跟票、跟查验、保队友），保证游戏不卡死。
- prompt 分层（借鉴 ai-werewolf）：`system_persona` + `board_line` + `private_ledger`（自己知道的私密事实）+ `grounding_facts`（公开可核事实）+ `history_compressed`（丢流程噪声、保票型）+ `task`。
- 所有 prompt 与响应入库，可在监看面板查看（god view），并标注 `redacted_for=players`。

### D9 监看：axum + SSE + 回放
- 只读面板，默认 `127.0.0.1:8787`，`Authorization: Bearer <token>`（token 首次启动生成并打印）。
- 路由：`GET /api/games`、`GET /api/games/:id`、`GET /api/games/:id/stream`（SSE）、`GET /api/games/:id/replay?t=`、`GET /api/games/:id/prompts`、静态页 `GET /`。
- 事件流带 `seq`，支持断线 `Last-Event-ID` 续传；回放读 SQLite 事件表，可按事件序号/时间轴拖动。
- 前端单文件 HTML + 原生 JS（`include_str!` 内嵌，无 Node 构建链），SSE 驱动。

### D10 崩溃恢复
- 每个 `Event` 落库后再对外发送（至少「阶段权威事件」如此），重启后按库重建状态，重建禁言，续跑计时器。
- 计时器不持久化「剩余秒数」而持久化「阶段开始时间 + 时长」，重启后按墙钟补算。

### D11 网络与代理
- 本机访问 Telegram 需要 HTTP 代理（已实测：`https_proxy=http://127.0.0.1:17890` 可通，`api.telegram.org` 返回 `401 Unauthorized` 说明连通）。
- 配置 `[net] proxy_url`，显式构造 `reqwest::Client` 注入 teloxide 与 LLM 客户端，不依赖环境变量（部署到无代理机器时留空即可）。

### D12 部署形态
- 单进程、单二进制、SQLite 单文件；systemd unit 与 Dockerfile 双份示例；`--config path.toml`。
- 一期支持**同一实例多群**（`HashMap<ChatId, Game>`），但默认只开白名单群；每群同时只允许 1 局。

### D13 体验：按钮优先，文本命令兜底
- 群里 `/join` `/start` 等命令；其余交互全按钮（避免「发送 12 条指令」的老式体验）。
- 文本命令保留最小集，便于老客户端与脚本化压测。

### D14 语言与文案
- 默认简体中文；文案集中到 `locales/zh-CN.toml`（`fluent` 或简单键值 + `format!`，一期用键值 + `strfmt` 风格占位），预留 `en-US`。

---

## 4. 角色与规则矩阵（一期全量）

| 角色 | 阵营 | 夜间 | 白天 | 特殊判定 |
|---|---|---|---|---|
| 狼人 | 狼 | 集体选刀（私聊多数票，平票取最早/随机，可配）；可自爆 | 发言/投票 | 自爆立即入夜并失去当日投票；有警长时按规则移交警徽 |
| 预言家 | 神 | 查验一人（得「狼/好人」） | 发言/投票 | 不可重复查验同一人（可配） |
| 女巫 | 神 | 知晓刀口；解药可救（首夜可自救，可配）；毒药可毒 | 发言/投票 | 同夜不可双开（可配）；被毒者无遗言、猎人不可开枪 |
| 猎人 | 神 | 无 | 发言/投票 | 被狼杀/被放逐可开枪；被毒不可；可放弃开枪 |
| 守卫 | 神 | 守护一人（不可连守同一人，可配） | 发言/投票 | 同守同救死（可配）；守卫不挡毒 |
| 白痴 | 神 | 无 | 发言/投票 | 被放逐翻牌不死、失去投票权、可继续发言 |
| 平民 | 民 | 无 | 发言/投票 | — |
| 警长 | 身份 | 无 | 竞选/归票 | 1.5 票（可配）；死亡移交警徽或撕毁 |

**胜利条件**：屠边（默认，神全灭或民全灭则狼胜）／屠城（可配）；好人胜＝狼全灭。达到 `max_days` 未分胜负按「平局」处理（可配为狼胜）。

**夜间结算顺序**（固定）：守卫守护 → 狼刀生效判定 → 女巫解药 → 女巫毒药 → 同守同救判定 → 死亡名单产出 → 猎人开枪（若可） → 警徽处理。

### 4.1 夜间结算算法（借鉴上游 B `game.py:152 resolve_night_deaths` 的裁定，Rust 重写）

输入：`knife: Option<Seat>`、`guard: Option<Seat>`、`save: bool`、`poison: Option<Seat>`；输出 `Vec<(DeathCause, Seat)>`，`DeathCause = Knife | Poison`。

```rust
// 1) 刀口判定：守+救同时命中 → 仍死（同守同救）；只守或只救 → 活
let knife_dies = match knife {
    Some(k) => (save && guard == Some(k)) || (!save && guard != Some(k)),
    None => false,
};
// 2) 追加毒杀；同一座位已死则不重复记死
// 3) 顺序保证 knife 在前、poison 在后（遗言/猎人判定依赖死因）
```

不变量（单测必覆盖）：
- `I1` 同守同救必死（`guard.same_guard_and_save=die` 时）；置为 `alive` 时只死一次且活。
- `I2` 刀毒同人只产出 1 条死亡，死因记 `Knife`（猎人按「非毒死」可开枪的规则需显式说明，见 RULES R3/R4）。
- `I3` 空刀（狼队弃权/全员超时）不产生刀死，但毒药仍生效。
- `I4` 守卫连续两夜守同一人且 `guard.consecutive_same_target=false` 时，第二夜按「未守护」结算（RULES R8）。

---

## 5. 游戏状态机

```
Lobby ──/start──▶ Night(1)
Night(1) ──结算──▶ DayAnnounce ──▶ [LastWords?] ──▶ Discussion ──▶ Vote ──▶ [PK] ──▶ Exile ──▶ [HunterShot] ──▶ [LastWords?] ──▶ Night(n+1)
                                                              └─ 白痴翻牌 ─▶ 继续
Night(n) ──结算──▶ …直至 WinCheck / max_days
任意阶段 ──/stop 或 全员离开──▶ Aborted（恢复权限、归档）
```

- 警长竞选（可选板子开启）：`SheriffSignup → SheriffSpeech(each) → SheriffVote → BadgeAssign`，插在第 1 天 `DayAnnounce` 之前。
- 每一阶段都有独立超时（§9 配置表），超时按「未操作即弃权/默认动作」推进，并在群内公告。

---

## 6. 禁言 / 解禁矩阵（谁在什么时候能说话）

| 阶段 | 玩家（存活） | 玩家（出局） | 未入座群友 | AI 座位 |
|---|---|---|---|---|
| Lobby | 可发言 | — | 可发言 | — |
| 夜晚 | 全禁（私聊行动） | 全禁 | 可发言 | 私聊内部推演 |
| 天亮公告 | 全禁（播报中） | 全禁 | 可发言 | — |
| 遗言 | 仅遗言者解禁（限 N 条/时长） | 仅遗言者 | 可发言 | — |
| 轮流发言 | 仅当前发言者解禁（限 N 条 + 时长） | 全禁 | 可发言 | AI 发言由 Bot 代发 |
| 投票 | 全禁（用 Poll/按钮） | 全禁 | 可发言 | 私聊内部决策 |
| 猎人开枪 / 警长竞选 | 仅当事者解禁 | 视规则 | 可发言 | 按钮代选 |
| 局终/中断 | 全解禁（恢复原权限） | 全解禁 | 不受影响 | — |

补充规则：
- 发言者单轮允许发送 `max_messages_per_turn`（默认 3）条；超出的消息 Bot 删除并私聊提醒（需 `can_delete_messages`，缺失则只提醒）。
- 发言者超时未说话 → 自动轮到下一位，状态板标注「跳过」。
- 出局玩家在一期**不做**「死者频道」；出局即全禁言直至局终（遗言窗口除外）。

---

## 7. Telegram 实现细节

### 7.1 依赖的 Bot API（均已核对 teloxide 0.17 / core 0.13 的方法名与参数）
`getMe`、`getChat`、`getChatMember`、`restrictChatMember`、`promoteChatMember`（仅 auto_demote 策略）、`sendMessage`（含 inline keyboard）、`editMessageText`、`deleteMessage`、`pinChatMessage`/`unpinChatMessage`、`sendPoll`、`stopPoll`、`answerCallbackQuery`、`setMyCommands`、`getUpdates`/webhook（默认 long polling）。

### 7.2 关键参数
- `restrictChatMember{ permissions, use_independent_chat_permissions=false, until_date }`：解禁时给 `SEND_MESSAGES`；直到局终不必设 `until_date`（避免时钟漂移导致提前解禁）。
- `sendPoll{ is_anonymous=false, open_period ∈ [5,600], type=regular }`。
- 私聊按钮 `callback_data` ≤64 字节：`w1:<game_short>:<action>:<seat>:<sig8>`。

### 7.3 调用预算与限流
- 经验限制：同一群 ≤1 msg/s、≤20 msg/min；全局 ≤30 req/s。
- 实现：`TokenBucket(per_chat: 1/s, global: 25/s)` + 串行 worker；状态板编辑 3 s 合并；错误 `429` 读 `retry_after` 退避，`400 not enough rights` / `USER_ADMIN_INVALID` 落到策略分支并公告。
- 单阶段调用估算：9 人局轮流发言（9 人）≈ 9×2 限制调用 + 2 条消息 ≈ 20 次，约 2 s 完成（限流下）。

**全流程调用预算**（用于压测断言与限流参数校准；群消息与私聊消息分桶计数）：

| 阶段 | `restrictChatMember` | 消息 / 编辑 | 备注 |
|---|---|---|---|
| 开局入座 | 2N（N＝入座人数） | 1 状态板 + N 张私聊角色卡 | 角色卡走私聊桶，不占群 20 msg/min |
| 夜晚 | 0 | 1 播报 | 玩家开局即已全禁，无需重复调用 |
| 天亮公告 | 0 | 1 播报 + 1 次状态板编辑 | 合并编辑 ≥3 s |
| 遗言 | 2 | 1～3 | 解禁 + 回收 |
| 轮流发言 | 2×存活数 | 1 播报 + 状态板编辑 | 每人解禁/回收各 1 次 |
| 投票 | 0 | 1 poll（或 1 消息 + N 回调应答） | 按钮模式回调走 `answerCallbackQuery`，单独桶 |
| 放逐/猎人/警徽 | 2～4 | 2～4 | 视触发 |
| 局终 | 2N | 1 | 还原权限 |

合计：**9 人局 ≈ 60–80 次调用 / 12 人局 ≈ 100–130 次**，摊在一局 15–30 分钟内，远低于全局 25 req/s 桶；预算表进 `tests/budget.rs` 作为回归断言（超出即测试失败）。

### 7.4 错误与降级
| 场景 | 处理 |
|---|---|
| Bot 非管理员 / 缺 `can_restrict_members` | 开局前自检并拒绝开局，给出「需要勾选：限制成员」提示 |
| 玩家是管理员 | 按 `admin_player_policy` 分支 |
| 玩家已退出群 | 标记离场，按弃权/死亡（可配）推进 |
| 私聊被用户屏蔽 | 提示「请解除对 Bot 的屏蔽」，超时未见 `/start` 则释放座位 |
| 群被转为普通群 | 暂停并提示转回超级群（per-member 限制仅超级群可用） |

---

## 8. 命令与交互面

### 8.1 群内命令（玩家）
`/werewolf`（面板 + 按钮：加入/离开/开始/规则/我的角色）、`/join`、`/leave`、`/rules`、`/mystatus`、`/vote`（回退入口）。
### 8.2 群内命令（房主/群管理员）
`/werewolf new`、`/werewolf start`、`/werewolf stop`、`/werewolf config get|set|reset`、`/werewolf board list|use`、`/werewolf mute all`（紧急静场）、`/werewolf unmute all`（紧急恢复）、`/werewolf unlock-all`（清禁言残留，见 `docs/DEPLOY.md` §6）、`/werewolf doctor`（自检：群类型/权限位/privacy mode/代理/SQLite/端口）、`/werewolf replay <game_id>`（导出回放链接）。
### 8.3 私聊（玩家）
`/start <nonce>`（绑定座位）、角色卡按钮、夜间行动按钮、遗言提交、投票（Poll 模式下不私聊）、`/my`（只看自己的信息）。
### 8.4 设置变更保护
`config set` 必须二次确认（inline 确认按钮 + 10 s 超时）+ 白名单 + 范围校验 + 写入审计表；`/werewolf config` 只允许列入 §9 白名单的键。

---

## 9. 配置项清单（**全部待你审批**）

优先级：P0 必须一期落地；P1 一期可留默认不可改；P2 二期。

| # | 键 | 默认 | 说明 | 审批点 |
|---|---|---|---|---|
| A1 | `telegram.bot_token_env` | 环境变量 `TG_BOT_TOKEN` | 不入库不入库不入日志 | 用 env 还是配置文件？建议 env |
| A2 | `telegram.allowed_chats` | `[]`（空=不限制？） | 白名单群 ID；建议空=拒绝一切 | 是否强制白名单 |
| A3 | `net.proxy_url` | `""`（本机部署填 `http://127.0.0.1:17890`） | 代理 | 本机开发是否默认填代理 |
| A4 | `game.board` | `nine` | 默认板子：`six/nine/twelve/twelve_guard/custom` | 默认 9 人 |
| A5 | `game.custom_roles` | `[]` | 自定义配比（走 `validate_board`） | 是否一期就开自定义 |
| A6 | `game.max_days` | `99` | 上限天数 | 保持 99 |
| A7 | `game.win_condition` | `side`（屠边） | `side|city` | 屠边默认 |
| A8 | `perm.admin_player_policy` | `reject` | `reject|allow_unmuted|auto_demote` | 默认拒绝 |
| A9 | `perm.restore_mode` | `chat_default` | 局终还原为群默认权限 | 是否接受该近似 |
| A10 | `perm.unmute_scope` | `仅 SEND_MESSAGES` | 发言者可发内容范围 | 是否允许贴纸/图片 |
| A11 | `speech.duration_sec` | `120` | 单人发言时长 | 120 s |
| A12 | `speech.max_messages_per_turn` | `3` | 单人单轮消息上限 | 3 条 |
| A13 | `speech.enforce_delete` | `true` | 超限删除（需删消息权限） | 默认开 |
| A14 | `night.action_timeout_sec` | `60` | 每个夜间行动段的独立超时 | 60 s |
| A15 | `vote.duration_sec` | `120` | 白天投票时长 | 120 s |
| A16 | `vote.mode` | `auto` | `auto|poll|buttons`；>10 人自动按钮 | 默认 auto |
| A17 | `vote.allow_abstain` | `true` | 是否允许弃票 | 默认允许 |
| A18 | `vote.pk_enabled` | `true` | 平票 PK | 默认开 |
| A19 | `vote.pk_tie_result` | `no_exile` | 再平票处理：`no_exile|random` | 默认无人出局 |
| A20 | `vote.announce_countdown_at` | `30` | 剩余 30 s 提醒（借鉴 astrbot） | 默认 30 |
| A21 | `last_words.enabled` | `true` | 遗言 | 默认开 |
| A22 | `last_words.duration_sec` | `120` | 遗言时长 | 120 s |
| A23 | `last_words.first_night_death` | `true` | 首夜死者有遗言 | 默认开 |
| A24 | `witch.self_save_first_night` | `true` | 首夜可自救 | 默认开 |
| A25 | `witch.self_save_any` | `false` | 任意夜自救 | 默认关 |
| A26 | `witch.both_potions_same_night` | `false` | 同夜双开 | 默认关 |
| A27 | `guard.consecutive_same_target` | `false` | 连守同一人 | 默认禁止 |
| A28 | `guard.same_guard_and_save` | `die` | 同守同救：`die|alive` | 默认死 |
| A29 | `hunter.can_shoot_when_poisoned` | `false` | 被毒可开枪 | 默认不可 |
| A30 | `wolf.self_explode_enabled` | `true` | 狼自爆 | 默认开 |
| A31 | `wolf.tie_break` | `earliest` | 狼队平票取哪一刀 | 默认最早 |
| A32 | `sheriff.enabled` | `false` | 警长机制（板子级开关） | 默认关？还是 12 人局默认开 |
| A33 | `sheriff.vote_weight` | `1.5` | 警长票权 | 默认 1.5 |
| A34 | `sheriff.badge_on_death` | `transfer` | `transfer|destroy` | 默认移交警徽 |
| A35 | `idiot.reveal_enabled` | `true` | 白痴翻牌 | 默认开 |
| A36 | `ai.enabled` | `true` | AI 总开关 | 默认开 |
| A37 | `ai.fill_empty_seats` | `true` | AI 补位 | 默认开 |
| A38 | `ai.max_fill` | `12` | 最多补几个 | 不限 |
| A39 | `ai.host_narration` | `true` | AI 主持播报 | 默认开 |
| A40 | `ai.review` | `true` | 局后 AI 复盘 | 默认开 |
| A41 | `ai.demo_mode` | `false` | 全 AI 演示局（`/werewolf demo`） | 默认关 |
| A42 | `llm.base_url` | `https://api.deepseek.com/v1` | OpenAI 兼容端点 | 你想用哪家 |
| A43 | `llm.model` | `deepseek-chat` | 模型 | 待你定 |
| A44 | `llm.api_key_env` | env `LLM_API_KEY` | 不入库 | env |
| A45 | `llm.temperature` | `0.8` | 采样温度 | 0.8 |
| A46 | `llm.max_tokens` | `400` | 单次决策上限 | 400 |
| A47 | `llm.concurrency` | `4` | 并发请求上限 | 4 |
| A48 | `llm.timeout_sec` | `45` | 单次超时 | 45 |
| A49 | `llm.retry` | `1` | 解析失败重试 | 1 |
| A50 | `llm.game_token_budget` | `300000` | 单局 token 预算，超出降级为启发式 | 30 万 |
| A51 | `llm.persona_per_seat` | `true` | 每座位独立人设 | 默认开 |
| A52 | `monitor.enabled` | `true` | 监看面板 | 默认开 |
| A53 | `monitor.bind` | `127.0.0.1:8787` | 监听地址 | 是否允许 0.0.0.0 |
| A54 | `monitor.token` | 首次启动生成 | 面板鉴权 | 是否用固定 token |
| A55 | `monitor.expose_ai_prompts` | `true` | 面板可见 AI 私密推演 | 默认开（仅本机） |
| A56 | `storage.path` | `data/werewolf.db` | SQLite 路径 | 默认 |
| A57 | `storage.retain_days` | `30` | 对局与 prompt 日志保留 | 30 天 |
| A58 | `bot.language` | `zh-CN` | 文案语言 | 中文 |
| A59 | `bot.state_board_edit_interval_ms` | `3000` | 状态板合并编辑间隔 | 3 s |
| A60 | `monitor.allow_admin` | `true` | 面板操作台（结束本局/全员解禁/踢座位） | 关掉即纯只读 |
| A60 | `telegram.require_privacy_mode_off` | `true` | 启动自检：未关 privacy 直接报错 | 强制 |

> 审批方式：直接在表里圈「改/保留」，或对我说「A11 改 90 秒，A32 改 12 人默认开」这类指令，我按你的批注更新为 v0.2 并锁定。

---

### 9.1 已解析、尚未接线的键（预留；引擎当前取固定行为）

`vote.mode`、`vote.pk_tie_result`、`perm.restore_mode`、`wolf.tie_break`、`wolf.self_explode_enabled`、`witch.self_save_first_night`、`witch.self_save_any`、`witch.both_potions_same_night`、`guard.consecutive_same_target`、`hunter.can_shoot_when_poisoned`、`idiot.reveal_enabled`、`llm.retry`、`llm.concurrency`、`llm.game_token_budget`、`ai.persona_per_seat`、`bot.language`。

引擎当前固定行为：平票必 PK、PK 再平无人出局；投票自动选 Poll/按钮（>10 按钮）；崩溃恢复常开；守卫不可连守；猎人被毒可开枪；白痴翻牌不死；女巫首夜可自救、同一夜只能用药一瓶。

**已接线（含更正）**：`vote.pk_enabled`（`Table::set_pk_enabled`，关闭时平票直接无人出局）、`game.custom_roles` 与 `game.win_condition`（`Config::board()` 内使用，v0.32 曾误列）、`vote.allow_abstain`、`vote.announce_countdown_at`、`speech.enforce_delete`、`llm.timeout_sec`。

---

## 10. 数据模型（SQLite，草案）

```sql
games(id TEXT PK, chat_id INTEGER, board TEXT, status TEXT, seed INTEGER,
      created_at INT, ended_at INT NULL, winner TEXT NULL, config_json TEXT);
players(game_id TEXT, user_id INTEGER, seat INT, role TEXT, is_ai INT,
        alive INT, joined_at INT, death_cause TEXT NULL, death_day INT NULL,
        PRIMARY KEY(game_id, seat));
events(game_id TEXT, seq INTEGER, at INT, kind TEXT, payload_json TEXT,
       visibility TEXT, PRIMARY KEY(game_id, seq));
votes(game_id TEXT, day INT, round TEXT, voter_seat INT, target_seat INT, at INT);
prompts(game_id TEXT, id INTEGER PK AUTOINCREMENT, seat INT, kind TEXT,
        model TEXT, request_json TEXT, response_json TEXT, tokens_in INT, tokens_out INT, at INT,
        ok INT, err TEXT NULL);
mutes(game_id TEXT, user_id INTEGER, prev_json TEXT, applied_at INT, restored_at INT NULL);
audit(chat_id INTEGER, actor INTEGER, action TEXT, detail_json TEXT, at INT);
```

---

## 11. 架构与工程结构

```
tg-ai-werewolf/
├── Cargo.toml                 # workspace
├── rust-toolchain.toml        # 1.100.0
├── LICENSE / NOTICE / README.md
├── docs/PLAN.md  docs/UPSTREAM.md  docs/DEPLOY.md  docs/RULES.md
├── crates/
│   ├── core/      # 纯引擎：board/roles/phase/settle/vote/win + Render + replay
│   ├── ai/        # LLM 客户端、prompt 分层、JSON schema、回退启发式、复盘
│   ├── store/     # sqlx(SQLite) 仓储、迁移、事件日志
│   ├── monitor/   # axum 服务 + SSE + 回放 + 内嵌前端
│   ├── tg/        # teloxide 适配：权限层、命令、按钮、poll、状态板、限流
│   └── app/       # 组装：配置、启动自检、Registry、优雅退出（bin: tg-ai-werewolf）
└── tests/         # 端到端：mock Bot API（本地 axum 假服务器）+ 回放
```

依赖（**已实测解析并编译**，详见 §20）：`teloxide 0.17.0`（features: `macros`,`throttle`,`rustls`,`webhooks-axum`）、`teloxide-core 0.13.0`、`tokio 1.54.1`、`serde 1.0.230`/`serde_json`、`toml`、`sqlx 0.8.6`（`runtime-tokio-rustls`,`sqlite`,`macros`,`migrate`）、`axum 0.8.9`、`url 2.5.9`（teloxide 未 re-export，需直接依赖）、`tokio-stream`、`tower-http`、`reqwest 0.12.28`（rustls,json）、`tracing 0.1.44`/`tracing-subscriber`、`thiserror 2.0.21`/`anyhow 1.0.105`、`chrono 0.4.46`、`rand_chacha`、`uuid`；dev: `insta`（快照）、`proptest`（性质测试）、`wiremock`（LLM 假服务）。

---

## 12. AI 层设计

### 12.1 四类用法
1. **补位**：空座由 AI 顶替，人设（`persona`）与隐藏「策略风格」分离；AI 与真人走同一套行动接口。
2. **主持/法官**：阶段播报、倒计时提醒、结算播报（默认用模板文案，`ai.host_narration=true` 时由 LLM 润色，失败回退模板）。
3. **复盘**：局终生成「胜负手/关键误判/票型分析」，落库并私聊各玩家（可关）。
4. **演示局**：`/werewolf demo` 全 AI 跑完整局，用于压测与录屏。

### 12.2 决策种类与输出契约
`speech`（文本）、`vote`（座位或弃票）、`wolf_kill`（座位）、`seer_check`（座位）、`witch_save`（bool）、`witch_poison`（座位/None）、`hunter_shot`（座位/None）、`guard_protect`（座位）、`self_explode`（bool）、`sheriff_run`（bool）、`badge_transfer`（座位）。每类一个 JSON schema + 解析器 + 单元测试。

### 12.3 事实锚定（防幻觉）
- 私密台账（`private_ledger`）只来自引擎，不来自模型记忆；模型输出里的座位号一律校验在存活集合内，越界即判非法并重试/回退。

### 12.4 成本与延迟
- 并发 4，单次 400 tokens，超 45 s 视为失败；单局预算 30 万 tokens，超预算自动降级为启发式 AI 并在监看面板告警。

### 12.5 可观测
- 记 tokens_in/out、时延、失败原因；面板可看每次决策的完整 prompt（god view），玩家不可见。

### 12.6 玩家指令（一期已实现）

| 指令 | 谁可用 | 作用 |
|---|---|---|
| `/join [座位]` | 群内所有人 | 入座（满员前）；`/leave` 大厅期离座 |
| `/start` | 管理员随时 / 满员后任何人 | 开局（人数=板子人数） |
| `/end` | 当前发言者；管理员在投票阶段 | 结束自己发言、交给下一位；管理员=提前关票 |
| `/vote [座位]` | 存活且有投票权 | 投票，不带座位=弃票 |
| `/kill [座位]` | 狼人（夜间） | 登记刀口，不带座位=空刀 |
| `/check 座位` | 预言家（夜间） | 查验 |
| `/save`、`/poison 座位` | 女巫（夜间，各整局一次） | 解药/毒药 |
| `/guard 座位` | 守卫（夜间） | 守护（不可连守同一人） |
| `/shoot [座位]` | 猎人（死亡触发时） | 开枪，不带座位=放弃 |
| `/pass` | 发言中/夜间 | 放弃本阶段（狼空刀、女巫不用药、跳过发言） |
| `/my` | 入座玩家 | 私聊本人身份卡（狼附队友列表） |
| `/status`、`/help` | 所有人 | 座位/阶段、指令帮助 |
| `/doctor`、`/unlock-all`、`/kick`、`/werewolf demo` | 管理员 | 权限自检、全员解禁兜底、踢人、全 AI 演示 |

### 12.7 预留（二期）

> **2026-12-11 用户批复**：警长/上警「可以」——列入下一批实现（`sheriff.enabled=false` 保持默认关，实现完成后由配置开启）。
- TTS 语音播报、语音消息转写（把玩家语音当发言内容）、多模型路由（主持/玩家/复盘各用不同模型）。

---

## 13. 监看面板（一期）

已实现的接口（`crates/monitor`，axum 0.8.9 + SSE，测试 4 项）：

| 路由 | 说明 |
|---|---|
| `GET /` | 单页前端（内嵌 HTML/JS，零构建）：对局列表 + 单局快照 + 事件流 + AI 推演 |
| `GET /api/games` | 未结束对局列表（读 SQLite `games.phase != finished`） |
| `GET /api/games/{id}` | 单局详情：快照、已落库事件数、Trace 数、是否结束 |
| `GET /api/games/{id}/replay?from=&to=` | 回放：按序号区间返回事件（时间轴拖动 = 改 `from`） |
| `GET /api/games/{id}/prompts` | AI 每次决策的 prompt/响应（`monitor.expose_ai_prompts=false` 时只回 `enabled:false`） |
| `GET /stats` | 独立历史统计页（HTML，静态） |
| `GET /manifest.webmanifest` / `GET /sw.js` / `GET /icon-{192,512}.png` | PWA 清单、Service Worker（根作用域）、应用图标；静态资源不鉴权（无敏感数据） |
| `GET /api/stats` | 全历史聚合：`finished`/`wins{good,wolf,draw,unknown}`/`boards`/`roles[{role,games,survived}]`/`ai_seats`/`sheriff_games`/`avg_days`（只读，Bearer 鉴权） |
| `POST /api/games/{id}/admin` | 面板操作台：`{"action":"finish"\|"unlock_all"\|"kick","seat":7}`；202=已下发，501=只读面板（`allow_admin=false` 或未接 Bot 进程） |
| `GET /api/games/{id}/stream` | SSE 实时流：每 400ms 拉增量；支持 `Last-Event-ID`/`?from=` 续传，终局补推完余量后发 `done` 关流 |

- 鉴权：`Authorization: Bearer <token>`；`EventSource` 不能带 header，故同时接受 `?token=`；默认仅 `127.0.0.1:8787`，公网必须反代 + TLS。
- 隐私：面板含全部私密信息，README 明确「不要在有旁人的屏幕/投屏时打开」。
- 一期未做（列入 M5 收尾）：事件可见性过滤（`public/seat/judge` 三类筛选）、countdown 服务端推送、时间轴拖拽控件（当前用 `from` 参数 + 「只看回放」按钮）。

---

## 14. 里程碑与验收标准

| 里程碑 | 内容 | 验收标准（可执行） |
|---|---|---|
| **M0 仓库骨架** | 建库（public+MIT）、workspace、CI（fmt/clippy/test）、LICENSE/NOTICE/README 借鉴声明、docs 骨架 | `cargo fmt --check && cargo clippy -D warnings && cargo test` 全绿；README 顶部含两个上游链接与借鉴点 |
| **M1 引擎核心** | 板子校验、6/9/12 板、夜晚结算、白天发言/投票/PK/遗言/猎人、胜负判定、Render 可见性 | ≥40 个单测 + 6 个 JSON 回放 fixture 全绿；`Perspective` 编译期隔离（故意泄露测试编译失败） |
| **M2 Telegram 权限与流程**（进行中：禁言矩阵 + 事件路由已通，剩深链/投票/命令/teloxide 落地） | 逐人禁言/解禁、深链私聊、Poll/按钮投票、状态板节流、命令与按钮、错误降级 | mock Bot API 端到端跑完 9 人局，断言限制调用序列与次数（已于 `crates/tg/tests/e2e_table.rs` 达成）；真实测试群冒烟（需你提供测试群与 Bot token） |
| **M3 AI** | 四类用法、JSON 契约、回退启发式、预算与告警 | 全 AI 演示局 100 局无卡死（脚本批量），非法输出注入测试（wiremock）通过 |
| **M4 进阶机制** | 白痴/守卫/自爆/警长/警徽/女巫细则/同守同救 | 每个机制至少 3 个边界用例（毒+枪、同守同救、自爆移交警徽…） |
| **M5 监看** | axum 面板 + SSE + 回放 + prompt 查看 | 浏览器实测：断线续传、回放定位、token 鉴权失败 401 |
| **M6 加固发布** | 限流压测、崩溃恢复、Docker/systemd、部署与规则文档、v0.1.0 Release | 12 人局连打 20 局无漏禁言；kill -9 后重启续局成功；`docker compose up` 可用 |

工作顺序：M0 → M1 → M2 → M3 → M4 → M5 → M6（M2/M3 可并行；M4 依赖 M1/M2 稳定）。

---

## 15. 测试策略

1. **引擎单元/性质测试**：板子合法性、结算顺序、胜负、席位边界（proptest 随机行动序列不 panic、不出现非法状态）。
2. **回放测试**：`tests/fixtures/*.jsonl` 事件脚本 → 重放 → 断言终局快照（`insta`）。
3. **权限层契约测试**：`trait ChatPort` 的 mock 记录每次 `restrict/allow` 调用，断言「谁在什么阶段被禁/解禁」以及调用次数上限。
4. **Bot API 端到端**：本地 axum 假服务器实现用到的 Bot API 子集，跑完整 9 人局（含超时、退群、管理员玩家、429 重试）。
5. **AI 契约测试**：wiremock 返回非法 JSON/超时/越界座位，断言重试与回退。
6. **真实环境冒烟（需你配合）**：一个测试群 + 一个测试 Bot，人工跑 2 局（9 人与 12 人）。

---

## 16. 运维与安全

- Token 只从环境变量/文件权限 600 读取，日志脱敏（正则过滤 `bot\d+:`、`sk-`）。
- 面板默认本机；公网必须 TLS + 强 token；面板不下发 bot token。
- 数据库含私密信息，`retain_days` 到期清理；备份策略写入 DEPLOY.md。
- 群内防刷：玩家消息配额、`/werewolf mute all` 紧急静场、单局最长时长硬上限。

---

## 17. 风险与对策

| 风险 | 影响 | 对策 |
|---|---|---|
| Poll 选项上限 10 | 12 人局首日无法用 Poll | 存活 >10 自动切按钮（D5） |
| Bot 无法限制管理员 | 管理员玩家无法禁言 | `admin_player_policy` 三档（D3） |
| 个体权限不可「清除」 | 局终还原只能近似群默认 | 快照 + 群默认回填，README 已知限制（D2） |
| 玩家未 `/start` | 收不到角色卡 | 深链引导 + 15 min 超时释放座位 |
| privacy mode 未关 | 收不到自由发言 | 启动自检直接拒绝运行（A60） |
| 群消息频率限制 | 阶段播报/状态板刷屏 | 令牌桶 + 合并编辑（§7.3） |
| LLM 非法输出/超时 | 流程卡死 | 重试 1 次 + 启发式回退 + 预算降级（D8） |
| 崩溃导致禁言泄漏 | 玩家被永久禁言 | 启动自愈 + `/werewolf unmute all` + 局终恢复任务重试入库 |
| 借鉴声明不充分 | 开源合规争议 | NOTICE + README + docs/UPSTREAM.md 三处（§2） |

---

## 18. 待审批清单（勾选即确认）

**审批记录**

| 日期 | 事项 | 结论 |
|---|---|---|
| 2026-12-11 | B4 仓库创建 | ✅ 已建 `AnteriorTAg127/tg-ai-werewolf`（public / MIT / `main`） |
| 2026-12-11 | B6 文档 | ✅ 已交付 PLAN / RULES / TESTVECTORS / UPSTREAM / DEPLOY / config 样例 / README / NOTICE / LICENSE |
| 2026-12-11 | B9 规则裁定 | ✅ R1–R20 全部照案 |
| 2026-12-11 | B10 刀毒同人死因 | ✅ 记「刀」，猎人可开枪 |
| 2026-12-11 | 本次推送授权 | ✅ 仅推送**文档**，不写业务代码 |
| 待定 | B1 / B2 / B3 / B5 / B7 / B8 | ⏳ 未答复（其中 B5 决定后续里程碑能否自动 push） |

- [ ] **B1** 是否按本文件 §3 的 D1–D14 执行（尤其 D1 只锁玩家、D2 还原近似、D5 投票回退、D8 AI 回退）。
- [ ] **B2** §9 配置表：默认值是否照此锁定（可直接批注修改项）。
- [ ] **B3** 里程碑顺序与范围（M0–M6）是否接受；是否要砍掉 M4 进阶机制到二期。
- [ ] **B4** 仓库：`AnteriorTAg127/tg-ai-werewolf`，public，MIT，description 与 topics 我拟。
- [ ] **B5** 代码提交策略：是否允许我在每个里程碑完成后直接 `git commit + push` 到 `main`（否则我只在本地提交，等你说推）。
- [ ] **B6** 是否需要我同步写 `README`（中文为主 + 英文摘要）与 `docs/RULES.md`（规则说明，面向玩家）。
- [ ] **B7** 真实环境冒烟：你提供测试群 + 测试 Bot token 的方式（临时 env / `.env` 文件路径）。
- [ ] **B8** 依赖与工具链：锁定 rustc 1.100.0；SQLite 用 `sqlx`；是否允许引入 `wiremock`/`insta`/`proptest` 作为 dev-deps。
- [x] **B9** `docs/RULES.md` 的 R1–R20 **全部按原案批准**（2026-12-11）：R1 同守同救死、R11 白痴二次放逐直接死、R19 满天数平局。
- [x] **B10** 刀毒同人**记「刀」→ 猎人可开枪**（2026-12-11 批准）；`TESTVECTORS.md` N6 与不变量 `I2` 按此生效。

---

## 19. 变更记录

### 第一夜结束就判「平局」（v1.0.4，2026-12-13）

- 现象：9 人局第 1 夜结束、白天投完票立刻「平局」。
- 根因：`Room::with_timings` 用 `Table::new(board, 0, ..)`；核心 `GameState::new` 把 0 夹成 1，
  于是 `begin_night` 里 `day(2) > max_days(1)` → `GameResult::Draw`。`config.game.max_days=99` 从没进过牌桌。
- 修复：`RoomSetup.max_days`（main 传 `config.game.max_days`）→ `Table::set_max_days` → `GameState::set_max_days`；
  恢复快照仍沿用「以当前配置为准」。
- 回归：`default_room_is_not_capped_at_one_day`（224 tests）。


### 投票按钮消失（v1.0.3，2026-12-13）

- 现象：白天投票只看到一句「请投票（可用 /vote 或按钮）」，没有按钮，也没有 Poll。
- 根因：警长选举（SheriffVoting）的投票会话在阶段切换时没被结算/清空，`Table::poll_open()` 一直为真；
  白天 Voting 进入 `Room::auto_open_poll` 时被这个残留会话挡掉，于是从不开票。
- 修复：`PollSession` 记录开票阶段；新增 `Table::poll_in_phase(phase)` 与 `Table::abort_poll()`；
  `Room::auto_open_poll` 检测到「有票但阶段不对」时先丢弃残留票再开新票。
- 回归：`stale_poll_from_previous_phase_is_detected_and_aborted`（223 tests）。


### 心跳误推进阶段（v1.0.2，2026-12-13）

- 现象：发言/投票/夜间显示限时 120 秒，实际十几秒就跳过。
- 根因：房间线程为了刷状态板每 15 秒醒一次，`run_loop` 醒来就调用 `Room::tick()` 无条件 `advance()`；
  限时只是“最长 15 秒”的上限。
- 修复：新增 `Room::tick_if_due()`——只有 `deadline() <= now` 才推进，其余只刷新状态板；`run_loop` 改用它。
- 回归：`heartbeat_does_not_advance_before_deadline`（开局 120 秒夜晚：心跳不推进；把起点拨回 121 秒后才推进）。


### 夜间上下文与用法提示（v1.0.1，2026-12-13）

- 入夜向所有存活真人私聊「第 N 夜开始 / 限时 / 超时视为放弃」，每夜一次；夜间技能提示补上同样的时限说明。
- 私聊缺参数命令（`/check`、`/poison`、`/guard`、`/kill`、`/kick`、`/badge`）改为回一条用法，不再静默。
- 回归：`missing_seat_replies_usage_instead_of_silence`、夜间上下文断言并入私聊开局用例；221 tests。


### 私聊开局补位（v0.99，2026-12-13）

- 缺口：玩家入座即禁言，群里打不出 `/start`；私聊 `/start` 之前不走 AI 补位，非管理员被「未满员」拒绝。
- 修复：`Room::fill_ai_before_start()` 统一群内/私聊两个入口；私聊开局补位后 `users + ai_seats == seats`，
  非管理员门槛自然满足。
- 回归：`seated_player_can_start_from_private_chat_with_ai_fill`（1 真人 + 8 AI = 9 座，私聊 `/start` 直接进 Night）。
- 入座私聊回执改为可操作指南（开局口令 / 禁言含义 / `/my` `/rules`）。


| 版本 | 日期 | 变更 |
|---|---|---|
| **v0.97** | 2026-12-13 | **A1/A2 落地（opt-in，默认关）**：`sheriff.order = run_order|left|right` 决定警长在场时的白天发言顺序（警左/警右绕圈）；`sheriff.badge_auto = true` 让警徽在警长死亡时自动移交下一位存活座位（末尾回绕、无继承者作废）；顺手修掉「警徽 destroy/自动路径不移交后不继续流程」的潜在卡死（`begin_badge` 现在先把 `BadgeResume` 存好再走非暂停分支）。新增 `crates/core/tests/badge_auto.rs`（左/右顺序、自动移交、destroy 回归）+ 配置解析测试；`docs/RULES.md`/`docs/TESTVECTORS.md`（S6–S9）/`docs/ROADMAP-v2.md`/`config.example.toml` 同步；版本 1.4.0 |
| **v0.82** | 2026-12-12 | 监看面板整页重写（子代理交付）：深色自适应、对局卡/席位棋盘（👑/🤖/✕）/时间线、401 锁定态与空态引导、token 入 `localStorage` 且从地址栏抹除、2s 链式轮询 + 指数退避、`textContent` 渲染（`innerHTML` 0 次）、无外链（`index_exposes_testable_hooks` 断言）；浏览器实测 320–1440px 无横滚、WCAG ≥4.5 |
| **v1.12** | 2026-12-12 | **启动韧性回归**：`corrupt_snapshot_is_ignored_instead_of_panicking`——快照 actions 截断 / 未知板子 / 已结束局全部「忽略并按新局处理」，正常快照仍可恢复。对应 `--check` 恢复体检里那行「损坏快照不阻塞启动」 |
| **v1.11** | 2026-12-12 | **fuzz 加核心不变量**：随机驱动里用共享 `WatchingBot` 记录每次 `restrict_text`，断言**任何时刻最多 1 人可发言**（禁言矩阵）、600 种子历史最大值 ≤1；同时校验乱按后的快照相位非空 |
| **v1.10** | 2026-12-12 | **命令层随机驱动测试**：`crates/app/tests/fuzz_table.rs`——600 个固定种子 × 24 次乱入座 + 400 tick 内随机命令（替身/投票/开枪/毒/守/警长/警徽/暂停/踢人/退水/乱文本），断言不 panic 且快照相位合法；1.4s 内跑完，进常规测试集 |
| **v1.09** | 2026-12-12 | **HTTP 传输集成测试**：新增 `crates/ai/tests/http_client.rs`——本地起 OpenAI 兼容端点，断言 `POST /v1/chat/completions`、`Authorization: Bearer`、请求体 model/system 文本，返回 content+usage 正确解析；另测 content=null 且只有 reasoning_content 时返回明确错误。连跑 10 次无 flake（修过一次服务端未读完 body 就 close 导致的 RST 竞态） |
| **v1.08** | 2026-12-12 | **文档索引补全**：README 文档表补 QUICKSTART/FAQ/SMOKE/REHEARSAL/RELEASE_NOTES 五行；config.example 标注从「草案待审批」改为「已批准，默认值即线上默认」 |
| **v1.07** | 2026-12-12 | **发布产物验收**：从 Release 下载 tar.gz → `sha256sum -c` 通过 → 解包 `./tg-ai-werewolf --version` = `1.3.0（MIT）`；示例配置空白名单按预期拒绝启动；填白名单后 `--check` 通过（含恢复体检「无快照」）；README 增「方式 A：下载二进制」并验证打包内容 |
| **v1.06** | 2026-12-12 | **发布流水线**：CI 增 `publish` job（tag `v*` 触发，`contents:write`，打包 Linux x86_64 二进制 + 示例配置 + 文档 + sha256，`softprops/action-gh-release` 自动发布）；首版 tag `v1.3.0` |
| **v1.05** | 2026-12-12 | **设计决策记录**：新增 `docs/DESIGN-NOTES.md`（禁言矩阵/身份隔离/纯状态机/原生 Poll/快照+事件/AI 校验回退/面板鉴权/命令入口/保守默认 9 条），README 文档表加链接；只写文档不动代码，190 tests 不变 |
| **v1.04** | 2026-12-12 | **版本对齐 + 手机端质检**：workspace 版本 0.1.0 → 1.3.0（健康检查/面板页脚显示 v1.3.0，与迭代版本号对齐）；Playwright 390×844 手机视口实测仪表盘/统计页 `scrollWidth == innerWidth`（无横向溢出），操作台 chip 自动换行；截图留存 mobile_dash/mobile_stats |
| **v1.03** | 2026-12-12 | **AI 缺 key 兜底提示**：`/healthz` 增 `ai_key`（只暴露 `LLM_API_KEY` 是否存在，不暴露值）；面板侧栏在缺 key 时显示「AI 未启用：未读到 LLM_API_KEY（只影响 AI 补位 / 全 AI 演示）」；Playwright 实测 `hint visible: True`、`ai_key: False` |
| **v1.02** | 2026-12-12 | **操作台一键命令**：详情页操作台新增 5 个 chip（`/werewolf status`、`extend 60`、`pause`、`resume`、`end`），点击即走既有 `action=text` 链路；「终局」二次确认；命中历史记录（localStorage）。Playwright 实测：进行中局 chips 可见（`状态/+60s/暂停/继续/终局`），大厅局渲染正常 |
| **v1.01** | 2026-12-12 | **平均时长**：`games.started_at` 列（新库建表即含；老库 ALTER + 用 `updated_at` 回填）→ `/api/stats` 增 `avg_seconds`（仅 `finished` 且 `updated_at ≥ started_at`）→ 统计页新增「平均时长」卡（分/秒，卡片栅格 6 列）；store/monitor 测试断言字段存在且非负 |
| **v1.00** | 2026-12-12 | **暂停可视化 + 操作台历史**：`Room::board_with_status` 在暂停时给状态板加「⏸ 计时已暂停：剩 N 秒（resume 继续 / extend N 追加）」前缀（`show_board`/节流刷新同源，文本未变不重复编辑）；面板命令操作台加 `datalist` 本机历史（localStorage，最近 10 条，隐私模式失败静默）；测试：timing e2e 断言暂停板文、monitor hooks 仍禁 innerHTML |
| **v0.99** | 2026-12-12 | **面板命令操作台**：`POST /api/games/{id}/admin` 新增 `{"action":"text","text":"/werewolf …"}`（非空、≤200 字符、必须以 `/` 开头由前端把关）；链路仍是 `RoomCmd::Admin` → 房间线程管理员命令；`Table::reply_to`：`user==0`（面板下发）回执发群里，修掉此前 `chat not found user=0` 的告警；面板操作台新增输入框+执行按钮；monitor 单测覆盖 text 转发与空 text 400 |
| **v0.98** | 2026-12-12 | **主持计时指令**：`/extend [秒]`（默认 60s，1–1800 夹取）、`/pause`、`/resume`（仅管理员，房间层拦截，不经过角色层）——`Room` 新增 `time_offset`/`paused`，`deadline()` 暂停时冻结、`tick()` 暂停不推进、阶段切换自动清零；帮助与 Bot 菜单同步；单测覆盖延长/冻结/恢复/非管理员提示 |
| **v0.97** | 2026-12-12 | **统计页交互增强**：胜者筛选（全部/好人/狼人/平局）、按天数排序；顶部「进行中 N 局」实时徽标；`EventSource` 订阅最多 8 个进行中局的 SSE（忽略 tick、`game`/`done` 触发 500ms 防抖重载），局结束自动计入统计 |
| **v0.96** | 2026-12-12 | **独立统计页**：`GET /stats`（内嵌 HTML，无框架，token 复用 localStorage）——胜负卡片、按板子、角色存活率、最近 20 局可点回面板（`/?token=…&game=<id>`，面板支持 `game` 深链）；demo 增加一局好人胜；`docs/DEPLOY.md` §10 补 Caddy 自签 HTTPS/PWA 安装说明 |
| **v0.95** | 2026-12-12 | **PWA + 统计详情**：`/manifest.webmanifest`、`/sw.js`（壳缓存、`/api/*` 永不缓存）、`/icon-192.png`、`/icon-512.png`（headless Chrome 渲染自绘狼头图标）；面板注册 SW 并加 apple-touch 图标；历史统计「详情」弹窗（按板子胜负、角色出场/存活率，DOM 构建不用 innerHTML） |
| **v0.94** | 2026-12-12 | **历史统计**：快照新增 `winner`（good/wolf/draw，SQLite 自动补列）→ `Store::stats()` 聚合胜负/角色存活/AI 席位/警长场次/平均天数；`GET /api/stats`；面板「历史统计」条（无已完成局自动隐藏）；demo-end 改为狼胜 + 1 AI 席 |
| **v0.93** | 2026-12-12 | **面板操作台**：`POST /api/games/{id}/admin`（`finish`/`unlock_all`/`kick`，202 下发、501 只读、401 无 token）+ `monitor.allow_admin`（A60）；执行侧新增 `RoomCmd::Admin{text}`（等价管理员在群里发命令），面板 → mpsc → 房间线程复用 `run_command`；演示面板带 stub 通道并打印操作 |
| **v0.81** | 2026-12-12 | **「默认禁言」语义修正**：真机反馈“小号发言结束后还能说话”。根因是 `Phase::Finished` 把入座玩家全部放行 + 入座时禁言；改为：**入座即禁言**（`join_as_player` 立刻 `restrict_text(false)`，管理员豁免）、**局终保持禁言**（需要放行由管理员 `/unlock-all`）；同步 `docs/TESTVECTORS.md` §6 矩阵与 FAQ 1c，更新 6 个测试；182 测试全过 |
| v0.1-draft | 2026-12-11 | 首版，含 8 项需求问答结论；待审批 |
| v0.2-draft | 2026-12-11 | 增补 §4.1 夜间结算算法与不变量 I1–I4、§7.3 全流程调用预算表；交付 `NOTICE`/`LICENSES/`/`LICENSE`/`docs/RULES.md`/`docs/UPSTREAM.md`/`docs/config.example.toml`/`docs/TESTVECTORS.md`/`README.md`；§9 键名与 TOML 样例对齐（60/60，A1–A60 无缺号）；审批项新增 B9（规则裁定）、B10（刀毒同人死因） |
| v0.3-draft | 2026-12-11 | 依赖与运行时可行性**实测**（§20：teloxide 0.17.0 + axum 0.8.9 单版本共存、webhook Router 与面板 `.merge()` 编译通过、sqlite WAL 事件日志 PROBE_OK）；§11 依赖固定为实测版本并补 `url 2.5.9`；§8.2 增加 `/werewolf doctor`、`unlock-all`、`replay`；交付 `docs/DEPLOY.md` |
| v0.3-draft → **v0.4** | 2026-12-11 | B9 规则裁定、B10 刀毒死因获批准并写入 §18 审批记录；RULES 升 v0.2；本次按授权仅推送文档 |
| **v0.5** | 2026-12-11 | 里程碑开工：**M0** workspace 骨架（6 个 crate、rust-toolchain 1.100.0、CI：fmt/clippy/test/doc/许可证自检）+ **M1** 引擎核心落地（`board`/`role`/`settle`/`vote`/`wolf`/`win`/`phase`/`rng`，纯 `#![forbid(unsafe_code)]`，无 I/O）；`docs/TESTVECTORS.md` §1–§5 共 40 条用例转成 `crates/core/tests/vectors.rs` 并全绿；`cargo clippy -D warnings` 与 `cargo fmt --check` 通过；追加 `view`（`Perspective` 字段私有，2 条 `compile_fail` 用例守住「伪造视角/读私密字段」）与 6 个 JSONL 夹具（55 条，格式见 TESTVECTORS §8） |
| **v0.6** | 2026-12-11 | **M2 前半落地**：`crates/core/src/state.rs` 状态机（夜晚缓冲→结算→天亮→遗言→发言→投票→PK→猎人/白痴/自爆/`max_days` 平局，动作全部可回放）；`crates/core/src/voice.rs` 发言权矩阵（`trait ChatPort` + `VoiceEngine`，幂等、只动入座玩家、局终还原）；新增 `crates/core/tests/fullgame.rs`（6 例）与 `crates/core/tests/voice_matrix.rs`（7 例）。警长竞选按 `sheriff.enabled=false` 默认后置到 M2 后半 |
| **v0.7** | 2026-12-11 | **M2 后半（同步层）**：`crates/tg/src/port.rs` 定义 `BotPort`（群文本/私聊/逐人限制/删消息）；`crates/tg/src/table.rs` 把 `GameState` 事件路由到群与私聊、按矩阵幂等调 `restrict_text`、按配额删消息并提醒（R15/R16）；`crates/tg/tests/e2e_table.rs` 5 例跑通 mock Bot API 9 人局。未完成（下一步）：深链入座、Poll/按钮投票、命令解析、teloxide `BotPort` 实现 |
| **v0.8** | 2026-12-11 | **投票轮询 + 深链**：`crates/tg/src/vote_poll.rs`（`PollPlan` 候选=存活/PK 候选、`PollVotes` 处理改票/撤票/越界/多选、只统计在座）；`Table::open_poll / record_poll_answer / close_poll`（非投票阶段拒绝、关闭先灌票再 `Advance`）；`crates/tg/src/deeplink.rs`（`join_link` + `parse_start` 白名单校验）；`crates/tg/tests/e2e_table.rs` 增至 7 例（含「不能自投」「夜里不能开投票」） |
| **v0.9** | 2026-12-11 | **命令层**：`crates/tg/src/commands.rs`（`/join /leave /start /vote /kick /status /help`，支持 `@bot` 后缀与中文别名、座位号 `1..=MAX_SEATS`）；`Table::run_command` 权限（开局/踢人仅管理员、`admin_player_policy=reject` 时管理员不入座、开局后不许离座、命令回复一律私聊）；`Board::seats()` 访问器；e2e 增 1 例覆盖权限矩阵 |
| **v0.10** | 2026-12-11 | **teloxide 端口**：`crates/tg/src/telegram.rs` 实现 `BotPort`（`sendMessage`/`restrictChatMember`（文字-only 权限位）/`deleteMessage`/`sendPoll` 非匿名 Regular/`stopPoll`），用 `Handle::block_on` 把同步主持层桥到 tokio 运行时；`PollId` 改为 Poll 消息 id（Telegram 按 message id 关票）；`crates/tg` 增加 `teloxide-core`+`tokio`+`tracing` 依赖（`Cargo.lock` 已离线解析） |
| **v0.11** | 2026-12-11 | **状态板 + 计时器 + 持久化**：状态板一条消息持续编辑（`send_board`/`edit_text`，节流 `bot.state_board_edit_interval_ms`）；`crates/app/src/room.rs` 计时器超时自动推进、投票阶段自动开 Poll；新增 `crates/store`（rusqlite 0.43 bundled、WAL）：每步 UPSERT `Snapshot{game_id,chat,board_id,phase,max_days,day,actions,users}`，启动时对未结束局按动作历史回放恢复、不重放事件只重新对齐禁言（`crates/app/tests/persistence.rs` 2 例） |
| **v0.12** | 2026-12-11 | **AI 接入主持层（M4 下半前段）**：`crates/tg` 引入 AI 座位（`seat_ai`/`fill_with_ai`，无 Telegram 用户、禁言与私聊自动跳过）与按座位记票（`PollVotes` 改为座位键，`record_poll_answer_seat` 供 AI 投票）；`crates/app/src/ai.rs` 新增 `AiRunner`：夜间按角色行动（狼刀/查验/女巫双药/守卫）、轮到自己发言时决策并代发、开票后一次性投票，每次决策落 `ai_traces`（两轮 prompt + 原始响应，面板可回放）；`Room::enable_ai(provider, fill)` + `/start` 时 AI 补满空位；`main` 按 `ai.enabled` + `llm.api_key_env` 装配 `OpenAiProvider`（无 key 只警告不影响真人局）；`ai_demo` 全 AI 六人局整局跑通（LLM 全失败走回退），共 116 项测试 |
| **v0.14** | 2026-12-11 | **真机联调修正**：①`/start` 不再管理员专属——**满员后任意玩家可开**，管理员不在线不阻塞（`Table::command_start`，e2e 覆盖 8/9 拒绝、9/9 放行）；②移除 `/j`、`/v` 单字母别名（易误触），保留中文/全拼，`/help` 同步；③`[telegram] api_base`（自建 Bot API 反代）+ 固定 UA（反代对默认 UA 回 403）；④`getUpdates` 网络错误改为退避重试而非退出；⑤命令菜单 `setMyCommands` 已注册 |
| **v0.13** | 2026-12-11 | **M5 监看面板**：新增 `crates/monitor`（axum 0.8.9 + SSE）——Bearer/`?token=` 双通道鉴权、未结束对局列表、单局快照、按序号回放、AI Trace（受 `expose_ai_prompts` 控制）、400ms 增量 SSE（`Last-Event-ID` 续传、终局补推 + `done`）；内嵌零构建单页（列表/详情/事件流/prompt 推演/回放按钮）；`main` 按 `monitor.enabled` 启动并在 token 为空时生成随机 token 打印；HTTP 级测试（401/200/首页/HTML）；`examples/panel_demo` 一键起假数据面板 |
| **v0.14** | 2026-12-11 | **M4 收尾**：法官播报（`ai.host_narration`，每 (天,阶段) 一次、LLM 失败静默走模板）、局后复盘（`ai.review` → `reviews` 表 + 群内播报）、`/werewolf demo` 全 AI 演示（仅管理员、需 `ai.demo_mode`、AI 补满整桌直接开局）、`ai.max_fill` 真正生效（`fill_with_ai(max)`）；`Engine::provider_mut` 让主持人复用同一 provider；复盘/播报也写 `ai_traces`（`seat:null`，source=narration/review）；测试 120→124 |
| **v0.15** | 2026-12-11 | **M5 收尾**：事件可见性过滤（`?vis=public\|seat\|judge`，服务端按 `GameEvent.visibility` 分类，前端下拉即时重连）、倒计时（`Snapshot.deadline_at` 新列 + 自动补列迁移；详情返回 `remaining_sec`；SSE 每秒 `tick` 推 `{phase,day,remaining_sec}`）、时间轴控件（`#from` + 回放到此，`/replay` 走过滤渲染）；新增测试 vis 分类/回放过滤/SSE tick/`deadline_at` 往返；测试 124→127 |
| **v0.16** | 2026-12-11 | **M6 主体**：`/doctor` 权限自检（私聊结果：发消息+撤回、禁言往返、投票创建/关闭）、8 群并发压测（`crates/app/tests/stress_rooms.rs`，共享 WAL 库、0 计时器全流程 finished + 事件落库）、`--check` 配置自检（CI 新增步骤）、Dockerfile/`docker-compose.yml`/`deploy/*.service`/`.dockerignore`（`systemd-analyze verify` 语法通过、`--check` 本机实测）；测试 127→129 |
| **v0.80** | 2026-12-12 | AI 真机连通修复：① `net.proxy_url` 只给 Telegram，LLM **直连**（a6api666 经本地代理会 401 `invalid_api_key`，直连 200）；② 推理型模型 `content` 可能为 `null`，解析器容忍并给出“只返回 reasoning”的明确错误；③ 新增 ignored 实测 `crates/app/tests/llm_live.rs`，本机 `live provider ok: OK`；④ 机器人已带 key 重启，日志 `AI 装配 ai=true` |
| **v0.79** | 2026-12-12 | `/healthz` 增加 `version` 字段（便于升级核对版本），单测断言；示例：`{"status":"ok","version":"0.1.0",…}` |
| **v0.78** | 2026-12-12 | 未知选项（如 `--nope`）现在报「未知选项 …；用 --help 查看用法」并退出非 0，不再被误当配置文件路径 |
| **v0.77** | 2026-12-12 | CLI `-h/--help`：此前会被当成配置文件路径报错；现在打印用法/选项（`-c/--config`、`--check`、`-V/--version`）并退出 0 |
| **v0.76** | 2026-12-12 | 库损坏可运维性：`--check`/启动打开快照库失败时给出“移走库或从 backups 恢复”的一步提示；实测坏库报 `database disk image is malformed` + 提示，退出码 1 |
| **v0.75** | 2026-12-12 | `scripts/backup.sh` 安全细节：备份目录 `700`、备份文件 `600`（含身份映射）；本机实测热备份 44K 成功 |
| **v0.74** | 2026-12-12 | 本机 config 漂移修复：board 六→九；时长 60/45/45→**120/120/120**（与审批默认一致）；`ai.host_narration/review` 恢复 true；`admin_player_policy` 暂保留 allow（群主单人可测，待你确认） |
| **v0.73** | 2026-12-12 | `/healthz` 每局增加 `board` 字段（板子漂移可直接从探活看到） |
| **v0.72** | 2026-12-12 | `--version` / `-V` 输出版本号，方便排查“跑的是哪一版” |
| **v0.71** | 2026-12-12 | 发布说明勘误：快速开始里的 token 环境变量应为 `TG_BOT_TOKEN`（配置 `bot_token_env` 决定），二进制名 `werewolf-app`；补验优雅退出（SIGTERM → 解禁 → 快照） |
| **v0.70** | 2026-12-12 | 多群压测可缩放：新增 ignored 测试 `soak_groups_from_env`（`WEREWOLF_STRESS_GROUPS=N`，默认 200 群/300s），ACCEPTANCE 1.7 记录命令 |
| **v0.69** | 2026-12-12 | CI 增加 `release` job（`cargo build --release --locked`，依赖 check 通过），防止“测试过但发布构建挂” |
| **v0.68** | 2026-12-12 | 起草 v1.0.0-rc1 发布说明（亮点/快速开始/明确未实现/致谢），供你验收后打 tag 发布 |
| **v0.67** | 2026-12-12 | 开源协作物料：issue 模板（bug/需求）与 `SECURITY.md`（私有报告、神视面板机密、权限服务为安全面），README 加安全段 |
| **v0.66** | 2026-12-12 | **新增 FAQ.md**：入座禁言语义、privacy mode/管理员缺失的排查链、重启回填、AI key、面板 token、升级流程、未实现清单 |
| **v0.65** | 2026-12-12 | **快照库权限收紧**：`Store::open` 在 Unix 上自动把库文件设为 `0600`（含身份与 AI 轨迹，原为默认 644）；单测断言权限；DEPLOY 建议 `data/` 用 700 |
| **v0.64** | 2026-12-12 | **可调 fuzz 种子**：`WEREWOLF_FUZZ_SEEDS=N` 控制随机动作浸泡规模（CI 默认 48）；本机 20000 种子 × 400 步（≈800 万动作）全部通过，无 panic |
| **v0.63** | 2026-12-12 | **开箱即用修复**：全新 checkout 下 `data/` 目录不存在，`--check`/启动直接报 `unable to open database file`；`Store::open` 现在自动补建父目录（含单测），实测全新目录 `--check` 通过 |
| **v0.62** | 2026-12-12 | **DEPLOY 自检描述纠偏**：样例配置因 `allowed_chats` 为空会被 `--check` 拒绝（安全默认），文档改述；另确认 `docs/config.example.toml` 已跟踪且含 `[sheriff]` 等全部区块 |
| **v0.61** | 2026-12-12 | **一键自检脚本** `scripts/selftest.sh`：fmt/clippy/测试/rustdoc/`--check`/`/healthz`/进程存活，彩色 ✓/✗ 与退出码；本机实跑全绿 |
| **v0.60** | 2026-12-12 | **验收清单校准**：本机复跑 fmt/clippy/rustdoc 全绿；修正 unit 文件名（`deploy/tg-ai-werewolf.service`，非 `werewolf.service`）；Docker 项注明需 Docker 环境 |
| **v0.59** | 2026-12-12 | **状态板倒计时保活**：房间空转时每 15s 自检一次，倒计时文本变化才编辑（相同文本不发编辑，避免 TG「message is not modified」）；阶段变化仍立即刷新 |
| **v0.58** | 2026-12-12 | **文档去幽灵配置**：`DEPLOY.md` 仍称“`[net].mode` 已解析但尚未接线”，实际 `[net]` 只有 `proxy_url`；更正为“无 webhook 代码与配置键”（与 README 口径一致） |
| **v0.57** | 2026-12-12 | **帮助补漏**：`/demo`（全 AI 演示局）此前可解析但不在 `/help` 与命令菜单中；补进帮助文本与 `setMyCommands`，帮助测试同时校验 |
| **v0.56** | 2026-12-12 | **命令菜单入库**：启动时 `setMyCommands` 注册 21 个命令（手机端 `/` 直接可选）；此前菜单只在验收时手工 curl 注册过，开源仓库跑起来是空的 |
| **v0.55** | 2026-12-12 | **重启自愈加固**：监看面板绑定失败（旧进程未释放端口）改为 5 次 ×1s 重试，失败才告警；避免重启后长时间无面板 |
| **v0.54** | 2026-12-12 | **身份卡投递失败可见**：`route` 返回送达状态，私聊事件（身份卡/查验/狼队）失败时按座位聚合，在群里提示「N 号收不到私聊消息，请 /start」。新增 tg e2e `start_warns_when_role_cards_undeliverable`；**173 例全绿** |
| **v0.53** | 2026-12-12 | **私聊可达性提示**：`BotPort::send_private` 改为返回 `bool`（teloxide 失败 = 用户未 /start 或屏蔽）；`/join` 私聊欢迎失败时在群里公开提示该座位先私聊 Bot，避免身份卡静默丢失。新增 tg e2e `join_warns_when_private_unreachable`；**172 例全绿** |
| **v0.52** | 2026-12-12 | **性质测试覆盖**：`fuzz_actions.rs` 动作生成器纳入 `SelfExplode`（15 种动作随机 400 步 × 多种子），验证自爆在任意非法时点只安全失败、不破坏不变量 |
| **v0.51** | 2026-12-12 | **真实交互缺陷修复**：自爆/提前离开投票阶段时，TG 里的原生投票此前只是本地丢弃（`poll=None`），**群友仍能对着已失效的投票继续点**；改为离场前 `stop_poll` 关闭。新增 tg e2e `explode_stops_open_poll`；**171 例全绿** |
| **v0.50** | 2026-12-12 | **投票介质回归**：新增 tg e2e `vote_mode_poll_forces_native_poll`（six 板、`VoteMode::Poll` → `open_poll()` 生成 6 候选原生投票）；**170 例全绿** |
| **v0.49** | 2026-12-12 | **自爆×警徽联动测试**：新增 `crates/core/tests/explode_badge.rs`——完整走「警长竞选→当选→白天下警长自爆→`Badge` 阶段→移交→直接入夜」，验证 `BadgeResume::Night` 路径；**169 例全绿** |
| **v0.48** | 2026-12-12 | **狼人自爆（A30/R9）实现**：新增 `Action::SelfExplode`、`DeathCause::Explode`、`BadgeResume::Night`、`GameError::SelfExplodeDisabled`；白天发言/PK/投票阶段自爆 → 自爆者出局、本日发言与投票中止、公开播报、直接入夜；警长为自爆者时先走 `BadgeResume::Night` 再入夜；`SideRules.self_explode_enabled`←`wolf.self_explode_enabled` 全链路透传；新增 `/explode` 命令（帮助/解析同步）；测试：core `self_explode.rs`（3 例）+ tg e2e `/explode`（1 例）。配置接线清单至此清零（`vote.announce_countdown_at` 复核早已接线，无需改动） |
| **v0.47** | 2026-12-12 | **`vote.mode` 接线**：新增 `werewolf_tg::VoteMode::{Auto,Poll,Buttons}`，`Table::set_vote_mode`；Buttons 强制内联按钮（消息说明「按 vote.mode=buttons 配置」），Auto/Poll 在候选 ≤10 时用原生 Poll、>10 自动回退按钮；`RoomSetup.vote_mode`/`RestoreData.vote_mode`/`TableRestore.vote_mode` 全链路透传；新增 tg e2e 用例 `vote_mode_buttons_forces_buttons_even_when_poll_fits`。剩余：`wolf.self_explode_enabled`（自爆机制待实现）、`vote.announce_countdown_at`（倒计时提醒） |
| **v0.46** | 2026-12-12 | **女巫/猎人细则接线**：新增 `werewolf_core::SideRules`（`self_save_first_night` / `self_save_any` / `both_potions_same_night` / `hunter_poison_shoot`），`GameState::set_side_rules` + 只读 getter；解药自救、同夜双药、猎人被毒开枪全部按配置生效；`Table::set_side_rules`、`TableRestore.side_rules`、`RoomSetup.side_rules`、`RestoreData.side_rules` 全链路透传（恢复后再以配置覆盖）；新增 `crates/core/tests/side_rules.rs`（3 例）。剩余待接线：`wolf.self_explode_enabled`（自爆机制未实现）、`vote.mode`、`vote.announce_countdown_at` |
| **v0.45** | 2026-12-12 | **配置接线一致性修复**：`guard.consecutive_same_target`→`NightRules.guard_no_repeat`、`guard.same_guard_and_save`→`NightRules`（core `GameState` 不再硬编码）、`vote.pk_tie_result`→`PkTie::{NoExile,Random}`（PK 再平票随机放逐已实现）、`speech.max_messages_per_turn`→`VoiceEngine` 配额；恢复路径 `Table::restore` 收成 `TableRestore` 结构并带规则回放（`GameState::replay_with`）。遗留待接线清单：`witch.self_save_any`、`witch.both_potions_same_night`、`hunter.can_shoot_when_poisoned`、`wolf.self_explode_enabled`、`vote.mode`（Poll/按钮选择）、`vote.announce_countdown_at`（倒计时提醒秒数） |
| **v0.44** | 2026-12-12 | DEPLOY §6.9 日志与轮转（logrotate 模板、`WEREWOLF_LOG` 级别）；config.example 顶部「环境变量速查」（TG_BOT_TOKEN/LLM_API_KEY/WEREWOLF_LOG/代理） |
| **v0.43** | 2026-12-12 | 容器探针升级：`deploy/healthcheck.sh` 先探 `GET /healthz`、失败回退 `--check`；Dockerfile 安装 curl 并改用该脚本；DEPLOY §5.5、SMOKE §4 增加 `/healthz` 验证步骤 |
| **v0.42c** | 2026-12-13 | 投票结算前公示票型（`vote_detail` 事件，ASTR 同款）；新增 `votes` 顺序回归与全 AI 局夜间播报顺序回归（227+ tests） |
| **v0.43** | 2026-12-14 | 禁言持久化台账：`mutes` 表 + 启动兜底解禁 + 房间首次心跳纠偏（`reconcile_voice`），解决崩溃/断电后永久禁言 |
| **v0.42d** | 2026-12-13 | 状态板显示当前夜段（「黑夜 · 守卫行动/狼人行动/预言家行动/女巫·解药/女巫·毒药」），配合分段的播报与计时 |
| **v0.42b** | 2026-12-13 | 夜间严格分段对齐 ASTR：守→狼→预→女巫解药→女巫毒药逐段提示、逐段限时；`WrongNightStage` 拒绝错段动作；`night.action_timeout_sec` 语义改为「每段」；AI/倒计时按段去重 |
| **v0.42** | 2026-12-12 | 面板 `GET /healthz`（**免 token** 只读）：`status/uptime_sec/now/games[chat,phase,day,players,deadline_sec]`，不暴露玩家与身份；新增单测；适合容器健康探针/`curl` 一眼看健康 |
| **v0.41** | 2026-12-12 | 运维脚本 `scripts/status.sh`（进程 + 最近日志 + 恢复体检一条龙）；DEPLOY §9 升级前自检说明（含 `--check` 四种恢复结论的解读） |
| **v0.40** | 2026-12-12 | `--check` 增加**恢复体检**：逐白名单群打印「无快照（新局）/将恢复：phase 第 N 天（M 动作）/空报名残留→忽略/已结束→不恢复」，运维一眼知道重启后会发生什么 |
| **v0.39** | 2026-12-12 | **恢复残留修复**：`restore_from_store` 跳过「lobby + 空动作 + 空名单」快照（演示局残留），恢复时 `max_days` 以当前配置为准（防止快照 max_days=1 污染正式局）；新增单测 |
| **v0.38** | 2026-12-12 | 运维脚本 `scripts/backup.sh`：config 解析 db 路径、`sqlite3 .backup` 优先、缺 CLI 时回退 python3 `VACUUM INTO` 只读热备；DEPLOY 备份行改为一条命令；`--check` 实测通过 |
| **v0.37** | 2026-12-12 | **SIGTERM 优雅退出**：`shutdown_signal()` 同时监听 SIGINT/SIGTERM，systemd/docker stop 也会「关房间→逐人解禁→落快照→退出」；真机实测 `kill -TERM` 后日志 `收到 SIGTERM…停机：已解除全部玩家禁言…已退出`（1.5 s） |
| **v0.36** | 2026-12-12 | 压测翻倍：`stress_rooms` 抽 `run_groups(n, budget)`，新增 **20 群并发**六人局（90 s 预算）——仍 0.15 s 全完成，SQLite WAL 并发写无冲突、20 线程干净退出、±全员解禁；SMOKE 增「privacy 关闭后再验证」5 步清单 |
| **v0.35** | 2026-12-12 | 启动自检兑现 A60：`getMe.can_read_all_group_messages` 为 false 且 `require_privacy_mode_off=true` 时**拒绝启动**并给出 BotFather 步骤；逐个白名单群 `getChat`+`getChatMember(bot)`，非管理员/未入群分别 warn；命令帮助一致性单测（help 覆盖全部可解析命令） |
| **v0.34** | 2026-12-12 | 接线 `vote.pk_enabled`：`GameState.pk_enabled`（默认 true）+ `Table::set_pk_enabled` + `RoomSetup.pk_enabled`；关闭时平票播报「无人出局（PK 关闭）」直接入夜；`e2e_table` 新增 4-4 平票用例；§9.1 清单同步 |
| **v0.33** | 2026-12-12 | **审计纠错**：逐键复核后重写 §9.1 未接线清单（17 项）与「引擎固定行为」说明；更正 v0.32 关于 `custom_roles`/`twelve_guard` 的误判 |
| **v0.32** | 2026-12-12 | **README 宣称审计**：特性拆为「已实现/规划中」——移除未实现的狼人自爆与 `?start=<nonce>` 深链表述（自定义配比经复核已实现，见 v0.33）；修正警徽超时默认（transfer）与测试数（152）；规划项显式标注未接线 |
| **v0.31** | 2026-12-12 | **宣称审计**：DEPLOY 明确 Webhook 为「规划中、当前仅长轮询」，nginx 样例加醒目提示；README 部署行同步；避免照文档配置却不生效 |
| **v0.30** | 2026-12-12 | 接通 `vote.announce_countdown_at`：发言/投票/夜间等计时阶段剩余到点后**群里播报一次**「⏳ 还剩 N 秒」（每阶段一次，不改变时长）；`Timings.announce_sec` + room 单测 |
| **v0.29** | 2026-12-12 | **配置一致性审计**：60 个键全部存在于 `config.rs`；修复 `vote.allow_abstain`（false 时 `/vote` 空参被拒）与 `llm.timeout_sec`（此前硬编码 60s）接线；§9 附「已解析未接线字段」清单，防止文档幻觉 |
| **v0.28** | 2026-12-12 | **`speech.enforce_delete` 真正接线上**：此前表里写死撤回，配置项是死字段；现在 `Table::set_enforce_delete` + `RoomSetup.enforce_delete` 透传，false 时非发言/超限只私聊提醒不删消息；e2e 用例覆盖 |
| **v0.27** | 2026-12-12 | 新增 **`docs/CHEATSHEET.md`**（板子/报名/发言/夜间/投票/警长/死亡结算/管理员/配置/故障排查速查）；README 索引与 SMOKE 互链 |
| **v0.26** | 2026-12-12 | **拉取循环故障恢复**：`getUpdates` 失败改指数退避（2s 起翻倍封顶 60s，成功即复位）；区分 409 `Conflict/Can'tGetUpdates`（旧实例或 webhook 未删）→ error 级提示先停旧进程或 deleteWebhook；新增 `next_backoff` 单测 |
| **v0.25** | 2026-12-12 | **随机动作风暴健壮性测试**：新增 `crates/core/tests/fuzz_actions.rs`（xorshift 固定种子；九人/十二人 × 警长开/关，48 局面 × 400 步，合法/非法动作混打，断言不 panic、座位不重复、存活/警长不越界、终局必有结果）；clippy 清零；测试 147→148 |
| **v0.24** | 2026-12-12 | **`/status` 增加警长与存活人数**（多一行「警长：👑N/无 · 存活 M 人」；e2e 断言补 `警长`）；面板与状态板口径一致 |
| **v0.23** | 2026-12-12 | **监看面板展示警长**：`Snapshot`/`games` 表新增 `sheriff` 列（含老库自动补列），`Room::snapshot` 写入、`unfinished`/详情 JSON 透出；面板列表与倒计时行显示「第 N 天 / 警长 👑N」；新增 store 往返测试 |
| **v0.22** | 2026-12-12 | **12 人局全流程回归**：新增 `crates/tg/tests/twelve.rs`（11 人上警→超过 Poll 上限走按钮→唯一选民计票→警长 1.5 票压过两普票→放逐警长→`/badge` 移交→全超时推进至胜负→全员解禁；另含 12 座容量与「猎人 /pass 弃枪」）；`/pass` 在猎人开枪窗口（LastWords/Dawn + pending_hunter）等价于放弃开枪，`/end` 被开枪挂起时给出「先 /shoot」提示；RULES/SMOKE 补 12 人、徽章窗口、猎人开枪验收步骤；测试 143→146 |
| **v0.21** | 2026-12-12 | **>10 选项自动回退内联按钮**：`Table::open_poll` 在候选 >`POLL_OPTION_LIMIT`(10) 时不再调 `createPoll`（Telegram 上限 10，必失败），改发 `InlineKeyboardMarkup`（每行一个座位，`callback_data=wv:<chat>:<seat>`），`poll.id=0` 时 `close_poll` 跳过 `stopPoll`；新增 `BotPort::send_buttons/answer_callback`（默认实现退化，旧桩无需改）、`Table::record_button_vote`（只收候选、覆盖改票、非法点击私聊提示）；main 处理 `CallbackQuery`（校验群白名单→路由房间→`answerCallbackQuery` 去转圈）；新增 `crates/tg/tests/button_vote.rs`（12 人局 12 个按钮、改票覆盖、非法座位私聊、开票放逐）；按钮票没有 Poll 记录，`close_poll` 改为补一条公开计票小结（`投票结果：3→6、4→弃`），原生 Poll 同样受益；测试 142→143 |
| **v0.20** | 2026-12-12 | **警长竞选 v1（M7 主线，用户授权的「其他游戏内容」）**：core 新增 Phase `SheriffRun/SheriffSpeech/SheriffVoting/Badge`、`BadgeMode{Transfer,Destroy}`、`BadgeResume`，`GameState::set_sheriff(enabled,badge,weight)` + `sheriff_candidates()/pending_badge()`；第 1 天首次发言前自动插入竞选（无候选则跳过）；候选人按座位序竞选发言、**候选人不可投票**、只能投候选人，最高票当选（平票=无警长）；`close_voting` 用 `sheriff_weight`（千分比，默认 1.5 票）计票；警长死亡（天亮/放逐/猎人开枪）进入 `Badge` 阶段：`/badge 座位` 移交、`/badge 0`（或 `/pass`）撕毁、超时自动撕毁，`destroy` 模式直接撕毁；tg 增加 `/sheriff`（上警/退水）与 `/badge`、PollPlan::sheriff、状态板 👑 行、`RoomSetup`（ai+sheriff 透传）；AI 用确定性策略上警、用 `legal_targets=候选人` 投票、死亡时自动移交；新增 `crates/core/tests/sheriff.rs` 4 例 + `crates/tg/tests/sheriff_table.rs` 1 例；测试 137→142 |
| **v0.19** | 2026-12-11 | **补位局可开局修复**：`/start` 的「满员」判定改为 `users + ai_seats == 座位数`（原先只数真人，AI 补满后非管理员点 `/start` 仍被拒——明天联调主路径会直接卡住）；新增 `crates/app/tests/human_fill.rs`（2 真人 + AI 补满 4 座跑完整局：只对真人 restrict、终局全解禁）；新增 `docs/REHEARSAL.md` 真机排练脚本（检查/流程/故障速查）；测试 136→137 |
| **v0.18** | 2026-12-11 | **基础指令补全 + 真机首局修正**：①夜间/发言指令 `/kill`（空刀）、`/check`、`/save`、`/poison`、`/guard`、`/shoot`（放弃）、`/pass`、`/end`（发言者结束本轮；投票阶段管理员提前关票）、`/my`（私聊身份卡，狼附队友）；②发言计时改为**按当前发言者**计时（`phase_window: Speaking => speech_sec`，`stamp` 加 `speaker()` 变化即重置），修复「一人说完不推进」导致的整局卡死；③管理员玩家豁免禁言（`admin_player_policy=allow` 入座的管理员不再尝试 restrict / 撤回，避免 `can't remove chat owner` 告警）；测试 130→136 |
| **v0.17** | 2026-12-11 | **M6 收尾**：`/unlock-all`（仅管理员，`VoiceEngine::restore_all` 幂等解禁全员）、停机收尾 `Room::shutdown` 自动解禁+落最后快照（`run_loop` 退出时调用）、压测断言停机解禁；`DEPLOY.md` §6 更新为「已内置」；测试 129→130 |







---

## 20. 附录 A：环境与依赖可行性验证（已实测，2026-12-11）

为避免「计划里写得好、M0 才发现依赖不兼容」，本轮在 `/tmp/probe-tg`（**一次性探针 crate，不进仓库**）做了 3 组实测。

| # | 验证项 | 结论 | 证据 |
|---|---|---|---|
| E1 | 全依赖集能否解析并编译（`edition 2024`，rustc/cargo 1.100.0） | **通过**，冷编 26 s | `cargo check` exit 0；解析出 `teloxide 0.17.0`、`teloxide-core 0.13.0`、`axum 0.8.9`、`sqlx 0.8.6`、`tokio 1.54.1`、`reqwest 0.12.28`、`thiserror 2.0.21`、`anyhow 1.0.105`、`chrono 0.4.46`、`serde 1.0.230`、`tracing 0.1.44` |
| E2 | teloxide 的 webhook 与我们的监看面板**共用 axum** | **通过**：teloxide 0.17 对 axum 的依赖是 `version = "0.8.0", optional`，与面板统一解析到 0.8.9，无重复版本 | 注册表 `teloxide-0.17.0/Cargo.toml` 的 `[dependencies.axum]`；`Cargo.lock` 中仅一个 `axum 0.8.9` |
| E3 | `webhooks::axum_to_router(bot, Options)` 返回值与面板 Router 合并 | **通过**：返回 `(impl UpdateListener, impl Future<Output=()>, axum::Router)`，`wh_router.merge(panel)` 编译成功；`Options::secret_token` 可设置（用于校验 `X-Telegram-Bot-Api-Secret-Token`） | 探针 `src/main.rs` 编译 exit 0；签名见 `teloxide-0.17.0/src/update_listeners/webhooks/axum.rs:110` |
| E4 | 是否需要直接依赖 `url` | **需要**：teloxide 未 re-export `url::Url`，但 `webhooks::Options::new` 需要它 → 依赖表补 `url = "2"`（解析 2.5.9） | 探针首次编译报 `E0433: cannot find module or crate 'url'`，补齐后通过 |
| E5 | SQLite 事件日志（D10）能否落地 | **通过**：`PRAGMA journal_mode=wal` 生效（回读仍为 `wal`）、`busy_timeout=5000`、`seq INTEGER PRIMARY KEY AUTOINCREMENT` 单调、事务内批量追加 + 按 `(game_id, seq)` 索引查询正常 | 探针输出 `journal_mode=wal busy_timeout=5000` → `seq=1 GameStarted` / `seq=2 RoleAssigned` / `total_events=2` / `PROBE_OK` |
| E6 | 网络可达性 | `https://api.telegram.org/bot123:abc/getMe` 返回 `{"ok":false,"error_code":401}`（缺 token，链路通）；`crates.io` 需 `http(s)_proxy=127.0.0.1:17890` | curl / cargo fetch |

结论：计划中的技术栈可直接进 M0，无需替换组件；唯一新增依赖是 `url`。
探针工程**不纳入仓库**，`cargo check` 与 `cargo run` 的输出已作为上面 E1–E5 的证据记录在案。
