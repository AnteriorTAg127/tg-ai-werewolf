# 规则测试向量（TESTVECTORS）

给 `crates/core` 的黄金用例：**输入 → 期望输出**。这些不是实现，是验收标准——M1 的测试直接照抄本文件的表；实现与本文件冲突时，以本文件（经审批后）为准。

语义来源：上游 B `backend/app/engine/game.py:152 resolve_night_deaths` / `:167 tally_wolf_votes` / `:183 sheriff_weighted_counts` / `board.py:96 validate_board` 的**裁定**（重写实现，不复制代码）。规则条文见 [`RULES.md`](RULES.md)。

座位用 1–12 的整数；`—` 表示未行动/未使用。

---

## 1. 夜间结算 `resolve_night(knife, guard, save, poison)`

| # | 刀 knife | 守 guard | 救 save | 毒 poison | 期望死亡 | 死因 | 规则 |
|---|---|---|---|---|---|---|---|
| N1 | 3 | — | 否 | — | 3 | 刀 | R2 之外的最简刀杀 |
| N2 | 3 | — | 是 | — | （无） | — | 解药挡刀 |
| N3 | 3 | 3 | 否 | — | （无） | — | 守卫挡刀 |
| N4 | 3 | 3 | 是 | — | **3** | 刀 | **R1 同守同救仍死** |
| N5 | 3 | 5 | 否 | — | 3 | 刀 | 守错人无效 |
| N6 | 3 | — | 否 | 3 | 3 | 刀 | **R3 刀毒同人只死一次，死因记刀** |
| N7 | 3 | — | 否 | 4 | 3, 4 | 刀, 毒 | 双死，顺序刀在前 |
| N8 | — | — | 否 | 4 | 4 | 毒 | 空刀不产生刀死（狼队弃权） |
| N9 | — | — | — | — | （无） | — | 全员未行动 |
| N10 | 3 | 3 | 是 | 3 | 3 | 刀 | 同守同救 + 刀毒同人 → 单死 |
| N11 | 3 | 3 | 是 | 4 | 3, 4 | 刀, 毒 | 组合场景 |
| N12 | 3 | 5 | 是 | — | （无） | — | 守别人但女巫救到 → 活 |
| N13 | 3 | — | 否 | 3（毒药被女巫自身限制禁用时） | 3 | 刀 | 毒药不可用时按无毒品处理 |

派生断言：

- `can_hunter_shoot`：死因为 `Knife` → 可开枪；`Poison` → 不可（R4）；`Exile` → 可（R5）。N6 属 `Knife` → **可开枪**（待 B10 确认）。
- 遗言：死因为 `Poison` → 无遗言；`Knife` → 有（受 `last_words.first_night_death` 约束）。
- 警徽：任何死因触发 `sheriff.badge_on_death` 处理。

---

## 2. 投票计票 `weighted_tally(votes, sheriff, weight)`

| # | 票型（座位→目标） | 警长 | 权重 | 期望 | 说明 |
|---|---|---|---|---|---|
| V1 | 1→2, 2→3, 3→2 | — | 1.5 | {2:2, 3:1} → 出局 2 | 普通多数 |
| V2 | 1→2, 2→3, 3→2 | 2 | 1.5 | {2:2, 3:1.5} → 出局 2 | 警长加权仍不翻盘 |
| V3 | 1→2, 2→3, 3→3 | 2 | 1.5 | {2:1, 3:2.5} → 出局 3 | 加权翻盘 |
| V4 | 1→2, 2→3, 3→0（弃） | — | 1.5 | {2:1, 3:1} → PK | `target=0` 不计（R18/§A17） |
| V5 | 全员弃票 | — | 1.5 | {} → 本日无人出局 | R18 |
| V6 | 1→2, 2→2, 3→3, 4→3 | 1 | 1.5 | {2:2.5, 3:2} → 出局 2 | 平票被警长票打破 |
| V7 | 1→2, 2→3, 3→2, 4→3 | — | 1.5 | {2:2, 3:2} → PK 轮（候选 2,3） | 平票进 PK |
| V8 | PK 轮 1→2, 2→3 | — | 1.5 | {2:1,3:1} → `no_exile` | R12 PK 再平票 |
| V9 | PK 轮 1→2, 2→3, 3→2 | — | 1.5 | {2:2,3:1} → 出局 2 | PK 决胜 |
| V10 | 1→2（1 已出局，非法票） | — | 1.5 | 拒绝该票 + 私聊提示 | 只有存活者可投 |

