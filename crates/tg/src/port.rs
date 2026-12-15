//! 群聊侧动作的最小端口：把「对 Telegram 做什么」与「怎么调 tg API」隔开。
//!
//! 生产实现由 teloxide 提供（`restrictChatMember` 带 `until_date=0`，只给
//! `can_send_messages`，其余字段显式 `false`，对应 `docs/RULES.md` §7 要点 2）；
//! 测试实现把调用记录成向量，用来断言「谁在什么阶段被禁言/解禁、调用了几次」。

use serde::{Deserialize, Serialize};

/// 群/私聊的会话 id。
pub type ChatId = i64;

/// 用户 id。
pub type UserId = i64;

/// 一条群内消息的 id。
pub type MessageId = i64;

/// 一个投票（Poll）的 id：**Poll 消息的 `message_id`**（Telegram 的 `stopPoll` 按消息 id 关闭）。
pub type PollId = i64;

/// 群消息的内容类型（P7：`speech` 只收文字；媒体/贴纸/投票必须单独判定）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupMessageKind {
    /// 普通文字消息。
    Text,
    /// 图片/视频等带说明文字的媒体消息。
    Caption,
    /// 媒体消息（无文字说明或规则不把它当文字计）。
    Media,
    /// 贴纸/动画。
    Sticker,
    /// 原生 Poll。
    Poll,
    /// 其它类型。
    Other,
}

impl GroupMessageKind {
    /// 是否可以按“文字发言”处理（Text / Caption）。
    #[must_use]
    pub const fn is_text_candidate(self) -> bool {
        matches!(self, Self::Text | Self::Caption)
    }
}

/// 对局内临时发言权限的范围（`perm.unmute_scope`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnmuteScope {
    /// 仅文字；媒体/贴纸/投票不授予。
    #[default]
    TextOnly,
    /// 文字 + 图片/贴纸等媒体（`perm.unmute_scope = text_media`）。
    ///
    /// **不包含 `SEND_POLLS`**：投票/建 Poll 权限在任何发言窗口都不授予。
    TextMedia,
}

/// 局终/大厅恢复权限的方式（`perm.restore_mode`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RestoreMode {
    /// 回填群默认成员权限。
    #[default]
    ChatDefault,
    /// 回填开局前快照（端口不支持时退化为群默认并告警）。
    Snapshot,
}

/// 群内一人当前的**实际**发言状态（以 Telegram 返回为准，而不是我们以为的）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemberVoice {
    /// `true` = 能发文字（其余媒体照样被禁）。
    pub can_speak: bool,
}

/// 一名用户在群里的个体权限快照（只记录 Telegram 的 `can_*` 权限位）。
///
/// 这是 `perm.restore_mode = snapshot` 的恢复依据：开局前记录、局终/大厅按它回填。
/// 字段与 Telegram 的 `ChatPermissions` 一一对应；`serde(default)` 保证未来新增字段
/// 时旧 JSON 仍可读取（缺失位按 false 解释，与 Telegram 的缺省语义一致）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoicePermissions {
    /// 允许发文字消息。
    pub can_send_messages: bool,
    /// 允许发音频。
    pub can_send_audios: bool,
    /// 允许发文件。
    pub can_send_documents: bool,
    /// 允许发图片。
    pub can_send_photos: bool,
    /// 允许发视频。
    pub can_send_videos: bool,
    /// 允许发视频消息（圆方视频）。
    pub can_send_video_notes: bool,
    /// 允许发语音消息。
    pub can_send_voice_notes: bool,
    /// 允许发动画、游戏、贴纸与使用内联机器人。
    pub can_send_other_messages: bool,
    /// 允许在消息中附带网页预览。
    pub can_add_web_page_previews: bool,
    /// 允许修改群标题/头像等设置。
    pub can_change_info: bool,
    /// 允许邀请新成员。
    pub can_invite_users: bool,
    /// 允许置顶消息。
    pub can_pin_messages: bool,
    /// 允许创建/重命名/开关话题。
    pub can_manage_topics: bool,
    /// 允许发起投票。
    pub can_send_polls: bool,
}

