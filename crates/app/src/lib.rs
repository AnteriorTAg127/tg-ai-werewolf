//! 装配层：配置、启动、调度、优雅关闭
//!
//! 当前包含：配置加载与校验（`config`）、房间 actor（`room`）。启动与调度见 `main.rs`（M2 收尾）。

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod ai;
pub mod config;
pub mod ledger;
pub mod room;

pub use ai::AiRunner;
pub use config::{Config, ConfigError};
pub use ledger::SqliteLedger;
pub use room::{RestoreData, Room, RoomCmd, RoomHandle, RoomReply, Timings, spawn_room};

pub use werewolf_tg::AdminPlayerPolicy;