---

## 3. 狼队刀口 `tally_wolf_votes(votes, seed, day)`

| # | 狼队票型 | 期望 |
|---|---|---|
| W1 | 1→5, 2→5 | 刀口 5，非随机裁定 |
| W2 | 1→5, 2→6 | `tie_break=earliest` → 5；`random` → 由 `seed:day:wolf` 派生，同 seed 同日可复现 |
| W3 | 1→5, 2→5, 3→6 | 刀口 5 |
| W4 | 无票（全员超时） | 空刀（不报错；见 N8） |
| W5 | 1→5, 2→5, 3→5（指向已死 5） | 拒绝该票，按剩余票计 |

---

## 4. 板子校验 `validate_board(roles, win_condition)`

| # | 配比 | 胜负 | 期望 |
|---|---|---|---|
| B1 | 2 狼 2 民 预女（6） | 屠城 | OK（`six`） |
| B2 | 3 狼 3 民 预女猎（9） | 屠边 | OK（`nine`） |
| B3 | 4 狼 4 民 预女猎白（12） | 屠边 | OK（`twelve`，白痴计神职） |
| B4 | 4 狼 4 民 预女猎守（12） | 屠边 | OK（`twelve_guard`） |
| B5 | 4 人 | 屠边 | 拒：人数 < 5 |
| B6 | 13 人 | 屠边 | 拒：人数 > 12 |
| B7 | 全员狼 | 屠边 | 拒：狼不得占满 |
| B8 | 2 预言家 | 屠边 | 拒：神职各 ≤1 |
| B9 | 5 狼 3 民（8 人，无任何神职） | 屠边 | 拒：神职侧为空 |
| B10 | 3 狼 0 民 预女猎（6 人） | 屠边 | 拒：村民侧为空 |
| B11 | 3 狼 3 民 预女猎（9 人） | 屠城 | OK（屠城不限神民比例） |
| B12 | 1 狼 2 民 预女（5 人） | 屠边 | OK（下界合法） |

---

## 5. 胜负判定

| # | 局面 | 期望 |
|---|---|---|
| F1 | 神职全灭（民与狼仍在） | 狼胜（屠边） |
| F2 | 平民全灭（神与狼仍在） | 狼胜（屠边） |
| F3 | 狼全灭且平民也全灭（同日结算） | **好人胜**（R20 狼全灭优先） |
| F4 | 所有非狼玩家死亡 | 狼胜（屠城） |
| F5 | 剩余 1 狼 1 民 1 神 | 继续（未满足屠边） |
| F6 | 达到 `max_days` | 平局（R19） |
| F7 | 猎人死后开枪带走最后一只狼 | 好人胜（判定在开枪后执行） |

---

## 6. 发言权矩阵（禁言状态快照）

> 可执行版本：`crates/core/tests/voice_matrix.rs`（7 例，断言 `ChatPort` 调用序列、幂等与「未入座玩家零调用」）。

以 `unmute_scope=text_only`、`admin_player_policy=reject` 为例，`allowed=仅 SEND_MESSAGES`，`denied=其余全禁`：

| 阶段 | 入座玩家 | 当前发言者 | 未入座群友 |
|---|---|---|---|
| Lobby | 入座即 denied（`/join` 当场禁言；未入座群友不触碰） | — | 不受影响 |
| Night | denied | — | 不受影响 |
| Dawn | denied | — | 不受影响 |
| LastWords | denied | allowed（限时/限条） | 不受影响 |
| Speaking | denied | allowed（限时/限条） | 不受影响 |
| Voting | denied | — | 不受影响 |
| Finished | denied（保持禁言；放行只能由管理员 `/unlock-all` 触发） | — | 不受影响 |

断言：**任何阶段都不得调用 `setChatPermissions`**；未入座玩家的权限不得被修改；
「默认禁言」贯穿全场（含 Lobby 与 Finished）——这是 Telegram 版的核心约定。

---

## 7. 崩溃恢复

> P1 可执行部分：`crates/core/tests/fullgame.rs::replay_reproduces_state_exactly`。P2/P3 待 M3 持久化层接入后补。

| # | 场景 | 期望 |
|---|---|---|
| P1 | 在 Speaking 阶段 `kill -9`，重启 | 重放事件得到同一阶段；重新应用发言权矩阵；当前发言者计时重置为其 `duration_sec` |
| P2 | 进程重启后群里权限与内存不一致（有人手动解禁了玩家） | 启动自检发现偏差 → 按矩阵重放纠正，写审计日志 |
| P3 | 同一 `game_id` 重复启动 | 幂等：只接管，不新建 |