/// 一人在开局前的个体权限快照。
///
/// - `GroupDefault`：该用户没有个体限制，恢复时应回填群默认权限；
/// - `Restricted(..)`：该用户被群单独限制，恢复时回填这组权限位。
///
/// 缺失（没有个体限制）用 `GroupDefault` 显式表达，避免把「读不到」误当默认。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceSnapshot {
    /// 无个体限制（群默认权限）。
    #[default]
    GroupDefault,
    /// 被单独限制的权限位。
    Restricted(VoicePermissions),
}

/// 禁言台账：先记账、再执行、成功才销账。
///
/// 崩溃/断电后重启时按台账逐人解禁，避免「已经禁言但进程没来得及解」变成永久禁言。
/// 生产实现落在 SQLite（`werewolf_store::Store`），测试用内存实现。
pub trait MuteLedger: Send + Sync {
    /// 记一条待解禁：该用户即将（或已经）被禁言。
    fn arm(&self, chat: ChatId, user: UserId, message: Option<MessageId>);
    /// 销账：确认该用户已解禁（或确认从未被禁）。
    fn clear(&self, chat: ChatId, user: UserId);
    /// 该群所有待解禁用户。
    fn pending(&self, chat: ChatId) -> Vec<UserId>;
    /// 启动兜底：全部待解禁的 `(chat, user)`。
    fn all_pending(&self) -> Vec<(ChatId, UserId)> {
        let _ = self;
        Vec::new()
    }
}

/// 空台账：不落盘（单测/只读场景）。
#[derive(Debug, Default)]
pub struct NullLedger;

impl MuteLedger for NullLedger {
    fn arm(&self, _chat: ChatId, _user: UserId, _message: Option<MessageId>) {}
    fn clear(&self, _chat: ChatId, _user: UserId) {}
    fn pending(&self, _chat: ChatId) -> Vec<UserId> {
        Vec::new()
    }
}

/// 不产生任何外部副作用的端口：用于隔离运行的影子桌面。
///
/// 所有发送/删除/权限调用都被丢弃，发送类调用返回“成功但没有消息 id”。
/// 这样在影子 [`crate::Table`] 上运行 AI 决策不会污染真实群聊，也不会误关真实 Poll。
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopPort;

impl BotPort for NoopPort {
    fn send_text(&mut self, _chat: ChatId, _text: &str) -> Option<MessageId> {
        None
    }

    fn send_private(&mut self, _user: UserId, _text: &str) -> bool {
        true
    }

    fn restrict_text(&mut self, _chat: ChatId, _user: UserId, _can_speak: bool) -> bool {
        true
    }

    fn delete_message(&mut self, _chat: ChatId, _message_id: MessageId) {}

    fn create_poll(&mut self, _chat: ChatId, _question: &str, _options: &[String]) -> PollId {
        0
    }

    fn stop_poll(&mut self, _chat: ChatId, _poll_id: PollId) {}
}

