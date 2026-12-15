//! teloxide 的真实 [`BotPort`] 实现：把同步的主持层调用桥接到 tokio 运行时。
//!
//! 线程模型（`docs/PLAN.md` M2/M6）：
//!
//! - tokio 运行时负责长轮询、HTTP 与定时器；
//! - 每局游戏跑在**独立的阻塞线程**上（std::thread），持有 `Table<TeloxidePort>`；
//! - 主持层是同步的，这里用 [`tokio::runtime::Handle::block_on`] 把一次调用同步化。
//!
//! # Panics
//! 不要在 tokio 的 async 任务里直接调用本类型的方法：`block_on` 不能嵌套在 runtime 内。
//! 本模块的用法始终是「async 任务把消息丢进 channel → 游戏线程阻塞处理」。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use teloxide_core::Bot;
use teloxide_core::payloads::{AnswerCallbackQuerySetters, SendMessageSetters, SendPollSetters};
use teloxide_core::prelude::Requester;
use teloxide_core::types::{
    CallbackQueryId, ChatId as TgChatId, ChatMemberKind, ChatPermissions, InlineKeyboardButton,
    InputPollOption, MessageId as TgMessageId, PollType, ReplyMarkup, UserId as TgUserId,
};

use tokio::runtime::Handle;

use crate::port::{BotPort, ChatId, MemberVoice, MessageId, PollId, UserId};

/// Poll id → 群 id 的登记表；`PollAnswer` 不带群，靠它把票路由回房间。
pub type PollRegistry = Arc<Mutex<HashMap<PollId, ChatId>>>;

/// 基于 teloxide 的 BotPort 实现。
pub struct TeloxidePort {
    bot: Bot,
    rt: Handle,
    polls: PollRegistry,
    /// 禁言台账（可为空实现：只读/单测场景）。
    ledger: Arc<dyn crate::port::MuteLedger>,
}

impl TeloxidePort {
    /// 用已构造的 [`Bot`]、运行时句柄和 Poll 登记表创建端口。
    #[must_use]
    pub fn new(bot: Bot, rt: Handle, polls: PollRegistry) -> Self {
        TeloxidePort {
            bot,
            rt,
            polls,
            ledger: Arc::new(crate::port::NullLedger),
        }
    }

    /// 挂上禁言台账：此后每次「禁言」先记账，成功解禁才销账。
    #[must_use]
    pub fn with_ledger(mut self, ledger: Arc<dyn crate::port::MuteLedger>) -> Self {
        self.ledger = ledger;
        self
    }

    /// 台账句柄（房间线程挪用它做启动纠偏）。
    #[must_use]
    pub fn ledger(&self) -> Arc<dyn crate::port::MuteLedger> {
        Arc::clone(&self.ledger)
    }

    /// 发言窗口内的权限：文字 + 表情贴纸/GIF + 图片/文件/语音 + 投票 + 链接预览。
    ///
    /// 之前只给 `SEND_MESSAGES`，玩家一发表情就吃
    /// “管理员已限制您发送贴纸”；用户真机反馈后放开（R5 的“仅文字”只针对
    /// **禁言态**，发言态本就该能发贴纸）。
    fn speaker_permissions() -> ChatPermissions {
        ChatPermissions::SEND_MESSAGES
            | ChatPermissions::SEND_POLLS
            | ChatPermissions::SEND_OTHER_MESSAGES
            | ChatPermissions::ADD_WEB_PAGE_PREVIEWS
            | ChatPermissions::SEND_AUDIOS
            | ChatPermissions::SEND_DOCUMENTS
            | ChatPermissions::SEND_PHOTOS
            | ChatPermissions::SEND_VIDEOS
            | ChatPermissions::SEND_VIDEO_NOTES
            | ChatPermissions::SEND_VOICE_NOTES
    }
}

impl BotPort for TeloxidePort {
    fn send_text(&mut self, chat: ChatId, text: &str) -> Option<MessageId> {
        let bot = self.bot.clone();
        let text = text.to_string();
        match self
            .rt
            .block_on(async move { bot.send_message(TgChatId(chat), text).await })
        {
            Ok(msg) => {
                // 能在这个群正常发消息，说明 Bot 自己没被禁言（与玩家台账无关）。
                Some(i64::from(msg.id.0))
            }
            Err(err) => {
                tracing::warn!(%err, chat, "发送群消息失败");
                None
            }
        }
    }

