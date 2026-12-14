//! 禁言台账的 SQLite 实现（`werewolf_tg::MuteLedger`）。
//!
//! 语义是「存了哪个人」：
//!
//! 1. 任何一次下发禁言（入座、阶段进入发言态之外的座位）→ 先 `arm`；
//! 2. 解禁调用发出 → `clear`；
//! 3. 进程崩溃/断电 → 表里剩下的就是「可能还被禁言的人」；
//! 4. 重启时先按台账逐人解禁并 `clear`，再按当前阶段重新施加（reconcile）。
//!
//! 台账操作失败只记日志，不影响主持流程。

use std::sync::Arc;

use werewolf_store::Store;
use werewolf_tg::{ChatId, MessageId, MuteLedger, UserId};

/// 落在 `werewolf_store::Store`（SQLite `mutes` 表）上的台账。
pub struct SqliteLedger {
    store: Arc<Store>,
}

impl SqliteLedger {
    /// 包一个已打开的存储句柄。
    #[must_use]
    pub fn new(store: Arc<Store>) -> Self {
        SqliteLedger { store }
    }
}

impl MuteLedger for SqliteLedger {
    fn arm(&self, chat: ChatId, user: UserId, message: Option<MessageId>) {
        if let Err(err) = self.store.mute_upsert(chat, user, message) {
            tracing::warn!(%err, chat, user, "禁言台账写入失败（不影响本次禁言）");
        }
    }

    fn clear(&self, chat: ChatId, user: UserId) {
        if let Err(err) = self.store.mute_clear(chat, user) {
            tracing::warn!(%err, chat, user, "禁言台账销账失败");
        }
    }

    fn pending(&self, chat: ChatId) -> Vec<UserId> {
        self.store.mutes_for_chat(chat).unwrap_or_else(|err| {
            tracing::warn!(%err, chat, "读取禁言台账失败");
            Vec::new()
        })
    }

    fn all_pending(&self) -> Vec<(ChatId, UserId)> {
        self.store.all_mutes().unwrap_or_else(|err| {
            tracing::warn!(%err, "读取全量禁言台账失败");
            Vec::new()
        })
    }
}
