//! 发言权（禁言）矩阵：把 [`GameState`](crate::state::GameState) 的阶段映射成
//! 「谁能发文字」的最小集合，并以**幂等**方式驱动一个可替换的 [`ChatPort`]。
//!
//! 这里不碰 Telegram：`ChatPort` 的生产实现由 `werewolf-tg` 提供（`restrictChatMember`），
//! 测试实现只记录调用序列。硬约束来自作者需求与 `docs/TESTVECTORS.md` §6：
//!
//! 1. 只有**入座玩家**会被改权限，未入座群友永远不被触碰；
//! 2. 任何阶段都**不调用** `setChatPermissions`（整群禁言），只做逐人限制；
//! 3. 限制是持久的（不设 `until_date`），解禁只给「发文字」，媒体/贴纸/投票保持禁止；
//! 4. 局终**保持禁言**——「默认禁言」是产品前提；整局收尾的放行由管理员 `/unlock-all` 显式触发。

use crate::phase::Phase;
use crate::role::Seat;

/// 对群成员权限的最小操作面。
pub trait ChatPort {
    /// 设置某座位当前能否发文字。
    fn set_text_voice(&mut self, seat: Seat, can_speak: bool);
}

/// 一条消息的处理结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageVerdict {
    /// 放行；`remaining` 为本次发言窗口剩余条数（`None` 表示不限条）。
    Allowed {
        /// 剩余条数。
        remaining: Option<u8>,
    },
    /// 当前不该说话：删除消息并私聊提醒（R15）。
    Muted,
    /// 条数用尽：删除消息（R16 的计数由上层审计）。
    OutOfQuota,
}

/// 记录型 `ChatPort`，测试与审计日志共用。
#[derive(Clone, Debug, Default)]
pub struct RecordingPort {
    calls: Vec<(Seat, bool)>,
}

impl RecordingPort {
    /// 调用记录（按发生顺序）。
    #[must_use]
    pub fn calls(&self) -> &[(Seat, bool)] {
        &self.calls
    }
}

impl ChatPort for RecordingPort {
    fn set_text_voice(&mut self, seat: Seat, can_speak: bool) {
        self.calls.push((seat, can_speak));
    }
}

/// 一位玩家的发言配额（`speech.max_messages_per_turn`）。
pub const DEFAULT_MAX_MESSAGES: u8 = 3;

/// 发言权引擎：按阶段推进、按人开关、按条计数。
///
/// 引擎**不持有** [`ChatPort`]：每次 [`VoiceEngine::enter`] 传入端口，
/// 这样上层可以同时用一个端口发消息、开投票，不必共享可变引用。
#[derive(Debug)]
pub struct VoiceEngine {
    max_messages: u8,
    current: Option<Seat>,
    /// 每个座位当前是否处于「允许发文字」状态（避免重复调用平台接口）。
    state: Vec<(Seat, bool)>,
    used: u8,
    seats: Vec<Seat>,
}

impl VoiceEngine {
    /// 新建引擎，`seats` 为大厅里已入座的座位。
    #[must_use]
    pub fn new(seats: Vec<Seat>) -> Self {
        Self {
            max_messages: DEFAULT_MAX_MESSAGES,
            current: None,
            state: seats.iter().map(|s| (*s, true)).collect(),
            used: 0,
            seats,
        }
    }

    /// 直接在引擎上设置单轮条数上限（用于已构建的 Table）。
    pub fn apply_max_messages(&mut self, n: u8) {
        self.max_messages = n.max(1);
    }

    /// 设置单轮最多几条消息（`speech.max_messages_per_turn`）。
    #[must_use]
    pub fn with_max_messages(mut self, n: u8) -> Self {
        self.max_messages = n.max(1);
        self
    }

    /// 新玩家入座（大厅阶段）。
    pub fn join(&mut self, seat: Seat) {
        if !self.seats.contains(&seat) {
            self.seats.push(seat);
            self.state.push((seat, true));
        }
    }

    /// 当前允许发文字的人。
    #[must_use]
    pub fn current(&self) -> Option<Seat> {
        self.current
    }

    /// 按阶段应用矩阵（幂等：状态没变化就不调平台接口）。
    ///
    /// - `Lobby`：不动任何权限；
    /// - `Night` / `Dawn` / `Voting` / `PkVoting`：入座玩家全部禁言；
    /// - `LastWords` / `Speaking` / `PkSpeaking`：只放行 `speaker`；
    /// - `Finished`：入座玩家全部禁言（与「默认禁言」一致；需要放行时由管理员 `/unlock-all`）。
    pub fn enter<C: ChatPort>(&mut self, phase: Phase, speaker: Option<Seat>, port: &mut C) {
        let target: Vec<(Seat, bool)> = match phase {
            Phase::Lobby => return,
            Phase::Finished => self.seats.iter().map(|s| (*s, false)).collect(),
            Phase::Night
            | Phase::Dawn
            | Phase::Voting
            | Phase::PkVoting
            | Phase::SheriffRun
            | Phase::SheriffVoting => self.seats.iter().map(|s| (*s, false)).collect(),
            Phase::LastWords
            | Phase::Speaking
            | Phase::PkSpeaking
            | Phase::SheriffSpeech
            | Phase::Badge => self
                .seats
                .iter()
                .map(|s| (*s, Some(*s) == speaker))
                .collect(),
        };
        if speaker != self.current {
            self.used = 0;
        }
        self.current = match phase {
            Phase::LastWords
            | Phase::Speaking
            | Phase::PkSpeaking
            | Phase::SheriffSpeech
            | Phase::Badge => speaker,
            _ => None,
        };
        for (seat, want) in target {
            let changed = match self.state.iter_mut().find(|(s, _)| *s == seat) {
                Some(entry) if entry.1 != want => {
                    entry.1 = want;
                    true
                }
                Some(_) => false,
                None => {
                    self.state.push((seat, want));
                    true
                }
            };
            if changed {
                port.set_text_voice(seat, want);
            }
        }
    }

    /// 处理一条群消息：是否放行、是否还有配额。
    pub fn on_message(&mut self, seat: Seat) -> MessageVerdict {
        if self.current != Some(seat) {
            return MessageVerdict::Muted;
        }
        if self.used >= self.max_messages {
            return MessageVerdict::OutOfQuota;
        }
        self.used += 1;
        MessageVerdict::Allowed {
            remaining: Some(self.max_messages.saturating_sub(self.used)),
        }
    }

    /// 解除全部座位的限制（停机/`/unlock-all` 兜底用），返回实际发出解禁的座位数。
    ///
    /// 不改变发言顺序，只保证每个人都不再被禁言；之后再次 `enter` 会按新阶段重新施加。
    pub fn restore_all<C: ChatPort>(&mut self, port: &mut C) -> usize {
        let mut released = 0;
        for i in 0..self.state.len() {
            if !self.state[i].1 {
                port.set_text_voice(self.state[i].0, true);
                self.state[i].1 = true;
                released += 1;
            }
        }
        self.current = None;
        self.used = 0;
        released
    }

    /// 退群/离场：不再管理该座位的权限。
    pub fn leave(&mut self, seat: Seat) {
        self.seats.retain(|s| *s != seat);
        self.state.retain(|(s, _)| *s != seat);
        if self.current == Some(seat) {
            self.current = None;
            self.used = 0;
        }
    }
}
