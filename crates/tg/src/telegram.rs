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
    CallbackQueryId, ChatFullInfoKind, ChatFullInfoPublicKind, ChatId as TgChatId, ChatMemberKind,
    ChatPermissions, InlineKeyboardButton, InputPollOption, MessageId as TgMessageId, PollType,
    ReplyMarkup, UserId as TgUserId,
};

use tokio::runtime::Handle;

use crate::port::{
    BotPort, ChatId, MemberVoice, MessageId, PollId, UnmuteScope, UserId, VoicePermissions,
    VoiceSnapshot,
};

/// Poll id → 群 id 的登记表；`PollAnswer` 不带群，靠它把票路由回房间。
pub type PollRegistry = Arc<Mutex<HashMap<PollId, ChatId>>>;

/// 基于 teloxide 的 BotPort 实现。
pub struct TeloxidePort {
    bot: Bot,
    rt: Handle,
    polls: PollRegistry,
    /// poll id ↔ 承载投票的群消息 id；停止原生 Poll 要用后者。
    poll_messages: HashMap<PollId, MessageId>,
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
            poll_messages: HashMap::new(),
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

    /// `text_only` 发言窗口：仅文字（链接预览不产生媒体消息）。
    fn text_permissions() -> ChatPermissions {
        ChatPermissions::SEND_MESSAGES | ChatPermissions::ADD_WEB_PAGE_PREVIEWS
    }

    /// `text_media` 发言窗口：文字 + 图片/文件/语音/贴纸/GIF。
    ///
    /// **不包含 `SEND_POLLS`**：投票/建 Poll 权限始终不授予（RULES §7）。
    fn text_media_permissions() -> ChatPermissions {
        Self::text_permissions()
            | ChatPermissions::SEND_OTHER_MESSAGES
            | ChatPermissions::ADD_WEB_PAGE_PREVIEWS
            | ChatPermissions::SEND_AUDIOS
            | ChatPermissions::SEND_DOCUMENTS
            | ChatPermissions::SEND_PHOTOS
            | ChatPermissions::SEND_VIDEOS
            | ChatPermissions::SEND_VIDEO_NOTES
            | ChatPermissions::SEND_VOICE_NOTES
    }

    /// 把快照还原成 Telegram 的权限位。
    fn permissions_of_snapshot(permissions: &VoicePermissions) -> ChatPermissions {
        let mut result = ChatPermissions::empty();
        if permissions.can_send_messages {
            result |= ChatPermissions::SEND_MESSAGES;
        }
        if permissions.can_send_audios {
            result |= ChatPermissions::SEND_AUDIOS;
        }
        if permissions.can_send_documents {
            result |= ChatPermissions::SEND_DOCUMENTS;
        }
        if permissions.can_send_photos {
            result |= ChatPermissions::SEND_PHOTOS;
        }
        if permissions.can_send_videos {
            result |= ChatPermissions::SEND_VIDEOS;
        }
        if permissions.can_send_video_notes {
            result |= ChatPermissions::SEND_VIDEO_NOTES;
        }
        if permissions.can_send_voice_notes {
            result |= ChatPermissions::SEND_VOICE_NOTES;
        }
        if permissions.can_send_other_messages {
            result |= ChatPermissions::SEND_OTHER_MESSAGES;
        }
        if permissions.can_add_web_page_previews {
            result |= ChatPermissions::ADD_WEB_PAGE_PREVIEWS;
        }
        if permissions.can_change_info {
            result |= ChatPermissions::CHANGE_INFO;
        }
        if permissions.can_invite_users {
            result |= ChatPermissions::INVITE_USERS;
        }
        if permissions.can_pin_messages {
            result |= ChatPermissions::PIN_MESSAGES;
        }
        if permissions.can_manage_topics {
            result |= ChatPermissions::MANAGE_TOPICS;
        }
        if permissions.can_send_polls {
            result |= ChatPermissions::SEND_POLLS;
        }
        result
    }