---

## 8. JSONL 回放夹具（`crates/core/tests/fixtures/*.jsonl`）

`§1–§5` 的同一批规则点还有一份**数据驱动**副本：每行一个 JSON 用例，测试用
`crates/core/tests/replay.rs` 读取并断言。好处是新增用例只改 JSON、不碰 Rust 代码，
且引擎输出与人写的期望值逐字段比对（`serde_json::Value` 相等）。

格式约定：

- 每行一个对象，空行与 `//` 开头的行忽略；必须有 `id`（与本文 §1–§5 的编号一致，`N4b` 这类后缀表示变体）。
- `kind` 决定走哪条断言通道：`night` / `night_alive_rule` / `vote` / `classify` / `wolf` / `board` / `win` / `visibility`。
- 座位号直接写整数；`null` 表示「无目标 / 弃票 / 空刀」。票型写成 `[[投票人, 目标|null], ...]`。
- 期望值：
  - night：`{"deaths":[{"seat":3,"cause":"knife"}]}`（顺序即结算顺序，刀在前）
  - vote：`{"outcome":"exiled|pk|no_exile", "seat":2}` 或 `"seats":[2,3]`；带 `input.pk_rounds_left` 时先按 PK 轮次兜底
  - wolf：`{"target":5,"tie_broken":false}`、`{"target":null}`（空刀）或 `{"target_any":[5,6]}`（随机策略只校验集合）
  - board：`{"ok":true}` 或 `{"ok":false,"error":"size|wolves|duplicate_god|no_gods|no_villagers"}`
  - win：`{"winner":"wolf"|"good"|null}`
  - visibility：`{"visible":true|false}`

夹具清单（6 个文件 / 55 条）：

| 文件 | 条数 | 覆盖 |
|---|---|---|
| `night.jsonl` | 14 | N1–N13 + N4b（同守同救配置为 `alive`） |
| `vote.jsonl` | 10 | V1–V10（V10 走 `classify`：已出局者投票被拒） |
| `wolf.jsonl` | 5 | W1–W4 + W2r（random 策略的集合断言） |
| `board.jsonl` | 12 | B1–B12 |
| `win.jsonl` | 7 | F1–F7 的 `check_win` 部分（F6 的天数平局属状态机，随 M2 落地） |
| `visibility.jsonl` | 7 | `Perspective::can_see` 的私密信息矩阵 |

> 整局级回放（`fixtures/*.jsonl` 的事件流 → 终局快照，`PLAN.md` §15.2）在状态机
> （`GameState`）落地后追加，届时沿用同一格式，`kind` 增加 `event`。


## 9. 警长（v1，对应 `crates/core/tests/sheriff.rs`）

| 编号 | 场景 | 断言 |
|---|---|---|
| S1 | 第 1 天首次发言前自动进入 `SheriffRun` | `phase == SheriffRun`、`sheriff()==None` |
| S2 | 2/5 上警 → 竞选发言按座位序 → 候选人不能投票、非候选人只能投候选人 | `speaker` 2→5；`Vote` 非法目标返回 `InvalidTarget` |
| S3 | 警长 1.5 票翻转放逐结果 | 3 号 3000 + 警长 1500 = 4500 > 5 号 3000，事件含「3 号被放逐」 |
| S4 | 狼刀警长 → `Badge` → `/badge` 移交 | `pending_badge==Some(警长)`，移交后 `sheriff()` 变为继任者 |
| S5 | `badge_on_death=destroy` | 警长死亡后不进入 `Badge`，`sheriff()==None` |
| S6 | `sheriff.order=left`（警长 5，存活 1–6） | 白天发言顺序 = 6,1,2,3,4,5；见 `crates/core/tests/badge_auto.rs` |
| S7 | `sheriff.order=right`（警长 5，存活 1–6） | 白天发言顺序 = 4,3,2,1,6,5 |
| S8 | `sheriff.badge_auto=true`，警长自爆 | 不进入 `Badge`，警徽自动移交给下一位存活座位后直接入夜 |
| S9 | `badge_on_death=destroy` 回归 | 撕毁后仍能正常进入下一流程（不卡在发言） |
| S6 | 无人上警 | 竞选直接结束，`sheriff()==None`，进入 `Speaking` |
