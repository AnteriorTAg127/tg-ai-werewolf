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
    fn restrict_text(&mut self, chat: ChatId, user: UserId, can_speak: bool);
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
}