    /// 读取群默认成员权限（`getChat` 的 `permissions`）。
    ///
    /// 读不到/不是群时返回 `None`，由调用方保留待办；不能静默回填一个
    /// 写死的“全开”权限集，否则会把群的限制放大成无限制。
    fn group_default_permissions(&mut self, chat: ChatId) -> Option<ChatPermissions> {
        let bot = self.bot.clone();
        match self
            .rt
            .block_on(async move { bot.get_chat(TgChatId(chat)).await })
        {
            Ok(info) => match info.kind {
                ChatFullInfoKind::Public(public) => match public.kind {
                    ChatFullInfoPublicKind::Group(group) => {
                        Some(group.permissions.unwrap_or_else(ChatPermissions::all))
                    }
                    ChatFullInfoPublicKind::Supergroup(supergroup) => {
                        Some(supergroup.permissions.unwrap_or_else(ChatPermissions::all))
                    }
                    ChatFullInfoPublicKind::Channel(_) => None,
                },
                ChatFullInfoKind::Private(_) => None,
            },
            Err(err) => {
                tracing::warn!(%err, chat, "读取群默认权限失败");
                None
            }
        }
    }

    fn apply_permissions(
        &mut self,
        chat: ChatId,
        user: UserId,
        can_speak: bool,
        permissions: ChatPermissions,
    ) -> bool {
        let Ok(user_id) = u64::try_from(user) else {
            tracing::warn!(user, "用户 id 非法");
            return false;
        };
        if !can_speak {
            // 禁言：**先记账**，哪怕随后进程被杀，重启也能按台账补一次解禁。
            self.ledger.arm(chat, user, None);
        }
        let bot = self.bot.clone();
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
        let permissions = if can_speak {
            Self::text_media_permissions()
        } else {
            ChatPermissions::empty()
        };
        self.apply_permissions(chat, user, can_speak, permissions)
    }

    fn restrict_voice(
        &mut self,
        chat: ChatId,
        user: UserId,
        can_speak: bool,
        scope: UnmuteScope,
    ) -> bool {
        let permissions = if !can_speak {
            ChatPermissions::empty()
        } else {
            match scope {
                UnmuteScope::TextOnly => Self::text_permissions(),
                UnmuteScope::TextMedia => Self::text_media_permissions(),
            }
        };
        self.apply_permissions(chat, user, can_speak, permissions)
    }

    fn restore_voice(&mut self, chat: ChatId, user: UserId) -> bool {
        let Some(defaults) = self.group_default_permissions(chat) else {
            return false;
        };
        self.apply_permissions(chat, user, true, defaults)
    }

    fn capture_voice(&mut self, chat: ChatId, user: UserId) -> Option<VoiceSnapshot> {
        let bot = self.bot.clone();
        let Ok(user_id) = u64::try_from(user) else {
            return None;
        };
        match self
            .rt
            .block_on(async move { bot.get_chat_member(TgChatId(chat), TgUserId(user_id)).await })
        {
            Ok(member) => match member.kind {
                ChatMemberKind::Owner(_)
                | ChatMemberKind::Administrator(_)
                | ChatMemberKind::Member(_) => Some(VoiceSnapshot::GroupDefault),
                ChatMemberKind::Restricted(restricted) => {
                    Some(VoiceSnapshot::Restricted(VoicePermissions {
                        can_send_messages: restricted.can_send_messages,
                        can_send_audios: restricted.can_send_audios,
                        can_send_documents: restricted.can_send_documents,
                        can_send_photos: restricted.can_send_photos,
                        can_send_videos: restricted.can_send_videos,
                        can_send_video_notes: restricted.can_send_video_notes,
                        can_send_voice_notes: restricted.can_send_voice_notes,
                        can_send_other_messages: restricted.can_send_other_messages,
                        can_add_web_page_previews: restricted.can_add_web_page_previews,
                        can_change_info: restricted.can_change_info,
                        can_invite_users: restricted.can_invite_users,
                        can_pin_messages: restricted.can_pin_messages,
                        can_manage_topics: restricted.can_manage_topics,
                        can_send_polls: restricted.can_send_polls,
                    }))
                }
                ChatMemberKind::Left | ChatMemberKind::Banned(_) => None,
            },
            Err(err) => {
                tracing::warn!(%err, chat, user, "读取成员权限失败，无法建立快照");
                None
            }
        }
    }