    fn send_private(&mut self, user: UserId, text: &str) -> bool {
        let bot = self.bot.clone();
        let text = text.to_string();
        match self
            .rt
            .block_on(async move { bot.send_message(TgChatId(user), text).await })
        {
            Ok(_) => true,
            Err(err) => {
                tracing::warn!(%err, user, "发送私聊失败（用户可能未 /start 或屏蔽 Bot）");
                false
            }
        }
    }

    fn restrict_text(&mut self, chat: ChatId, user: UserId, can_speak: bool) -> bool {
        let Ok(user_id) = u64::try_from(user) else {
            tracing::warn!(user, "用户 id 非法");
            return false;
        };
        if !can_speak {
            // 禁言：**先记账**，哪怕随后进程被杀，重启也能按台账补一次解禁。
            self.ledger.arm(chat, user, None);
        }
        let bot = self.bot.clone();
        let permissions = if can_speak {
            Self::speaker_permissions()
        } else {
            ChatPermissions::empty()
        };
        match self.rt.block_on(async move {
            bot.restrict_chat_member(TgChatId(chat), TgUserId(user_id), permissions)
                .await
        }) {
            Ok(_) => {
                // **只有平台确认了才销账**：解禁失败还销账 = 人还禁着、台账却空了，
                // 重启也不会再补，就成了永久禁言。
                if can_speak {
                    self.ledger.clear(chat, user);
                }
                true
            }
            Err(err) => {
                tracing::warn!(%err, chat, user, can_speak, "设置发言权限失败");
                if !can_speak {
                    // 禁言都没成功，就不必留待解禁记录（否则重启会多此一举地解禁一次）。
                    self.ledger.clear(chat, user);
                } else {
                    // 解禁失败：保留台账「已解除」的旧标记没有意义，
                    // 重新 arm 一次，交给重启兜底与下一次 enter 重试。
                    self.ledger.arm(chat, user, None);
                }
                false
            }
        }
    }

    fn delete_message(&mut self, chat: ChatId, message_id: MessageId) {
        let bot = self.bot.clone();
        let Ok(message_id) = i32::try_from(message_id) else {
            tracing::warn!(message_id, "message id 超出 i32");
            return;
        };
        if let Err(err) = self.rt.block_on(async move {
            bot.delete_message(TgChatId(chat), TgMessageId(message_id))
                .await
        }) {
            tracing::warn!(%err, chat, message_id, "删除消息失败");
        }
    }

    fn create_poll(&mut self, chat: ChatId, question: &str, options: &[String]) -> PollId {
        let bot = self.bot.clone();
        let question = question.to_string();
        let options: Vec<InputPollOption> = options
            .iter()
            .map(|text| InputPollOption {
                text: text.clone(),
                formatting: None,
            })
            .collect();
        let message = self.rt.block_on(async move {
            bot.send_poll(TgChatId(chat), question, options)
                .is_anonymous(false)
                .type_(PollType::Regular)
                .await
        });
        match message {
            Ok(message) => {
                let id = PollId::from(message.id.0);
                tracing::info!(chat, poll_id = %message.id.0, "投票已发起");
                self.polls.lock().expect("poll registry").insert(id, chat);
                id
            }
            Err(err) => {
                tracing::warn!(%err, chat, "发起投票失败");
                0
            }
        }
    }

    fn send_buttons(
        &mut self,
        chat: ChatId,
        text: &str,
        buttons: &[(String, String)],
    ) -> Option<MessageId> {
        let bot = self.bot.clone();
        let text = text.to_string();
        // 每行一个按钮：12 人局最多 12 行，手机端也无需横向滚动。
        let rows: Vec<Vec<InlineKeyboardButton>> = buttons
            .iter()
            .map(|(label, data)| vec![InlineKeyboardButton::callback(label.clone(), data.clone())])
            .collect();
        match self.rt.block_on(async move {
            bot.send_message(TgChatId(chat), text)
                .reply_markup(ReplyMarkup::inline_kb(rows))
                .await
        }) {
            Ok(message) => {
                let id = i64::from(message.id.0);
                tracing::info!(
                    chat,
                    message_id = id,
                    buttons = buttons.len(),
                    "按钮投票已发送"
                );
                Some(id)
            }
            Err(err) => {
                tracing::warn!(%err, chat, "发送按钮投票失败");
                None
            }
        }
    }

