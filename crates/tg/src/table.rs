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
    Role, Seat, Visibility, VoiceEngine, VoteKind,
};

use crate::commands::{self, AdminPlayerPolicy, Command, CommandOutcome};
use crate::port::{
    BotPort, ChatId, GroupMessageKind, MessageId, NoopPort, PollId, RestoreMode, UnmuteScope,
    UserId, VoiceSnapshot,
};
use crate::vote_poll::{PollPlan, PollVotes};

/// Telegram 原生 Poll 的选项上限（超过则改用内联按钮计票）。
pub const POLL_OPTION_LIMIT: usize = 10;

/// 内联按钮投票的 callback_data 前缀：`wv:<chat_id>:<seat>:<session>:<round>`。
pub const CALLBACK_PREFIX: &str = "wv:";

/// 解析按钮回调（P4：必须带开票时的投票 session 与局次 `round_no`）。
///
/// 返回 `(chat, target_seat, vote_session, round_no)`；旧格式或脏数据返回 `None`。
#[must_use]
pub fn parse_vote_callback(data: &str) -> Option<(ChatId, Seat, u64, u64)> {
    let mut parts = data.strip_prefix(CALLBACK_PREFIX)?.split(':');
    let chat = parts.next()?.parse::<ChatId>().ok()?;
    let seat = parts.next()?.parse::<Seat>().ok()?;
    let session = parts.next()?.parse::<u64>().ok()?;
    let round = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((chat, seat, session, round))
}

/// 正在进行的 Poll 会话（一个投票同一时刻只允许一份）。
#[derive(Clone, Debug)]
struct PollSession {
    /// 原生 Poll 的真实 id（`0` 表示按钮票，没有原生 Poll）。
    id: PollId,
    /// 承载 Poll 的群消息 id；停止 Poll 必须用这个，而不是 `id`。
    message_id: MessageId,
    plan: PollPlan,
    votes: PollVotes,
    /// 开票时所在阶段；阶段变了说明这是上一轮的残留票。
    phase: werewolf_core::Phase,
    /// 开票时的投票轮次；回调查询必须与它一致（P4：旧按钮不能投进新票箱）。
    session: u64,
    /// 开票时的局次（P4：重启/下一局后旧 PollAnswer 不能落进新票箱）。
    round_no: u64,
}

/// 影子桌面上记录的一次可回放效果。
///
/// 只有会改变桌面状态或产生公开输出的入口会被记录：AI 发言、一次性动作和投票。
/// 记录只发生在调用方显式 [`Table::begin_effects`] 之后；不在记录状态时不产生
/// 任何额外日志或行为变化。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableEffect {
    /// 以某个座位身份发言（不包含随后是否推进阶段）。
    Speech {
        /// 发言座位。
        seat: Seat,
        /// 原始发言文本（不含 `💬 N 号：` 前缀）。
        text: String,
    },
    /// 一次成功应用的核心动作（包括 `Advance`）。
    Act {
        /// 触发者；系统推进为 `None`。
        actor: Option<Seat>,
        /// 要应用的动作。
        action: Action,
    },
    /// 一次被票箱接受的投票（含改票/撤票）。
    Vote {
        /// 投票座位。
        seat: Seat,
        /// Poll 选项下标；空表示撤票/弃票。
        choices: Vec<usize>,
        /// 原生 Poll 的真实 id；按钮票没有原生 Poll，为 `None`。
        poll_id: Option<PollId>,
        /// 开票时的投票会话号。
        session: u64,
        /// 开票时的局次。
        round_no: u64,
    },
}

/// 可在隔离端口上运行的影子桌面类型。
///
/// 由 [`Table::shadow`] 构造；它持有同一局面的独立副本，适合交给异步 worker
/// 计算 AI 决策，再把 [`TableEffect`] 回放到真实桌面。
pub type TableShadow = Table<NoopPort>;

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
    /// 非文字消息（媒体/贴纸/投票/其它），未计入文字配额。
    NonText {
        /// 对同一玩家的第几次提醒（R15 审计用）。
        warnings: u8,
    },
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
    /// 发言窗口授予的权限范围（`perm.unmute_scope`）。
    unmute_scope: UnmuteScope,
    /// 局终/大厅恢复权限的方式（`perm.restore_mode`）。
    restore_mode: RestoreMode,
    /// `restore_mode=snapshot` 时每名真人开局前的个体权限快照。
    voice_snapshots: BTreeMap<UserId, VoiceSnapshot>,
    /// 开局时读取权限失败、没有拿到快照的用户（降级为群默认，需告警/持久化）。
    snapshot_missing: BTreeSet<UserId>,
    /// 恢复默认权限失败的待办：user → 是否应解禁（true=恢复默认）。
    pending_voice: BTreeMap<UserId, bool>,
    /// 本桌认识过的全部用户（含已退群/已退座），`/unlock-all` 与终局恢复用。
    known_users: BTreeSet<UserId>,
    /// 是否正在记录可回放效果（`None` = 不记录）。
    effect_log: Option<Vec<TableEffect>>,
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
    /// 发言窗口权限范围。
    scope: UnmuteScope,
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
        self.port
            .restrict_voice(self.chat, *user, can_speak, self.scope)
    }
}

/// 只更新 `VoiceEngine` 记忆、不真正调用平台的桥：用于 `reconcile_voice` 已逐个下发后
/// 同步记忆，避免重复调用 Telegram。`failed` 中的座位返回 `false`，记忆保持不变。
struct MemoryBridge<'a> {
    failed: &'a BTreeSet<Seat>,
}

impl ChatPort for MemoryBridge<'_> {
    fn set_text_voice(&mut self, seat: Seat, _can_speak: bool) -> bool {
        !self.failed.contains(&seat)
    }
}