/// 群聊端口。
pub trait BotPort {
    /// 群里发一条普通文本（公告、指令反馈）；返回消息 id（失败 `None`）。
    fn send_text(&mut self, chat: ChatId, text: &str) -> Option<MessageId>;
    /// 私聊发一条文本（身份、查验、夜间行动提示、禁言提醒）。
    ///
    /// 返回 `false` 表示用户 **还没私聊过 Bot / 屏蔽了 Bot**，调用方应改用群内提示。
    fn send_private(&mut self, user: UserId, text: &str) -> bool;
    /// 设置某用户能否发文字：`true` = 只允许 `can_send_messages`，其余媒体/贴纸/投票一律禁止；
    /// `false` = 全部禁止。限制**不带到期时间**。
    /// 设置某人能否发文字；返回 `true` = 平台已确认生效。
    ///
    /// 返回值的意义：失败时调用方**不能**把「已解禁」写进本地记忆，
    /// 否则一次 429/网络抖动就把某人永久钉在禁言里（审计 I-6）。
    fn restrict_text(&mut self, chat: ChatId, user: UserId, can_speak: bool) -> bool;
    /// 按 `perm.unmute_scope` 设置对局内发言权限。
    ///
    /// 默认实现退化为 [`BotPort::restrict_text`]；真实 Telegram 端口会按范围
    /// 只授予 `SEND_MESSAGES`（TextOnly）或文字+媒体（TextMedia）。
    fn restrict_voice(
        &mut self,
        chat: ChatId,
        user: UserId,
        can_speak: bool,
        _scope: UnmuteScope,
    ) -> bool {
        self.restrict_text(chat, user, can_speak)
    }
    /// 恢复群默认成员权限（Finished/大厅/`/unlock-all` 用）。
    ///
    /// 默认实现退化为“放开文字”；真实端口的覆盖实现会回填群默认权限。
    fn restore_voice(&mut self, chat: ChatId, user: UserId) -> bool {
        self.restrict_text(chat, user, true)
    }
    /// 读取某用户当前的个体权限快照（开局前捕获，用于 `restore_mode=snapshot`）。
    ///
    /// 返回 `None` 表示读取失败或端口不支持；调用方必须记入
    /// `snapshot_missing` 并降级为群默认权限，不能把它当作「无个体限制」。
    fn capture_voice(&mut self, _chat: ChatId, _user: UserId) -> Option<VoiceSnapshot> {
        None
    }
    /// 按开局前快照回填权限。默认实现只支持 `GroupDefault`（走
    /// [`BotPort::restore_voice`]），对 `Restricted` 返回 `false`，由上层保留待办。
    fn restore_voice_snapshot(
        &mut self,
        chat: ChatId,
        user: UserId,
        snapshot: &VoiceSnapshot,
    ) -> bool {
        match snapshot {
            VoiceSnapshot::GroupDefault => self.restore_voice(chat, user),
            VoiceSnapshot::Restricted(_) => false,
        }
    }
    /// 删除一条消息（R15：禁止阶段发言的清理）。
    fn delete_message(&mut self, chat: ChatId, message_id: MessageId);
    /// 在群里发起非匿名单选举投票，返回 Poll id。
    fn create_poll(&mut self, chat: ChatId, question: &str, options: &[String]) -> PollId;
    /// 发起原生 Poll，同时返回 `(poll_id, 承载 Poll 的 message_id)`。
    ///
    /// 平台需要两个 id 才能“发投票 + 关投票”：`poll_id` 用于路由 `PollAnswer`，
    /// `message_id` 才是 `stopPoll` 参数。默认实现把两者视为同一个值，
    /// 只适用于原本就用消息 id 当 poll id 的测试桩。
    fn create_poll_message(
        &mut self,
        chat: ChatId,
        question: &str,
        options: &[String],
    ) -> (PollId, MessageId) {
        let id = self.create_poll(chat, question, options);
        (id, id)
    }
    /// 关闭投票。入参是承载 Poll 的 **message id**；`0` 表示按钮票，调用方应跳过。
    fn stop_poll(&mut self, chat: ChatId, message_id: MessageId);
    /// 选项超过 10 时用内联按钮代替原生 Poll；返回消息 id（失败 `None`）。
    ///
    /// 按钮入参为 `(label, callback_data)`。默认实现退化为普通文本（无按钮），
    /// 供不关心投票介质的测试桩使用。
    fn send_buttons(
        &mut self,
        chat: ChatId,
        text: &str,
        _buttons: &[(String, String)],
    ) -> Option<MessageId> {
        self.send_text(chat, text)
    }
    /// 回应内联按钮回调（清除“转圈”），`text` 为空则仅确认。
    fn answer_callback(&mut self, _callback_id: &str, _text: &str) {}
    /// 发一条可后续编辑的「状态板」消息；返回消息 id（失败返回 `None`）。
    ///
    /// 默认实现退化为 [`BotPort::send_text`]（不可编辑）。
    fn send_board(&mut self, chat: ChatId, text: &str) -> Option<MessageId> {
        let _ = self.send_text(chat, text);
        None
    }
    /// 编辑状态板（失败静默：下一轮刷新会重发）。
    fn edit_text(&mut self, _chat: ChatId, _message_id: MessageId, _text: &str) {}

    /// 是否**确认**发出了群消息（用于清台账：能发消息 = 肯定没被误禁言）。
    ///
    /// 默认按「有消息 id 就算成功」。
    fn message_confirmed(&self, message_id: Option<MessageId>) -> bool {
        message_id.is_some()
    }

    /// 读某人当前能否发文字；默认「读不到」。
    fn member_voice(&mut self, _chat: ChatId, _user: UserId) -> Option<MemberVoice> {
        None
    }

    /// 是否支持批量读取成员列表（默认不支持；纠偏走逐人 `member_voice`）。
    fn supports_member_list(&self) -> bool {
        false
    }
}
