//! 桌面服务：把 [`GameState`] 的事件与发言权矩阵落到一个群里。
//!
//! 这一层是同步的、可测试的「主持人」：它不关心更新是怎么进来的（teloxide、CLI 回放、
//! 集成测试都一样），只负责：
//!
//! 1. 应用动作 → 广播新事件（公开事件进群、私密事件进对应私聊、狼队事件进每匹狼私聊）；
//! 2. 每次阶段变化后按发言权矩阵调 [`BotPort::restrict_text`]（幂等，见 `werewolf_core::voice`）；
//! 3. 处理玩家在群里的发言：非发言者删除并私聊提醒（R15），配额用尽删除（R16）。

use std::collections::{BTreeMap, BTreeSet};

use werewolf_core::{
    Action, BadgeMode, Board, ChatPort, GameError, GameEvent, GameState, MessageVerdict, Phase,
    Role, Seat, Visibility, VoiceEngine,
};

use crate::commands::{self, AdminPlayerPolicy, Command, CommandOutcome};
use crate::port::{BotPort, ChatId, MessageId, PollId, UserId};
use crate::vote_poll::{PollPlan, PollVotes};

/// Telegram 原生 Poll 的选项上限（超过则改用内联按钮计票）。
pub const POLL_OPTION_LIMIT: usize = 10;

/// 内联按钮投票的 callback_data 前缀：`wv:<chat_id>:<seat>`。
pub const CALLBACK_PREFIX: &str = "wv:";

/// 正在进行的 Poll 会话（一个投票同一时刻只允许一份）。
#[derive(Debug)]
struct PollSession {
    id: PollId,
    plan: PollPlan,
    votes: PollVotes,
    /// 开票时所在阶段；阶段变了说明这是上一轮的残留票。
    phase: werewolf_core::Phase,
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

/// 投票介质（`vote.mode`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VoteMode {
    /// 存活 ≤10 用原生 Poll，否则按钮。
    #[default]
    Auto,
    /// 一律 Poll（选项 >10 时 API 不支持，自动回退按钮并提示）。
    Poll,
    /// 一律按钮。
    Buttons,
}

/// 一张桌子（一个群的一局游戏）。
#[derive(Debug)]
pub struct Table<P: BotPort> {
    chat: ChatId,
    state: GameState,
    voice: VoiceEngine,
    ai_seats: BTreeSet<Seat>,
    users: BTreeMap<Seat, UserId>,
    port: P,
    warnings: BTreeMap<Seat, u8>,
    poll: Option<PollSession>,
    vote_mode: VoteMode,
    admin_policy: AdminPlayerPolicy,
    board: Option<MessageId>,
    /// 是否允许 `/werewolf demo`（`ai.demo_mode`）。
    demo_allowed: bool,
    /// 非发言/超限消息是否撤回（`speech.enforce_delete`）。
    enforce_delete: bool,
    /// 是否允许弃票（`vote.allow_abstain`）。
    allow_abstain: bool,
    /// 豁免禁言的用户（管理员玩家；Telegram 不允许禁言群主/管理员）。
    exempt: BTreeSet<UserId>,
    /// 已确认可以私聊（发过私聊消息/点过入座深链）的用户。
    ///
    /// 开局前用来**逐人预检**“能不能收到身份卡”，避免开局后才发现投递失败。
    pub dm_ok: BTreeSet<UserId>,
    /// 警长竞选按钮是否已发过（同阶段只发一次）。
    sheriff_hinted: bool,
    /// 是否启用“开局前私聊预检”（生产开启；单测直接建 Table 时关闭）。
    dm_preflight: bool,
    /// 每轮发言条数上限（`speech.max_messages_per_turn`），重建 VoiceEngine 时沿用。
    max_messages: u8,
    /// 第几局（每次成功开局 +1）；Room 用它判断「是不是新的一局」。
    round_no: u64,
}

fn seed_from_clock() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x5EED_1234_5678_9ABC, |d| d.as_nanos() as u64)
}

/// 把座位号映射成 Telegram 用户 id 的端口适配器。
struct SeatBridge<'a, P: BotPort> {
    port: &'a mut P,
    chat: ChatId,
    users: &'a BTreeMap<Seat, UserId>,
    /// 豁免禁言的用户（`admin_player_policy = allow` 的管理员玩家）。
    exempt: &'a BTreeSet<UserId>,
}

impl<P: BotPort> ChatPort for SeatBridge<'_, P> {
    fn set_text_voice(&mut self, seat: Seat, can_speak: bool) -> bool {
        let Some(user) = self.users.get(&seat) else {
            return false;
        };
        // 群主/管理员无法被 Bot 禁言（Telegram 会回 "can't remove chat owner"），
        // 这类座位直接豁免，避免每轮无意义调用与告警。
        if self.exempt.contains(user) {
            return true;
        }
        self.port.restrict_text(self.chat, *user, can_speak)
    }
}

/// 恢复一局所需的静态参数（把长参数列表收敛成结构体）。
#[derive(Clone, Debug)]
pub struct TableRestore {
    /// 板子。
    pub board: Board,
    /// 天数上限。
    pub max_days: u32,
    /// 夜间结算规则。
    pub night_rules: werewolf_core::NightRules,
    /// PK 再平票处理。
    pub pk_tie: werewolf_core::PkTie,
    /// 群 id。
    pub chat: ChatId,
    /// 座位 → 用户。
    pub users: BTreeMap<Seat, UserId>,
    /// 每轮发言条数上限。
    pub max_messages: u8,
    /// 女巫/猎人细则。
    pub side_rules: werewolf_core::SideRules,
    /// 投票介质。
    pub vote_mode: VoteMode,
    /// AI 占用的座位（恢复时必须还原，否则 `reset_round` 会把它们丢掉）。
    pub ai_seats: BTreeSet<Seat>,
}

