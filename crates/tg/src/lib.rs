//! Telegram 适配：teloxide 调用、禁言/解禁、按钮与回调、消息渲染
//!
//! 当前包含两个同步层，便于在没有网络的情况下测通全部流程：
//! - [`port`]：`BotPort` 抽象（发文本 / 私聊 / 逐人禁言 / 删消息）；
//! - [`table`]：把 `werewolf_core::GameState` 的事件与发言权矩阵落到群里。
//!
//! teloxide 的具体实现与长轮询入口在后续里程碑补齐（`docs/PLAN.md` M3）。

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod commands;
pub mod deeplink;
pub mod port;
pub mod table;
pub mod telegram;
pub mod vote_poll;

pub use commands::{AdminPlayerPolicy, Command, CommandOutcome};
pub use deeplink::{GameId, StartCommand, join_link, parse_start};
pub use port::{
    BotPort, ChatId, GroupMessageKind, MemberVoice, MessageId, MuteLedger, NoopPort, NullLedger,
    PollId, RestoreMode, UnmuteScope, UserId, VoicePermissions, VoiceSnapshot,
};
pub use table::{
    CALLBACK_PREFIX, HandleMessage, Table, TableEffect, TableRestore, TableShadow, VoteMode,
    parse_vote_callback,
};
pub use telegram::TeloxidePort;
pub use vote_poll::{PollPlan, PollVotes};