    fn restore_voice_snapshot(
        &mut self,
        chat: ChatId,
        user: UserId,
        snapshot: &VoiceSnapshot,
    ) -> bool {
        match snapshot {
            VoiceSnapshot::GroupDefault => self.restore_voice(chat, user),
            VoiceSnapshot::Restricted(permissions) => {
                self.apply_permissions(chat, user, true, Self::permissions_of_snapshot(permissions))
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

    fn create_poll_message(
        &mut self,
        chat: ChatId,
        question: &str,
        options: &[String],
    ) -> (PollId, MessageId) {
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
                let tg_message_id = message.id.0;
                let message_id = i64::from(tg_message_id);
                let Some(id) = message
                    .poll()
                    .and_then(|poll| poll.id.0.parse::<i64>().ok())
                else {
                    tracing::warn!(chat, message_id, "投票消息缺少可解析的 poll id，回退按钮");
                    let bot = self.bot.clone();
                    let _ = self.rt.block_on(async move {
                        bot.delete_message(TgChatId(chat), TgMessageId(tg_message_id))
                            .await
                    });
                    return (0, 0);
                };
                tracing::info!(chat, poll_id = id, message_id, "投票已发起");
                self.polls.lock().expect("poll registry").insert(id, chat);
                self.poll_messages.insert(id, message_id);
                (id, message_id)
            }
            Err(err) => {
                tracing::warn!(%err, chat, "发起投票失败");
                (0, 0)
            }
        }
    }

    fn create_poll(&mut self, chat: ChatId, question: &str, options: &[String]) -> PollId {
        self.create_poll_message(chat, question, options).0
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

    fn stop_poll(&mut self, chat: ChatId, message_id: MessageId) {
        let poll_id = self
            .poll_messages
            .iter()
            .find_map(|(poll_id, message)| (*message == message_id).then_some(*poll_id));
        if let Some(poll_id) = poll_id {
            self.poll_messages.remove(&poll_id);
            self.polls.lock().expect("poll registry").remove(&poll_id);
        }
        let bot = self.bot.clone();
        let Ok(message_id) = i32::try_from(message_id) else {
            tracing::warn!(message_id, "投票消息 id 超出 i32");
            return;
        };
        if let Err(err) = self
            .rt
            .block_on(async move { bot.stop_poll(TgChatId(chat), TgMessageId(message_id)).await })
        {
            tracing::warn!(%err, chat, message_id, "关闭投票失败");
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
        let p = TeloxidePort::text_media_permissions();
        for flag in [
            ChatPermissions::SEND_MESSAGES,
            ChatPermissions::SEND_OTHER_MESSAGES,
            ChatPermissions::SEND_PHOTOS,
        ] {
            assert!(p.contains(flag.clone()), "权限位缺失：{flag:?}");
        }
        assert!(
            !p.contains(ChatPermissions::SEND_POLLS),
            "text_media 不得授予建投票权限"
        );
        assert!(ChatPermissions::empty().is_empty());
    }

    #[test]
    fn text_only_permissions_never_allow_media_or_polls() {
        let p = TeloxidePort::text_permissions();
        assert!(p.contains(ChatPermissions::SEND_MESSAGES));
        assert!(!p.contains(ChatPermissions::SEND_PHOTOS));
        assert!(!p.contains(ChatPermissions::SEND_POLLS));
        assert!(!p.contains(ChatPermissions::SEND_OTHER_MESSAGES));
    }
}