/// 恢复一局所需的静态参数（把长参数列表收敛成结构体）。
#[derive(Clone, Debug)]
pub struct TableRestore {
    /// 板子。
    pub board: Board,
    /// 天数上限。
    pub max_days: u32,
    /// 完整规则快照（R1/D8：恢复必须严格回放同一套规则）。
    pub rules: werewolf_core::GameRules,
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
    /// 管理员豁免名单（恢复时必须还原，避免管理员被禁言）。
    pub exempt: BTreeSet<UserId>,
    /// 已确认可私聊的用户（恢复后开局预检不能丢）。
    pub dm_ok: BTreeSet<UserId>,
    /// 是否启用开局前私聊预检。
    pub dm_preflight: bool,
    /// 管理员入座策略（恢复后必须沿用）。
    pub admin_policy: AdminPlayerPolicy,
    /// 发言窗口权限范围（`perm.unmute_scope`；恢复后必须沿用）。
    pub unmute_scope: UnmuteScope,
    /// 局终/大厅恢复权限方式（`perm.restore_mode`；恢复后必须沿用）。
    pub restore_mode: RestoreMode,
    /// 开局前个体权限快照。
    pub voice_snapshots: BTreeMap<UserId, VoiceSnapshot>,
    /// 开局时读取权限失败的用户。
    pub snapshot_missing: BTreeSet<UserId>,
    /// 已开始的局次（P4：重启后仍须拒绝上一局的旧投票按钮）。
    pub round_no: u64,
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
            unmute_scope: UnmuteScope::TextOnly,
            restore_mode: RestoreMode::ChatDefault,
            voice_snapshots: BTreeMap::new(),
            snapshot_missing: BTreeSet::new(),
            pending_voice: BTreeMap::new(),
            known_users: BTreeSet::new(),
            effect_log: None,
        }
    }

    /// 构造一份隔离的影子桌面，供异步 AI worker 运行决策。
    ///
    /// 影子与当前桌面共享同一份 `GameState` 快照、局次、投票会话、座位/用户映射和
    /// 规则配置，但端口是 [`NoopPort`]，不会向 Telegram 发送任何消息。AI 在影子上的
    /// 发言/动作/投票通过 [`Table::begin_effects`] 记录后，可用 [`Table::apply_effect`]
    /// 逐条回放到真实桌面。
    #[must_use]
    pub fn shadow(&self) -> TableShadow {
        // VoiceEngine 保存的是平台权限的本地记忆；影子不需要下发，只需要一个与
        // 当前入座者对应的新引擎，避免复制任何尚未完成的平台调用。
        let mut voice = VoiceEngine::new(self.users.keys().copied().collect());
        voice.apply_max_messages(self.max_messages);
        Table {
            chat: self.chat,
            state: self.state.clone(),
            voice,
            ai_seats: self.ai_seats.clone(),
            users: self.users.clone(),
            port: NoopPort,
            warnings: self.warnings.clone(),
            poll: self.poll.clone(),
            vote_mode: self.vote_mode,
            admin_policy: self.admin_policy,
            board: self.board,
            demo_allowed: self.demo_allowed,
            exempt: self.exempt.clone(),
            enforce_delete: self.enforce_delete,
            allow_abstain: self.allow_abstain,
            dm_ok: self.dm_ok.clone(),
            sheriff_hinted: self.sheriff_hinted,
            dm_preflight: self.dm_preflight,
            max_messages: self.max_messages,
            round_no: self.round_no,
            unmute_scope: self.unmute_scope,
            restore_mode: self.restore_mode,
            voice_snapshots: self.voice_snapshots.clone(),
            snapshot_missing: self.snapshot_missing.clone(),
            pending_voice: self.pending_voice.clone(),
            known_users: self.known_users.clone(),
            effect_log: None,
        }
    }

    /// 清空并开始记录随后产生的 [`TableEffect`]。
    ///
    /// 记录期间只影响本地日志，不改变任何同步调用的返回值和 Telegram 行为。
    pub fn begin_effects(&mut self) {
        self.effect_log = Some(Vec::new());
    }

    /// 停止记录并取走已记录的效果；未开始记录时返回空列表。
    pub fn take_effects(&mut self) -> Vec<TableEffect> {
        self.effect_log.take().unwrap_or_default()
    }

    /// 把一条效果回放到当前桌面。
    ///
    /// 回放期间临时暂停效果记录，避免真实桌面把回放动作再次记入日志。
    /// `Speech` 只发言不推进阶段；`Act` 走 [`Table::act`]；`Vote` 在核对局次/会话/
    /// Poll id 后写入当前票箱。回放不满足当前桌面状态时返回错误。
    ///
    /// # Errors
    /// 动作非法、投票过期或当前没有匹配的票箱时返回 [`GameError`]。
    pub fn apply_effect(&mut self, effect: &TableEffect) -> Result<(), GameError> {
        let saved_log = self.effect_log.take();
        let result = match effect {
            TableEffect::Speech { seat, text } => {
                self.say_as(*seat, text);
                Ok(())
            }
            TableEffect::Act { actor, action } => self.act(*actor, action.clone()).map(|_| ()),
            TableEffect::Vote {
                seat,
                choices,
                poll_id,
                session,
                round_no,
            } => {
                if self.round_no != *round_no {
                    return self.restore_and_fail(
                        saved_log,
                        GameError::Refused(format!(
                            "投票效果属于第 {round_no} 局，当前是第 {} 局",
                            self.round_no
                        )),
                    );
                }
                let current_session = self.state.vote_spec().map_or(0, |spec| spec.session);
                if current_session != *session {
                    return self.restore_and_fail(
                        saved_log,
                        GameError::StalePoll {
                            expected: *session,
                            actual: current_session,
                        },
                    );
                }
                let current_poll_id = self
                    .poll
                    .as_ref()
                    .and_then(|poll| (poll.id != 0).then_some(poll.id));
                if current_poll_id != *poll_id {
                    return self.restore_and_fail(
                        saved_log,
                        GameError::Refused(
                            "投票效果与当前票箱不一致（票箱可能已关闭或被替换）".to_string(),
                        ),
                    );
                }
                if self.record_poll_answer_seat(*seat, choices, *poll_id) {
                    Ok(())
                } else {
                    Err(GameError::Refused(
                        "投票未被当前票箱接受（可能已过期或该座位没有投票资格）".to_string(),
                    ))
                }
            }
        };
        self.effect_log = saved_log;
        result
    }

    /// 恢复效果日志并在失败路径返回同一个错误。
    fn restore_and_fail<T>(
        &mut self,
        saved_log: Option<Vec<TableEffect>>,
        error: GameError,
    ) -> Result<T, GameError> {
        self.effect_log = saved_log;
        Err(error)
    }

    /// 在记录开启时追加一条效果。
    fn record_effect(&mut self, effect: TableEffect) {
        if let Some(log) = self.effect_log.as_mut() {
            log.push(effect);
        }
    }

    /// 从动作历史恢复一局（崩溃恢复，`docs/PLAN.md` M3 / D6）。
    ///
    /// 恢复后**不重放事件**（不刷屏），只按当前阶段重新对齐发言权：该禁言的禁、
    /// 该解禁的解。`poll` 不恢复——正在进行的投票由计时器重新开。
    #[must_use]
    pub fn restore(restore: TableRestore, actions: &[werewolf_core::Action], port: P) -> Self {
        Self::try_restore(restore, actions, port)
            .unwrap_or_else(|reason| panic!("恢复对局失败：{reason}"))
    }

    /// 可失败的恢复入口：严格回放失败时返回中文原因，由 Room 记录并拒绝恢复。
    ///
    /// # Errors
    /// 历史动作不合法、规则与历史不一致时返回错误说明。
    pub fn try_restore(
        restore: TableRestore,
        actions: &[werewolf_core::Action],
        port: P,
    ) -> Result<Self, String> {
        let state =
            GameState::replay_strict(restore.board, restore.max_days, &restore.rules, actions)
                .map_err(|err| err.to_string())?;
        let vote_mode = restore.vote_mode;
        // AI 座位没有 Telegram 用户，不进 VoiceEngine；但必须登记进 `ai_seats`，
        // 否则「人齐了」的判定与 `reset_round` 的座位收集都会漏掉它们。
        let voice = VoiceEngine::new(restore.users.keys().copied().collect())
            .with_max_messages(restore.max_messages);
        let users = restore.users;
        let ai_seats = restore.ai_seats;
        let chat = restore.chat;
        let max_messages = restore.max_messages;
        let known_users: BTreeSet<UserId> = users.values().copied().collect();
        let allow_abstain = state.rules().allow_abstain;
        let table = Table {
            chat,
            state,
            voice,
            ai_seats,
            users,
            port,
            warnings: BTreeMap::new(),
            poll: None,
            vote_mode,
            admin_policy: restore.admin_policy,
            board: None,
            demo_allowed: false,
            exempt: restore.exempt,
            enforce_delete: true,
            allow_abstain,
            dm_ok: restore.dm_ok,
            sheriff_hinted: false,
            dm_preflight: restore.dm_preflight,
            max_messages,
            round_no: restore.round_no.max(1),
            unmute_scope: restore.unmute_scope,
            restore_mode: restore.restore_mode,
            voice_snapshots: restore.voice_snapshots,
            snapshot_missing: restore.snapshot_missing,
            pending_voice: BTreeMap::new(),
            known_users,
            effect_log: None,
        };
        // 不在这里 flush：恢复后权限可能是上一轮残留的禁言，Room 会先
        // `release_all_on_restore()` 再 `reconcile_voice()`；在这里 enter 会把它盖回去。
        Ok(table)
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

    /// 当前冻结的规则快照。
    #[must_use]
    pub fn rules(&self) -> &werewolf_core::GameRules {
        self.state.rules()
    }

    /// 注入完整规则快照（开局前或恢复时）；同步 `allow_abstain` 缓存。
    pub fn set_game_rules(&mut self, rules: werewolf_core::GameRules) {
        self.allow_abstain = rules.allow_abstain;
        self.state.set_rules(rules);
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
        self.known_users.insert(user);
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
        self.flush_after_action(Some(&events));
        Ok(())
    }

    /// 用 AI 补最多 `max` 个空位，返回补位数量（`usize::MAX` = 补满）。
    ///
    /// # Errors
    /// 大厅已开局等返回 [`GameError`]。
    pub fn fill_with_ai(&mut self, max: usize) -> Result<usize, GameError> {
        // R9：终局后的补位是下一局的准备动作；核心只允许在 Lobby 入座，
        // 所以先走唯一的换局入口，再补 AI。Room 的 fill_ai_before_start
        // 在 `/start` 前调用本函数，不能等到 command_start 里的 start() 才 reset。
        if self.state.phase() == Phase::Finished {
            self.reset_round();
        }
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

    /// 管理员豁免名单（恢复/持久化用）。
    #[must_use]
    pub fn exempt_users(&self) -> &BTreeSet<UserId> {
        &self.exempt
    }

    /// 已确认可私聊的用户（恢复/持久化用）。
    #[must_use]
    pub fn dm_ok_users(&self) -> &BTreeSet<UserId> {
        &self.dm_ok
    }

    /// 是否启用开局前私聊预检（恢复/持久化用）。
    #[must_use]
    pub fn dm_preflight(&self) -> bool {
        self.dm_preflight
    }

    /// 设置发言窗口权限范围（`perm.unmute_scope`）。
    pub fn set_unmute_scope(&mut self, scope: UnmuteScope) {
        self.unmute_scope = scope;
    }

    /// 设置局终/大厅恢复权限方式（`perm.restore_mode`）。
    pub fn set_restore_mode(&mut self, mode: RestoreMode) {
        self.restore_mode = mode;
    }

    /// 开局前个体权限快照（R7：`perm.restore_mode = snapshot`；持久化用）。
    #[must_use]
    pub fn voice_snapshots(&self) -> &BTreeMap<UserId, VoiceSnapshot> {
        &self.voice_snapshots
    }

    /// 开局时读取权限失败、按群默认降级的用户（R7）。
    #[must_use]
    pub fn snapshot_missing_users(&self) -> &BTreeSet<UserId> {
        &self.snapshot_missing
    }

    /// 尚待重试的权限恢复/放开数量（测试与面板用）。
    #[must_use]
    pub fn pending_voice_count(&self) -> usize {
        self.pending_voice.len()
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
        self.record_effect(TableEffect::Speech {
            seat,
            text: text.to_string(),
        });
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
        // R7：开局成功后、第一次 flush 收权前，记录每名真人开局前的个体权限。
        // 预检失败或核心拒绝开局时不会走到这里，旧快照不会被冲掉。
        self.capture_voice_snapshots();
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
        let recorded_action = self.effect_log.is_some().then(|| action.clone());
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
        if let Some(action) = recorded_action {
            self.record_effect(TableEffect::Act { actor, action });
        }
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
            scope: self.unmute_scope,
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

    /// 只读查询当前投票介质（供 app 生成与实际入口一致的提示）。
    #[must_use]
    pub fn vote_mode(&self) -> VoteMode {
        self.vote_mode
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
        // R9：换局只走核心的唯一入口；它保留 Board/Rules/max_days 和未退群座位，
        // 清空上一局身份、历史、警长/投票/夜间状态，并回到 Lobby。
        if self.state.reset_for_next_round().is_err() {
            return;
        }
        let kept: BTreeSet<Seat> = self
            .state
            .players()
            .iter()
            .filter(|player| !player.left)
            .map(|player| player.seat)
            .collect();
        self.users.retain(|seat, _| kept.contains(seat));
        self.ai_seats.retain(|seat| kept.contains(seat));
        self.exempt
            .retain(|user| self.users.values().any(|seated| seated == user));
        // AI 座位没有 Telegram 用户，不进 VoiceEngine；只登记真人。
        let seats: Vec<Seat> = self.users.keys().copied().collect();
        self.voice = VoiceEngine::new(seats).with_max_messages(self.max_messages);
        self.poll = None;
        self.board = None;
        self.warnings.clear();
        self.sheriff_hinted = false;
        self.pending_voice.clear();
        // 上一局终局把所有真人禁言了；新大厅里必须全部放开，否则
        // `VoiceEngine` 记着「已解禁」而 Telegram 侧仍是禁言，玩家永远说不话。
        // 新引擎的 `restore_all` 不认识「已禁言」的记忆（全是 true），是空操作；
        // 必须主动下发恢复群默认权限。
        let _ = self.restore_group_defaults();
        // 旧局的快照只用于上面这一次恢复；下一局开局成功后会按新状态重新捕获。
        self.voice_snapshots.clear();
        self.snapshot_missing.clear();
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
        // R9：核心只在 Lobby 接受 Join；Finished 必须先由管理员重开新局（`start`
        // 会先调用 `reset_for_next_round`），不能往上一局残骸里补座。
        if self.state.phase() != Phase::Lobby {
            return Err(if self.state.phase() == Phase::Finished {
                "本局已结束，请管理员先开下一局，再入座。".to_string()
            } else {
                "本局已经开始，等下一局再来。".to_string()
            });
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
        // 大厅是自由发言场景：入座不再禁言。P10：入座即禁言与 Lobby 可发言
        // 相互矛盾，统一以「大厅可发言、开局后才按阶段收权」为准。
        Ok(seat)
    }

    /// 命令与深链共用的管理员入座入口：先按策略判定/完成后才登记豁免。
    ///
    /// 深链与群命令必须走到同一条路径，否则管理员可用深链绕过
    /// `admin_player_policy = reject`（P11）。豁免只在**成功入座**后写入，
    /// 入座失败不会留下幽灵豁免；入座成功后立刻回填群默认权限，避免沿用旧禁言。
    ///
    /// # Errors
    /// 管理员策略拒绝、入座失败或已入座。
    pub fn join_as_player_with_admin(
        &mut self,
        user: UserId,
        seat: Option<Seat>,
        is_admin: bool,
    ) -> Result<Seat, String> {
        if is_admin && self.admin_policy == AdminPlayerPolicy::Reject {
            return Err("管理员默认不参与游戏（admin_player_policy = reject）。".to_string());
        }
        let seat = self.join_as_player(user, seat)?;
        if is_admin {
            self.exempt.insert(user);
            self.known_users.insert(user);
            // 管理员不能被 Bot 禁言；成功入座后把可能残留的限制放开。
            if self.port.restore_voice(self.chat, user) {
                self.pending_voice.remove(&user);
            } else {
                self.pending_voice.insert(user, true);
            }
        }
        let joined = format!(
            "已入座 {seat} 号。\n\
             开局：私聊我发 /start（空位会自动由 AI 补齐，不用等满人）。\n\
             群里会被禁言，轮到你发言时才解禁；身份看 /my，规则看 /rules。"
        );
        if self.port.send_private(user, &joined) {
            self.note_dm(user);
        } else {
            self.port.send_text(
                self.chat,
                &format!(
                    "⚠️ {seat} 号座位已入座，但该玩家还没私聊机器人：\
                     请先私聊 Bot 发送 /start，否则开局收不到身份卡。"
                ),
            );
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
                let legal = self.state.legal_actions(seat);
                // A10：不能用“直接回 OK”伪造成功；/pass 必须映射到核心真正接受的动作。
                // 狼人的空刀保留专用动作（进入女巫解药段），其余夜间角色走通用 Pass。
                if legal.iter().any(|action| {
                    matches!(
                        action,
                        Action::WolfKill {
                            seat: s,
                            target: None
                        } if *s == seat
                    )
                }) {
                    match self.act(None, Action::WolfKill { seat, target: None }) {
                        Ok(_) => CommandOutcome::Ok("已记录：狼队空刀。".to_string()),
                        Err(err) => CommandOutcome::Refused(err.zh()),
                    }
                } else if legal
                    .iter()
                    .any(|action| matches!(action, Action::Pass { seat: s } if *s == seat))
                {
                    match self.act(None, Action::Pass { seat }) {
                        Ok(_) => CommandOutcome::Ok("已记录：本轮不行动。".to_string()),
                        Err(err) => CommandOutcome::Refused(err.zh()),
                    }
                } else {
                    CommandOutcome::Refused(
                        "当前夜段没有需要你放弃的行动（可能还没轮到你，或本局无需行动）。"
                            .to_string(),
                    )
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
        let hint = if !player.alive {
            // 已出局玩家不再收到夜间行动/刀口等任何“当前可操作”提示（T1）。
            None
        } else {
            match phase {
                Phase::Night => match player.role {
                    Role::Wolf => Some("🌙 现在是夜晚：私聊 /kill 座位 选刀（可改）。".to_string()),
                    Role::Seer => Some("🌙 现在是夜晚：私聊 /check 座位 查验。".to_string()),
                    Role::Witch => {
                        let knife = self.state.night().knife.map_or_else(
                            || "狼人尚未落刀".to_string(),
                            |t| format!("刀口：{t} 号"),
                        );
                        Some(format!(
                            "🌙 现在是夜晚：私聊 /save 救人 或 /poison 座位 毒人（同夜只能用一瓶）；{knife}。"
                        ))
                    }
                    Role::Guard => {
                        Some("🌙 现在是夜晚：私聊 /guard 座位 守护（不能连守）。".to_string())
                    }
                    _ => None,
                },
                Phase::Voting | Phase::PkVoting => Some(format!(
                    "🗳 投票进行中：{}（群内本阶段禁言）。",
                    self.vote_entry_hint()
                )),
                Phase::SheriffVoting => Some(format!(
                    "🗳 上警投票进行中：{}（群内本阶段禁言）。",
                    self.vote_entry_hint()
                )),
                Phase::SheriffRun => {
                    Some("🎖 上警竞选：发 /sheriff 上警，再发一次 /sheriff 退水。".to_string())
                }
                _ => None,
            }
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

    /// 当前投票实际可用的入口，供私聊提示使用；不能提示不存在的按钮。
    fn vote_entry_hint(&self) -> &'static str {
        match self.poll.as_ref() {
            Some(poll) if poll.id != 0 => "私聊 /vote 座位，或直接在群里的投票消息中作答",
            Some(_) => "私聊 /vote 座位，或点群里的投票按钮",
            None => "私聊 /vote 座位",
        }
    }

    fn command_join(&mut self, user: UserId, is_admin: bool, seat: Option<Seat>) -> CommandOutcome {
        match self.join_as_player_with_admin(user, seat, is_admin) {
            Ok(seat) => {
                if is_admin {
                    self.port.send_private(
                        user,
                        "ℹ️ 你是群管理员/群主：Telegram 不允许 Bot 禁言管理员，\
                         本局你不会被禁言（发言窗口只作提示）。想体验完整禁言请用小号，\
                         或把 perm.admin_player_policy 设为 reject。",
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
                self.exempt.remove(&user);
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
                self.exempt.remove(&user);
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
        self.restore_group_defaults()
    }

    fn capture_voice_snapshots(&mut self) {
        if self.restore_mode != RestoreMode::Snapshot {
            return;
        }
        self.voice_snapshots.clear();
        self.snapshot_missing.clear();
        let targets: Vec<UserId> = self
            .users
            .values()
            .copied()
            .filter(|user| !self.exempt.contains(user))
            .collect();
        for user in targets {
            match self.port.capture_voice(self.chat, user) {
                Some(snapshot) => {
                    self.voice_snapshots.insert(user, snapshot);
                }
                None => {
                    tracing::warn!(
                        chat = self.chat,
                        user,
                        "开局前读取成员权限失败，快照缺失，按群默认权限降级"
                    );
                    self.snapshot_missing.insert(user);
                }
            }
        }
    }

    /// 恢复一名用户的权限（R7）：豁免跳过；snapshot 模式按快照回填，缺失/失败降级群默认。
    fn restore_user_voice(&mut self, user: UserId) -> bool {
        if self.exempt.contains(&user) {
            self.pending_voice.remove(&user);
            return true;
        }
        let ok = match self.restore_mode {
            RestoreMode::Snapshot => match self.voice_snapshots.get(&user).cloned() {
                Some(snapshot) => self.port.restore_voice_snapshot(self.chat, user, &snapshot),
                None => {
                    tracing::warn!(
                        chat = self.chat,
                        user,
                        "缺少开局前权限快照，按群默认权限降级"
                    );
                    self.snapshot_missing.insert(user);
                    self.port.restore_voice(self.chat, user)
                }
            },
            RestoreMode::ChatDefault => self.port.restore_voice(self.chat, user),
        };
        if ok {
            self.pending_voice.remove(&user);
        } else {
            self.pending_voice.insert(user, true);
        }
        ok
    }

    /// 真实权限兜底：给所有已知用户恢复开局前权限（或群默认），并重建 VoiceEngine 记忆。
    ///
    /// - `Finished`/大厅/`/unlock-all`/恢复首拍都走这里（P8/P9/P10）；
    /// - 失败的用户记入 `pending_voice`，由 [`Table::retry_pending_voice`] 在后续 flush 重试；
    /// - 管理员豁免用户跳过（Bot 无法限制群主/管理员）；
    /// - `restore_mode=snapshot` 按开局前快照回填；没有快照的用户降级群默认并告警。
    fn restore_group_defaults(&mut self) -> usize {
        let users: BTreeSet<UserId> = self
            .known_users
            .iter()
            .copied()
            .chain(self.users.values().copied())
            .chain(self.pending_voice.keys().copied())
            .collect();
        let mut restored = 0usize;
        for user in users {
            if self.restore_user_voice(user) {
                restored += 1;
            }
        }
        // 记忆整体归零：这些用户现在都是“可发言”，真正的阶段收权由后续
        // `flush_after_action` / `reconcile_voice` 下发，不会在恢复首拍误禁。
        self.voice = VoiceEngine::new(self.users.keys().copied().collect())
            .with_max_messages(self.max_messages);
        restored
    }

    /// 重试之前失败的权限恢复/放开（P8：失败留待办，下次 flush 重试）。
    pub fn retry_pending_voice(&mut self) -> usize {
        let pending = std::mem::take(&mut self.pending_voice);
        let mut done = 0usize;
        for (user, can_speak) in pending {
            if self.exempt.contains(&user) {
                continue;
            }
            let ok = if can_speak {
                self.restore_user_voice(user)
            } else {
                self.port
                    .restrict_voice(self.chat, user, false, self.unmute_scope)
            };
            if ok {
                done += 1;
            } else if !can_speak {
                self.pending_voice.insert(user, can_speak);
            }
        }
        done
    }

    /// 终局恢复：对所有已知玩家解除对局限制（P8）。
    pub fn apply_finished_permissions(&mut self) -> usize {
        self.restore_group_defaults()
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
        // 记忆里没记过的座位 `restore_all` 不会碰，所以按真实用户全量下发恢复默认。
        self.restore_group_defaults()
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
        if matches!(phase, Phase::Lobby | Phase::Finished) {
            // 大厅/终局是“自由发言”场景：不是按阶段禁言，而是恢复群默认权限。
            let mut restored = 0usize;
            let targets: BTreeSet<UserId> = self
                .known_users
                .iter()
                .copied()
                .chain(users.values().copied())
                .collect();
            for user in targets {
                if exempt.contains(&user) {
                    self.pending_voice.remove(&user);
                    continue;
                }
                if self.restore_user_voice(user) {
                    restored += 1;
                }
            }
            self.voice = VoiceEngine::new(users.keys().copied().collect())
                .with_max_messages(self.max_messages);
            return (0, restored);
        }
        let mut failed: BTreeSet<Seat> = BTreeSet::new();
        // 第一轮：把「不是当前发言人」的全部禁言（含记忆里以为已禁言的）；
        // 当前发言人按阶段规则解禁。这样任何残留限制都会被强制归一。
        for (seat, user) in &users {
            if exempt.contains(user) {
                continue;
            }
            let can_speak = match phase {
                Phase::LastWords
                | Phase::Speaking
                | Phase::PkSpeaking
                | Phase::SheriffSpeech
                | Phase::Badge => speaker == Some(*seat),
                Phase::Lobby
                | Phase::Finished
                | Phase::Night
                | Phase::Dawn
                | Phase::Voting
                | Phase::PkVoting
                | Phase::SheriffRun
                | Phase::SheriffVoting => false,
            };
            let ok = self
                .port
                .restrict_voice(chat, *user, can_speak, self.unmute_scope);
            if !ok {
                failed.insert(*seat);
                self.pending_voice.insert(*user, can_speak);
            } else {
                self.pending_voice.remove(user);
            }
            if can_speak {
                freed += 1;
            } else {
                muted += 1;
            }
        }
        // VoiceEngine 的记忆跟着更新，避免下一轮重复下发。
        let mut bridge = MemoryBridge { failed: &failed };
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
        let (poll, message) = self.port.create_poll_message(
            self.chat,
            "🩺 自检投票（立即关闭）",
            &["OK".to_string()],
        );
        if poll != 0 {
            self.port.stop_poll(self.chat, message);
        }
        lines.push(format!(
            "✅ 投票创建 + 关闭：已发起（poll id {poll}，message id {message}）"
        ));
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
        // 按钮/Poll 票箱开着时，私聊 `/vote` 也必须进同一个票箱：
        // 否则关票时旧按钮票会覆盖刚下的命令票（P4/P5 的数据流一致性）。
        if let Some(session) = self.poll.as_ref() {
            let expected = session.session;
            let Some(spec) = self.state.vote_spec_for(seat) else {
                return CommandOutcome::Refused(
                    "你当前没有投票资格（可能已出局、已退群、是上警候选人或是 PK 当事人）。"
                        .to_string(),
                );
            };
            if spec.session != expected {
                return CommandOutcome::Refused("当前投票已过期，请等待新的投票。".to_string());
            }
            if let Some(t) = target {
                if !spec.targets.contains(&t) {
                    return CommandOutcome::Refused(format!("{t} 号不在本次投票候选里。"));
                }
            }
            let Some(poll) = self.poll.as_mut() else {
                return CommandOutcome::Refused("现在没有进行中的投票。".to_string());
            };
            let choices: Vec<usize> = match target {
                Some(t) => match poll.plan.seats().iter().position(|s| *s == t) {
                    Some(index) => vec![index],
                    None => {
                        return CommandOutcome::Refused(format!("{t} 号不在本次投票候选里。"));
                    }
                },
                None => Vec::new(),
            };
            if poll.votes.record(seat, &choices, &poll.plan).is_none() {
                return CommandOutcome::Refused("这张票无效。".to_string());
            }
            return CommandOutcome::Ok(match target {
                Some(t) => format!("已投 {t} 号。"),
                None => "已弃票。".to_string(),
            });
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
        let spec = self.state.vote_spec()?;
        let plan = match spec.kind {
            VoteKind::Exile => PollPlan::exile(&spec.targets, spec.day),
            VoteKind::Sheriff => PollPlan::sheriff(&spec.targets),
            VoteKind::Pk => PollPlan::pk(&spec.targets),
        };
        if plan.is_empty() {
            return None;
        }
        // 一次投票只呈现一种入口：原生 Poll 或内联按钮。原生 Poll 最多 10 个选项；
        // 11+、强制按钮或平台不支持 sendPoll 时才退回按钮。
        let use_poll = self.vote_mode != VoteMode::Buttons && plan.len() <= POLL_OPTION_LIMIT;
        let session = spec.session;
        let round = self.round_no;
        let mut poll_id = 0;
        let mut message_id = 0;
        let mut button_reason = None;
        if use_poll {
            let (id, message) =
                self.port
                    .create_poll_message(self.chat, plan.question(), &plan.labels());
            if id != 0 && message != 0 {
                poll_id = id;
                message_id = message;
            } else {
                button_reason = Some(if self.vote_mode == VoteMode::Poll {
                    "原生 Poll 创建失败（平台不接受投票）"
                } else {
                    "原生 Poll 不可用（平台不支持 sendPoll）"
                });
            }
        } else if self.vote_mode == VoteMode::Buttons {
            button_reason = Some("vote.mode=buttons");
        } else {
            button_reason = Some("候选超过 10（平台上限）");
        }
        if let Some(reason) = button_reason {
            self.send_vote_buttons(&plan, session, round, reason);
        }
        tracing::info!(
            chat = self.chat,
            phase = ?self.state.phase(),
            mode = ?self.vote_mode,
            options = plan.len(),
            use_poll,
            native_poll = poll_id != 0,
            "开启投票"
        );
        // 上一场 Poll 没关就覆盖会让群里那个投票永远可点、回票被静默丢弃。
        // 停止原生投票必须用承载它的消息 id，不能用 poll id。
        if let Some(old) = self.poll.take() {
            if old.message_id != 0 {
                self.port.stop_poll(self.chat, old.message_id);
            }
        }
        self.poll = Some(PollSession {
            id: poll_id,
            message_id,
            plan: plan.clone(),
            votes: PollVotes::new(),
            phase: spec.phase,
            session: spec.session,
            round_no: round,
        });
        Some((poll_id, plan))
    }

    /// 发送带按钮的投票提示；`reason` 说明为什么没有用原生 Poll，保证文案与实际一致。
    fn send_vote_buttons(&mut self, plan: &PollPlan, session: u64, round: u64, reason: &str) {
        {
            let buttons: Vec<(String, String)> = plan
                .seats()
                .iter()
                .map(|seat| {
                    (
                        format!("{seat} 号"),
                        format!("{CALLBACK_PREFIX}{}:{seat}:{session}:{round}", self.chat),
                    )
                })
                .collect();
            let seats_line: String = plan
                .seats()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            let text = format!(
                "🗳 {}（{reason}；请点下方按钮投票；群内本阶段禁言，按钮不可用时请私聊 Bot 发 /vote 座位；可重复点击改票）\n可选：{seats_line}",
                plan.question()
            );
            self.port.send_buttons(self.chat, &text, &buttons);
        }
    }

    /// 处理一次内联按钮点击：`target` 必须是当前选项表里的座位。
    ///
    /// 非法点击会私聊提示原因（不静默），合法点击覆盖该座位上一票。
    ///
    /// 直接调用（不带 callback 里的局次）按当前局次处理；Telegram 回调路径必须用
    /// [`Table::record_button_vote_round`]，才能拒绝上一局残留的 `session=1` 按钮。
    pub fn record_button_vote(&mut self, user: UserId, target: Seat, session: Option<u64>) -> bool {
        let round = self.round_no;
        self.record_button_vote_round(user, target, session, round)
    }

    /// 处理内联按钮点击，并校验 callback 携带的局次（P4）。
    ///
    /// 终局 `reset_for_next_round()` 会把核心 `vote_session` 重置为 0，因此第二局首票
    /// 的 `session` 仍可能是 1；必须靠 `round_no` 区分上一局的旧按钮。
    pub fn record_button_vote_round(
        &mut self,
        user: UserId,
        target: Seat,
        session: Option<u64>,
        round: u64,
    ) -> bool {
        let Some(seat) = self
            .users
            .iter()
            .find(|(_, u)| **u == user)
            .map(|(s, _)| *s)
        else {
            let _ = self.port.send_private(user, "你还没入座，不能投票。");
            return false;
        };
        let Some(expected) = session else {
            let _ = self
                .port
                .send_private(user, "这张投票按钮已过期，请用当前投票的新按钮。");
            return false;
        };
        if round != self.round_no {
            let _ = self
                .port
                .send_private(user, "这张投票按钮已过期，请用当前投票的新按钮。");
            return false;
        }
        let Some(spec) = self.state.vote_spec_for(seat) else {
            let _ = self.port.send_private(
                user,
                "你当前没有投票资格（可能已出局、已退群、是上警候选人或是 PK 当事人）。",
            );
            return false;
        };
        if spec.session != expected {
            let _ = self
                .port
                .send_private(user, "这张投票按钮已过期，请用当前投票的新按钮。");
            return false;
        }
        let Some(poll) = self.poll.as_mut() else {
            let _ = self.port.send_private(user, "现在没有进行中的投票。");
            return false;
        };
        if poll.id != 0 {
            let _ = self.port.send_private(
                user,
                "本轮使用原生投票，请直接在群里的投票消息中作答；按钮已失效。",
            );
            return false;
        }
        if poll.session != expected {
            let _ = self
                .port
                .send_private(user, "这张投票按钮已过期，请用当前投票的新按钮。");
            return false;
        }
        if poll.round_no != round || poll.phase != spec.phase {
            let _ = self
                .port
                .send_private(user, "这张投票按钮已过期，请用当前投票的新按钮。");
            return false;
        }
        if !spec.targets.contains(&target) || !poll.plan.seats().contains(&target) {
            self.port
                .send_private(user, &format!("{target} 号不在本次投票候选里。"));
            return false;
        }
        let Some(index) = poll.plan.seats().iter().position(|s| *s == target) else {
            return false;
        };
        if poll.votes.record(seat, &[index], &poll.plan).is_some() {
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
    pub fn record_poll_answer(&mut self, poll_id: PollId, user: UserId, choices: &[usize]) -> bool {
        let Some(seat) = self
            .users
            .iter()
            .find(|(_, u)| **u == user)
            .map(|(s, _)| *s)
        else {
            let _ = self.port.send_private(user, "你还没入座，不能投票。");
            return false;
        };
        // 先确定本次选项对应的目标，用于私聊回执（Telegram 没有每票的 toast）。
        let target = self.poll.as_ref().and_then(|poll| {
            if choices.len() == 1 {
                poll.plan.seat_at(choices[0])
            } else {
                None
            }
        });
        let accepted = self.record_poll_answer_seat(seat, choices, Some(poll_id));
        let text = if accepted {
            if choices.is_empty() {
                "已记录：你投了弃票（可在投票中改票）。".to_string()
            } else if let Some(target) = target {
                format!("已记录你的票：{target} 号（可在投票中改票）。")
            } else {
                "已记录你的投票。".to_string()
            }
        } else {
            "投票未记录：本轮投票已结束、这张票已过期，或你没有投票资格/选项无效。".to_string()
        };
        let _ = self.port.send_private(user, &text);
        accepted
    }

    /// 当前投票的候选座位（没有进行中的投票 → `None`）。
    #[must_use]
    pub fn poll_candidates(&self) -> Option<Vec<Seat>> {
        self.poll.as_ref().map(|s| s.plan.seats().to_vec())
    }

    /// 按**座位**记票（AI 座位没有 Telegram 用户，走这条）。
    pub fn record_poll_answer_seat(
        &mut self,
        seat: Seat,
        choices: &[usize],
        poll_id: Option<PollId>,
    ) -> bool {
        let Some(spec) = self.state.vote_spec_for(seat) else {
            return false;
        };
        if choices.is_empty() && !spec.allow_abstain {
            return false;
        }
        let Some(poll_id_state) = self.poll.as_ref().map(|poll| (poll.id, poll.session)) else {
            return false;
        };
        if self
            .poll
            .as_ref()
            .is_some_and(|poll| poll.round_no != self.round_no)
        {
            return false;
        }
        if poll_id_state.1 != spec.session {
            return false;
        }
        let Some(poll) = self.poll.as_mut() else {
            return false;
        };
        if poll.phase != spec.phase {
            return false;
        }
        if let Some(poll_id) = poll_id {
            if poll.id == 0 || poll.id != poll_id {
                return false;
            }
        }
        let accepted = poll.votes.record(seat, choices, &poll.plan).is_some();
        if accepted {
            self.record_effect(TableEffect::Vote {
                seat,
                choices: choices.to_vec(),
                poll_id: (poll_id_state.0 != 0).then_some(poll_id_state.0),
                session: poll_id_state.1,
                round_no: self.round_no,
            });
        }
        accepted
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
            if session.message_id != 0 {
                self.port.stop_poll(self.chat, session.message_id);
            }
        }
    }

    /// 关闭 Poll 并结算：先把票灌进引擎，再 `Advance` 出结果。
    ///
    /// # Errors
    /// 没有进行中的投票，或引擎拒绝某一张票/结算。
    pub fn close_poll(&mut self) -> Result<Vec<GameEvent>, GameError> {
        let Some(session) = self.poll.as_ref() else {
            return Err(GameError::StalePhase {
                expected: Phase::Voting,
                actual: self.state.phase(),
            });
        };
        let Some(current) = self.state.vote_spec() else {
            return Err(GameError::StalePhase {
                expected: Phase::Voting,
                actual: self.state.phase(),
            });
        };
        if session.session != current.session {
            return Err(GameError::StalePoll {
                expected: session.session,
                actual: current.session,
            });
        }
        let votes = session.votes.to_votes();
        let tuples: Vec<(Seat, Option<Seat>)> =
            votes.iter().map(|vote| (vote.seat, vote.target)).collect();
        // P5：先用核心的原子关票一次完成「校验 → 写票 → 推进（失败自动回滚）」，
        // 成功之后才公示票型并停 Poll。任何失败都不会先公告再翻车。
        self.state.validate_votes(&tuples)?;
        let text = if votes.is_empty() {
            None
        } else {
            // 按钮票没有 Poll 记录，这里补一条公开的小结（R14：投票不保密）。
            let detail: Vec<String> = votes
                .iter()
                .map(|vote| match vote.target {
                    Some(target) => format!("{}→{target}", vote.seat),
                    None => format!("{}→弃", vote.seat),
                })
                .collect();
            Some(format!("投票结果：{}", detail.join("、")))
        };
        let events = self.state.close_poll_for(session.session, &tuples)?;
        let session = self.poll.take().expect("poll checked above");
        if session.message_id != 0 {
            self.port.stop_poll(self.chat, session.message_id);
        }
        if !votes.is_empty() {
            if let Some(text) = text {
                self.port.send_text(self.chat, &text);
            }
        }
        self.flush_after_action(Some(&events));
        Ok(events)
    }

    /// 处理一条群消息：按当前发言权与配额决定放行/删除。
    pub fn on_group_message(
        &mut self,
        user: UserId,
        message: MessageId,
        kind: GroupMessageKind,
    ) -> HandleMessage {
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
        if matches!(self.state.phase(), Phase::Lobby | Phase::Finished) {
            // 大厅/终局是自由发言：不套用发言矩阵（VoiceEngine 在 Lobby 不设 current）。
            return HandleMessage::Allowed { remaining: None };
        }
        let text_candidate = match kind {
            GroupMessageKind::Text => true,
            GroupMessageKind::Caption => self.unmute_scope == UnmuteScope::TextMedia,
            GroupMessageKind::Media
            | GroupMessageKind::Sticker
            | GroupMessageKind::Poll
            | GroupMessageKind::Other => false,
        };
        if !text_candidate && self.voice.current() == Some(seat) {
            let count = self.warnings.entry(seat).or_insert(0);
            *count += 1;
            let warnings = *count;
            let (chat, user) = (self.chat, user);
            if self.enforce_delete {
                self.port.delete_message(chat, message);
            }
            let _ = self.port.send_private(
                user,
                "本阶段只允许文字发言，媒体/贴纸/投票不计入发言配额，消息已处理。",
            );
            return HandleMessage::NonText { warnings };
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
        let keep_poll = self.poll.as_ref().is_some_and(|session| {
            self.state
                .vote_spec()
                .is_some_and(|spec| spec.session == session.session)
        });
        if !keep_poll {
            // 阶段被抢跑离开投票（自爆/提前关票等）：先把还在 Telegram 里的
            // 原生投票关掉，避免群友对着一个「已失效」的投票继续点。
            if let Some(session) = self.poll.take() {
                if session.message_id != 0 {
                    self.port.stop_poll(self.chat, session.message_id);
                }
            }
        }
        let speaker = self.state.speaker();
        if matches!(phase, Phase::Lobby | Phase::Finished) {
            // Lobby 自由发言；Finished 恢复群默认权限（P8/P10）。
            self.restore_group_defaults();
        } else {
            let _ = self.retry_pending_voice();
            let mut bridge = SeatBridge {
                port: &mut self.port,
                chat: self.chat,
                users: &self.users,
                exempt: &self.exempt,
                scope: self.unmute_scope,
            };
            self.voice.enter(phase, speaker, &mut bridge);
            // VoiceEngine 下发失败的座位留待办，下一次 flush 再试（成功才会销账）。
            let stuck: Vec<(Seat, bool)> = self.voice.stuck().to_vec();
            for (seat, want) in stuck {
                if let Some(user) = self.users.get(&seat).copied() {
                    if !self.exempt.contains(&user) {
                        self.pending_voice.insert(user, want);
                    }
                }
            }
        }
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
                    .filter(|p| p.role == Role::Wolf && p.alive && !p.left)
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
    struct NullBot {
        private: Vec<UserId>,
        texts: Vec<String>,
    }

    impl BotPort for NullBot {
        fn send_text(&mut self, _chat: ChatId, text: &str) -> Option<MessageId> {
            self.texts.push(text.to_string());
            Some(1)
        }

        fn send_private(&mut self, user: UserId, _text: &str) -> bool {
            self.private.push(user);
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
        let mut table: Table<NullBot> = Table::new(
            werewolf_core::by_id("six").expect("six"),
            99,
            -100,
            NullBot::default(),
        );
        table.poll = Some(PollSession {
            id: 0,
            message_id: 0,
            plan: PollPlan::sheriff(&[1]),
            votes: PollVotes::new(),
            phase: werewolf_core::Phase::SheriffVoting,
            session: 0,
            round_no: 0,
        });
        assert!(table.poll_open());
        assert!(!table.poll_in_phase(werewolf_core::Phase::Voting));
        table.abort_poll();
        assert!(!table.poll_open(), "abort 后必须清空");
    }

    #[test]
    fn wolves_event_skips_dead_and_left_wolves() {
        let mut table: Table<NullBot> = Table::new(
            werewolf_core::by_id("nine").expect("nine"),
            99,
            -100,
            NullBot::default(),
        );
        for seat in 1..=9 {
            table.seat(seat, 1000 + UserId::from(seat)).expect("入座");
        }
        table.start(7).expect("开局");
        let wolf = table
            .state()
            .players()
            .iter()
            .find(|p| p.role == Role::Wolf)
            .map(|p| p.seat)
            .expect("有狼");
        table
            .act(None, Action::Leave { seat: wolf })
            .expect("狼退群");
        assert!(!table.state().player(wolf).expect("玩家").alive);
        table.port_mut().private.clear();
        let delivered = table.route(&GameEvent::new(
            999,
            "night",
            Visibility::Wolves,
            "狼人请行动",
        ));
        assert!(delivered, "仍应有存活狼收到行动提示");
        assert!(
            !table.port().private.contains(&(1000 + UserId::from(wolf))),
            "已出局/退群狼人不得收到狼队夜间私聊"
        );
        let alive_wolves = table
            .state()
            .players()
            .iter()
            .filter(|p| p.role == Role::Wolf && p.alive && !p.left)
            .count();
        assert_eq!(table.port().private.len(), alive_wolves);
    }

    #[test]
    fn failed_close_poll_does_not_announce_or_drop_the_ballot_box() {
        let mut table: Table<NullBot> = Table::new(
            werewolf_core::by_id("nine").expect("nine"),
            99,
            -100,
            NullBot::default(),
        );
        for seat in 1..=9 {
            table.seat(seat, 1000 + UserId::from(seat)).expect("入座");
        }
        table.start(7).expect("开局");
        let mut guard = 0;
        while table.state().phase() != werewolf_core::Phase::Voting {
            table
                .act(None, werewolf_core::Action::Advance)
                .expect("推进到投票");
            guard += 1;
            assert!(guard < 40);
        }
        table.open_poll().expect("开票");
        // 模拟票箱与核心会话失配：close_poll 必须失败且不产生“投票结果”公告。
        table.poll.as_mut().expect("poll").session += 1;
        let before = table.port().texts.len();
        assert!(table.close_poll().is_err());
        assert!(
            table.port().texts[before..]
                .iter()
                .all(|text| !text.contains("投票结果")),
            "关票失败前不得先发结果: {:?}",
            &table.port().texts[before..]
        );
        assert!(table.poll_open(), "失败时票箱不能被清空");
    }
}
