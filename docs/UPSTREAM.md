# 借鉴映射（UPSTREAM）

本文逐条记录 `tg-ai-werewolf` 从两个上游 MIT 项目借鉴了**什么**、落在**哪里**、以及**做了什么改动**。
用于开源合规审计：任何人可据此核对「借鉴点」与「未复制代码」的边界。

- 上游 A：[libin99527/astrbot_plugin_werewolf](https://github.com/libin99527/astrbot_plugin_werewolf)，Copyright (c) 2025 Bin Li，MIT，审阅快照 `5da41b4`（2026-01-05）
- 上游 B：[guyu0327/ai-werewolf](https://github.com/guyu0327/ai-werewolf)，Copyright (c) 2026 guyu0327，MIT，审阅快照 `4836ca1`（2026-10-20）

> 原则：**只借鉴设计，不复制代码**。表格中的「上游锚点」是审阅位置（`文件:行`），不是本项目的代码来源。
> 若日后确需移植片段，必须在文件头标注 `// Ported from <repo> @ <commit>, MIT`，并把上游 LICENSE 全文放入 `LICENSES/`。

---

## 1. 上游 A（AstrBot 插件）

| # | 上游锚点 | 借鉴内容 | 本项目落点 | 差异 |
|---|---|---|---|---|
| A-1 | `_conf_schema.json`（全文） | 配置项语义与默认值：9 人 / 3 狼 / 1 预 / 1 女巫 / 1 猎 / 3 民，各阶段 `timeout_*`，`enable_ai_review`、`ai_review_prompt` 占位符思路 | `docs/PLAN.md` §9 配置表（A4–A14、A21–A23、A40），`docs/config.example.toml` | 删除 `ban_duration_days`（30 天禁言不再需要）；新增 Telegram 专属项（含 `perm.admin_player_policy`、`vote.mode`、`monitor.*`） |
| A-2 | `models/enums.py` | 角色/阵营/阶段枚举划分 | `crates/core/src/role.rs`、`phase.rs` | 改为 Rust `enum` + 编译期穷尽匹配；阶段拆更细（含警长、自爆子阶段） |
| A-3 | `models/room.py:18-19`（`pk_players` / `is_pk_vote`） | 平票 PK 的建模方式：PK 候选人集合 + 「当前是 PK 轮」标志 | `crates/core/src/vote.rs::PkRound` | 改为状态机显式字段（`VoteRound::Regular / Pk`），PK 结果作为事件而非可变字段 |
| A-4 | `models/room.py:97`（`banned_player_ids`） | 「被禁言玩家集合」的概念 | `crates/tg/src/perm.rs` | **不持久化集合**：禁言矩阵由「阶段 + 玩家状态」推导（§6），崩溃后重放即自愈 |
| A-5 | `services/ban_service.py:19-20`（`set_group_ban(duration=86400*ban_duration_days)`） | 原始「禁言到局终」的实现方式 | `crates/tg/src/perm.rs::restrict_player / release_player` | **弃用时长式封禁**：改 `restrictChatMember` 逐人限制，`until_date=None`，局终按快照/群默认权限还原（D2） |
| A-6 | `phases/phase_manager.py:31`、`phases/day_speaking.py:42`（「开启/确保全群禁言」） | 「阶段开始即静场」的秩序思路 | `crates/tg/src/perm.rs::apply_phase_matrix` | **只锁入座玩家**，绝不调用 `setChatPermissions`，普通群友不受影响（D1，用户明确要求） |
| A-7 | `phases/day_vote.py:73-102`（`enter_pk_vote`） | 平票后进入 PK、仅 PK 者入选项、PK 投票独立计时 | `crates/core/src/vote.rs` + `crates/app/src/poll.rs` | 投票介质换为原生 Poll（存活 ≤10）/ 内联按钮（>10），事件统一为 `VoteCast`（D5） |
| A-8 | `roles/hunter.py` | 猎人「被毒不可开枪、被刀/被放逐可开枪」判定 | `crates/core/src/settle.rs::can_hunter_shoot` | 死亡原因改为 `DeathCause` 枚举（`Knife/Exile/Poison/…`），判定集中在一处 |
| A-9 | `services/ai/actions/*`（`speech.py` / `vote.py` / `seer.py` / `hunter.py`） | 「按角色 + 按动作」拆分 AI 决策模块 | `crates/ai/src/decide.rs::ActionKind` 分派表 | 统一为 11 类结构化决策 + JSON 契约 + 回退启发式（D8） |
| A-10 | `main.py`、`handlers/*` | 命令面分层（房主/玩家/查询） | `crates/tg/src/cmd/*` | 由「文本命令为主」改为「按钮为主、命令兜底」（D13） |
| A-11 | `draw/*`（角色卡图片渲染、字体资源） | 角色卡视觉呈现思路 | — | **不采纳**：文本 + emoji + 按钮即可，避免 2 MB 字体与图片渲染依赖 |

---

## 2. 上游 B（ai-werewolf）

| # | 上游锚点 | 借鉴内容 | 本项目落点 | 差异 |
|---|---|---|---|---|
| B-1 | `backend/app/engine/board.py:8`（`BUILTIN_BOARDS`） | 四套板子配比：6 人 2狼2民预女；9 人 3狼3民预女猎；12 人 4狼4民预女猎白；12 人守卫局 | `crates/core/src/board.rs::BUILTIN` | 配比逐项对齐；另加「自定义配比」（用户选） |
| B-2 | `board.py:96`（`validate_board`） | 校验规则：5–12 人、狼≥1 且不占满、神职各≤1、屠边局神民两侧非空（白痴算神） | `crates/core/src/board.rs::validate` | 错误类型化（`BoardError` 枚举），文案与上游语义对齐 |
| B-3 | `game.py:10`（`emit(... visibility=)`）、`:43 visible_to`、`:59 view_events` | 事件携带可见性、按座位过滤视图 | `crates/core/src/event.rs` + `Perspective`（D7） | 可见性升为**类型级**隔离：私密事件只能构造 `Perspective::Seat(n)`，公开渲染器在编译期拿不到狼队内容 |
| B-4 | `game.py:152`（`resolve_night_deaths`） | 结算顺序与裁定：守护只防刀不防毒；救或守任一挡刀；**同守同救仍死**；刀毒同人只死一次 | `crates/core/src/settle.rs::resolve_night`（→ `docs/RULES.md` §4） | 保持同一裁定，扩展为可配（`guard.same_guard_and_save`、`witch.self_save_*`） |
| B-5 | `game.py:167`（`tally_wolf_votes`） | 狼队票型平票时用 `seed:day:wolf` 派生确定性随机裁定 | `crates/core/src/wolf.rs::tally` | 同为「种子 + 日 + 角色」派生，保证回放可重现；平票策略可配（`wolf.tie_break`） |
| B-6 | `game.py:183`（`sheriff_weighted_counts`） | 警长 1.5 票加权、`target=0` 视为弃票不计 | `crates/core/src/vote.rs::weighted_tally` | 权重可配（`sheriff.vote_weight`），弃票语义保留 |
| B-7 | `game.py:194`（`public_state`） | 身份可见性：本人 / 狼队互认 / 白痴翻牌后 / 局终公开；局中死者不翻牌；god view 全开 | `crates/core/src/view.rs` + `crates/monitor` | 拆为 `View::Player(seat)` / `View::God`，面板直接用 `God` |
| B-8 | `llm/prompts.py:16`（`render_event`）、`:181`（`render_history`，丢流程噪声、保票型） | 事件渲染为玩家可读文本；历史压缩策略 | `crates/ai/src/prompt/history.rs` | 压缩规则配置化（保留票型/查验/死亡/警徽事件，丢弃主持垫话与夜间私聊过程） |
| B-9 | `llm/prompts.py:332`（`private_ledger`）、`:376`（`grounding_facts`）、`:248`（`system_prompt`） | 事实锚定的三段式：私密台账（只来自引擎）+ 公开可核事实 + 人设 | `crates/ai/src/prompt/{ledger,ground,persona}.rs` | 台账由引擎 `Perspective` 生成，**模型无法写入**；输出座位号强制校验在存活集合内 |
| B-10 | `llm/prompts.py:147`（`summary_messages`） | 复盘输入的组织方式 | `crates/ai/src/review.rs` | 追加胜负手/关键误判两类输出，私聊各玩家（可关） |
| B-11 | `llm/client.py:70`（`extract_json`）、`:185`（`decide`）、`:16`（`LlmError/LlmFatalError`） | JSON 抽取与解析容错；致命/可重试错误分层 | `crates/ai/src/client.rs` | `serde` 严格解析 + 重试 1 次 + 启发式回退 + 单局 token 预算（D8、A50） |
| B-12 | `backend/app/events.py`（`GameHub`）、`routes/stream.py:44`（`/stream`）、`:20`（`_passes_view`） | SSE 事件总线、按视图过滤、断线续传思路 | `crates/monitor/src/sse.rs` | 用 `axum` + `Last-Event-ID` + `seq` 持久化；过滤改为 SQL/类型层而非运行期字典比对 |
| B-13 | `engine/store.py`（JSON 存档） | 对局持久化与原子写 | `crates/store`（SQLite） | 改为事件溯源 + 全量状态快照，支持 kill -9 续局（D10） |

---

## 3. 明确不采纳的上游做法

| 来源 | 做法 | 不采纳原因 |
|---|---|---|
| A（QQ/AstrBot） | `set_group_ban` + 30 天封禁时长 | 群里禁言与「禁言到期」语义都不对；改用逐人权限限制 |
| A | 全群禁言（`确保全群禁言`） | 会误伤未参与的普通群友（用户明确否决） |
| A | 要求 Bot 为群主、改群昵称、设管理员 | Telegram 只需管理员 + `can_restrict_members` |
| A | 图片角色卡 + 2 MB 字体 | 文本 + 按钮信息量足够，减少依赖与首包体积 |
| B | Electron 桌面壳 + 前端 npm 工程 | 改为纯 Rust 后端 + 内嵌单页（`include_str!`） |
| B | 讯飞语音识别（`voice/iat.py`） | 一期不做语音，留二期接口位 |

---

## 4. 审计方法（可复现）

```bash
git clone --depth 1 https://github.com/libin99527/astrbot_plugin_werewolf /tmp/up-a
git clone --depth 1 https://github.com/guyu0327/ai-werewolf /tmp/up-b
# 核对本文每个「上游锚点」的行号与语义
# 在本仓库执行以下命令，应当查不到上游代码片段（无 Python 源码、无上游字符串常量）
grep -rn "astrbot\|from ..models import\|import asyncio" --include=*.rs . || echo "no upstream code found"
```

## 7. 流程对照（借鉴落点）

| ASTR 插件（上游） | 本项目（Rust） | 实现位置 |
|---|---|---|
| 夜晚按 守卫→狼人→预言家→女巫（解药/毒药）逐段收动作 | 同序严格分段，错段拒绝（`WrongNightStage`） | `crates/core/src/state.rs` `NightStage` / `advance_night_stage` |
| 天亮公布死讯、首夜死者遗言 | `Dawn` → `LastWords`（首夜死亡可留遗言） | `state.rs` `enter_dawn` / `enter_last_words` |
| 白天按座位顺序发言（警长决定起手） | `Speaking` + `SheriffOrder`（left/right/random） | `state.rs` `enter_first_speaking` |
| 投票→放逐→遗言→下一夜；平票 PK | `Voting`/`PkVoting` → `LastWords` → `begin_night` | `state.rs` `close_voting` |
| 猎人被刀/被票可开枪；被毒不可开枪 | `pending_hunter` + `hunter.poison_shoot` | `state.rs` / `settle.rs` |
| 警长竞选、警徽移交/撕毁 | `SheriffRun`/`SheriffSpeech`/`SheriffVoting` + `badge_auto` | `state.rs` |
| QQ 群禁言实现「只有发言人能说话」 | Telegram `restrictChatMember` 按阶段解禁/收回 + 越权撤回 | `crates/tg/src/table.rs` `refresh_voice` |
| 后台面板看局 | 只读 HTTP 面板（Bearer）+ 回放 + 统计 | `crates/monitor` |
