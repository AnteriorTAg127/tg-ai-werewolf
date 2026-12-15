//! 纯狼人杀引擎。
//!
//! 设计约束（见 `docs/PLAN.md` D7）：
//! - **无 I/O、无 async、无全局状态**：所有输入是显式参数，所有输出是值。
//! - **可回放**：随机性一律来自注入的 `seed`，同 seed + 同日 + 同标签 ⇒ 同结果。
//! - **私密信息**：只能经后续里程碑的 `view::Perspective` 渲染，引擎本身不带「谁知道什么」的隐式状态。
//!
//! 规则裁定见 `docs/RULES.md`，验收用例见 `docs/TESTVECTORS.md`（§1–§5 已由
//! `crates/core/tests/vectors.rs` 覆盖；JSONL 回放见 `crates/core/tests/replay.rs`）。
//!
//! 私密信息隔离：见 [`view::Perspective`]——字段全私有，伪造视角在编译期即失败。

#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(rust_2018_idioms)]

pub mod board;
pub mod phase;
pub mod rng;
pub mod role;
pub mod settle;
pub mod state;
pub mod view;
pub mod voice;
pub mod vote;
pub mod win;
pub mod wolf;

pub use board::{Board, BoardError, WinCondition, builtin, by_id, validate};
pub use phase::Phase;
pub use role::{Faction, Role, Seat};
pub use settle::{
    Death, DeathCause, NightRules, SameGuardAndSave, can_hunter_shoot, guard_allows, primary_cause,
    resolve_night,
};
pub use state::{
    Action, BadgeMode, BadgeResume, DeadlineKind, GameError, GameResult, GameRules, GameState,
    MAX_SEATS, NightBuffer, NightStage, PkTie, Player, ReplayError, SheriffOrder, SideRules,
    VoteKind, VoteSpec,
};
pub use view::{GameEvent, Perspective, Visibility};
pub use voice::{ChatPort, MessageVerdict, RecordingPort, VoiceEngine};
pub use vote::{
    DEFAULT_SHERIFF_WEIGHT, Outcome, VOTE_UNIT, Vote, classify, decide, resolve_pk, weighted_tally,
};
pub use win::{AliveComposition, check_win};
pub use wolf::{WolfDecision, WolfTieBreak, tally_wolf_votes};