    fn answer_callback(&mut self, callback_id: &str, text: &str) {
        let bot = self.bot.clone();
        let id = CallbackQueryId(callback_id.to_string());
        let text = text.to_string();
        if let Err(err) = self
            .rt
            .block_on(async move { bot.answer_callback_query(id).text(text).await })
        {
            tracing::debug!(%err, "回应按钮回调失败");
        }
    }

    fn send_board(&mut self, chat: ChatId, text: &str) -> Option<MessageId> {
        let bot = self.bot.clone();
        let text = text.to_string();
        match self
            .rt
            .block_on(async move { bot.send_message(TgChatId(chat), text).await })
        {
            Ok(message) => Some(i64::from(message.id.0)),
            Err(err) => {
                tracing::warn!(%err, chat, "发送状态板失败");
                None
            }
        }
    }

    fn edit_text(&mut self, chat: ChatId, message_id: MessageId, text: &str) {
        let bot = self.bot.clone();
        let text = text.to_string();
        let Ok(message_id) = i32::try_from(message_id) else {
            tracing::warn!(message_id, "状态板 message id 超出 i32");
            return;
        };
        let edited = self.rt.block_on(async move {
            bot.edit_message_text(TgChatId(chat), TgMessageId(message_id), text)
                .await
        });
        if let Err(err) = edited {
            // 内容未变化时 Telegram 会返回 400，属正常抖动。
            tracing::debug!(%err, chat, "编辑状态板失败");
        }
    }

    fn stop_poll(&mut self, chat: ChatId, poll_id: PollId) {
        self.polls.lock().expect("poll registry").remove(&poll_id);
        let bot = self.bot.clone();
        let Ok(message_id) = i32::try_from(poll_id) else {
            tracing::warn!(poll_id, "poll id 超出 i32");
            return;
        };
        if let Err(err) = self
            .rt
            .block_on(async move { bot.stop_poll(TgChatId(chat), TgMessageId(message_id)).await })
        {
            tracing::warn!(%err, chat, poll_id, "关闭投票失败");
        }
    }

    /// 读真实禁言态：`owner/admin/member` 都算能发言；`restricted` 看 `can_send_messages`，
    /// `banned`（被 Telegram 判为禁言的一种形态）算不能发言。
    fn member_voice(&mut self, chat: ChatId, user: UserId) -> Option<MemberVoice> {
        let bot = self.bot.clone();
        let Ok(user_id) = u64::try_from(user) else {
            return None;
        };
        match self
            .rt
            .block_on(async move { bot.get_chat_member(TgChatId(chat), TgUserId(user_id)).await })
        {
            Ok(member) => Some(MemberVoice {
                can_speak: match member.kind {
                    ChatMemberKind::Owner(_) | ChatMemberKind::Administrator(_) => true,
                    ChatMemberKind::Member(_) => true,
                    ChatMemberKind::Restricted(r) => r.can_send_messages,
                    ChatMemberKind::Left | ChatMemberKind::Banned(_) => false,
                },
            }),
            Err(err) => {
                tracing::debug!(%err, chat, user, "读取成员状态失败");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_permissions_allow_stickers_and_media() {
        let p = TeloxidePort::speaker_permissions();
        for flag in [
            ChatPermissions::SEND_MESSAGES,
            ChatPermissions::SEND_OTHER_MESSAGES,
            ChatPermissions::SEND_PHOTOS,
            ChatPermissions::SEND_POLLS,
        ] {
            assert!(p.contains(flag.clone()), "权限位缺失：{flag:?}");
        }
        assert!(ChatPermissions::empty().is_empty());
    }
}
