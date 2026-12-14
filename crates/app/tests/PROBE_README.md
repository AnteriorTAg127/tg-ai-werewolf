# 行为验证探针（`probe_*`）总览

本目录下的 `probe_*.rs` 是「用真实用户操作序列驱动 `Room`」的行为探针，
不是单元测试：它们不摸引擎内部状态，只发命令 + `tick_if_due()`，
断言的是**正确的产品行为**（不为了跑绿而弱化）。

公共脚手架：`crates/app/tests/probe_common/mod.rs`。

| 文件 | 覆盖场景 |
| --- | --- |
| `probe_lifecycle.rs` | 完整生命周期：连续三局（不重启不退群）、座位不丢、`/status` 仍报座 |
| `probe_departures.rs` | 局中退群 / 局中入座 / 局中踢人 / 踢发言者 / 踢 AI / 终局后 /leave 与 /join / 全员退群 |
| `probe_headcount.rs` | 1 人开局、空大厅开局、满员、超员、`/join 7`、只剩 1 个存活者、全退群后开局 |
| `probe_timers.rs` | `/pause` `/resume` `/extend` 在 Lobby/Night/Voting/Finished 的行为、暂停中延长、非管理员、零命令心跳 |
| `probe_voting.rs` | 平票进 PK、PK 再平票、弃票、自票、死者投票、关票后过期投票 |
| `probe_restore.rs` | 快照 → `restore_from_store` → 继续跑；空大厅不恢复；终局不恢复 |
| `probe_garbage.rs` | 空串/超长/纯数字/乱码 `/xxx`、`/leave 1`、非管理员执行管理员命令、`/extend` 非法参数 |
| `probe_ai_only.rs` | 纯 AI 满座 / 1 真人 + 5 AI 全靠心跳打完 |

## 已知失败项（真实 bug，保留为红）

1. **`leave_refusal_advice_must_match_actual_behavior`**
   局中 `/leave` 拒绝文案是「开局后不能离座；要退出请直接退群（按弃权处理）」，
   但 `RoomCmd` 没有 `left_chat_member` 入口 → 真退群后座位与身份都还在、
   对局会一直等这个人（夜里等行动、白天等发言、投票等弃票），
   是本轮事故「永久锁座」的同一族卡死。**这是「退群处理」任务的规格。**

2. **`extend_with_invalid_argument_must_not_silently_apply_default`**
   `Command::Extend(Option<u64>)` 把 `/extend 99999999999999999999`、`/extend -5`、
   `/extend abc`、`/extend `（空参数）全部解析成 `Extend(None)`，
   房间层再按默认 60 秒执行 —— 管理员以为命令发错了，实际**延长了 60 秒**。

## 说明

- 恢复中途快照时 `Room::restored` 会用 `Instant::now()` 重新计时，
  `Snapshot.deadline_at` 属于死数据（恢复后倒计时不是「剩余」而是「整个窗口」）。
  当前不是阻塞性 bug，但值得在持久化任务里对齐。
- 夜间按夜段推进（守卫→狼→预言家→女巫解药→女巫毒药→天亮），
  每个夜段各吃一次窗口超时，所以「一次 `tick_if_due` 出不了 Night」是正常行为。
