//! 桌面服务：把 [`GameState`] 的事件与发言权矩阵落到一个群里。
//!
//! 这一层是同步的、可测试的「主持人」：它不关心更新是怎么进来的（teloxide、CLI 回放、
//! 集成测试都一样），只负责：
//!
//! 1. 应用动作 → 广播新事件（公开事件进群、私密事件进对应私聊、狼队事件进每匹狼私聊）；
//! 2. 每次阶段变化后按发言权矩阵调 [`BotPort::restrict_text`]（幂等，见 `werewolf_core::voice`）；
//! 3. 处理玩家在群里的发言：非发言者删除并私聊提醒（R15），配额用尽删除（R16）。

use std::collections::BTreeMap;

use werewolf_core::{
    Action, Board, ChatPort, GameError, GameEvent, GameState, MessageVerdict, Phase, Role, Seat,
    Visibility, VoiceEngine,
};

use crate::port::{BotPort, ChatId, MessageId, PollId, UserId};
use crate::vote_poll::{PollPlan, PollVotes};

/// 正在进行的 Poll 会话（一个投票同一时刻只允许一份）。
#[derive(Debug)]
struct PollSession {
    id: PollId,
    plan: PollPlan,
    votes: PollVotes,
}

/// 一次群消息的处理结论（供 teloxide 层决定是否回删/回复）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandleMessage {
    /// 放行，剩余配额。
    Allowed {
        /// 剩余条数。
        remaining: Option<u8>,
    },
    /// 已删除并私聊提醒（当前不是发言者）。
    Muted {
        /// 对同一玩家的第几次提醒（R15 审计用）。
        warnings: u8,
    },
    /// 已删除（配额用尽）。
    QuotaExhausted,
}

/// 一张桌子（一个群的一局游戏）。
#[derive(Debug)]
pub struct Table<P: BotPort> {
    chat: ChatId,
    state: GameState,
    voice: VoiceEngine,
    users: BTreeMap<Seat, UserId>,
    port: P,
    warnings: BTreeMap<Seat, u8>,
    poll: Option<PollSession>,
}

/// 把座位号映射成 Telegram 用户 id 的端口适配器。
struct SeatBridge<'a, P: BotPort> {
    port: &'a mut P,
    chat: ChatId,
    users: &'a BTreeMap<Seat, UserId>,
}

impl<P: BotPort> ChatPort for SeatBridge<'_, P> {
    fn set_text_voice(&mut self, seat: Seat, can_speak: bool) {
        if let Some(user) = self.users.get(&seat) {
            self.port.restrict_text(self.chat, *user, can_speak);
        }
    }
}

impl<P: BotPort> Table<P> {
    /// 新建一局（大厅态）。
    #[must_use]
    pub fn new(board: Board, max_days: u32, chat: ChatId, port: P) -> Self {
        Self {
            chat,
            state: GameState::new(board, max_days),
            voice: VoiceEngine::new(Vec::new()),
            users: BTreeMap::new(),
            port,
            warnings: BTreeMap::new(),
            poll: None,
        }
    }

    /// 局面（只读）。
    #[must_use]
    pub fn state(&self) -> &GameState {
        &self.state
    }

    /// 端口（只读，测试取调用记录用）。
    #[must_use]
    pub fn port(&self) -> &P {
        &self.port
    }

    /// 端口（可变）。
    pub fn port_mut(&mut self) -> &mut P {
        &mut self.port
    }

    /// 入座：注册座位 ↔ 用户映射，并把座位交给发言权引擎。
    ///
    /// # Errors
    /// 座位重复、大厅已开局等返回 [`GameError`]。
    pub fn seat(&mut self, seat: Seat, user: UserId) -> Result<(), GameError> {
        if self.users.values().any(|u| *u == user) {
            return Err(GameError::InvalidTarget(seat));
        }
        let events = self.state.apply(Action::Join { seat })?;
        self.users.insert(seat, user);
        self.voice.join(seat);
        self.flush_after_action(Some(&events));
        Ok(())
    }

    /// 开局。
    ///
    /// # Errors
    /// 人数不符等返回 [`GameError`]。
    pub fn start(&mut self, seed: u64) -> Result<(), GameError> {
        let events = self.state.apply(Action::Start { seed })?;
        self.flush_after_action(Some(&events));
        Ok(())
    }

    /// 应用一个动作并广播。`actor` 用于私聊报错（可选）。
    ///
    /// # Errors
    /// 动作非法时向 `actor` 私聊错误说明并原样返回错误。
    pub fn act(
        &mut self,
        actor: Option<Seat>,
        action: Action,
    ) -> Result<Vec<GameEvent>, GameError> {
        let events = match self.state.apply(action) {
            Ok(events) => events,
            Err(err) => {
                if let Some(seat) = actor {
                    if let Some(user) = self.users.get(&seat) {
                        let text = err.zh();
                        let user = *user;
                        self.port.send_private(user, &text);
                    }
                }
                return Err(err);
            }
        };
        self.flush_after_action(Some(&events));
        Ok(events)
    }

