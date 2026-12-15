//! 群聊侧动作的最小端口：把「对 Telegram 做什么」与「怎么调 tg API」隔开。
//!
//! 生产实现由 teloxide 提供（`restrictChatMember` 带 `until_date=0`，只给
//! `can_send_messages`，其余字段显式 `false`，对应 `docs/RULES.md` §7 要点 2）；
//! 测试实现把调用记录成向量，用来断言「谁在什么阶段被禁言/解禁、调用了几次」。

/// 群/私聊的会话 id。
pub type ChatId = i64;

/// 用户 id。
pub type UserId = i64;

/// 一条群内消息的 id。
pub type MessageId = i64;

/// 一个投票（Poll）的 id：**Poll 消息的 `message_id`**（Telegram 的 `stopPoll` 按消息 id 关闭）。
pub type PollId = i64;

/// 群内一人当前的**实际**发言状态（以 Telegram 返回为准，而不是我们以为的）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemberVoice {
    /// `true` = 能发文字（其余媒体照样被禁）。
    pub can_speak: bool,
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
    /// 删除一条消息（R15：禁止阶段发言的清理）。
    fn delete_message(&mut self, chat: ChatId, message_id: MessageId);
    /// 在群里发起非匿名单选举投票，返回 Poll id。
    fn create_poll(&mut self, chat: ChatId, question: &str, options: &[String]) -> PollId;
    /// 关闭投票。`poll_id == 0`（内联按钮票）时调用方应跳过。
    fn stop_poll(&mut self, chat: ChatId, poll_id: PollId);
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
