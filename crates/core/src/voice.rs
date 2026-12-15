//! 发言权（禁言）矩阵：把 [`GameState`](crate::state::GameState) 的阶段映射成
//! 「谁能发文字」的最小集合，并以**幂等**方式驱动一个可替换的 [`ChatPort`]。
//!
//! 这里不碰 Telegram：`ChatPort` 的生产实现由 `werewolf-tg` 提供（`restrictChatMember`），
//! 测试实现只记录调用序列。硬约束来自作者需求与 `docs/TESTVECTORS.md` §6：
//!
//! 1. 只有**入座玩家**会被改权限，未入座群友永远不被触碰；
//! 2. 任何阶段都**不调用** `setChatPermissions`（整群禁言），只做逐人限制；
//! 3. 限制是持久的（不设 `until_date`）；引擎只表达“当前能否发言”，具体权限位
//!    （仅文字/媒体范围）与终局恢复方式由上层 `ChatPort` 实现；
//! 4. 大厅与终局都放开文字权限（P8/P10）；局终由管理员 `/unlock-all` 只作为兜底。

use crate::phase::Phase;
use crate::role::Seat;

/// 对群成员权限的最小操作面。
pub trait ChatPort {
    /// 设置某座位当前能否发文字；返回 `true` = 平台已确认生效。
    ///
    /// 失败（`false`）时引擎**不更新记忆**，下一次 `enter` 会再试一次——
    /// 否则一次 429/网络抖动就会把某人永久钉在禁言里。
    fn set_text_voice(&mut self, seat: Seat, can_speak: bool) -> bool;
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
    fn set_text_voice(&mut self, seat: Seat, can_speak: bool) -> bool {
        self.calls.push((seat, can_speak));
        true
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
    /// 下发失败、还没补上的 (座位, 目标状态)；宿主读 [`VoiceEngine::stuck`] 打日志/告警。
    stuck: Vec<(Seat, bool)>,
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
            stuck: Vec::new(),
        }
    }

    /// 还没成功下发的权限变更（平台失败留下的欠账）。
    ///
    /// 每次 `enter`/`restore_all` 成功后自动清空；非空说明有人当前的实际权限
    /// 与引擎记忆不一致，宿主应当打日志并在下一次阶段切换时重试。
    #[must_use]
    pub fn stuck(&self) -> &[(Seat, bool)] {
        &self.stuck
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
    /// - `Lobby` / `Finished`：入座玩家全部放开文字权限；
    /// - `Night` / `Dawn` / `Voting` / `PkVoting`：入座玩家全部禁言；
    /// - `LastWords` / `Speaking` / `PkSpeaking`：只放行 `speaker`；
    /// - `Finished`：解除限制，让玩家在下一局大厅/群聊里能正常说话。
    pub fn enter<C: ChatPort>(&mut self, phase: Phase, speaker: Option<Seat>, port: &mut C) {
        let target: Vec<(Seat, bool)> = match phase {
            Phase::Lobby | Phase::Finished => self.seats.iter().map(|s| (*s, true)).collect(),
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
            let known = self.state.iter().find(|(s, _)| *s == seat).map(|(_, v)| *v);
            if known == Some(want) {
                continue;
            }
            // **先下发、成功才写记忆**：写记忆等于「这件事已完成」，
            // 平台没确认就不能记账，否则下一次 enter 会因「状态没变化」而跳过（I-6）。
            if !port.set_text_voice(seat, want) {
                // 纯引擎不依赖日志设施：把失败记进台面，由宿主读 `stuck()` 打日志/告警。
                if !self.stuck.contains(&(seat, want)) {
                    self.stuck.push((seat, want));
                }
                continue;
            }
            match self.state.iter_mut().find(|(s, _)| *s == seat) {
                Some(entry) => entry.1 = want,
                None => self.state.push((seat, want)),
            }
            self.stuck.retain(|(s, w)| *s != seat || *w != want);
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
            // P10：不能因为记忆里是 true 就跳过——平台侧可能仍是禁言。
            // 对每个已知座位强制下发 true，成功才记账。
            if port.set_text_voice(self.state[i].0, true) {
                self.state[i].1 = true;
                self.stuck.retain(|(s, _)| *s != self.state[i].0);
                released += 1;
            } else {
                self.state[i].1 = false;
                let seat = self.state[i].0;
                if !self.stuck.contains(&(seat, true)) {
                    self.stuck.push((seat, true));
                }
            }
        }
        self.current = None;
        self.used = 0;
        released
    }

    /// 退群/离场：不再管理该座位的权限。
    ///
    /// 只摘记忆是不够的：人已经走了，但 Telegram 那边的 restriction 还在，
    /// 下次他再进群/再入座时就是「幽灵禁言」。所以**先尝试解禁**，
    /// 成功才把台账销掉；失败则保留这笔欠账（`stuck`），等下一次 `enter` 重试。
    pub fn leave<C: ChatPort>(&mut self, seat: Seat, port: &mut C) {
        let blocked = self.state.iter().any(|(s, ok)| *s == seat && !*ok);
        if blocked && !port.set_text_voice(seat, true) {
            if !self.stuck.contains(&(seat, true)) {
                self.stuck.push((seat, true));
            }
            // 记忆里留着「被禁」，下一次 enter 会再试。
            if let Some(entry) = self.state.iter_mut().find(|(s, _)| *s == seat) {
                entry.1 = false;
            }
            self.seats.retain(|s| *s != seat);
            if self.current == Some(seat) {
                self.current = None;
                self.used = 0;
            }
            return;
        }
        self.seats.retain(|s| *s != seat);
        self.state.retain(|(s, _)| *s != seat);
        self.stuck.retain(|(s, _)| *s != seat);
        if self.current == Some(seat) {
            self.current = None;
            self.used = 0;
        }
    }
}