/// 夜段中文标签（状态板用，不含身份）。
pub(crate) fn night_stage_zh(stage: werewolf_core::NightStage) -> &'static str {
    match stage {
        werewolf_core::NightStage::Guard => "守卫行动",
        werewolf_core::NightStage::Wolf => "狼人行动",
        werewolf_core::NightStage::Seer => "预言家行动",
        werewolf_core::NightStage::WitchSave => "女巫·解药",
        werewolf_core::NightStage::WitchPoison => "女巫·毒药",
        werewolf_core::NightStage::Done => "等待天亮",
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
            ai_seats: BTreeSet::new(),
            users: BTreeMap::new(),
            port,
            warnings: BTreeMap::new(),
            poll: None,
            vote_mode: VoteMode::Auto,
            admin_policy: AdminPlayerPolicy::default(),
            board: None,
            demo_allowed: false,
            exempt: BTreeSet::new(),
            enforce_delete: true,
            allow_abstain: true,
            dm_ok: BTreeSet::new(),
            sheriff_hinted: false,
            dm_preflight: false,
            max_messages: werewolf_core::voice::DEFAULT_MAX_MESSAGES,
            round_no: 0,
        }
    }

    /// 从动作历史恢复一局（崩溃恢复，`docs/PLAN.md` M3 / D6）。
    ///
    /// 恢复后**不重放事件**（不刷屏），只按当前阶段重新对齐发言权：该禁言的禁、
    /// 该解禁的解。`poll` 不恢复——正在进行的投票由计时器重新开。
    #[must_use]
    pub fn restore(restore: TableRestore, actions: &[werewolf_core::Action], port: P) -> Self {
        let mut state = GameState::replay_with(
            restore.board,
            restore.max_days,
            restore.night_rules,
            restore.pk_tie,
            actions,
        );
        state.set_side_rules(restore.side_rules);
        let vote_mode = restore.vote_mode;
        // AI 座位没有 Telegram 用户，不进 VoiceEngine；但必须登记进 `ai_seats`，
        // 否则「人齐了」的判定与 `reset_round` 的座位收集都会漏掉它们。
        let voice = VoiceEngine::new(restore.users.keys().copied().collect())
            .with_max_messages(restore.max_messages);
        let users = restore.users;
        let ai_seats = restore.ai_seats;
        let chat = restore.chat;
        let max_messages = restore.max_messages;
        let mut table = Table {
            chat,
            state,
            voice,
            ai_seats,
            users,
            port,
            warnings: BTreeMap::new(),
            poll: None,
            vote_mode,
            admin_policy: AdminPlayerPolicy::default(),
            board: None,
            demo_allowed: false,
            exempt: BTreeSet::new(),
            enforce_delete: true,
            allow_abstain: true,
            dm_ok: BTreeSet::new(),
            sheriff_hinted: false,
            dm_preflight: false,
            max_messages,
            round_no: 1,
        };
        table.flush_after_action(None);
        table
    }

    /// 座位 → 用户映射（快照用）。
    #[must_use]
    pub fn users(&self) -> &BTreeMap<Seat, UserId> {
        &self.users
    }

    /// 本桌所属群。
    #[must_use]
    pub fn chat_id(&self) -> ChatId {
        self.chat
    }

    /// 当前管理员策略。
    #[must_use]
    pub fn admin_policy(&self) -> AdminPlayerPolicy {
        self.admin_policy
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

    /// AI 入座：占一个座位但不绑定 Telegram 用户（私聊/禁言对 AI 座位自动跳过）。
    ///
    /// # Errors
    /// 座位已被占用、大厅已开局等返回 [`GameError`]。
    pub fn seat_ai(&mut self, seat: Seat) -> Result<(), GameError> {
        if self.users.contains_key(&seat) || self.ai_seats.contains(&seat) {
            return Err(GameError::InvalidTarget(seat));
        }
        let events = self.state.apply(Action::Join { seat })?;
        self.ai_seats.insert(seat);
        self.voice.join(seat);
        self.flush_after_action(Some(&events));
        Ok(())
    }

    /// 用 AI 补最多 `max` 个空位，返回补位数量（`usize::MAX` = 补满）。
    ///
    /// # Errors
    /// 大厅已开局等返回 [`GameError`]。
    pub fn fill_with_ai(&mut self, max: usize) -> Result<usize, GameError> {
        let mut filled = 0;
        for seat in 1..=self.state.board().seats() {
            if filled >= max {
                break;
            }
            if self.users.contains_key(&seat) || self.ai_seats.contains(&seat) {
                continue;
            }
            self.seat_ai(seat)?;
            filled += 1;
        }
        Ok(filled)
    }

    /// 当前是第几局（0 = 还没开过）。
    #[must_use]
    pub fn round_no(&self) -> u64 {
        self.round_no
    }

    /// 是否允许演示局。
    pub fn set_demo_allowed(&mut self, allowed: bool) {
        self.demo_allowed = allowed;
    }

    /// 该座位是否是 AI。
    #[must_use]
    pub fn is_ai(&self, seat: Seat) -> bool {
        self.ai_seats.contains(&seat)
    }

    /// 全部 AI 座位。
    #[must_use]
    pub fn ai_seats(&self) -> &BTreeSet<Seat> {
        &self.ai_seats
    }

    /// 以某个座位的身份在群里发言（AI 玩家用；人类发言走群消息）。
    pub fn say_as(&mut self, seat: Seat, text: &str) {
        self.say(&format!("💬 {seat} 号：{text}"));
    }

    /// 开局。
    ///
    /// # Errors
    /// 人数不符等返回 [`GameError`]。
    pub fn start(&mut self, seed: u64) -> Result<(), GameError> {
        // 上一局已结束：先回到大厅，否则核心状态机永远拒绝再开局（AlreadyStarted）。
        if self.state.phase() == Phase::Finished {
            self.reset_round();
        }
        // ① 开局前逐人预检：每个真人座位都必须跟 Bot 私聊过，否则身份卡/夜间提示
        //    一定投递不到（Telegram 不允许 Bot 主动给“没打过招呼”的用户发消息）。
        let missing: Vec<Seat> = if self.dm_preflight {
            self.users
                .iter()
                .filter(|(seat, user)| !self.ai_seats.contains(seat) && !self.dm_ok.contains(user))
                .map(|(seat, _)| *seat)
                .collect()
        } else {
            Vec::new()
        };
        if !missing.is_empty() {
            let seats: Vec<String> = missing.iter().map(ToString::to_string).collect();
            return Err(GameError::Refused(format!(
                "{} 号还没私聊过机器人，收不到身份卡/夜间提示。请对应玩家先私聊 Bot 点 /start（或点入座深链），再开局。",
                seats.join("、")
            )));
        }
        let events = self.state.apply(Action::Start { seed })?;
        self.round_no += 1;
        self.flush_after_action(Some(&events));
        // ② 开局瞬间私聊下发身份卡（推迟到下一拍就是 bug：玩家第一眼就要知道身份）。
        self.send_identity_cards();
        Ok(())
    }

    /// 启用/关闭“开局前私聊预检”（`Room` 构造时开启）。
    pub fn set_dm_preflight(&mut self, enabled: bool) {
        self.dm_preflight = enabled;
    }

    /// 记录“该用户已与 Bot 建立私聊”（收到任意私聊消息/入座深链时调用）。
    pub fn note_dm(&mut self, user: UserId) {
        self.dm_ok.insert(user);
    }

    /// 给每个真人座位私聊身份卡；投递失败在群里点名（AI 座位不需要）。
    fn send_identity_cards(&mut self) {
        let seats: Vec<Seat> = self.users.keys().copied().collect();
        let mut failed: Vec<Seat> = Vec::new();
        for seat in seats {
            let Some(user) = self.users.get(&seat).copied() else {
                continue;
            };
            if self.ai_seats.contains(&seat) {
                continue;
            }
            let Some(card) = self.identity_card(seat) else {
                continue;
            };
            if !self.port.send_private(user, &card) {
                failed.push(seat);
            }
        }
        if !failed.is_empty() {
            let seats: Vec<String> = failed.iter().map(ToString::to_string).collect();
            let _ = self.port.send_text(
                self.chat,
                &format!(
                    "⚠️ {} 号身份卡投递失败（私聊不可达）：请私聊 Bot 点 /start 后让管理员重开一局。",
                    seats.join("、")
                ),
            );
        }
    }

    /// 生成某个座位的身份卡文本（含阵营与狼队友，不含其他神职信息）。
    #[must_use]
    pub fn identity_card(&self, seat: Seat) -> Option<String> {
        let player = self.state.player(seat)?;
        let role = player.role;
        let camp = match role {
            Role::Wolf => "狼人阵营",
            _ => "好人阵营",
        };
        let skill = match role {
            Role::Wolf => "夜里和狼队友一起刀人；白天可以自爆（/explode）。",
            Role::Seer => "每晚可以查验一名玩家的阵营（/check 座位）。",
            Role::Witch => "有一瓶解药和一瓶毒药，每晚最多用一瓶。",
            Role::Guard => "每晚守护一名玩家（不能连续两晚守同一人）。",
            Role::Hunter => "出局时可以开枪带走一名玩家（/shoot 座位）。",
            Role::Idiot => "被公投出局会翻牌存活，但失去投票权。",
            Role::Villager => "没有夜间技能，靠发言和投票找出狼人。",
        };
        let mut text = format!("你是 {seat} 号，身份：{}（{camp}）。\n{skill}", role.zh());
        if role == Role::Wolf {
            let teammates: Vec<String> = self
                .state
                .players()
                .iter()
                .filter(|p| p.role == Role::Wolf && p.seat != seat)
                .map(|p| p.seat.to_string())
                .collect();
            if !teammates.is_empty() {
                text.push_str(&format!("\n狼队友：{} 号。", teammates.join("、")));
            }
        }
        Some(text)
    }

    /// 警长竞选按钮：上警/退水（禁言中也能点）。
    pub fn sheriff_button(&mut self, user: UserId, run: bool) -> Result<(), GameError> {
        let seat = self.seat_of(user).ok_or(GameError::NotSeated)?;
        if self.state.phase() != Phase::SheriffRun {
            return Err(GameError::StalePhase {
                expected: Phase::SheriffRun,
                actual: self.state.phase(),
            });
        }
        let events = self.state.apply(Action::SheriffRun { seat, run })?;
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
                        let _ = self.port.send_private(user, &text);
                    }
                }
                return Err(err);
            }
        };
        self.flush_after_action(Some(&events));
        Ok(events)
    }

    /// 让某个座位离场：先解禁、成功才摘台账（失败留下欠账，下次阶段切换重试）。
    ///
    /// 必须在 `users.remove` **之前**调用——端口要靠 `users` 找到 `user_id`。
    fn release_voice(&mut self, seat: Seat) {
        let users = &self.users;
        let exempt = &self.exempt;
        let chat = self.chat;
        let mut bridge = SeatBridge {
            port: &mut self.port,
            chat,
            users,
            exempt,
        };
        self.voice.leave(seat, &mut bridge);
    }

    /// 配置警长竞选（开局前调用；`Room` 从 `[sheriff]` 配置透传）。
    pub fn set_sheriff(&mut self, enabled: bool, badge: BadgeMode, weight: u32) {
        self.state.set_sheriff(enabled, badge, weight);
    }

    /// 配置警长发言顺序（A1）。
    pub fn set_sheriff_order(&mut self, order: werewolf_core::SheriffOrder) {
        self.state.set_sheriff_order(order);
    }

    /// 配置警徽自动移交（A2）。
    pub fn set_sheriff_badge_auto(&mut self, auto: bool) {
        self.state.set_sheriff_badge_auto(auto);
    }

    /// 本局是否允许弃票（`vote.allow_abstain`，默认允许）。
    pub fn set_allow_abstain(&mut self, allowed: bool) {
        self.allow_abstain = allowed;
    }

    /// 设置超限/非发言消息是否撤回（`speech.enforce_delete`）。
    pub fn set_enforce_delete(&mut self, enabled: bool) {
        self.enforce_delete = enabled;
    }

    /// 平票是否 PK（`vote.pk_enabled`）。
    pub fn set_pk_enabled(&mut self, enabled: bool) {
        self.state.set_pk_enabled(enabled);
    }

    /// 夜间结算规则（`guard.*`）。
    pub fn set_night_rules(&mut self, rules: werewolf_core::NightRules) {
        self.state.set_night_rules(rules);
    }

    /// PK 再平票处理（`vote.pk_tie_result`）。
    pub fn set_pk_tie(&mut self, pk_tie: werewolf_core::PkTie) {
        self.state.set_pk_tie(pk_tie);
    }

    /// 女巫/猎人细则（`witch.*` / `hunter.*`）。
    pub fn set_side_rules(&mut self, rules: werewolf_core::SideRules) {
        self.state.set_side_rules(rules);
    }

    /// 投票介质（`vote.mode`）。
    /// 设置投票介质（`vote.mode`）。
    pub fn set_vote_mode(&mut self, mode: VoteMode) {
        self.vote_mode = mode;
    }

    /// 天数上限（`game.max_days`）；0 按 1 处理。
    pub fn set_max_days(&mut self, days: u32) {
        self.state.set_max_days(days);
    }

    /// 每轮发言条数上限（`speech.max_messages_per_turn`）。
    pub fn set_max_messages(&mut self, n: u8) {
        self.max_messages = n;
        self.voice.apply_max_messages(n);
    }

    /// 一局结束后回到大厅：保留座位/AI/配置，重开一份干净状态，便于“原班人马再来一局”。
    fn reset_round(&mut self) {
        let board = self.state.board().clone();
        // 换局必须把「配置态」原样搬过去：`replay_with` 只还原板子/天数/夜间规则/PK 细则，
        // `sheriff_enabled`、`badge_mode`、`sheriff_weight`、`sheriff_order`、`badge_auto`、
        // `pk_enabled` 都会回落成默认值——第 2 局起就会静默变成「没有警长竞选」。
        let (sheriff_on, badge_mode, weight) = (
            self.state.sheriff_enabled(),
            self.state.badge_mode(),
            self.state.sheriff_weight(),
        );
        let (sheriff_order, badge_auto, pk_on) = (
            self.state.sheriff_order(),
            self.state.sheriff_badge_auto(),
            self.state.pk_enabled(),
        );
        // 座位保留：把已入座的玩家重新「登记」进新状态（Join 动作），
        // 否则核心状态机会认为大厅是空的（EmptyLobby）。
        let mut seats: std::collections::BTreeSet<Seat> = self.users.keys().copied().collect();
        seats.extend(self.ai_seats.iter().copied());
        let joins: Vec<werewolf_core::Action> = seats
            .into_iter()
            .map(|seat| werewolf_core::Action::Join { seat })
            .collect();
        let mut state = werewolf_core::GameState::replay_with(
            board,
            self.state.max_days(),
            self.state.night_rules(),
            self.state.pk_tie(),
            &joins,
        );
        state.set_side_rules(self.state.side_rules());
        state.set_sheriff(sheriff_on, badge_mode, weight);
        state.set_sheriff_order(sheriff_order);
        state.set_sheriff_badge_auto(badge_auto);
        state.set_pk_enabled(pk_on);
        // 兜底：`users` 里有、状态机里却没有的座位补一条 Join，
        // 否则这些人的离座/踢出会被核心当成 UnknownSeat，永远下不来。
        for seat in self.users.keys().copied() {
            if state.player(seat).is_none() {
                let _ = state.apply(werewolf_core::Action::Join { seat });
            }
        }
        self.state = state;
        let mut seats: Vec<Seat> = self.users.keys().copied().collect();
        seats.extend(self.ai_seats.iter().copied());
        seats.sort_unstable();
        seats.dedup();
        self.voice = VoiceEngine::new(seats).with_max_messages(self.max_messages);
        self.poll = None;
        self.board = None;
        self.warnings.clear();
        self.sheriff_hinted = false;
        // 上一局终局把所有真人禁言了；新大厅里必须全部放开，否则
        // `VoiceEngine` 记着「已解禁」而 Telegram 侧仍是禁言，玩家永远说不话。
        // 只动记忆（`restore_all` 只给「记账为禁言中」的座位下发解禁），不会出现
        // 「大厅两人同时可发言」——真正的解禁动作仍由随后的 `flush_after_action` 下发。
        let chat = self.chat;
        let users = &self.users;
        let mut bridge = SeatBridge {
            port: &mut self.port,
            chat,
            users,
            exempt: &self.exempt,
        };
        self.voice.restore_all(&mut bridge);
    }

    /// 设置管理员入座策略（`admin_player_policy`）。
    pub fn set_admin_policy(&mut self, policy: AdminPlayerPolicy) {
        self.admin_policy = policy;
    }

    /// 该用户当前所在的座位。
    #[must_use]
    pub fn seat_of(&self, user: UserId) -> Option<Seat> {
        self.users
            .iter()
            .find(|(_, u)| **u == user)
            .map(|(s, _)| *s)
    }

    /// 直接向某用户发一条私聊（大厅播报、深链回执等）。
    pub fn say_private(&mut self, user: UserId, text: &str) {
        let _ = self.port.send_private(user, text);
    }

    /// 命令回执：真人 → 私聊；`user == 0`（面板下发）→ 群里回，避免 chat not found。
    fn reply_to(&mut self, user: UserId, text: &str) {
        if user == 0 {
            self.say(text);
        } else {
            let _ = self.port.send_private(user, text);
        }
    }

    /// 大厅入座（命令与深链共用的唯一入口）。
    ///
    /// # Errors
    /// 已开局、重复入座、座位越界或被占、大厅满、引擎拒绝时返回人话原因。
    pub fn join_as_player(&mut self, user: UserId, seat: Option<Seat>) -> Result<Seat, String> {
        // 大厅、以及**终局之后的空档**都允许入座：否则打完一局后想换人的只能干等。
        if !matches!(self.state.phase(), Phase::Lobby | Phase::Finished) {
            return Err("本局已经开始，等下一局再来。".to_string());
        }
        if let Some(existing) = self.seat_of(user) {
            return Err(format!("你已经在 {existing} 号座位上。"));
        }
        let seats = self.state.board().seats();
        let seat = match seat {
            Some(0) => return Err(format!("座位号需在 1..={seats}。")),
            Some(s) if s > seats => return Err(format!("座位号需在 1..={seats}。")),
            Some(s) if self.users.contains_key(&s) => return Err(format!("{s} 号已被占用。")),
            Some(s) => s,
            None => (1..=seats)
                .find(|s| !self.users.contains_key(s) && !self.ai_seats.contains(s))
                .ok_or_else(|| format!("大厅已满（{seats} 人）。"))?,
        };
        self.seat(seat, user).map_err(|err| err.zh().to_string())?;
        // 「加入即默认禁言」：入座立刻收走文字权限（管理员豁免由 command_join 处理）。
        if !self.exempt.contains(&user) {
            self.port.restrict_text(self.chat, user, false);
        }
        Ok(seat)
    }

    /// 处理一条群命令；回复一律走私聊。
    ///
    /// 权限：`/start`、`/kick` 仅管理员；管理员能否入座由 [`AdminPlayerPolicy`] 决定。
    pub fn run_command(&mut self, user: UserId, is_admin: bool, text: &str) -> CommandOutcome {
        let Some(command) = commands::parse(text) else {
            if commands::looks_like_command(text) {
                let reply = "命令参数不对，/help 查看用法。".to_string();
                self.reply_to(user, &reply);
                return CommandOutcome::Refused(reply);
            }
            return CommandOutcome::Ignore;
        };
        let outcome = match command {
            Command::Help => CommandOutcome::Ok(commands::help_text().to_string()),
            Command::Status => CommandOutcome::Ok(self.status_text()),
            Command::Rules => CommandOutcome::Ok(self.rules_text()),
            Command::Doctor => self.command_doctor(user, is_admin),
            Command::UnlockAll => self.command_unlock_all(user, is_admin),
            // 计时类命令由房间层（`Room::try_timing_command`）优先拦截；走到这里说明角色层直调。
            Command::Extend(_) | Command::PauseTimer | Command::ResumeTimer => {
                CommandOutcome::Ok("计时命令由房间层执行".to_string())
            }
            Command::History => {
                CommandOutcome::Refused("战绩由房间层查询（需要持久化）。".to_string())
            }
            Command::Sheriff => self.command_sheriff(user),
            Command::AddAi(seat) => self.command_add_ai(is_admin, seat),
            Command::KickAi(seat) => self.command_kick_ai(is_admin, seat),
            Command::Badge(target) => self.command_badge(user, target),
            Command::Join(seat) => self.command_join(user, is_admin, seat),
            Command::Leave => self.command_leave(user),
            Command::Start => self.command_start(user, is_admin),
            Command::WolfKill(target) => {
                self.command_night(user, |seat| Action::WolfKill { seat, target })
            }
            Command::SeerCheck(target) => {
                self.command_night(user, |seat| Action::SeerCheck { seat, target })
            }
            Command::WitchSave => self.command_night(user, |seat| Action::WitchHeal { seat }),
            Command::WitchPoison(target) => {
                self.command_night(user, |seat| Action::WitchPoison { seat, target })
            }
            Command::Guard(target) => {
                self.command_night(user, |seat| Action::GuardProtect { seat, target })
            }
            Command::Shoot(target) => {
                self.command_night(user, |seat| Action::HunterShoot { seat, target })
            }
            Command::Explode => self.command_explode(user),
            Command::Pass => self.command_pass(user),
            Command::End => self.command_end(user, is_admin),
            Command::MyRole => self.command_my_role(user),
            Command::Kick(seat) => self.command_kick(user, is_admin, seat),
            Command::Vote(target) => self.command_vote(user, target),
            Command::Demo => self.command_demo(user, is_admin),
        };
        if let CommandOutcome::Ok(reply) | CommandOutcome::Refused(reply) = &outcome {
            self.reply_to(user, reply);
        }
        // `/doctor` 自己会把详细结果私聊出去，这里的 Ok 只是「已发送」回执。
        outcome
    }

    fn rules_text(&self) -> String {
        let board = self.state.board();
        let mut order: Vec<&'static str> = Vec::new();
        let mut counts: std::collections::BTreeMap<&'static str, usize> =
            std::collections::BTreeMap::new();
        for role in &board.roles {
            let name = role.zh();
            if !counts.contains_key(name) {
                order.push(name);
            }
            *counts.entry(name).or_insert(0) += 1;
        }
        let mut out = format!("🎲 板子：{}（{} 人）\n", board.name, board.seats());
        for name in order {
            out.push_str(&format!(
                "· {name} ×{}\n",
                counts.get(name).copied().unwrap_or(0)
            ));
        }
        let win = match board.win {
            werewolf_core::WinCondition::Side => "屠边：神职全灭或平民全灭即狼胜",
            werewolf_core::WinCondition::City => "屠城：非狼玩家全部死亡即狼胜",
        };
        out.push_str(&format!("胜负：好人放逐全部狼人；狼人{win}"));
        out
    }

    fn status_text(&self) -> String {
        let mut lines = vec![format!(
            "阶段：{} · 第 {} 天 · 结果：{}",
            self.state.phase().zh(),
            self.state.day(),
            self.state
                .result()
                .map_or("进行中".to_string(), |r| r.zh().to_string())
        )];
        if let Some(speaker) = self.state.speaker() {
            lines.push(format!("当前发言：{speaker} 号"));
        }
        lines.push(format!(
            "警长：{} · 存活 {} 人",
            self.state
                .sheriff()
                .map_or("无".to_string(), |s| format!("👑 {s} 号")),
            self.state.alive_seats().len()
        ));
        for seat in 1..=self.state.board().seats() {
            let who = self
                .users
                .get(&seat)
                .map_or_else(|| "空位".to_string(), |u| format!("用户 {u}"));
            let state = self.state.player(seat).map_or("未入座".to_string(), |p| {
                if !p.alive {
                    "已死亡".to_string()
                } else if p.left {
                    "已退群".to_string()
                } else {
                    "存活".to_string()
                }
            });
            lines.push(format!("{seat} 号：{who}（{state}）"));
        }
        lines.join("\n")
    }

    /// 夜间动作的统一入口：先把 Telegram 用户映射到座位，再交给主持层校验角色/阶段。
    fn command_night(
        &mut self,
        user: UserId,
        action_of: impl FnOnce(Seat) -> Action,
    ) -> CommandOutcome {
        let Some(seat) = self.seat_of(user) else {
            return CommandOutcome::Refused("你还没入座。".to_string());
        };
        // 错误由 run_command 统一私聊回执，避免重复两条。
        // 成功回执不能只说「已记录」——夜里在自己的段之外发指令，核心会静默拒绝，
        // 玩家会以为已经生效、然后整夜白过。这里显式比对夜段。
        match self.act(None, action_of(seat)) {
            Ok(_) => CommandOutcome::Ok(format!(
                "{seat} 号：已记录（{}）。",
                self.night_stage_label()
            )),
            Err(err) => CommandOutcome::Refused(err.zh()),
        }
    }

    /// 当前夜段的中文标签（非夜间阶段返回阶段名）。
    fn night_stage_label(&self) -> String {
        match self.state.phase() {
            Phase::Night => night_stage_zh(self.state.night_stage()).to_string(),
            _ => self.state.phase().zh().to_string(),
        }
    }

    /// `/pass`：放弃本阶段行动（狼空刀 / 女巫不用药 / 守卫空守 / 发言跳过）。
    /// `/explode`：狼人自爆（仅白天发言/投票阶段）。
    fn command_explode(&mut self, user: UserId) -> CommandOutcome {
        let Some(seat) = self.seat_of(user) else {
            return CommandOutcome::Refused("你还没有入座".to_string());
        };
        match self.act(Some(seat), Action::SelfExplode { seat }) {
            Ok(_) => CommandOutcome::Ok(format!("{seat} 号自爆，直接入夜")),
            Err(err) => CommandOutcome::Refused(err.zh()),
        }
    }

    fn command_pass(&mut self, user: UserId) -> CommandOutcome {
        let Some(seat) = self.seat_of(user) else {
            return CommandOutcome::Refused("你还没入座。".to_string());
        };
        match self.state.phase() {
            Phase::Night => {
                let role = self.state.player(seat).map(|p| p.role);
                if role == Some(Role::Wolf) {
                    match self.act(None, Action::WolfKill { seat, target: None }) {
                        Ok(_) => CommandOutcome::Ok("已记录：狼队空刀。".to_string()),
                        Err(err) => CommandOutcome::Refused(err.zh()),
                    }
                } else {
                    CommandOutcome::Ok("已记录：本轮不行动。".to_string())
                }
            }
            Phase::LastWords | Phase::Dawn if self.state.pending_hunter() == Some(seat) => {
                // 猎人遗言/天亮窗口被开枪挂起：`/pass` 等价于放弃开枪。
                match self.act(None, Action::HunterShoot { seat, target: None }) {
                    Ok(_) => CommandOutcome::Ok("已放弃开枪。".to_string()),
                    Err(err) => CommandOutcome::Refused(err.zh()),
                }
            }
            Phase::Speaking
            | Phase::PkSpeaking
            | Phase::LastWords
            | Phase::Dawn
            | Phase::SheriffSpeech => self.command_end(user, false),
            Phase::Badge => {
                let Some(seat) = self.seat_of(user) else {
                    return CommandOutcome::Refused("你还没入座。".to_string());
                };
                self.command_badge(user, {
                    let _ = seat;
                    None
                })
            }
            _ => CommandOutcome::Refused("当前阶段没有可放弃的行动。".to_string()),
        }
    }

    /// `/sheriff`：上警/退水（第 1 天报名阶段）。
    fn command_sheriff(&mut self, user: UserId) -> CommandOutcome {
        let Some(seat) = self.seat_of(user) else {
            return CommandOutcome::Refused("你还没入座。".to_string());
        };
        let run = !self.state.sheriff_candidates().contains(&seat);
        match self.act(None, Action::SheriffRun { seat, run }) {
            Ok(_) => CommandOutcome::Ok(if run {
                format!("{seat} 号：上警。")
            } else {
                format!("{seat} 号：退水。")
            }),
            Err(err) => CommandOutcome::Refused(err.zh()),
        }
    }

    /// `/addai [座位]`：大厅里加一个 AI 玩家（ASTR 的「小咪加入」对应物）。
    fn command_add_ai(&mut self, is_admin: bool, seat: Option<Seat>) -> CommandOutcome {
        if !is_admin {
            return CommandOutcome::Refused("只有管理员能加 AI 玩家。".to_string());
        }
        if !matches!(self.state.phase(), Phase::Lobby | Phase::Finished) {
            return CommandOutcome::Refused("只能在开局前加 AI。".to_string());
        }
        let seat = match seat {
            Some(seat) => seat,
            None => (1..=self.state.board().seats())
                .find(|s| !self.users.contains_key(s) && !self.ai_seats.contains(s))
                .unwrap_or(0),
        };
        if seat == 0 {
            return CommandOutcome::Refused("没有空座位了。".to_string());
        }
        match self.seat_ai(seat) {
            Ok(()) => CommandOutcome::Ok(format!("🤖 {seat} 号已由 AI 入座。")),
            Err(err) => CommandOutcome::Refused(err.zh().to_string()),
        }
    }

    /// `/kickai 座位`：大厅里移除 AI 玩家。
    fn command_kick_ai(&mut self, is_admin: bool, seat: Seat) -> CommandOutcome {
        if !is_admin {
            return CommandOutcome::Refused("只有管理员能移出 AI。".to_string());
        }
        if !matches!(self.state.phase(), Phase::Lobby | Phase::Finished) {
            return CommandOutcome::Refused("只能在开局前移出 AI。".to_string());
        }
        if !self.ai_seats.contains(&seat) {
            return CommandOutcome::Refused(format!("{seat} 号不是 AI。"));
        }
        match self.state.apply(Action::Leave { seat }) {
            Ok(events) => {
                self.ai_seats.remove(&seat);
                self.release_voice(seat);
                self.flush_after_action(Some(&events));
                CommandOutcome::Ok(format!("🤖 已移出 {seat} 号 AI。"))
            }
            Err(err) => CommandOutcome::Refused(err.zh().to_string()),
        }
    }

    /// `/badge 座位|0`：死亡警长移交警徽或撕毁。
    fn command_badge(&mut self, user: UserId, target: Option<Seat>) -> CommandOutcome {
        let Some(seat) = self.seat_of(user) else {
            return CommandOutcome::Refused("你还没入座。".to_string());
        };
        match self.act(
            None,
            Action::BadgeTransfer {
                from: seat,
                to: target,
            },
        ) {
            Ok(_) => CommandOutcome::Ok(match target {
                Some(t) => format!("警徽移交给 {t} 号。"),
                None => "警徽已撕毁。".to_string(),
            }),
            Err(err) => CommandOutcome::Refused(err.zh()),
        }
    }

    /// `/end`：结束自己的发言；投票阶段管理员 = 提前关票。
    fn command_end(&mut self, user: UserId, is_admin: bool) -> CommandOutcome {
        let phase = self.state.phase();
        if matches!(
            phase,
            Phase::Voting | Phase::PkVoting | Phase::SheriffVoting
        ) {
            if !is_admin {
                return CommandOutcome::Refused("只有管理员能提前结束投票。".to_string());
            }
            return if self.poll_open() {
                match self.close_poll() {
                    Ok(_) => CommandOutcome::Ok("已提前关票结算。".to_string()),
                    Err(err) => CommandOutcome::Refused(err.zh()),
                }
            } else {
                CommandOutcome::Refused("现在没有进行中的投票。".to_string())
            };
        }
        if !matches!(
            phase,
            Phase::Speaking
                | Phase::PkSpeaking
                | Phase::LastWords
                | Phase::Dawn
                | Phase::SheriffSpeech
        ) {
            return CommandOutcome::Refused("现在不是发言阶段。".to_string());
        }
        let Some(seat) = self.seat_of(user) else {
            return CommandOutcome::Refused("你还没入座。".to_string());
        };
        let speaker = self.speaker();
        if !is_admin && speaker != Some(seat) {
            return CommandOutcome::Refused(format!(
                "现在不是你的发言轮次（当前：{}）。",
                speaker.map_or("无人".to_string(), |s| format!("{s} 号"))
            ));
        }
        match self.advance() {
            Ok(_) => CommandOutcome::Ok("已结束发言，交给下一位。".to_string()),
            Err(GameError::PendingHunter(hunter)) => CommandOutcome::Refused(format!(
                "{hunter} 号猎人还没开枪：先用 /shoot 座位（或 /shoot 放弃），再 /end。"
            )),
            Err(err) => CommandOutcome::Refused(err.zh()),
        }
    }

    /// `/my`：私聊本人身份卡 + 当前阶段能做什么（不泄漏他人）。
    fn command_my_role(&mut self, user: UserId) -> CommandOutcome {
        let Some(seat) = self.seat_of(user) else {
            return CommandOutcome::Refused("你还没入座。".to_string());
        };
        let Some(player) = self.state.player(seat) else {
            return CommandOutcome::Refused("你还没入座。".to_string());
        };
        let Some(mut text) = self.identity_card(seat) else {
            return CommandOutcome::Refused("你还没入座。".to_string());
        };
        text = text.replace(
            "夜里和狼队友一起刀人；白天可以自爆（/explode）。",
            "夜里和狼队友一起刀人（/kill 座位）；白天可以自爆（/explode）。",
        );
        text.push_str(if player.alive {
            "\n状态：存活"
        } else {
            "\n状态：已出局"
        });
        // 当前阶段能做什么：只提示本人，绝不泄漏他人信息。
        let phase = self.state.phase();
        let hint = match phase {
            Phase::Night => match player.role {
                Role::Wolf => Some("🌙 现在是夜晚：私聊 /kill 座位 选刀（可改）。".to_string()),
                Role::Seer => Some("🌙 现在是夜晚：私聊 /check 座位 查验。".to_string()),
                Role::Witch => {
                    let knife = self
                        .state
                        .night()
                        .knife
                        .map_or_else(|| "狼人尚未落刀".to_string(), |t| format!("刀口：{t} 号"));
                    Some(format!(
                        "🌙 现在是夜晚：私聊 /save 救人 或 /poison 座位 毒人（同夜只能用一瓶）；{knife}。"
                    ))
                }
                Role::Guard => {
                    Some("🌙 现在是夜晚：私聊 /guard 座位 守护（不能连守）。".to_string())
                }
                _ => None,
            },
            Phase::Voting | Phase::PkVoting => {
                Some("🗳 投票进行中：私聊 /vote 座位，或在群里点选项。".to_string())
            }
            Phase::SheriffVoting => {
                Some("🗳 上警投票进行中：私聊 /vote 座位，或在群里点选项。".to_string())
            }
            Phase::SheriffRun => {
                Some("🎖 上警竞选：/sheriff 上警，/werewolf withdraw 退水。".to_string())
            }
            _ => None,
        };
        if let Some(hint) = hint {
            text.push('\n');
            text.push_str(&hint);
        }
        if self.state.speaker() == Some(seat) {
            text.push_str("\n🎤 现在轮到你说话。");
        }
        CommandOutcome::Ok(text)
    }

    fn command_join(&mut self, user: UserId, is_admin: bool, seat: Option<Seat>) -> CommandOutcome {
        if is_admin && self.admin_policy == AdminPlayerPolicy::Reject {
            return CommandOutcome::Refused(
                "管理员默认不参与游戏（admin_player_policy = reject）。".to_string(),
            );
        }
        // 先登记豁免再入座：入座即禁言，管理员不能被 Bot 限制，必须跳过这次调用。
        if is_admin {
            self.exempt.insert(user);
        }
        match self.join_as_player(user, seat) {
            Ok(seat) => {
                if is_admin {
                    self.port.send_private(
                        user,
                        "ℹ️ 你是群管理员/群主：Telegram 不允许 Bot 禁言管理员，\
                         本局你不会被禁言（发言窗口只作提示）。想体验完整禁言请用小号，\
                         或把 perm.admin_player_policy 设为 reject。",
                    );
                }
                if self.port.send_private(
                    user,
                    &format!(
                        "已入座 {seat} 号。\n\
                             开局：私聊我发 /start（空位会自动由 AI 补齐，不用等满人）。\n\
                             群里会被禁言，轮到你发言时才解禁；身份看 /my，规则看 /rules。"
                    ),
                ) {
                    // 入座回执能发出去 = 私聊可达，直接记为预检通过（无需额外骚扰消息）。
                    self.note_dm(user);
                } else {
                    // 用户还没私聊过 Bot：私聊发不进去，身份卡也会丢——在群里点名提示。
                    self.port.send_text(
                        self.chat,
                        &format!(
                            "⚠️ {seat} 号座位已入座，但该玩家还没私聊机器人：\
                             请先私聊 Bot 发送 /start，否则开局收不到身份卡。"
                        ),
                    );
                }
                CommandOutcome::Ok(format!("已入座 {seat} 号。"))
            }
            Err(reason) => CommandOutcome::Refused(reason),
        }
    }

    fn command_leave(&mut self, user: UserId) -> CommandOutcome {
        let Some(seat) = self.seat_of(user) else {
            return CommandOutcome::Refused("你还没入座。".to_string());
        };
        // 允许离座的阶段：大厅、终局之后、以及尚未开局的「准备态」。
        // 绝不能只认 Lobby：终局后大厅是空的，玩家想换人反而被永久锁死（实测踩过）。
        if !matches!(self.state.phase(), Phase::Lobby | Phase::Finished) {
            return CommandOutcome::Refused(
                "开局后不能离座；要退出请直接退群（按弃权处理）。".to_string(),
            );
        }
        match self.state.apply(Action::Leave { seat }) {
            Ok(events) => {
                self.release_voice(seat);
                self.users.remove(&seat);
                self.flush_after_action(Some(&events));
                CommandOutcome::Ok(format!("已离开 {seat} 号。"))
            }
            Err(err) => CommandOutcome::Refused(err.zh().to_string()),
        }
    }

    fn command_start(&mut self, _user: UserId, is_admin: bool) -> CommandOutcome {
        // 管理员随时可开局；**满员后任何玩家**都能开（避免管理员不在线就卡死）。
        // 满员 = 真人座位 + AI 补位座位（AI 也是玩家，否则补位局永远开不了）。
        let seats = usize::from(self.state.board().seats());
        let full = self.users.len() + self.ai_seats.len() == seats;
        if !is_admin && !full {
            return CommandOutcome::Refused(format!(
                "只有管理员能开局；或等满 {seats} 人后任意玩家开（当前 {}/{seats}）。",
                self.users.len() + self.ai_seats.len()
            ));
        }
        // 大厅可以开；**终局后也可以直接再开一局**（内部会 reset_round）。
        if !matches!(self.state.phase(), Phase::Lobby | Phase::Finished) {
            return CommandOutcome::Refused("本局已经在进行中。".to_string());
        }
        let seed = seed_from_clock();
        match self.start(seed) {
            Ok(()) => CommandOutcome::Ok("开局！身份已私聊下发，入夜请闭眼。".to_string()),
            Err(err) => CommandOutcome::Refused(err.zh().to_string()),
        }
    }

    /// 某人退群：座位交给状态机按「弃权」处理，本桌侧同步清理。
    ///
    /// - 大厅/终局：直接撤座；
    /// - 局中：`do_leave` 把它标成弃权，并清掉所有指向他的悬空引用
    ///   （发言权、猎人待开枪、警徽、上警/PK 名单、票箱）；
    /// - 若他正被禁言在册，台账也要抹掉，避免退群后还挂着一个永久的「待解禁」。
    ///
    /// 返回被处理的座位；不在本桌则 `None`。
    pub fn member_left(&mut self, user: UserId) -> Option<Seat> {
        let seat = self.seat_of(user)?;
        match self.state.apply(Action::Leave { seat }) {
            Ok(events) => {
                self.release_voice(seat);
                self.users.remove(&seat);
                self.ai_seats.remove(&seat);
                self.exempt.remove(&user);
                self.flush_after_action(Some(&events));
                self.say(&format!("{seat} 号已退群，本局按弃权处理。"));
                Some(seat)
            }
            Err(err) => {
                tracing::warn!(seat, error = err.zh(), "退群处理失败");
                None
            }
        }
    }

    fn command_kick(&mut self, _user: UserId, is_admin: bool, seat: Seat) -> CommandOutcome {
        if !is_admin {
            return CommandOutcome::Refused("只有管理员能踢人。".to_string());
        }
        if !matches!(self.state.phase(), Phase::Lobby | Phase::Finished) {
            return CommandOutcome::Refused("只能在开局前踢人。".to_string());
        }
        if !self.users.contains_key(&seat) && self.ai_seats.contains(&seat) {
            // AI 座位没有 Telegram 用户：走同一条撤座路径，只是不私聊。
            return self.command_kick_ai(is_admin, seat);
        }
        let Some(user) = self.users.get(&seat).copied() else {
            return CommandOutcome::Refused(format!("{seat} 号没有玩家。"));
        };
        match self.state.apply(Action::Leave { seat }) {
            Ok(events) => {
                self.release_voice(seat);
                self.users.remove(&seat);
                self.flush_after_action(Some(&events));
                self.port
                    .send_private(user, &format!("你已被移出 {seat} 号座位。"));
                CommandOutcome::Ok(format!("已移出 {seat} 号。"))
            }
            Err(err) => CommandOutcome::Refused(err.zh().to_string()),
        }
    }

    fn command_demo(&mut self, _user: UserId, is_admin: bool) -> CommandOutcome {
        if !is_admin {
            return CommandOutcome::Refused("演示局仅管理员可用。".to_string());
        }
        if !self.demo_allowed {
            return CommandOutcome::Refused("演示局未开启（ai.demo_mode = false）。".to_string());
        }
        if !matches!(self.state.phase(), Phase::Lobby | Phase::Finished) {
            return CommandOutcome::Refused("当前不是大厅阶段。".to_string());
        }
        let filled = match self.fill_with_ai(usize::MAX) {
            Ok(n) => n,
            Err(err) => return CommandOutcome::Refused(err.zh().to_string()),
        };
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(1);
        match self.start(seed) {
            Ok(()) => {
                let msg =
                    format!("🤖 演示局开始：{filled} 个空位由 AI 补位（全 AI 对局可在面板看推演）");
                self.say(&msg);
                CommandOutcome::Ok(format!("演示局已开始（AI 补位 {filled}）"))
            }
            Err(err) => CommandOutcome::Refused(err.zh().to_string()),
        }
    }

    /// `/unlock-all`：解除本局全部玩家的个体限制（仅管理员）。
    ///
    /// 用于 Bot 崩溃/被踢/强杀后残留禁言的兜底；正常阶段推进不受影响。
    pub fn unlock_all(&mut self) -> usize {
        let chat = self.chat;
        let users = &self.users;
        let voice = &mut self.voice;
        let mut bridge = SeatBridge {
            port: &mut self.port,
            chat,
            users,
            exempt: &self.exempt,
        };
        voice.restore_all(&mut bridge)
    }

    /// 恢复态的**首拍**对齐：只解禁，不再重新禁言。
    ///
    /// 崩溃/断电重启时上一轮留下的限制状态无人清理，`sweep_stale_mutes` 会按台账
    /// 解禁，但房间线程的首拍若再按阶段 `reconcile_voice`，会把解禁又盖回去
    /// （`Night`/`Voting`/`Finished` 全禁），玩家直到管理员手动 `/unlock-all` 都出不来。
    /// 所以恢复后的第一次对齐走这一条：**所有人先放开**，之后由正常流程
    /// （阶段推进 / 下一条消息）重新收权——多放几秒的发言权，比永久禁言安全得多。
    #[must_use]
    pub fn release_all_on_restore(&mut self) -> usize {
        let chat = self.chat;
        let users = &self.users;
        let voice = &mut self.voice;
        // 记忆里没记过的座位 `restore_all` 不会碰，所以先按真实用户全量下发一次解禁，
        // 再把 VoiceEngine 的记忆整体归零（`enter` 之后会按阶段收权）。
        let mut released = 0usize;
        for (seat, user) in users.iter() {
            if self.exempt.contains(user) {
                continue;
            }
            self.port.restrict_text(chat, *user, true);
            released += 1;
            let _ = seat;
        }
        let mut bridge = SeatBridge {
            port: &mut self.port,
            chat,
            users,
            exempt: &self.exempt,
        };
        voice.restore_all(&mut bridge);
        released
    }

    /// 按**真实状态**对齐禁言：toward-lock 一律禁言全部未豁免玩家（不论我们以为他们是什么状态），
    /// toward-unlock 先解禁再按当前阶段重新施加。
    ///
    /// 与常规 `flush_after_action` 的区别：VoiceEngine 的记忆可能已经和 Telegram
    /// 实际不同步（重启/崩溃/手动改权限），这里不看记忆、全部重发一次。
    /// 返回 `(下发禁言, 下发解禁)` 次数。
    pub fn reconcile_voice(&mut self) -> (usize, usize) {
        let chat = self.chat;
        let users = self.users.clone();
        let exempt = self.exempt.clone();
        let mut muted = 0usize;
        let mut freed = 0usize;
        let phase = self.state.phase();
        let speaker = self.state.speaker();
        // 第一轮：把「不是当前发言人」的全部禁言（含记忆里以为已禁言的）；
        // 当前发言人按阶段规则解禁。这样任何残留限制都会被强制归一。
        for (seat, user) in &users {
            if exempt.contains(user) {
                continue;
            }
            let can_speak = match phase {
                Phase::Lobby => true,
                Phase::LastWords
                | Phase::Speaking
                | Phase::PkSpeaking
                | Phase::SheriffSpeech
                | Phase::Badge => speaker == Some(*seat),
                Phase::Finished
                | Phase::Night
                | Phase::Dawn
                | Phase::Voting
                | Phase::PkVoting
                | Phase::SheriffRun
                | Phase::SheriffVoting => false,
            };
            self.port.restrict_text(chat, *user, can_speak);
            if can_speak {
                freed += 1;
            } else {
                muted += 1;
            }
        }
        // VoiceEngine 的记忆跟着更新，避免下一轮重复下发。
        let mut bridge = SeatBridge {
            port: &mut self.port,
            chat,
            users: &self.users,
            exempt: &self.exempt,
        };
        self.voice.enter(phase, speaker, &mut bridge);
        (muted, freed)
    }

    fn command_unlock_all(&mut self, _user: UserId, is_admin: bool) -> CommandOutcome {
        if !is_admin {
            return CommandOutcome::Refused("解除禁言仅管理员可用。".to_string());
        }
        let n = self.unlock_all();
        let msg = format!("🔓 已解除 {n} 名玩家的发言限制。");
        self.say(&msg);
        CommandOutcome::Ok(msg)
    }

    /// `/doctor`：逐项验证 Bot 在本群的能力，结果**私聊**给管理员。
    ///
    /// 端口层失败只记日志不返回错误，所以每项只报「已发起」或「无法验证」；
    /// 真实失败请看 `WEREWOLF_LOG=warn` 下的端口日志。
    fn command_doctor(&mut self, user: UserId, is_admin: bool) -> CommandOutcome {
        if !is_admin {
            return CommandOutcome::Refused("权限自检仅管理员可用。".to_string());
        }
        let mut lines = vec!["🩺 权限自检（失败项请看日志）".to_string()];
        match self.port.send_text(self.chat, "🩺 自检探针（即将撤回）") {
            Some(id) => {
                self.port.delete_message(self.chat, id);
                lines.push("✅ 发消息 + 撤回：已发起".to_string());
            }
            None => lines.push("⚠️ 发消息未返回 id，撤回能力无法验证".to_string()),
        }
        if self.seat_of(user).is_some() {
            self.port.restrict_text(self.chat, user, false);
            self.port.restrict_text(self.chat, user, true);
            lines.push("✅ 禁言/解禁往返：已发起（若仍被禁言，检查管理员豁免）".to_string());
        } else {
            lines.push("⚠️ 管理员未入座：跳过禁言探测（不打扰群友）".to_string());
        }
        let poll = self
            .port
            .create_poll(self.chat, "🩺 自检投票（立即关闭）", &["OK".to_string()]);
        self.port.stop_poll(self.chat, poll);
        lines.push(format!("✅ 投票创建 + 关闭：已发起（id {poll}）"));
        let _ = self.port.send_private(user, &lines.join("\n"));
        CommandOutcome::Ok("自检结果已私聊发送。".to_string())
    }

    fn command_vote(&mut self, user: UserId, target: Option<Seat>) -> CommandOutcome {
        let Some(seat) = self.seat_of(user) else {
            return CommandOutcome::Refused("你不在本局中。".to_string());
        };
        if target.is_none() && !self.allow_abstain {
            return CommandOutcome::Refused("本局不允许弃票，请 /vote 座位。".to_string());
        }
        match self.act(Some(seat), Action::Vote { seat, target }) {
            Ok(_) => CommandOutcome::Ok(match target {
                Some(t) => format!("已投 {t} 号。"),
                None => "已弃票。".to_string(),
            }),
            Err(err) => CommandOutcome::Refused(err.zh().to_string()),
        }
    }

    /// 推进到下一阶段（计时器用；不携带玩家动作）。
    ///
    /// # Errors
    /// 引擎拒绝推进时透传 [`GameError`]。
    pub fn advance(&mut self) -> Result<Vec<GameEvent>, GameError> {
        self.act(None, Action::Advance)
    }

    /// 当前是否有进行中的 Poll。
    #[must_use]
    pub fn has_poll(&self) -> bool {
        self.poll.is_some()
    }

    /// 当前投票（投票人 → 目标；未投票/弃票不出现在结果里）。
    #[must_use]
    pub fn current_votes(&self) -> Vec<(Seat, Seat)> {
        self.poll
            .as_ref()
            .map(|session| {
                session
                    .votes
                    .to_votes()
                    .into_iter()
                    .filter_map(|vote| vote.target.map(|target| (vote.seat, target)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 当前投票是否还开着。
    pub fn poll_open(&self) -> bool {
        self.poll.is_some()
    }

    /// 往群里发一条主持文本。
    pub fn say(&mut self, text: &str) {
        let _ = self.port.send_text(self.chat, text);
    }

    /// 状态板文本：阶段、天数、存活/出局座位、本阶段限时（不泄漏任何身份）。
    #[must_use]
    pub fn render_board(&self, window: Option<u64>) -> String {
        let state = &self.state;
        let phase = state.phase();
        let phase_text = if phase == Phase::Night {
            format!("黑夜 · {}", night_stage_zh(state.night_stage()))
        } else {
            phase.zh().to_string()
        };
        let alive: Vec<String> = state
            .alive_seats()
            .iter()
            .map(ToString::to_string)
            .collect();
        let dead: Vec<String> = (1..=state.board().seats())
            .filter(|seat| !state.alive_seats().contains(seat))
            .map(|seat| seat.to_string())
            .collect();
        let total = state.board().seats();
        let time = window.map_or_else(|| "—".to_string(), |secs| format!("{secs}s"));
        format!(
            "🐺 狼人杀 · 第 {} 天 · {}\n\
             存活 {}/{}：{}\n\
             警长：{}\n\
             出局：{}\n\
             本阶段限时：{}",
            state.day(),
            phase_text,
            alive.len(),
            total,
            alive.join(" "),
            state
                .sheriff()
                .map_or("无".to_string(), |s| format!("👑 {s} 号")),
            if dead.is_empty() {
                "无".to_string()
            } else {
                dead.join(" ")
            },
            time,
        )
    }

    /// 刷新状态板：首次发送并记住 message id，之后原地编辑。
    pub fn refresh_board(&mut self, window: Option<u64>) {
        let text = self.render_board(window);
        match self.board {
            Some(id) => self.port.edit_text(self.chat, id, &text),
            None => self.board = self.port.send_board(self.chat, &text),
        }
    }

    /// 在当前阶段发起 Poll 投票；非投票阶段返回 `None`。
    pub fn open_poll(&mut self) -> Option<(PollId, PollPlan)> {
        let plan = match self.state.phase() {
            Phase::Voting => PollPlan::exile(&self.state.alive_seats(), self.state.day()),
            Phase::SheriffVoting => PollPlan::sheriff(self.state.sheriff_candidates()),
            Phase::PkVoting => PollPlan::pk(self.state.pk_candidates()),
            _ => return None,
        };
        if plan.is_empty() {
            return None;
        }
        // 原生 Poll 最多 10 个选项；11+ 或强制按钮时改用内联按钮，计票走同一条 vote 路径。
        let use_poll = self.vote_mode != VoteMode::Buttons && plan.len() <= POLL_OPTION_LIMIT;
        // 投票阶段的玩家大多处于禁言：**按钮永远发**（点按钮不需要发言权限），
        // 原生 Poll 只是锦上添花；小接口/代理不支持 sendPoll 时也不会卡死。
        {
            let buttons: Vec<(String, String)> = plan
                .seats()
                .iter()
                .map(|seat| {
                    (
                        format!("{seat} 号"),
                        format!("{CALLBACK_PREFIX}{}:{seat}", self.chat),
                    )
                })
                .collect();
            let seats_line: String = plan
                .seats()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            let text = if self.vote_mode == VoteMode::Buttons {
                format!(
                    "🗳 {}（按 vote.mode=buttons 配置，点按钮投票或群里发 /vote 座位）\n可选：{seats_line}",
                    plan.question()
                )
            } else if plan.len() > POLL_OPTION_LIMIT {
                format!(
                    "🗳 {}（候选超过 10，改用按钮投票或 /vote 座位；可重复点击改票）\n可选：{seats_line}",
                    plan.question()
                )
            } else {
                format!(
                    "🗳 {}（点按钮或群里发 /vote 座位均可；可重复点击改票；消息被刷走就直接发 /vote 座位）\n可选：{seats_line}",
                    plan.question()
                )
            };
            self.port.send_buttons(self.chat, &text, &buttons);
        }
        tracing::info!(
            chat = self.chat,
            phase = ?self.state.phase(),
            mode = ?self.vote_mode,
            options = plan.len(),
            use_poll,
            "开启投票"
        );
        let id = if use_poll {
            self.port
                .create_poll(self.chat, plan.question(), &plan.labels())
        } else {
            // 按钮已在上面统一发出（见 use_poll 分支上方的 send_buttons）。
            0
        };
        // 上一场 Poll 没关就覆盖会让群里那个按钮永远可点、回票被静默丢弃。
        if let Some(old) = self.poll.take() {
            if old.id != 0 {
                self.port.stop_poll(self.chat, old.id);
            }
        }
        self.poll = Some(PollSession {
            id,
            plan: plan.clone(),
            votes: PollVotes::new(),
            phase: self.state.phase(),
        });
        Some((id, plan))
    }

    /// 处理一次内联按钮点击：`target` 必须是当前选项表里的座位。
    ///
    /// 非法点击会私聊提示原因（不静默），合法点击覆盖该座位上一票。
    pub fn record_button_vote(&mut self, user: UserId, target: Seat) -> bool {
        let Some(seat) = self
            .users
            .iter()
            .find(|(_, u)| **u == user)
            .map(|(s, _)| *s)
        else {
            let _ = self.port.send_private(user, "你还没入座，不能投票。");
            return false;
        };
        let Some(session) = self.poll.as_mut() else {
            let _ = self.port.send_private(user, "现在没有进行中的投票。");
            return false;
        };
        if !session.plan.seats().contains(&target) {
            self.port
                .send_private(user, &format!("{target} 号不在本次投票候选里。"));
            return false;
        }
        let Some(index) = session.plan.seats().iter().position(|s| *s == target) else {
            return false;
        };
        if session
            .votes
            .record(seat, &[index], &session.plan)
            .is_some()
        {
            let _ = self.port.send_private(
                user,
                &format!("已记录你的票：{target} 号（可再次点击改票）。"),
            );
            true
        } else {
            self.port
                .send_private(user, "这张票无效（可能你已出局或该座位不可投）。");
            false
        }
    }

    /// 处理一条 `PollAnswer`；返回是否被接受（非法选项/无进行中的投票 → `false`）。
    pub fn record_poll_answer(&mut self, user: UserId, choices: &[usize]) -> bool {
        let Some(seat) = self
            .users
            .iter()
            .find(|(_, u)| **u == user)
            .map(|(s, _)| *s)
        else {
            return false;
        };
        self.record_poll_answer_seat(seat, choices)
    }

    /// 当前投票的候选座位（没有进行中的投票 → `None`）。
    #[must_use]
    pub fn poll_candidates(&self) -> Option<Vec<Seat>> {
        self.poll.as_ref().map(|s| s.plan.seats().to_vec())
    }

    /// 按**座位**记票（AI 座位没有 Telegram 用户，走这条）。
    pub fn record_poll_answer_seat(&mut self, seat: Seat, choices: &[usize]) -> bool {
        let phase = self.state.phase();
        let Some(session) = self.poll.as_mut() else {
            return false;
        };
        // 上一阶段残留的按钮点回来：票属于旧场，直接丢弃。
        if session.phase != phase {
            return false;
        }
        session.votes.record(seat, choices, &session.plan).is_some()
    }

    /// 当前是否有进行中的投票。
    #[must_use]
    pub fn poll_in_phase(&self, phase: werewolf_core::Phase) -> bool {
        self.poll
            .as_ref()
            .is_some_and(|session| session.phase == phase)
    }

    /// 丢弃残留投票（不发结算、不推进阶段）：阶段已切换时用。
    pub fn abort_poll(&mut self) {
        if let Some(session) = self.poll.take() {
            if session.id != 0 {
                self.port.stop_poll(self.chat, session.id);
            }
        }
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
        if session.id != 0 {
            self.port.stop_poll(self.chat, session.id);
        }
        let votes = session.votes.to_votes();
        if !votes.is_empty() {
            // 按钮票没有 Poll 记录，这里补一条公开的小结（R14：投票不保密）。
            let detail: Vec<String> = votes
                .iter()
                .map(|vote| match vote.target {
                    Some(target) => format!("{}→{target}", vote.seat),
                    None => format!("{}→弃", vote.seat),
                })
                .collect();
            let text = format!("投票结果：{}", detail.join("、"));
            self.port.send_text(self.chat, &text);
        }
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
        if self.exempt.contains(&user) {
            // 管理员玩家：Bot 无权禁言，也不做撤回（否则等于单向处罚）。
            return HandleMessage::Allowed { remaining: None };
        }
        match self.voice.on_message(seat) {
            MessageVerdict::Allowed { remaining } => HandleMessage::Allowed { remaining },
            MessageVerdict::Muted => {
                let count = self.warnings.entry(seat).or_insert(0);
                *count += 1;
                let warnings = *count;
                let (chat, user) = (self.chat, user);
                if self.enforce_delete {
                    self.port.delete_message(chat, message);
                }
                let _ = self.port.send_private(
                    user,
                    if self.enforce_delete {
                        "现在还没轮到你发言，消息已撤回；轮到你会通知你。"
                    } else {
                        "现在还没轮到你发言；轮到你会通知你。"
                    },
                );
                HandleMessage::Muted { warnings }
            }
            MessageVerdict::OutOfQuota => {
                let (chat, user) = (self.chat, user);
                if self.enforce_delete {
                    self.port.delete_message(chat, message);
                }
                let _ = self.port.send_private(
                    user,
                    if self.enforce_delete {
                        "本轮发言条数已用完，消息已撤回。"
                    } else {
                        "本轮发言条数已用完。"
                    },
                );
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
        let mut unreachable: Vec<Seat> = Vec::new();
        if let Some(events) = events {
            for ev in events {
                if !self.route(ev) {
                    if let Visibility::Seat(seat) = ev.visibility {
                        // AI 座位没有 Telegram 用户，本来就不该私聊；不算“收不到”。
                        if !self.ai_seats.contains(&seat) {
                            unreachable.push(seat);
                        }
                    }
                }
            }
        }
        if !unreachable.is_empty() {
            unreachable.sort_unstable();
            unreachable.dedup();
            let seats: Vec<String> = unreachable.iter().map(ToString::to_string).collect();
            let _ = self.port.send_text(
                self.chat,
                &format!(
                    "⚠️ {} 号收不到私聊消息（身份卡/查验/夜间提示）：请对应玩家私聊机器人发送 /start。",
                    seats.join("、")
                ),
            );
        }
        let phase = self.state.phase();
        if !matches!(phase, Phase::Voting | Phase::PkVoting) {
            // 阶段被抢跑离开投票（自爆/提前关票等）：先把还在 Telegram 里的
            // 原生投票关掉，避免群友对着一个「已失效」的投票继续点。
            if let Some(session) = self.poll.take() {
                if session.id != 0 {
                    self.port.stop_poll(self.chat, session.id);
                }
            }
        }
        let speaker = self.state.speaker();
        let mut bridge = SeatBridge {
            port: &mut self.port,
            chat: self.chat,
            users: &self.users,
            exempt: &self.exempt,
        };
        self.voice.enter(phase, speaker, &mut bridge);
        // 警长竞选阶段全员禁言，文本命令发不出去：发一次内联按钮（点按钮不需要发言权限）。
        if phase == Phase::SheriffRun {
            if !self.sheriff_hinted {
                self.sheriff_hinted = true;
                let chat = self.chat;
                let data_run = format!("ws:{chat}:run");
                let data_out = format!("ws:{chat}:out");
                let _ = self.port.send_buttons(
                    chat,
                    "🎖 警长竞选开始：存活玩家点下方按钮「上警」或「退水」（禁言中也能点，再点一次可退水）。",
                    &[
                        ("上警".to_string(), data_run),
                        ("退水".to_string(), data_out),
                    ],
                );
                // send_buttons 返回 Option<MessageId>（旧接口的投票用法），这里只关心是否发出。
            }
        } else {
            self.sheriff_hinted = false;
        }
        if phase == Phase::Finished {
            self.warnings.clear();
        }
    }

    /// 路由一条事件，返回是否送达（私聊失败可用于提示“该玩家没 /start”）。
    fn route(&mut self, ev: &GameEvent) -> bool {
        let chat = self.chat;
        match ev.visibility {
            Visibility::Public => {
                let _ = self.port.send_text(chat, &ev.text);
                true
            }
            Visibility::Judge => {
                let _ = self.port.send_text(chat, &ev.text);
                true
            }
            Visibility::Seat(seat) => {
                if let Some(user) = self.users.get(&seat).copied() {
                    return self.port.send_private(user, &ev.text);
                }
                false
            }
            Visibility::Wolves => {
                let wolves: Vec<UserId> = self
                    .state
                    .players()
                    .iter()
                    .filter(|p| p.role == Role::Wolf)
                    .filter_map(|p| self.users.get(&p.seat).copied())
                    .collect();
                let mut delivered = false;
                for user in wolves {
                    delivered |= self.port.send_private(user, &ev.text);
                }
                delivered
            }
        }
    }
}

#[cfg(test)]
mod poll_regression_tests {
    use super::*;

    #[derive(Clone, Default)]
    struct NullBot;

    impl BotPort for NullBot {
        fn send_text(&mut self, _chat: ChatId, _text: &str) -> Option<MessageId> {
            Some(1)
        }

        fn send_private(&mut self, _user: UserId, _text: &str) -> bool {
            true
        }

        fn restrict_text(&mut self, _chat: ChatId, _user: UserId, _restricted: bool) -> bool {
            true
        }

        fn delete_message(&mut self, _chat: ChatId, _message_id: MessageId) {}

        fn create_poll(&mut self, _chat: ChatId, _q: &str, _options: &[String]) -> PollId {
            0
        }

        fn stop_poll(&mut self, _chat: ChatId, _poll_id: PollId) {}
    }

    #[test]
    fn stale_poll_from_previous_phase_is_detected_and_aborted() {
        // 回归：警长选举残留票会让 poll_open() 在白天投票阶段仍为真，
        // 新阶段就不开票了（群里只剩一句「请投票」而没有按钮）。
        let mut table: Table<NullBot> =
            Table::new(werewolf_core::by_id("six").expect("six"), 99, -100, NullBot);
        table.poll = Some(PollSession {
            id: 0,
            plan: PollPlan::sheriff(&[1]),
            votes: PollVotes::new(),
            phase: werewolf_core::Phase::SheriffVoting,
        });
        assert!(table.poll_open());
        assert!(!table.poll_in_phase(werewolf_core::Phase::Voting));
        table.abort_poll();
        assert!(!table.poll_open(), "abort 后必须清空");
    }
}