    /// 在当前阶段发起 Poll 投票；非投票阶段返回 `None`。
    pub fn open_poll(&mut self) -> Option<(PollId, PollPlan)> {
        let plan = match self.state.phase() {
            Phase::Voting => PollPlan::exile(&self.state.alive_seats(), self.state.day()),
            Phase::PkVoting => PollPlan::pk(self.state.pk_candidates()),
            _ => return None,
        };
        if plan.is_empty() {
            return None;
        }
        let id = self
            .port
            .create_poll(self.chat, plan.question(), &plan.labels());
        self.poll = Some(PollSession {
            id: id.clone(),
            plan: plan.clone(),
            votes: PollVotes::new(),
        });
        Some((id, plan))
    }

    /// 处理一条 `PollAnswer`；返回是否被接受（非法选项/无进行中的投票 → `false`）。
    pub fn record_poll_answer(&mut self, user: UserId, choices: &[usize]) -> bool {
        let Some(session) = self.poll.as_mut() else {
            return false;
        };
        session.votes.record(user, choices, &session.plan).is_some()
    }

    /// 关闭 Poll 并结算：先把票灌进引擎，再 `Advance` 出结果。
    ///
    /// # Errors
    /// 没有进行中的投票，或引擎拒绝某一张票/结算。
    pub fn close_poll(&mut self) -> Result<Vec<GameEvent>, GameError> {
        let Some(session) = self.poll.take() else {
            return Err(GameError::StalePhase {
                expected: Phase::Voting,
                actual: self.state.phase(),
            });
        };
        self.port.stop_poll(self.chat, &session.id);
        let votes = session.votes.to_votes(&self.users);
        for vote in votes {
            self.act(
                None,
                Action::Vote {
                    seat: vote.seat,
                    target: vote.target,
                },
            )?;
        }
        self.act(None, Action::Advance)
    }

    /// 处理一条群消息：按当前发言权与配额决定放行/删除。
    pub fn on_group_message(&mut self, user: UserId, message: MessageId) -> HandleMessage {
        let seat = self
            .users
            .iter()
            .find(|(_, u)| **u == user)
            .map(|(s, _)| *s);
        let Some(seat) = seat else {
            // 未入座的群友：不受任何限制。
            return HandleMessage::Allowed { remaining: None };
        };
        match self.voice.on_message(seat) {
            MessageVerdict::Allowed { remaining } => HandleMessage::Allowed { remaining },
            MessageVerdict::Muted => {
                let count = self.warnings.entry(seat).or_insert(0);
                *count += 1;
                let warnings = *count;
                let (chat, user) = (self.chat, user);
                self.port.delete_message(chat, message);
                self.port
                    .send_private(user, "现在还没轮到你发言，消息已撤回；轮到你会通知你。");
                HandleMessage::Muted { warnings }
            }
            MessageVerdict::OutOfQuota => {
                let (chat, user) = (self.chat, user);
                self.port.delete_message(chat, message);
                self.port
                    .send_private(user, "本轮发言条数已用完，消息已撤回。");
                HandleMessage::QuotaExhausted
            }
        }
    }

    /// 当前允许发言的人（测试与面板共用）。
    #[must_use]
    pub fn speaker(&self) -> Option<Seat> {
        self.state.speaker()
    }

    fn flush_after_action(&mut self, events: Option<&[GameEvent]>) {
        if let Some(events) = events {
            for ev in events {
                self.route(ev);
            }
        }
        let phase = self.state.phase();
        if !matches!(phase, Phase::Voting | Phase::PkVoting) {
            self.poll = None;
        }
        let speaker = self.state.speaker();
        let mut bridge = SeatBridge {
            port: &mut self.port,
            chat: self.chat,
            users: &self.users,
        };
        self.voice.enter(phase, speaker, &mut bridge);
        if phase == Phase::Finished {
            self.warnings.clear();
        }
    }

    fn route(&mut self, ev: &GameEvent) {
        let chat = self.chat;
        match ev.visibility {
            Visibility::Public => self.port.send_text(chat, &ev.text),
            Visibility::Judge => self.port.send_text(chat, &ev.text),
            Visibility::Seat(seat) => {
                if let Some(user) = self.users.get(&seat).copied() {
                    self.port.send_private(user, &ev.text);
                }
            }
            Visibility::Wolves => {
                let wolves: Vec<UserId> = self
                    .state
                    .players()
                    .iter()
                    .filter(|p| p.role == Role::Wolf)
                    .filter_map(|p| self.users.get(&p.seat).copied())
                    .collect();
                for user in wolves {
                    self.port.send_private(user, &ev.text);
                }
            }
        }
    }
}
