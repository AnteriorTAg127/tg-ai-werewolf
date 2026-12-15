//! 局面状态机：夜晚缓冲 → 结算 → 天亮 → 遗言 → 发言 → 投票 → PK → 入夜。
//!
//! 设计约束：
//! - **纯逻辑**：不持有任何 Telegram/网络句柄，所有外部副作用通过返回的 [`GameEvent`] 交给上层；
//! - **可回放**：每次成功 [`GameState::apply`] 都把 [`Action`] 记进 `history`，
//!   [`GameState::replay`] 重放同一序列得到完全相同的状态（崩溃恢复前提，见 `docs/TESTVECTORS.md` §7 P1）；
//! - **随机性只有一处**：开局洗角色用 `seed`；结算不含随机。
//!
//! 警长竞选默认关闭（`sheriff.enabled=false`），`sheriff()` 字段已预留。

use crate::board::Board;
use crate::phase::Phase;
use crate::rng::SplitMix64;
use crate::role::{Faction, Role, Seat};
use crate::settle::{self, Death, DeathCause, NightRules};
use crate::view::{GameEvent, Visibility};
use crate::vote::{self, Outcome, Vote};
use crate::win;
use crate::wolf;
use crate::wolf::WolfTieBreak;

/// 一局最多 12 个座位。
pub const MAX_SEATS: u8 = 12;

/// 玩家快照（对上层只读）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Player {
    /// 座位号（1 起）。
    pub seat: Seat,
    /// 角色。
    pub role: Role,
    /// 是否存活。
    pub alive: bool,
    /// 是否仍有投票权（白痴翻牌后为 `false`）。
    pub can_vote: bool,
    /// 白痴是否已翻牌（公开信息）。
    pub idiot_revealed: bool,
    /// 是否已退群（R17：标记离场，按弃权处理）。
    pub left: bool,
}

/// 终局结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameResult {
    /// 好人胜。
    GoodWin,
    /// 狼人胜。
    WolfWin,
    /// 平局（达到 `max_days` 或主持人和牌）。
    Draw,
}

impl GameResult {
    /// 中文说明。
    #[must_use]
    pub fn zh(self) -> &'static str {
        match self {
            Self::GoodWin => "好人阵营胜利",
            Self::WolfWin => "狼人阵营胜利",
            Self::Draw => "平局",
        }
    }
}

/// 玩家/系统动作。所有状态迁移只能通过它发生。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    /// 大厅入座（座位号 1..=12，不可重复）。
    Join {
        /// 座位。
        seat: Seat,
    },
    /// 退群/离场。
    Leave {
        /// 座位。
        seat: Seat,
    },
    /// 开局：按 `seed` 洗角色后发牌。
    Start {
        /// 洗牌种子（可复现）。
        seed: u64,
    },
    /// 狼人登记刀口（最后一次登记的为准；`None` 表示空刀）。
    WolfKill {
        /// 狼人座位。
        seat: Seat,
        /// 目标。
        target: Option<Seat>,
    },
    /// 预言家查验。
    SeerCheck {
        /// 预言家座位。
        seat: Seat,
        /// 目标。
        target: Seat,
    },
    /// 女巫使用解药（整局一次）。
    WitchHeal {
        /// 女巫座位。
        seat: Seat,
    },
    /// 女巫使用毒药（整局一次）。
    WitchPoison {
        /// 女巫座位。
        seat: Seat,
        /// 目标。
        target: Seat,
    },
    /// 守卫守护。
    GuardProtect {
        /// 守卫座位。
        seat: Seat,
        /// 目标。
        target: Seat,
    },
    /// 阶段自然推进（或超时）。
    Advance,
    /// 当前行动者明确放弃本次行动（A10）：夜间角色跳过本段、投票弃票、猎人不开枪。
    Pass {
        /// 行动者。
        seat: Seat,
    },
    /// 投票；`target: None` 为弃票。
    Vote {
        /// 投票人。
        seat: Seat,
        /// 目标。
        target: Option<Seat>,
    },
    /// 猎人开枪；`target: None` 为放弃。
    HunterShoot {
        /// 猎人座位。
        seat: Seat,
        /// 目标。
        target: Option<Seat>,
    },
    /// 上警报名/退水（第 1 天报名阶段，存活玩家可用）。
    SheriffRun {
        /// 报名者。
        seat: Seat,
        /// true=上警，false=退水。
        run: bool,
    },
    /// 移交警徽；`to: None` 表示撕毁。
    BadgeTransfer {
        /// 死亡警长座位。
        from: Seat,
        /// 继任者（存活；None=撕毁）。
        to: Option<Seat>,
    },
    /// 狼人自爆（白天发言/投票阶段；自爆者出局、本日直接入夜）。
    SelfExplode {
        /// 自爆的狼人座位。
        seat: Seat,
    },
    /// 主持人和牌。
    Draw,
}

/// 动作被拒绝的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GameError {
    /// 当前阶段不接受该动作。
    StalePhase {
        /// 期望的阶段。
        expected: Phase,
        /// 实际阶段。
        actual: Phase,
    },
    /// 座位不在局内。
    UnknownSeat(Seat),
    /// 玩家已死亡/离场，或已失去投票权。
    NotAble(Seat),
    /// 角色与动作不符。
    WrongRole {
        /// 实际角色。
        actual: Role,
    },
    /// 目标不合法（自己、已死、狼队友、重复等）。
    InvalidTarget(Seat),
    /// 座位已满。
    BoardFull(u8),
    /// 未凑齐板子人数就开局。
    NotEnoughPlayers {
        /// 当前人数。
        have: usize,
        /// 板子人数。
        need: usize,
    },
    /// 已开过局。
    AlreadyStarted,
    /// 大厅还没有人。
    EmptyLobby,
    /// 猎人还没做选择，流程被门控。
    PendingHunter(Seat),
    /// 警徽还没移交，流程被门控（`Seat` 是待移交的死亡警长）。
    PendingBadge(Seat),
    /// 女巫同夜不可双开/该药已用完。
    WitchLimit,
    /// 配置关闭了狼人自爆。
    SelfExplodeDisabled,
    /// 玩家还没入座。
    NotSeated,
    /// 业务规则拒绝（附中文说明，例如开局前的私聊预检未通过）。
    Refused(String),
    /// 夜段不符（例如守卫在狼人段行动）。
    WrongNightStage {
        /// 期望的夜段。
        expected: NightStage,
        /// 实际夜段。
        actual: NightStage,
    },
    /// 票箱已经过期（新一轮投票已开启）。
    StalePoll {
        /// 调用方持有的票箱会话号。
        expected: u64,
        /// 当前票箱会话号。
        actual: u64,
    },
}

impl GameError {
    /// 中文说明，供提示与审计日志使用。
    #[must_use]
    pub fn zh(&self) -> String {
        match self {
            Self::StalePhase { expected, actual } => {
                format!(
                    "当前阶段是 {}，此操作需要 {} 阶段",
                    actual.zh(),
                    expected.zh()
                )
            }
            Self::UnknownSeat(seat) => format!("{seat} 号不在局内"),
            Self::NotAble(seat) => format!("{seat} 号现在不能做这个操作"),
            Self::WrongRole { actual } => format!("你的身份（{}）不能做这个操作", actual.zh()),
            Self::InvalidTarget(seat) => format!("{seat} 号不是合法目标"),
            Self::BoardFull(n) => format!("座位已满（上限 {n} 人）"),
            Self::NotEnoughPlayers { have, need } => format!("当前 {have} 人，板子需要 {need} 人"),
            Self::AlreadyStarted => "本局已经开始".to_string(),
            Self::EmptyLobby => "大厅还没有人".to_string(),
            Self::PendingHunter(seat) => format!("{seat} 号猎人还没有选择开枪目标"),
            Self::PendingBadge(seat) => format!("{seat} 号警长的警徽还没有移交"),
            Self::WitchLimit => "女巫这一夜不能用这个药（同夜不可双开/整局仅一次）".to_string(),
            Self::SelfExplodeDisabled => "本局配置关闭了狼人自爆".to_string(),
            Self::NotSeated => "你还没入座".to_string(),
            Self::Refused(text) => text.clone(),
            Self::WrongNightStage { expected, actual } => {
                format!("现在是{}，此操作属于{}", actual.zh(), expected.zh())
            }
            Self::StalePoll { expected, actual } => {
                format!("投票已经过期（提交的是第 {expected} 轮，当前是第 {actual} 轮）")
            }
        }
    }
}

/// 夜间行动缓冲。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NightBuffer {
    /// 狼队刀口（最后一次登记的为准）。
    pub knife: Option<Seat>,
    /// 狼队内部票型（审计用）。
    pub wolf_votes: Vec<(Seat, Seat)>,
    /// 守卫守护目标。
    pub guard: Option<Seat>,
    /// 女巫是否用了解药。
    pub saved: bool,
    /// 女巫毒药目标。
    pub poison: Option<Seat>,
    /// 预言家查验结果（座位, 目标, 是否狼）。
    pub seer_checks: Vec<(Seat, Seat, bool)>,
}

impl NightBuffer {
    /// 按狼队票数决定刀口：票最多者胜，平票用 `seed` 定序随机，没有票就是空刀。
    ///
    /// 与 `wolf::tally_wolf_votes` 同一语义，但确定性来自局 seed，
    /// 保证「同一份 Action 序列重放得到同一刀口」（A-10 / A-16）。
    #[must_use]
    pub fn knife_from_votes(&self, seed: u64) -> Option<Seat> {
        let mut counts: Vec<(Seat, usize)> = Vec::new();
        for (_, t) in &self.wolf_votes {
            match counts.iter_mut().find(|(s, _)| s == t) {
                Some((_, n)) => *n += 1,
                None => counts.push((*t, 1)),
            }
        }
        let best = counts.iter().map(|(_, n)| *n).max()?;
        let mut tied: Vec<Seat> = counts
            .iter()
            .filter(|(_, n)| *n == best)
            .map(|(s, _)| *s)
            .collect();
        tied.sort_unstable();
        if tied.len() == 1 {
            return tied.first().copied();
        }
        let idx = SplitMix64::new(seed).pick_index(tied.len());
        tied.get(idx).copied()
    }
}

/// 警长死亡时警徽的处理方式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BadgeMode {
    /// 移交给指定存活玩家（超时未指定则撕毁）。
    #[default]
    Transfer,
    /// 直接撕毁。
    Destroy,
}

/// 警长在场时的白天发言顺序（A1）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SheriffOrder {
    /// 沿用普通顺序（存活座位升序）。
    #[default]
    RunOrder,
    /// 从警长左手边（座位号增大方向）开始。
    Left,
    /// 从警长右手边（座位号减小方向）开始。
    Right,
}

/// 进入移交警徽阶段前所处的位置（决定处理完回到哪）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeResume {
    /// 天亮公布死讯后。
    Dawn,
    /// 放逐之后（携带被放逐座位：处理完警徽再给他遗言）。
    Exile(Seat),
    /// 猎人开枪之后。
    Shoot,
    /// 自爆之后（直接进入夜晚）。
    Night,
}

/// PK 再平票的处置方式（`vote.pk_tie_result`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PkTie {
    /// 无人出局（默认）。
    #[default]
    NoExile,
    /// 从平票候选人里随机放逐一人。
    Random,
}

/// 女巫/猎人细则（`witch.*` / `hunter.*`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SideRules {
    /// 首夜可自救（`witch.self_save_first_night`）。
    pub self_save_first_night: bool,
    /// 任意夜可自救（`witch.self_save_any`）。
    pub self_save_any: bool,
    /// 同夜双药（`witch.both_potions_same_night`）。
    pub both_potions_same_night: bool,
    /// 猎人被毒可开枪（`hunter.can_shoot_when_poisoned`）。
    pub hunter_poison_shoot: bool,
    /// 狼人可自爆（`wolf.self_explode_enabled`）。
    pub self_explode_enabled: bool,
}

impl Default for SideRules {
    fn default() -> Self {
        Self {
            self_save_first_night: true,
            self_save_any: false,
            both_potions_same_night: false,
            hunter_poison_shoot: false,
            self_explode_enabled: true,
        }
    }
}

/// 一局冻结的完整规则快照（由宿主配置在开局前注入，随局面保存/回放）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GameRules {
    /// 夜间结算细则。
    pub night_rules: NightRules,
    /// 女巫/猎人/自爆细则。
    pub side_rules: SideRules,
    /// 是否启用平票 PK。
    pub pk_enabled: bool,
    /// PK 再平票处理。
    pub pk_tie: PkTie,
    /// 是否启用遗言阶段。
    pub last_words_enabled: bool,
    /// 首夜死者是否有遗言。
    pub first_night_words: bool,
    /// 是否启用警长竞选。
    pub sheriff_enabled: bool,
    /// 警徽处理方式。
    pub sheriff_badge_mode: BadgeMode,
    /// 警徽是否自动移交给下家。
    pub sheriff_badge_auto: bool,
    /// 警长票权（千分比）。
    pub sheriff_weight: u32,
    /// 白天发言顺序。
    pub sheriff_order: SheriffOrder,
    /// 狼人平票处理。
    pub wolf_tie_break: WolfTieBreak,
    /// 预言家整局不可重复查验同一人。
    pub seer_no_repeat: bool,
    /// 白痴被放逐是否翻牌。
    pub idiot_reveal_enabled: bool,
    /// 投票是否允许弃票。
    pub allow_abstain: bool,
}

impl Default for GameRules {
    fn default() -> Self {
        Self {
            night_rules: NightRules::default(),
            side_rules: SideRules::default(),
            pk_enabled: true,
            pk_tie: PkTie::default(),
            last_words_enabled: true,
            first_night_words: true,
            sheriff_enabled: false,
            sheriff_badge_mode: BadgeMode::Transfer,
            sheriff_badge_auto: false,
            sheriff_weight: vote::DEFAULT_SHERIFF_WEIGHT,
            sheriff_order: SheriffOrder::default(),
            wolf_tie_break: WolfTieBreak::default(),
            seer_no_repeat: true,
            idiot_reveal_enabled: true,
            allow_abstain: true,
        }
    }
}

/// 投票类型（`VoteSpec::kind`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoteKind {
    /// 警长竞选投票。
    Sheriff,
    /// 白天放逐投票。
    Exile,
    /// 平票 PK 投票。
    Pk,
}

/// 一次投票的唯一规则快照：公告、按钮、AI 与核心校验共用。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VoteSpec {
    /// 轮次会话号（每次进入投票阶段递增）。
    pub session: u64,
    /// 投票类型。
    pub kind: VoteKind,
    /// 当前阶段。
    pub phase: Phase,
    /// 第几天。
    pub day: u32,
    /// 第几轮（0=首轮，1=PK 轮）。
    pub round: u8,
    /// 合格选民（升序）。
    pub voters: Vec<Seat>,
    /// 可选目标（升序）。
    pub targets: Vec<Seat>,
    /// 是否允许弃票。
    pub allow_abstain: bool,
}

/// 当前应等待的超时种类（具体秒数由宿主配置决定）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeadlineKind {
    /// 夜晚行动。
    Night,
    /// 猎人开枪。
    Hunter,
    /// 警徽移交。
    Badge,
    /// 遗言/发言。
    Speech,
    /// 上警报名。
    SheriffRun,
    /// 投票。
    Voting,
    /// 其他阶段推进。
    Advance,
}

/// 严格回放失败的位置与原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayError {
    /// 历史中的动作下标。
    pub index: usize,
    /// 失败前的行动序号。
    pub seq: u64,
    /// 失败的动作。
    pub action: Action,
    /// 核心拒绝原因。
    pub source: GameError,
}

impl std::fmt::Display for ReplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "第 {} 条动作（seq {}）回放失败：{}",
            self.index,
            self.seq,
            self.source.zh()
        )
    }
}

impl std::error::Error for ReplayError {}

/// 一局狼人杀的全部状态。
/// 夜晚内部的有序分段（对齐 ASTR 流程：守卫→狼→预言家→女巫解药→女巫毒药）。
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum NightStage {
    /// 守卫行动。
    #[default]
    Guard,
    /// 狼人刀人。
    Wolf,
    /// 预言家查验。
    Seer,
    /// 女巫解药。
    WitchSave,
    /// 女巫毒药。
    WitchPoison,
    /// 夜已结算。
    Done,
}

impl NightStage {
    /// 中文简称（状态板/提示用）。
    #[must_use]
    pub fn zh(self) -> &'static str {
        match self {
            Self::Guard => "守卫行动",
            Self::Wolf => "狼人行动",
            Self::Seer => "预言家行动",
            Self::WitchSave => "女巫·解药",
            Self::WitchPoison => "女巫·毒药",
            Self::Done => "夜晚结束",
        }
    }
}

/// 猎人开枪完成后回到哪里。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HunterResume {
    /// 夜间死亡：回到天亮后的死亡流程。
    #[default]
    DayFlow,
    /// 放逐死亡：开完枪后直接进入夜晚。
    Exile,
}

/// 遗言结束后回到哪里。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum LastWordsResume {
    /// 天亮/夜间死亡流程，继续进入发言或上警。
    #[default]
    DayFlow,
    /// 放逐遗言结束后进入夜晚（或猎人开枪）。
    Exile,
}

/// 一局对局的完整状态（核心状态机；所有规则判定都在这里，`tg` 只做 Telegram 映射）。
#[derive(Clone, Debug)]
pub struct GameState {
    board: Board,
    players: Vec<Player>,
    phase: Phase,
    day: u32,
    max_days: u32,
    night_stage: NightStage,
    seed: u64,
    night: NightBuffer,
    votes: Vec<Vote>,
    pk: Vec<Seat>,
    pk_round: u8,
    pk_enabled: bool,
    speaking: Vec<Seat>,
    speaker: Option<Seat>,
    last_words: Vec<Seat>,
    pending_hunter: Option<Seat>,
    /// 本局所有死亡记录（跨天累积，`day_deaths` 每天清空，不能用来复核开枪资格）。
    deaths: Vec<Death>,
    last_guard: Option<Seat>,
    heal_used: bool,
    poison_used: bool,
    first_night_words: bool,
    sheriff: Option<Seat>,
    day_deaths: Vec<Death>,
    /// 是否启用警长竞选（`sheriff.enabled`）。
    sheriff_enabled: bool,
    /// 警徽处理方式。
    badge_mode: BadgeMode,
    /// 警长在场时的发言顺序（A1）。
    sheriff_order: SheriffOrder,
    /// 警徽是否自动移交给下一位存活玩家（A2）。
    badge_auto: bool,
    /// 第 1 天竞选是否已经进行过（含「无人上警」）。
    sheriff_done: bool,
    /// 警长票权（千分比）。
    sheriff_weight: u32,
    /// 上警候选人（按座位升序）。
    sheriff_candidates: Vec<Seat>,
    /// 等待移交的警徽（死亡警长座位）。
    pending_badge: Option<Seat>,
    /// 移交警徽结束后回到哪里。
    badge_resume: Option<BadgeResume>,
    /// 冻结的完整规则快照。
    rules: GameRules,
    /// 是否启用遗言阶段。
    last_words_enabled: bool,
    /// 预言家不可重复查验。
    seer_no_repeat: bool,
    /// 已查验过的目标（整局）。
    seer_checked: Vec<Seat>,
    /// 白痴可翻牌。
    idiot_reveal_enabled: bool,
    /// 投票允许弃票。
    allow_abstain: bool,
    /// 狼人平票处理。
    wolf_tie_break: WolfTieBreak,
    /// 本夜已行动的狼人。
    wolf_acted: Vec<Seat>,
    /// 当前投票会话号。
    vote_session: u64,
    /// 放逐猎人的待办续点。
    hunter_resume: HunterResume,
    /// 遗言结束后的续点。
    last_words_resume: LastWordsResume,
    /// 夜间结算规则（`guard.*` 配置）。
    night_rules: NightRules,
    /// PK 再平票处理（`vote.pk_tie_result`）。
    pk_tie: PkTie,
    /// 解药首夜可自救（`witch.self_save_first_night`）。
    self_save_first_night: bool,
    /// 解药任意夜可自救（`witch.self_save_any`）。
    self_save_any: bool,
    /// 同夜可用双药（`witch.both_potions_same_night`）。
    both_potions_same_night: bool,
    /// 猎人被毒可开枪（`hunter.can_shoot_when_poisoned`）。
    hunter_poison_shoot: bool,
    /// 狼人可自爆（`wolf.self_explode_enabled`）。
    self_explode_enabled: bool,
    result: Option<GameResult>,
    started: bool,
    seq: u64,
    events: Vec<GameEvent>,
    history: Vec<Action>,
}

impl GameState {
    /// 新建大厅态。
    #[must_use]
    pub fn new(board: Board, max_days: u32) -> Self {
        Self {
            board,
            players: Vec::new(),
            phase: Phase::Lobby,
            day: 0,
            max_days: max_days.max(1),
            night_stage: NightStage::Done,
            seed: 0,
            night: NightBuffer::default(),
            votes: Vec::new(),
            pk: Vec::new(),
            pk_round: 0,
            pk_enabled: true,
            speaking: Vec::new(),
            speaker: None,
            last_words: Vec::new(),
            pending_hunter: None,
            deaths: Vec::new(),
            last_guard: None,
            heal_used: false,
            poison_used: false,
            first_night_words: true,
            sheriff: None,
            day_deaths: Vec::new(),
            sheriff_enabled: false,
            badge_mode: BadgeMode::Transfer,
            sheriff_order: SheriffOrder::RunOrder,
            badge_auto: false,
            sheriff_done: false,
            sheriff_weight: vote::DEFAULT_SHERIFF_WEIGHT,
            sheriff_candidates: Vec::new(),
            rules: GameRules::default(),
            last_words_enabled: true,
            seer_no_repeat: true,
            seer_checked: Vec::new(),
            idiot_reveal_enabled: true,
            allow_abstain: true,
            wolf_tie_break: WolfTieBreak::default(),
            wolf_acted: Vec::new(),
            vote_session: 0,
            hunter_resume: HunterResume::default(),
            last_words_resume: LastWordsResume::default(),
            night_rules: NightRules::default(),
            pk_tie: PkTie::default(),
            self_save_first_night: true,
            self_save_any: false,
            both_potions_same_night: false,
            hunter_poison_shoot: false,
            self_explode_enabled: true,
            pending_badge: None,
            badge_resume: None,
            result: None,
            started: false,
            seq: 0,
            events: Vec::new(),
            history: Vec::new(),
        }
    }

    /// 用完整规则快照新建大厅态。
    #[must_use]
    pub fn with_rules(board: Board, max_days: u32, rules: GameRules) -> Self {
        let mut state = Self::new(board, max_days);
        state.set_rules(rules);
        state
    }

    /// 注入完整规则快照（开局前/恢复时）。
    pub fn set_rules(&mut self, rules: GameRules) {
        self.rules = rules.clone();
        self.night_rules = rules.night_rules;
        self.self_save_first_night = rules.side_rules.self_save_first_night;
        self.self_save_any = rules.side_rules.self_save_any;
        self.both_potions_same_night = rules.side_rules.both_potions_same_night;
        self.hunter_poison_shoot = rules.side_rules.hunter_poison_shoot;
        self.self_explode_enabled = rules.side_rules.self_explode_enabled;
        self.pk_enabled = rules.pk_enabled;
        self.pk_tie = rules.pk_tie;
        self.last_words_enabled = rules.last_words_enabled;
        self.first_night_words = rules.first_night_words;
        self.sheriff_enabled = rules.sheriff_enabled;
        self.badge_mode = rules.sheriff_badge_mode;
        self.badge_auto = rules.sheriff_badge_auto;
        self.sheriff_weight = rules
            .sheriff_weight
            .clamp(vote::VOTE_UNIT, 2 * vote::VOTE_UNIT);
        self.sheriff_order = rules.sheriff_order;
        self.wolf_tie_break = rules.wolf_tie_break;
        self.seer_no_repeat = rules.seer_no_repeat;
        self.idiot_reveal_enabled = rules.idiot_reveal_enabled;
        self.allow_abstain = rules.allow_abstain;
    }

    /// 当前冻结的规则快照。
    #[must_use]
    pub fn rules(&self) -> &GameRules {
        &self.rules
    }

    /// 是否启用遗言阶段。
    pub fn set_last_words_enabled(&mut self, on: bool) {
        self.last_words_enabled = on;
        self.rules.last_words_enabled = on;
    }

    /// 是否允许预言家重复查验。
    pub fn set_seer_no_repeat(&mut self, on: bool) {
        self.seer_no_repeat = on;
        self.rules.seer_no_repeat = on;
    }

    /// 白痴是否可翻牌。
    pub fn set_idiot_reveal_enabled(&mut self, on: bool) {
        self.idiot_reveal_enabled = on;
        self.rules.idiot_reveal_enabled = on;
    }

    /// 是否允许弃票。
    pub fn set_allow_abstain(&mut self, on: bool) {
        self.allow_abstain = on;
        self.rules.allow_abstain = on;
    }

    /// 设置狼人平票处理。
    pub fn set_wolf_tie_break(&mut self, tie: WolfTieBreak) {
        self.wolf_tie_break = tie;
        self.rules.wolf_tie_break = tie;
    }

    /// 关闭/开启「首夜死者有遗言」（`last_words.first_night_death`）。
    #[must_use]
    pub fn with_first_night_words(mut self, on: bool) -> Self {
        self.first_night_words = on;
        self.rules.first_night_words = on;
        self
    }

    /// 重放动作序列（P1 崩溃恢复）。
    #[must_use]
    pub fn replay(board: Board, max_days: u32, history: &[Action]) -> Self {
        Self::replay_with(
            board,
            max_days,
            NightRules::default(),
            PkTie::default(),
            history,
        )
    }

    /// 带规则的回放（恢复对局时用，保证历史夜间结算与配置一致）。
    #[must_use]
    pub fn replay_with(
        board: Board,
        max_days: u32,
        night_rules: NightRules,
        pk_tie: PkTie,
        history: &[Action],
    ) -> Self {
        let mut state = Self::new(board, max_days);
        state.set_night_rules(night_rules);
        state.set_pk_tie(pk_tie);
        for action in history {
            // 回放中遇到非法动作说明数据损坏：跳过并继续，尽力恢复。
            let _ = state.apply(action.clone());
        }
        state
    }

    /// 设置夜间结算规则（开局/恢复时由配置注入）。
    pub fn set_night_rules(&mut self, rules: NightRules) {
        self.night_rules = rules;
        self.rules.night_rules = rules;
    }

    /// 设置 PK 再平票处理。
    pub fn set_pk_tie(&mut self, pk_tie: PkTie) {
        self.pk_tie = pk_tie;
        self.rules.pk_tie = pk_tie;
    }

    /// 设置女巫/猎人细则（`witch.*` / `hunter.*` 配置）。
    pub fn set_side_rules(&mut self, rules: SideRules) {
        self.self_save_first_night = rules.self_save_first_night;
        self.self_save_any = rules.self_save_any;
        self.both_potions_same_night = rules.both_potions_same_night;
        self.hunter_poison_shoot = rules.hunter_poison_shoot;
        self.self_explode_enabled = rules.self_explode_enabled;
        self.rules.side_rules = rules;
    }

    /// 当前夜间结算规则。
    #[must_use]
    pub fn night_rules(&self) -> NightRules {
        self.night_rules
    }

    /// 当前 PK 再平票规则。
    #[must_use]
    pub fn pk_tie(&self) -> PkTie {
        self.pk_tie
    }

    /// 当前女巫/猎人细则。
    #[must_use]
    pub fn side_rules(&self) -> SideRules {
        SideRules {
            self_save_first_night: self.self_save_first_night,
            self_save_any: self.self_save_any,
            both_potions_same_night: self.both_potions_same_night,
            hunter_poison_shoot: self.hunter_poison_shoot,
            self_explode_enabled: self.self_explode_enabled,
        }
    }

    /// 女巫是否可自救（按配置与天数）。
    fn can_self_save(&self) -> bool {
        self.self_save_any || (self.self_save_first_night && self.day == 1)
    }

    /// 设置天数上限（下限 1）：把 `app` 配置灌进运行中的牌桌。
    pub fn set_max_days(&mut self, days: u32) {
        self.max_days = days.max(1);
    }

    /// 强制以完整规则重建规则快照（恢复历史时使用，不改变历史已产生的字段）。
    pub fn restore_rules(&mut self, rules: GameRules) {
        self.set_rules(rules);
    }

    /// 天数上限（用于快照恢复）。
    #[must_use]
    pub fn max_days(&self) -> u32 {
        self.max_days
    }

    /// 板子定义。
    #[must_use]
    pub fn board(&self) -> &Board {
        &self.board
    }

    /// 当前阶段。
    #[must_use]
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// 第几天（入夜时 +1）。
    #[must_use]
    pub fn day(&self) -> u32 {
        self.day
    }

    /// 终局结果。
    #[must_use]
    pub fn result(&self) -> Option<GameResult> {
        self.result
    }

    /// 警长座位（本阶段恒 `None`）。
    #[must_use]
    pub fn sheriff(&self) -> Option<Seat> {
        self.sheriff
    }

    /// 配置警长竞选（开局前调用；`Table`/`Room` 从 `sheriff.*` 配置透传）。
    pub fn set_sheriff(&mut self, enabled: bool, badge: BadgeMode, weight: u32) {
        self.sheriff_enabled = enabled;
        self.badge_mode = badge;
        self.sheriff_weight = weight.clamp(vote::VOTE_UNIT, 2 * vote::VOTE_UNIT);
        self.rules.sheriff_enabled = enabled;
        self.rules.sheriff_badge_mode = badge;
        self.rules.sheriff_weight = self.sheriff_weight;
    }

    /// 配置警长发言顺序（A1；开局前调用）。
    pub fn set_sheriff_order(&mut self, order: SheriffOrder) {
        self.sheriff_order = order;
        self.rules.sheriff_order = order;
    }

    /// 配置警徽自动移交（A2；开局前调用）。
    pub fn set_sheriff_badge_auto(&mut self, auto: bool) {
        self.badge_auto = auto;
        self.rules.sheriff_badge_auto = auto;
    }

    /// 是否开启警长竞选。
    #[must_use]
    pub fn sheriff_enabled(&self) -> bool {
        self.sheriff_enabled
    }

    /// 警徽模式（配置透传/换局保留用）。
    #[must_use]
    pub fn badge_mode(&self) -> BadgeMode {
        self.badge_mode
    }

    /// 警长票权（配置透传/换局保留用）。
    #[must_use]
    pub fn sheriff_weight(&self) -> u32 {
        self.sheriff_weight
    }

    /// 警长发言顺序（A1）。
    #[must_use]
    pub fn sheriff_order(&self) -> SheriffOrder {
        self.sheriff_order
    }

    /// 警徽是否自动移交（A2）。
    #[must_use]
    pub fn sheriff_badge_auto(&self) -> bool {
        self.badge_auto
    }

    /// 上警候选人（报名阶段结束后到投票结束前有效）。
    #[must_use]
    pub fn sheriff_candidates(&self) -> &[Seat] {
        &self.sheriff_candidates
    }

    /// 等待移交警徽的座位。
    #[must_use]
    pub fn pending_badge(&self) -> Option<Seat> {
        self.pending_badge
    }

    /// 玩家快照。
    #[must_use]
    pub fn players(&self) -> &[Player] {
        &self.players
    }

    /// 按座位查玩家。
    #[must_use]
    pub fn player(&self, seat: Seat) -> Option<&Player> {
        self.players.iter().find(|p| p.seat == seat)
    }

    /// 存活座位（升序）。
    #[must_use]
    pub fn alive_seats(&self) -> Vec<Seat> {
        let mut v: Vec<Seat> = self
            .players
            .iter()
            .filter(|p| p.alive && !p.left)
            .map(|p| p.seat)
            .collect();
        v.sort_unstable();
        v
    }

    /// 座位是否仍在局内（存活且未退群）。
    #[must_use]
    pub fn active(&self, seat: Seat) -> bool {
        self.player(seat).is_some_and(|p| p.alive && !p.left)
    }

    /// 仍在局内的座位（`alive_seats` 的别名）。
    #[must_use]
    pub fn active_seats(&self) -> Vec<Seat> {
        self.alive_seats()
    }

    /// 当前投票阶段的唯一规则快照；非投票阶段为 `None`。
    #[must_use]
    pub fn vote_spec(&self) -> Option<VoteSpec> {
        let kind = match self.phase {
            Phase::SheriffVoting => VoteKind::Sheriff,
            Phase::Voting => VoteKind::Exile,
            Phase::PkVoting => VoteKind::Pk,
            _ => return None,
        };
        let mut voters: Vec<Seat> = self
            .players
            .iter()
            .filter(|p| p.alive && !p.left && p.can_vote)
            .filter(|p| !(kind == VoteKind::Sheriff && self.sheriff_candidates.contains(&p.seat)))
            .filter(|p| !(kind == VoteKind::Pk && self.pk.contains(&p.seat)))
            .map(|p| p.seat)
            .collect();
        voters.sort_unstable();
        let mut targets: Vec<Seat> = match kind {
            VoteKind::Sheriff => self
                .sheriff_candidates
                .iter()
                .copied()
                .filter(|s| self.active(*s))
                .collect(),
            VoteKind::Pk => self
                .pk
                .iter()
                .copied()
                .filter(|s| self.active(*s))
                .collect(),
            VoteKind::Exile => self.alive_seats(),
        };
        targets.sort_unstable();
        targets.dedup();
        let round = if kind == VoteKind::Pk { 1 } else { 0 };
        Some(VoteSpec {
            session: self.vote_session,
            kind,
            phase: self.phase,
            day: self.day,
            round,
            voters,
            targets,
            allow_abstain: self.allow_abstain,
        })
    }

    /// 某座位作为选民看到的投票规则（目标中排除自己）。
    #[must_use]
    pub fn vote_spec_for(&self, seat: Seat) -> Option<VoteSpec> {
        let mut spec = self.vote_spec()?;
        if !spec.voters.contains(&seat) {
            return None;
        }
        spec.targets.retain(|s| *s != seat);
        Some(spec)
    }

    /// 当前投票阶段的合格选民。
    #[must_use]
    pub fn eligible_voters(&self) -> Vec<Seat> {
        self.vote_spec().map(|s| s.voters).unwrap_or_default()
    }

    /// `eligible_voters` 的别名。
    #[must_use]
    pub fn vote_eligibility(&self) -> Option<VoteSpec> {
        self.vote_spec()
    }

    /// 当前真正需要行动、且其行动会推进流程的座位（AI 调度用，C10/A10）。
    /// 按座位升序返回；已行动/已投票者不再出现。
    #[must_use]
    pub fn pending_actors(&self) -> Vec<Seat> {
        let mut out: Vec<Seat> = match self.phase {
            Phase::Lobby | Phase::Finished => Vec::new(),
            Phase::Night => match self.night_stage {
                NightStage::Guard => self.alive_seat_of(Role::Guard).into_iter().collect(),
                NightStage::Wolf => self
                    .alive_seats()
                    .into_iter()
                    .filter(|s| self.role_of(*s) == Some(Role::Wolf))
                    .filter(|s| !self.wolf_acted.contains(s))
                    .collect(),
                NightStage::Seer => self.alive_seat_of(Role::Seer).into_iter().collect(),
                NightStage::WitchSave | NightStage::WitchPoison => {
                    self.alive_seat_of(Role::Witch).into_iter().collect()
                }
                NightStage::Done => Vec::new(),
            },
            Phase::Dawn => self.pending_hunter.into_iter().collect(),
            Phase::Badge => self.pending_badge.into_iter().collect(),
            Phase::LastWords | Phase::Speaking | Phase::PkSpeaking | Phase::SheriffSpeech => {
                self.speaker.into_iter().collect()
            }
            Phase::Voting | Phase::PkVoting | Phase::SheriffVoting => {
                let voted: Vec<Seat> = self.votes.iter().map(|v| v.seat).collect();
                self.vote_spec()
                    .map(|s| {
                        s.voters
                            .into_iter()
                            .filter(|v| !voted.contains(v))
                            .collect()
                    })
                    .unwrap_or_default()
            }
            Phase::SheriffRun => self.alive_seats(),
        };
        out.sort_unstable();
        out.dedup();
        out
    }

    /// 某座位在当前局面下可被核心接受的动作（不试跑、不产生副作用）。
    ///
    /// 除具体目标动作外，按 AI 契约显式包含“跳过/弃权”：
    /// 夜间有 `Pass` 与 `WolfKill{None}`/`HunterShoot{None}`，投票有
    /// `Vote{None}`+`Pass`，并且保留 `Advance` 作为主持人/超时推进。
    #[must_use]
    pub fn legal_actions(&self, seat: Seat) -> Vec<Action> {
        let mut out: Vec<Action> = Vec::new();
        if !self.started {
            if self.phase == Phase::Lobby && self.player(seat).is_none() {
                out.push(Action::Join { seat });
            }
            return out;
        }
        if self.phase == Phase::Finished {
            return out;
        }
        let Some(player) = self.player(seat) else {
            return out;
        };
        if !player.alive || player.left {
            return out;
        }
        let active = self.alive_seats();
        let add_advance = !(self.phase == Phase::Dawn && self.pending_hunter.is_some());
        match self.phase {
            Phase::Night => {
                match (self.night_stage, player.role) {
                    (NightStage::Guard, Role::Guard) => {
                        for t in active.iter().copied() {
                            out.push(Action::GuardProtect { seat, target: t });
                        }
                    }
                    (NightStage::Wolf, Role::Wolf) => {
                        for t in active.iter().copied() {
                            if self.role_of(t) != Some(Role::Wolf) {
                                out.push(Action::WolfKill {
                                    seat,
                                    target: Some(t),
                                });
                            }
                        }
                        // 与 AI 契约同名：空刀是显式的“跳过本夜”。
                        out.push(Action::WolfKill { seat, target: None });
                    }
                    (NightStage::Seer, Role::Seer) => {
                        for t in active.iter().copied() {
                            if t == seat {
                                continue;
                            }
                            if self.night.seer_checks.iter().any(|(_, x, _)| *x == t) {
                                continue;
                            }
                            if self.seer_no_repeat && self.seer_checked.contains(&t) {
                                continue;
                            }
                            out.push(Action::SeerCheck { seat, target: t });
                        }
                    }
                    (NightStage::WitchSave, Role::Witch) => {
                        // 与 do_witch_heal 的接受条件保持一致：有刀口、未用药、
                        // 未同夜双开、刀口目标仍存活、遵守自救规则。
                        let knife = self.night.knife;
                        let heal_legal = knife.is_some_and(|t| self.active(t))
                            && !self.heal_used
                            && !self.night.saved
                            && !(self.night.poison.is_some() && !self.both_potions_same_night)
                            && self.night.poison != knife
                            && (knife != Some(seat) || self.can_self_save());
                        if heal_legal {
                            out.push(Action::WitchHeal { seat });
                        }
                    }
                    (NightStage::WitchPoison, Role::Witch) => {
                        // 与 do_witch_poison 的接受条件保持一致：未用药、
                        // 同夜已救且不允许双开时不可再毒，目标存活且不能是自己。
                        if !self.poison_used && !(self.night.saved && !self.both_potions_same_night)
                        {
                            for t in active.iter().copied() {
                                if t != seat {
                                    out.push(Action::WitchPoison { seat, target: t });
                                }
                            }
                        }
                    }
                    _ => return out,
                }
                out.push(Action::Pass { seat });
                if add_advance {
                    out.push(Action::Advance);
                }
            }
            Phase::Dawn => {
                if self.pending_hunter == Some(seat) {
                    for t in active.iter().copied() {
                        if t != seat {
                            out.push(Action::HunterShoot {
                                seat,
                                target: Some(t),
                            });
                        }
                    }
                    out.push(Action::HunterShoot { seat, target: None });
                    out.push(Action::Pass { seat });
                } else if add_advance {
                    out.push(Action::Advance);
                }
            }
            Phase::Badge => {
                if self.pending_badge == Some(seat) {
                    for t in active.iter().copied() {
                        if t != seat {
                            out.push(Action::BadgeTransfer {
                                from: seat,
                                to: Some(t),
                            });
                        }
                    }
                    out.push(Action::BadgeTransfer {
                        from: seat,
                        to: None,
                    });
                    out.push(Action::Advance);
                }
            }
            Phase::LastWords | Phase::Speaking | Phase::PkSpeaking | Phase::SheriffSpeech => {
                if self.speaker == Some(seat) {
                    out.push(Action::Advance);
                    if matches!(self.phase, Phase::Speaking | Phase::PkSpeaking)
                        && player.role == Role::Wolf
                        && self.self_explode_enabled
                    {
                        out.push(Action::SelfExplode { seat });
                    }
                }
            }
            Phase::Voting | Phase::PkVoting | Phase::SheriffVoting => {
                if let Some(spec) = self.vote_spec_for(seat) {
                    for t in spec.targets {
                        out.push(Action::Vote {
                            seat,
                            target: Some(t),
                        });
                    }
                    if spec.allow_abstain {
                        out.push(Action::Vote { seat, target: None });
                        out.push(Action::Pass { seat });
                    }
                    out.push(Action::Advance);
                }
            }
            Phase::SheriffRun => {
                out.push(Action::SheriffRun { seat, run: true });
                out.push(Action::SheriffRun { seat, run: false });
                out.push(Action::Advance);
            }
            Phase::Lobby | Phase::Finished => {}
        }
        out
    }

    /// 当前阶段某座位可选的“目标座位”（从合法动作中提取，供 AI 上下文）。
    #[must_use]
    pub fn legal_targets(&self, seat: Seat) -> Vec<Seat> {
        let mut targets: Vec<Seat> = Vec::new();
        for action in self.legal_actions(seat) {
            let target = match action {
                Action::WolfKill { target, .. }
                | Action::Vote { target, .. }
                | Action::HunterShoot { target, .. } => target,
                Action::SeerCheck { target, .. } => Some(target),
                Action::GuardProtect { target, .. } => Some(target),
                Action::WitchPoison { target, .. } => Some(target),
                Action::BadgeTransfer { to, .. } => to,
                _ => None,
            };
            if let Some(t) = target {
                if t != seat {
                    targets.push(t);
                }
            }
        }
        targets.sort_unstable();
        targets.dedup();
        targets
    }

    /// 校验一组选票（全量、无副作用）。空 slice 与不投票等价。
    pub fn validate_votes(&self, votes: &[(Seat, Option<Seat>)]) -> Result<(), GameError> {
        let spec = self.vote_spec().ok_or_else(|| self.fail(Phase::Voting))?;
        let mut seen: Vec<Seat> = Vec::new();
        for (seat, target) in votes {
            if seen.contains(seat) {
                return Err(GameError::Refused(format!("{seat} 号重复投票")));
            }
            seen.push(*seat);
            if !spec.voters.contains(seat) {
                return Err(GameError::NotAble(*seat));
            }
            match target {
                Some(t) => {
                    if t == seat || !spec.targets.contains(t) || !self.active(*t) {
                        return Err(GameError::InvalidTarget(*t));
                    }
                }
                None if !spec.allow_abstain => {
                    return Err(GameError::Refused("本局不允许弃票".to_string()));
                }
                None => {}
            }
        }
        Ok(())
    }

    /// 原子写入一批选票（只写票、不推进阶段）；任一票非法则整批不生效。
    pub fn apply_votes(
        &mut self,
        votes: &[(Seat, Option<Seat>)],
    ) -> Result<Vec<GameEvent>, GameError> {
        self.validate_votes(votes)?;
        let snapshot = self.clone();
        let before = self.events.len();
        for (seat, target) in votes {
            if let Err(err) = self.apply(Action::Vote {
                seat: *seat,
                target: *target,
            }) {
                *self = snapshot;
                return Err(err);
            }
        }
        Ok(self.events[before..].to_vec())
    }

    /// 原子关票：校验并写入全部选票，再推进结算。
    pub fn close_poll(
        &mut self,
        votes: &[(Seat, Option<Seat>)],
    ) -> Result<Vec<GameEvent>, GameError> {
        let snapshot = self.clone();
        let before = self.events.len();
        let result = (|| {
            self.validate_votes(votes)?;
            self.apply_votes(votes)?;
            self.apply(Action::Advance)?;
            Ok(self.events[before..].to_vec())
        })();
        if result.is_err() {
            *self = snapshot;
        }
        result
    }

    /// 按会话号原子关票；旧会话直接拒绝。
    pub fn close_poll_for(
        &mut self,
        session: u64,
        votes: &[(Seat, Option<Seat>)],
    ) -> Result<Vec<GameEvent>, GameError> {
        let actual = self.vote_spec().map(|s| s.session).unwrap_or(0);
        if session != actual {
            return Err(GameError::StalePoll {
                expected: session,
                actual,
            });
        }
        self.close_poll(votes)
    }

    /// 严格回放：遇到第一个非法动作立即返回错误。
    pub fn replay_strict(
        board: Board,
        max_days: u32,
        rules: &GameRules,
        history: &[Action],
    ) -> Result<Self, ReplayError> {
        let mut state = Self::with_rules(board, max_days, rules.clone());
        for (index, action) in history.iter().enumerate() {
            let seq = state.seq;
            if let Err(source) = state.apply(action.clone()) {
                return Err(ReplayError {
                    index,
                    seq,
                    action: action.clone(),
                    source,
                });
            }
        }
        Ok(state)
    }

    /// 已成功应用动作数（可用于检测外部重复消费）。
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.history.len() as u64
    }

    /// 当前事件序号。
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// 当前阶段的计时键：只要阶段/轮次/行动者变化就会变化。
    #[must_use]
    pub fn phase_key(&self) -> String {
        format!(
            "d{}-{:?}-n{:?}-s{:?}-ph{:?}-pk{}-v{}-hb{:?}{:?}",
            self.day,
            self.phase,
            self.night_stage,
            self.speaker,
            self.pending_hunter,
            self.pk_round,
            self.vote_session,
            self.pending_badge,
            self.badge_resume
        )
    }

    /// 当前需要等待的超时种类（秒数由宿主配置）。
    #[must_use]
    pub fn next_deadline(&self) -> Option<DeadlineKind> {
        match self.phase {
            Phase::Lobby | Phase::Finished => None,
            Phase::Night => Some(DeadlineKind::Night),
            Phase::Dawn if self.pending_hunter.is_some() => Some(DeadlineKind::Hunter),
            Phase::Dawn if self.pending_badge.is_some() => Some(DeadlineKind::Badge),
            Phase::Dawn => Some(DeadlineKind::Advance),
            Phase::Badge => Some(DeadlineKind::Badge),
            Phase::LastWords | Phase::Speaking | Phase::PkSpeaking | Phase::SheriffSpeech => {
                Some(DeadlineKind::Speech)
            }
            Phase::SheriffRun => Some(DeadlineKind::SheriffRun),
            Phase::Voting | Phase::PkVoting | Phase::SheriffVoting => Some(DeadlineKind::Voting),
        }
    }

    /// 已入座全部座位（升序），禁言矩阵用。
    #[must_use]
    pub fn in_game_seats(&self) -> Vec<Seat> {
        let mut v: Vec<Seat> = self.players.iter().map(|p| p.seat).collect();
        v.sort_unstable();
        v
    }

    /// 夜间缓冲（AI 决策与监看用）。
    #[must_use]
    pub fn night(&self) -> &NightBuffer {
        &self.night
    }

    /// 女巫解药是否已用。
    #[must_use]
    pub fn heal_used(&self) -> bool {
        self.heal_used
    }

    /// 女巫毒药是否已用。
    #[must_use]
    pub fn poison_used(&self) -> bool {
        self.poison_used
    }

    /// 上一夜守卫守的座位。
    #[must_use]
    pub fn last_guard(&self) -> Option<Seat> {
        self.last_guard
    }

    /// 当前唯一允许发文字的人（`None` = 全员禁言）。
    ///
    /// 只有遗言 / 轮流发言 / PK 发言阶段且轮到某人时返回 `Some`；
    /// 夜晚、天亮播报、投票、局终一律 `None`（`docs/RULES.md` §7）。
    pub fn speaker(&self) -> Option<Seat> {
        match self.phase {
            Phase::LastWords
            | Phase::Speaking
            | Phase::PkSpeaking
            | Phase::SheriffSpeech
            | Phase::Badge => self.speaker,
            _ => None,
        }
    }

    /// 已产生的事件。
    #[must_use]
    pub fn events(&self) -> &[GameEvent] {
        &self.events
    }

    /// 成功应用过的动作序列。
    #[must_use]
    pub fn history(&self) -> &[Action] {
        &self.history
    }

    /// PK 候选座位（非 PK 阶段为空）。
    #[must_use]
    pub fn pk_candidates(&self) -> &[Seat] {
        &self.pk
    }

    /// 平票是否启用 PK 轮（默认启用；关闭时平票直接无人出局）。
    pub fn set_pk_enabled(&mut self, enabled: bool) {
        self.pk_enabled = enabled;
        self.rules.pk_enabled = enabled;
    }

    /// 平票 PK 是否启用。
    pub fn pk_enabled(&self) -> bool {
        self.pk_enabled
    }

    /// 正等待选择开枪的猎人座位。
    #[must_use]
    pub fn pending_hunter(&self) -> Option<Seat> {
        self.pending_hunter
    }

    /// 当前夜/当日死亡名单。
    #[must_use]
    pub fn day_deaths(&self) -> &[Death] {
        &self.day_deaths
    }

    fn require_night_stage(&self, stage: NightStage) -> Result<(), GameError> {
        if self.phase != Phase::Night || self.night_stage != stage {
            return Err(GameError::WrongNightStage {
                expected: stage,
                actual: self.night_stage(),
            });
        }
        Ok(())
    }

    fn emit(&mut self, visibility: Visibility, kind: &str, text: impl Into<String>) -> GameEvent {
        self.seq += 1;
        let ev = GameEvent::new(self.seq, kind, visibility, text);
        self.events.push(ev.clone());
        ev
    }

    fn fail(&self, expected: Phase) -> GameError {
        GameError::StalePhase {
            expected,
            actual: self.phase,
        }
    }

    fn role_of(&self, seat: Seat) -> Option<Role> {
        self.player(seat).map(|p| p.role)
    }

    /// 应用一个动作，返回本次新增的事件。
    ///
    /// # Errors
    /// 阶段不符、角色不符、目标非法等返回 [`GameError`]，状态不变。
    pub fn apply(&mut self, action: Action) -> Result<Vec<GameEvent>, GameError> {
        let before = self.events.len();
        let recorded = action.clone();
        match action {
            Action::Join { seat } => self.do_join(seat)?,
            Action::Leave { seat } => self.do_leave(seat)?,
            Action::Start { seed } => self.do_start(seed)?,
            Action::WolfKill { seat, target } => self.do_wolf_kill(seat, target)?,
            Action::SeerCheck { seat, target } => self.do_seer_check(seat, target)?,
            Action::WitchHeal { seat } => self.do_witch_heal(seat)?,
            Action::WitchPoison { seat, target } => self.do_witch_poison(seat, target)?,
            Action::GuardProtect { seat, target } => self.do_guard(seat, target)?,
            Action::Vote { seat, target } => self.do_vote(seat, target)?,
            Action::SheriffRun { seat, run } => self.do_sheriff_run(seat, run)?,
            Action::BadgeTransfer { from, to } => self.do_badge_transfer(from, to)?,
            Action::SelfExplode { seat } => self.do_self_explode(seat)?,
            Action::HunterShoot { seat, target } => self.do_hunter_shoot(seat, target)?,
            Action::Advance => self.do_advance()?,
            Action::Pass { seat } => self.do_pass(seat)?,
            Action::Draw => {
                // 大厅里「散场」不是 draw：从未开过局就把大厅烧成 Finished 会让
                // `started` 与 `phase` 互相矛盾（A-1）。先开局才有平局可谈。
                if !self.started || self.phase == Phase::Finished {
                    return Err(self.fail(Phase::Speaking));
                }
                self.finish(GameResult::Draw);
            }
        }
        self.history.push(recorded);
        Ok(self.events[before..].to_vec())
    }

    // ---- 大厅 ----

    fn do_join(&mut self, seat: Seat) -> Result<(), GameError> {
        // R9：入座只能在真正的大厅。终局后必须显式调用 `reset_for_next_round`
        // 回到 Lobby，不能靠 Finished 直接补座（否则会丢失/混淆上一局状态）。
        if self.started && self.phase != Phase::Finished {
            return Err(GameError::AlreadyStarted);
        }
        if self.phase != Phase::Lobby {
            return Err(self.fail(Phase::Lobby));
        }
        if seat == 0 || seat > MAX_SEATS {
            return Err(GameError::InvalidTarget(seat));
        }
        if self.players.iter().any(|p| p.seat == seat) {
            return Err(GameError::InvalidTarget(seat));
        }
        let cap = self.board.roles.len().min(usize::from(MAX_SEATS));
        if self.players.len() >= cap {
            return Err(GameError::BoardFull(u8::try_from(cap).unwrap_or(MAX_SEATS)));
        }
        self.players.push(Player {
            seat,
            role: Role::Villager,
            alive: true,
            can_vote: true,
            idiot_revealed: false,
            left: false,
        });
        self.emit(Visibility::Public, "join", format!("{seat} 号入座"));
        Ok(())
    }

    /// R9：终局后回到大厅的唯一入口。保留房间级配置（板子/规则/天数）与尚未
    /// 退群的座位；清空整局历史、身份、事件和所有回合内状态。
    pub fn reset_for_next_round(&mut self) -> Result<(), GameError> {
        if self.phase != Phase::Finished {
            return Err(self.fail(Phase::Finished));
        }
        let board = self.board.clone();
        let max_days = self.max_days;
        let rules = self.rules.clone();
        let seats: Vec<Seat> = self
            .players
            .iter()
            .filter(|p| !p.left)
            .map(|p| p.seat)
            .collect();
        let mut fresh = Self::with_rules(board, max_days, rules);
        // 直接构造大厅座位，保留“原班人马”的座位，但不产生上一局事件/历史。
        for seat in seats {
            fresh.players.push(Player {
                seat,
                role: Role::Villager,
                alive: true,
                can_vote: true,
                idiot_revealed: false,
                left: false,
            });
        }
        *self = fresh;
        Ok(())
    }

    fn do_leave(&mut self, seat: Seat) -> Result<(), GameError> {
        let player = self
            .player(seat)
            .copied()
            .ok_or(GameError::UnknownSeat(seat))?;
        if player.left {
            return Ok(());
        }
        if !self.started {
            self.players.retain(|p| p.seat != seat);
            self.emit(Visibility::Public, "leave", format!("{seat} 号离开大厅"));
            return Ok(());
        }
        if self.phase == Phase::Finished {
            // 终局后的空档：座位真的释放（新人才能补进来），同时清理该座位的
            // 一切残留（警长/上警/PK/待开枪/投票），否则会留下悬空引用把局卡死。
            self.farewell_leave(seat);
            self.emit(Visibility::Public, "leave", format!("{seat} 号离场"));
            return Ok(());
        }
        if let Some(p) = self.players.iter_mut().find(|p| p.seat == seat) {
            p.left = true;
            p.alive = false;
            p.can_vote = false;
        }
        let phase = self.phase;
        let role = player.role;
        let was_speaker = self.speaker == Some(seat);
        let next_in_speaking = if was_speaker {
            self.speaking
                .iter()
                .position(|s| *s == seat)
                .and_then(|idx| {
                    self.speaking[idx + 1..]
                        .iter()
                        .copied()
                        .find(|s| *s != seat && self.player(*s).is_some_and(|p| p.alive && !p.left))
                })
        } else {
            None
        };
        let next_in_sheriff = if phase == Phase::SheriffSpeech && was_speaker {
            self.sheriff_candidates
                .iter()
                .position(|s| *s == seat)
                .and_then(|idx| {
                    self.sheriff_candidates[idx + 1..]
                        .iter()
                        .copied()
                        .find(|s| *s != seat && self.player(*s).is_some_and(|p| p.alive && !p.left))
                })
        } else {
            None
        };
        let next_in_last_words = if phase == Phase::LastWords && was_speaker {
            self.last_words
                .iter()
                .position(|s| *s == seat)
                .and_then(|idx| {
                    self.last_words[idx + 1..]
                        .iter()
                        .copied()
                        .find(|s| *s != seat && self.player(*s).is_some_and(|p| !p.left))
                })
        } else {
            None
        };
        let pending_hunter_left = self.pending_hunter == Some(seat);
        let pending_badge_left = self.pending_badge == Some(seat);
        let wolf_actor_left =
            phase == Phase::Night && self.night_stage == NightStage::Wolf && role == Role::Wolf;
        self.emit(
            Visibility::Public,
            "leave",
            format!("{seat} 号退群，本局视为弃权"),
        );
        // 队列中一律不保留离场者，避免之后再把发言权/竞选资格交给已退群座位。
        let active = self.alive_seats();
        let not_left: Vec<Seat> = self
            .players
            .iter()
            .filter(|p| !p.left)
            .map(|p| p.seat)
            .collect();
        self.speaking.retain(|s| active.contains(s));
        self.last_words.retain(|s| not_left.contains(s));
        self.sheriff_candidates.retain(|s| active.contains(s));
        self.pk.retain(|s| active.contains(s));
        // 退群者自己的票、投给退群者的票都失效（C5）。
        self.votes
            .retain(|v| active.contains(&v.seat) && v.target.is_none_or(|t| active.contains(&t)));
        // 狼队夜间票同样要清掉离场者及离场目标，否则旧票会继续参与平票并
        // 让已退群目标“占坑”（B1/C5）。
        self.night
            .wolf_votes
            .retain(|(voter, target)| active.contains(voter) && active.contains(target));
        if self.pending_hunter == Some(seat) {
            self.pending_hunter = None;
        }
        if self.pending_badge == Some(seat) {
            self.pending_badge = None;
        }
        if self.sheriff == Some(seat) {
            self.sheriff = None;
        }
        // 夜间阶段的行动者退群：视为弃权并推进（C5/A10）。
        if phase == Phase::Night {
            if wolf_actor_left {
                self.wolf_acted.push(seat);
            }
            self.reconcile_night_after_leave();
            return Ok(());
        }
        // 警徽待移交者退群：清掉挂起并沿原续点继续，不能留在 Badge 死锁（C4）。
        if pending_badge_left {
            let resume = self.badge_resume.take();
            self.pending_badge = None;
            self.speaker = None;
            if let Some(resume) = resume {
                self.after_badge_resume(resume);
            } else {
                self.enter_first_speaking();
            }
            return Ok(());
        }
        // 猎人待办者退群：取消开枪窗口并继续流程（C5）。
        if pending_hunter_left {
            if self.phase == Phase::LastWords {
                self.speaker = next_in_last_words;
                if let Some(next) = next_in_last_words {
                    self.emit(
                        Visibility::Public,
                        "last_words",
                        format!("请 {next} 号留遗言"),
                    );
                } else {
                    self.after_last_words();
                }
            } else if self.phase == Phase::Dawn {
                self.speaker = None;
                // 取消射击窗口后沿原本的续点继续：放逐出局直接入夜；
                // 夜间出局回到白天流程（C5/B1）。
                match self.hunter_resume {
                    HunterResume::Exile => {
                        if let Some(res) = self.check_win() {
                            self.finish(res);
                        } else {
                            self.enter_night_after_day();
                        }
                    }
                    HunterResume::DayFlow => {
                        // 与 `end_night` 取消猎人窗口后的收尾保持一致：
                        // 先判胜负，再处理同夜死亡的警长/警徽，最后续接白天流程。
                        if let Some(res) = self.check_win() {
                            self.finish(res);
                        } else if let Some(s) = self
                            .sheriff
                            .filter(|s| self.player(*s).is_none_or(|p| !p.alive || p.left))
                        {
                            self.begin_badge(s, BadgeResume::Dawn);
                        } else {
                            self.phase = Phase::Dawn;
                            self.after_dawn_death_flow();
                        }
                    }
                }
            }
            return Ok(());
        }
        match self.phase {
            Phase::Speaking | Phase::PkSpeaking if was_speaker => {
                if let Some(next) = next_in_speaking {
                    self.speaker = Some(next);
                    self.emit(Visibility::Public, "speaking", format!("请 {next} 号发言"));
                } else {
                    self.speaker = None;
                    self.advance_after_speaking();
                }
            }
            Phase::SheriffSpeech if was_speaker => {
                if let Some(next) = next_in_sheriff {
                    self.speaker = Some(next);
                    self.emit(
                        Visibility::Public,
                        "sheriff",
                        format!("请 {next} 号竞选发言（其余人保持安静）"),
                    );
                } else {
                    self.speaker = None;
                    self.enter_sheriff_voting();
                }
            }
            Phase::LastWords if was_speaker => {
                if let Some(next) = next_in_last_words {
                    self.speaker = Some(next);
                    self.emit(
                        Visibility::Public,
                        "last_words",
                        format!("请 {next} 号留遗言"),
                    );
                } else {
                    self.after_last_words();
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// 夜间阶段有人退群后，如果当前段已没有可行动者就跳到下一段。
    fn reconcile_night_after_leave(&mut self) {
        if self.phase != Phase::Night {
            return;
        }
        match self.night_stage {
            NightStage::Guard if !self.alive_role(Role::Guard) => self.advance_night_stage(),
            NightStage::Seer if !self.alive_role(Role::Seer) => self.advance_night_stage(),
            NightStage::WitchSave | NightStage::WitchPoison if !self.alive_role(Role::Witch) => {
                self.advance_night_stage();
            }
            NightStage::Wolf => self.finalize_wolf_if_ready(),
            _ => {}
        }
    }

    /// 玩家彻底离开这张桌子：释放座位并清掉所有指向他的残留状态。
    ///
    /// 悬空引用（`pending_hunter`/`pending_badge`/`sheriff`/上警名单/PK 名单/票箱）
    /// 会让 `advance` 永远卡在「等 4 号开枪」这类分支上，必须一并清掉。
    fn farewell_leave(&mut self, seat: Seat) {
        if let Some(p) = self.players.iter_mut().find(|p| p.seat == seat) {
            p.alive = false;
            p.can_vote = false;
            p.left = true;
        }
        self.players.retain(|p| p.seat != seat);
        if self.speaker == Some(seat) {
            self.speaker = None;
        }
        self.speaking.retain(|s| *s != seat);
        self.last_words.retain(|s| *s != seat);
        self.sheriff_candidates.retain(|s| *s != seat);
        self.pk.retain(|s| *s != seat);
        if self.sheriff == Some(seat) {
            self.sheriff = None;
        }
        if self.pending_hunter == Some(seat) {
            self.pending_hunter = None;
        }
        if self.pending_badge == Some(seat) {
            self.pending_badge = None;
        }
        self.votes.retain(|v| v.seat != seat);
    }

    fn do_start(&mut self, seed: u64) -> Result<(), GameError> {
        if self.started {
            return Err(GameError::AlreadyStarted);
        }
        if self.players.is_empty() {
            return Err(GameError::EmptyLobby);
        }
        if self.players.len() != self.board.roles.len() {
            return Err(GameError::NotEnoughPlayers {
                have: self.players.len(),
                need: self.board.roles.len(),
            });
        }
        self.seed = seed;
        self.players.sort_unstable_by_key(|p| p.seat);
        let mut roles = self.board.roles.clone();
        let mut rng = SplitMix64::new(seed);
        for i in (1..roles.len()).rev() {
            let j = rng.pick_index(i + 1);
            roles.swap(i, j);
        }
        for (player, role) in self.players.iter_mut().zip(roles) {
            player.role = role;
        }
        self.started = true;
        self.day = 0;
        let name = self.board.name;
        let n = self.players.len();
        self.emit(
            Visibility::Public,
            "start",
            format!("{name} 开局，共 {n} 人"),
        );
        self.begin_night();
        Ok(())
    }

    // ---- 夜晚 ----

    fn check_night_seat(&self, seat: Seat, role: Role) -> Result<(), GameError> {
        let p = self.player(seat).ok_or(GameError::UnknownSeat(seat))?;
        if !p.alive || p.left {
            return Err(GameError::NotAble(seat));
        }
        if p.role != role {
            return Err(GameError::WrongRole { actual: p.role });
        }
        Ok(())
    }

    fn do_wolf_kill(&mut self, seat: Seat, target: Option<Seat>) -> Result<(), GameError> {
        self.require_night_stage(NightStage::Wolf)?;
        self.check_night_seat(seat, Role::Wolf)?;
        if let Some(t) = target {
            let victim = self.player(t).ok_or(GameError::InvalidTarget(t))?;
            if !victim.alive || victim.left || victim.role == Role::Wolf {
                return Err(GameError::InvalidTarget(t));
            }
            // 同一只狼改主意：原地覆盖（保留首次提名顺序），不留两条。
            if let Some(v) = self.night.wolf_votes.iter_mut().find(|(s, _)| *s == seat) {
                v.1 = t;
            } else {
                self.night.wolf_votes.push((seat, t));
            }
        } else {
            self.night.wolf_votes.retain(|(s, _)| *s != seat);
        }
        if !self.wolf_acted.contains(&seat) {
            self.wolf_acted.push(seat);
        }
        self.finalize_wolf_if_ready();
        Ok(())
    }

    /// 所有仍可行动的狼都出手/弃权后，才统一汇总刀口并推进（C10）。
    fn finalize_wolf_if_ready(&mut self) {
        if self.phase != Phase::Night || self.night_stage != NightStage::Wolf {
            return;
        }
        let pending = self
            .alive_seats()
            .into_iter()
            .filter(|s| self.role_of(*s) == Some(Role::Wolf))
            .any(|s| !self.wolf_acted.contains(&s));
        if pending {
            return;
        }
        self.finalize_wolf_stage();
    }

    fn finalize_wolf_stage(&mut self) {
        let votes: Vec<Vote> = self
            .night
            .wolf_votes
            .iter()
            .map(|(seat, target)| Vote {
                seat: *seat,
                target: Some(*target),
            })
            .collect();
        let knife = wolf::tally_wolf_votes(&votes, self.wolf_tie_break, self.seed, self.day)
            .map(|decision| decision.target);
        self.night.knife = knife;
        // 女巫只在本段结束后得到一次最终信息：有刀口告知刀口；空刀也要明确告知（A10）。
        if let Some(witch) = self.alive_seat_of(Role::Witch) {
            if let Some(t) = knife {
                self.emit(
                    Visibility::Seat(witch),
                    "witch_knife",
                    format!("🗡 女巫提示：{t} 号被狼人刀了（要救就回 /save）。"),
                );
            } else {
                self.emit(
                    Visibility::Seat(witch),
                    "witch_no_knife",
                    "🌙 女巫提示：狼队本夜空刀，没有可救目标；请等待毒药阶段。",
                );
            }
        }
        self.advance_night_stage();
    }

    fn do_seer_check(&mut self, seat: Seat, target: Seat) -> Result<(), GameError> {
        self.require_night_stage(NightStage::Seer)?;
        self.check_night_seat(seat, Role::Seer)?;
        let t = self
            .player(target)
            .ok_or(GameError::InvalidTarget(target))?;
        if !t.alive || t.left || target == seat {
            return Err(GameError::InvalidTarget(target));
        }
        if self.night.seer_checks.iter().any(|(_, x, _)| *x == target) {
            return Err(GameError::InvalidTarget(target));
        }
        if self.seer_no_repeat && self.seer_checked.contains(&target) {
            return Err(GameError::InvalidTarget(target));
        }
        let is_wolf = t.role == Role::Wolf;
        self.night.seer_checks.push((seat, target, is_wolf));
        if !self.seer_checked.contains(&target) {
            self.seer_checked.push(target);
        }
        self.advance_night_stage();
        let verdict = if is_wolf { "狼人" } else { "好人" };
        self.emit(
            Visibility::Seat(seat),
            "seer",
            format!("查验结果：{target} 号是{verdict}"),
        );
        Ok(())
    }

    fn do_witch_heal(&mut self, seat: Seat) -> Result<(), GameError> {
        self.require_night_stage(NightStage::WitchSave)?;
        self.check_night_seat(seat, Role::Witch)?;
        if self.heal_used {
            return Err(GameError::WitchLimit);
        }
        if self.night.saved {
            return Err(GameError::WitchLimit);
        }
        if self.night.poison.is_some() && !self.both_potions_same_night {
            return Err(GameError::WitchLimit);
        }
        if self.night.poison == Some(self.night.knife.unwrap_or(0)) {
            // 自己刚毒了这个人又要救，等于白烧两瓶药，直接拒（A-11）。
            return Err(GameError::Refused(
                "你已经给这个座位下了毒，同一夜再救回来没有意义".to_string(),
            ));
        }
        // 没被刀的一夜用了解药等于白烧一次技能，直接拒（旧实现不校验，A-11）。
        let Some(target) = self.night.knife else {
            return Err(GameError::Refused("今夜没有刀口，解药无从下手".to_string()));
        };
        // 刀口目标必须在场；已退群/离场者不能被救。
        if !self.active(target) {
            return Err(GameError::InvalidTarget(target));
        }
        // 自救规则：`witch.self_save_first_night`（默认首夜）/ `witch.self_save_any`。
        if target == seat && !self.can_self_save() {
            return Err(GameError::WitchLimit);
        }
        self.night.saved = true;
        self.advance_night_stage();
        Ok(())
    }

    fn do_witch_poison(&mut self, seat: Seat, target: Seat) -> Result<(), GameError> {
        self.require_night_stage(NightStage::WitchPoison)?;
        self.check_night_seat(seat, Role::Witch)?;
        if self.poison_used || (self.night.saved && !self.both_potions_same_night) {
            return Err(GameError::WitchLimit);
        }
        let t = self
            .player(target)
            .ok_or(GameError::InvalidTarget(target))?;
        if !t.alive || t.left || target == seat {
            return Err(GameError::InvalidTarget(target));
        }
        self.night.poison = Some(target);
        self.advance_night_stage();
        Ok(())
    }

    fn do_guard(&mut self, seat: Seat, target: Seat) -> Result<(), GameError> {
        self.require_night_stage(NightStage::Guard)?;
        self.check_night_seat(seat, Role::Guard)?;
        let t = self
            .player(target)
            .ok_or(GameError::InvalidTarget(target))?;
        if !t.alive || t.left {
            return Err(GameError::InvalidTarget(target));
        }
        if self.night_rules.guard_no_repeat && self.last_guard == Some(target) {
            // 连守同一人不是非法动作，而是本次守护无效（C11）：不报错、不免疫。
            self.night.guard = None;
            self.emit(
                Visibility::Seat(seat),
                "guard",
                format!("🛡 你连续两夜守护 {target} 号，本次守护无效。"),
            );
            self.advance_night_stage();
            return Ok(());
        }
        self.night.guard = Some(target);
        self.advance_night_stage();
        Ok(())
    }

    fn resolve_night(&mut self) -> Vec<Death> {
        let rules = self.night_rules;
        let saved_this_night = self.night.saved && !self.heal_used;
        let poisoned_this_night = self.night.poison.filter(|_| !self.poison_used);
        let deaths = settle::resolve_night(
            self.night.knife,
            self.night.guard,
            saved_this_night,
            poisoned_this_night,
            &rules,
        );
        // 已退群者不再参与夜间结算，也不进入 public day_deaths（C5）。
        let deaths: Vec<Death> = deaths
            .into_iter()
            .filter(|d| self.player(d.seat).is_some_and(|p| !p.left))
            .collect();
        if self.night.saved {
            self.heal_used = true;
        }
        if self.night.poison.is_some() {
            self.poison_used = true;
        }
        self.last_guard = self.night.guard;
        for d in &deaths {
            if let Some(p) = self.players.iter_mut().find(|p| p.seat == d.seat) {
                p.alive = false;
                p.can_vote = false;
            }
            self.deaths.push(*d);
        }
        deaths
    }

    fn begin_night(&mut self) {
        self.day += 1;
        if self.day > self.max_days {
            self.finish(GameResult::Draw);
            return;
        }
        self.phase = Phase::Night;
        self.night = NightBuffer::default();
        self.wolf_acted.clear();
        self.votes.clear();
        self.pk.clear();
        self.pk_round = 0;
        self.speaker = None;
        self.speaking.clear();
        self.last_words.clear();
        self.day_deaths.clear();
        self.emit(
            Visibility::Public,
            "phase",
            format!("第 {} 夜，天黑请闭眼", self.day),
        );
        let first = self.first_night_stage();
        self.enter_night_stage(first);
    }

    /// 本夜第一段：有守卫就守卫先动，否则直接从狼人开始。
    fn first_night_stage(&self) -> NightStage {
        if self.alive_role(Role::Guard) {
            NightStage::Guard
        } else {
            NightStage::Wolf
        }
    }

    fn alive_role(&self, role: Role) -> bool {
        self.players
            .iter()
            .any(|p| p.alive && !p.left && p.role == role)
    }

    fn alive_seat_of(&self, role: Role) -> Option<Seat> {
        self.players
            .iter()
            .find(|p| p.alive && !p.left && p.role == role)
            .map(|p| p.seat)
    }

    /// 进入某个夜段：公开一条只有“哪一段”的信息 + 给该角色发私聊提示。
    fn enter_night_stage(&mut self, stage: NightStage) {
        self.night_stage = stage;
        if stage == NightStage::Done {
            self.end_night();
            return;
        }
        self.emit(
            Visibility::Public,
            "night_stage",
            format!("🌙 第 {} 夜 · {}", self.day, stage.zh()),
        );
        match stage {
            NightStage::Guard => {
                if let Some(seat) = self.alive_seat_of(Role::Guard) {
                    self.emit(
                        Visibility::Seat(seat),
                        "night_prompt",
                        "🛡 守卫行动（限时内有效，超时视为放弃）：私聊 /guard 座位 守护一名玩家（不能连守同一人）。",
                    );
                }
            }
            NightStage::Wolf => {
                let wolves: Vec<String> = self
                    .alive_seats()
                    .iter()
                    .filter(|s| self.role_of(**s) == Some(Role::Wolf))
                    .map(|s| format!("{s} 号"))
                    .collect();
                self.emit(
                    Visibility::Wolves,
                    "wolf_prompt",
                    format!(
                        "🐺 狼人行动（第 {} 夜，限时内有效，超时视为空刀）：队友 {}。私聊 /kill 座位 选刀。",
                        self.day,
                        wolves.join("、")
                    ),
                );
            }
            NightStage::Seer => {
                if let Some(seat) = self.alive_seat_of(Role::Seer) {
                    self.emit(
                        Visibility::Seat(seat),
                        "night_prompt",
                        "🔮 预言家行动（限时内有效，超时视为放弃）：私聊 /check 座位 查验一名玩家。",
                    );
                }
            }
            NightStage::WitchSave => {
                // 只对女巫本人提示。绝不能向 `Wolves` 发「本夜没有女巫段」之类的事件：
                // 那等于开局就把「本局无女巫」告诉狼队（审计 A-2）。
                if let (Some(seat), Some(knife)) =
                    (self.alive_seat_of(Role::Witch), self.night.knife)
                {
                    self.emit(
                        Visibility::Seat(seat),
                        "night_prompt",
                        format!(
                            "🧪 女巫·解药（限时内有效）：昨晚 {knife} 号被袭击。私聊 /save 使用解药，不用就等超时。"
                        ),
                    );
                }
            }
            NightStage::WitchPoison => {
                if let Some(seat) = self.alive_seat_of(Role::Witch) {
                    self.emit(
                        Visibility::Seat(seat),
                        "night_prompt",
                        "🧪 女巫·毒药（限时内有效）：私聊 /poison 座位 毒人，不用就等超时。",
                    );
                }
            }
            NightStage::Done => {}
        }
    }

    /// 推进到下一段（跳过没人/没药的段），最后一段结束后结算天亮。
    fn advance_night_stage(&mut self) {
        let mut next = match self.night_stage {
            NightStage::Guard => NightStage::Wolf,
            NightStage::Wolf => NightStage::Seer,
            NightStage::Seer => NightStage::WitchSave,
            NightStage::WitchSave => NightStage::WitchPoison,
            NightStage::WitchPoison | NightStage::Done => NightStage::Done,
        };
        loop {
            match next {
                NightStage::Guard => next = NightStage::Wolf,
                NightStage::Wolf => break,
                NightStage::Seer if self.alive_role(Role::Seer) => break,
                NightStage::Seer => next = NightStage::WitchSave,
                NightStage::WitchSave
                    if self.alive_role(Role::Witch)
                        && !self.heal_used
                        && self.night.knife.is_some() =>
                {
                    break;
                }
                NightStage::WitchSave => next = NightStage::WitchPoison,
                NightStage::WitchPoison if self.alive_role(Role::Witch) && !self.poison_used => {
                    break;
                }
                NightStage::WitchPoison | NightStage::Done => {
                    next = NightStage::Done;
                    break;
                }
            }
        }
        self.enter_night_stage(next);
    }

    /// 当前夜段（非夜晚时为 `Done`）。
    #[must_use]
    pub fn night_stage(&self) -> NightStage {
        if self.phase == Phase::Night {
            self.night_stage
        } else {
            NightStage::Done
        }
    }

    /// 挂起期间（等猎人开枪 / 等移交警徽）只接受解挂动作。
    ///
    /// 之前只有 `do_advance` 做了这个门控，`SelfExplode`/`Draw`/投票等入口各走各的，
    /// 于是能绕开猎人开枪窗口（A-4）。这里把「不变式」收敛到一处。
    fn reject_while_pending(&self) -> Result<(), GameError> {
        if let Some(h) = self.pending_hunter {
            return Err(GameError::PendingHunter(h));
        }
        if let Some(b) = self.pending_badge {
            return Err(GameError::PendingBadge(b));
        }
        Ok(())
    }

    fn do_advance(&mut self) -> Result<(), GameError> {
        match self.phase {
            Phase::Lobby | Phase::Finished => Err(self.fail(Phase::Night)),
            Phase::Night => {
                // 狼人段超时/主持人推进：按已收集的票汇总（未行动的狼视为弃权）。
                if self.night_stage == NightStage::Wolf {
                    self.finalize_wolf_stage();
                } else {
                    self.advance_night_stage();
                }
                Ok(())
            }
            Phase::Dawn => {
                if let Some(h) = self.pending_hunter {
                    return Err(GameError::PendingHunter(h));
                }
                self.enter_first_speaking();
                Ok(())
            }
            Phase::LastWords => {
                self.after_last_words();
                Ok(())
            }
            Phase::Speaking | Phase::PkSpeaking => {
                self.next_speaker();
                Ok(())
            }
            Phase::Voting | Phase::PkVoting => {
                self.close_voting();
                Ok(())
            }
            Phase::SheriffRun => {
                self.close_sheriff_run();
                Ok(())
            }
            Phase::SheriffSpeech => {
                self.next_sheriff_speaker();
                Ok(())
            }
            Phase::SheriffVoting => {
                self.close_sheriff_voting();
                Ok(())
            }
            Phase::Badge => {
                self.badge_timeout();
                Ok(())
            }
        }
    }

    /// 当前行动者的明确放弃：夜间跳过本段、猎人不开枪、投票者弃票。
    /// 非当前行动者一律拒绝，且状态不变（A10）。
    fn do_pass(&mut self, seat: Seat) -> Result<(), GameError> {
        if self.pending_hunter.is_some() {
            if self.phase == Phase::LastWords {
                return Err(GameError::Refused(
                    "遗言阶段不能使用 /pass 代替开枪".to_string(),
                ));
            }
            return self.do_hunter_shoot(seat, None);
        }
        if self.phase == Phase::Night {
            match self.night_stage {
                NightStage::Wolf => return self.do_wolf_kill(seat, None),
                NightStage::Guard => {
                    self.require_night_stage(NightStage::Guard)?;
                    self.check_night_seat(seat, Role::Guard)?;
                    self.night.guard = None;
                    self.advance_night_stage();
                    return Ok(());
                }
                NightStage::Seer => {
                    self.require_night_stage(NightStage::Seer)?;
                    self.check_night_seat(seat, Role::Seer)?;
                    self.advance_night_stage();
                    return Ok(());
                }
                NightStage::WitchSave => {
                    self.require_night_stage(NightStage::WitchSave)?;
                    self.check_night_seat(seat, Role::Witch)?;
                    self.advance_night_stage();
                    return Ok(());
                }
                NightStage::WitchPoison => {
                    self.require_night_stage(NightStage::WitchPoison)?;
                    self.check_night_seat(seat, Role::Witch)?;
                    self.advance_night_stage();
                    return Ok(());
                }
                NightStage::Done => return Err(self.fail(Phase::Night)),
            }
        }
        if matches!(
            self.phase,
            Phase::Voting | Phase::PkVoting | Phase::SheriffVoting
        ) {
            return self.do_vote(seat, None);
        }
        Err(self.fail(self.phase))
    }

    fn end_night(&mut self) {
        let deaths = self.resolve_night();
        self.day_deaths = deaths.clone();
        if deaths.is_empty() {
            self.emit(Visibility::Public, "dawn", "天亮了，昨夜是平安夜");
        } else {
            let list = deaths
                .iter()
                .map(|d| d.seat.to_string())
                .collect::<Vec<_>>()
                .join("、");
            self.emit(
                Visibility::Public,
                "dawn",
                format!("天亮了，昨夜 {list} 号死亡"),
            );
        }
        for d in &deaths {
            if self.player(d.seat).is_none_or(|p| p.left) {
                continue;
            }
            let shot_by_knife = d.cause == DeathCause::Knife;
            let shot_by_poison = d.cause == DeathCause::Poison && self.hunter_poison_shoot;
            if (shot_by_knife || shot_by_poison) && self.role_of(d.seat) == Some(Role::Hunter) {
                self.pending_hunter = Some(d.seat);
                self.hunter_resume = HunterResume::DayFlow;
            }
        }
        if let Some(hunter) = self.pending_hunter {
            // 狼全灭（好人胜）是终局，不因猎人未开枪而拖延（R20/A-8）；
            // 但狼胜必须等猎人完成开枪，否则最后的神猎人被刀时枪会被吞（C6）。
            if let Some(res) = self.check_win().filter(|r| *r == GameResult::GoodWin) {
                self.finish(res);
                return;
            }
            self.phase = Phase::Dawn;
            self.speaker = None;
            self.emit(
                Visibility::Seat(hunter),
                "hunter_prompt",
                "你被狼刀了：私聊机器人 /shoot 座位 带走一人，或 /pass 放弃",
            );
            return;
        }
        if let Some(res) = self.check_win() {
            self.finish(res);
            return;
        }
        if let Some(s) = deaths
            .iter()
            .map(|d| d.seat)
            .find(|s| self.sheriff == Some(*s))
        {
            // 快路径已在 `begin_badge` 内部接管后续流程；这里无论是否挂起都必须返回。
            self.begin_badge(s, BadgeResume::Dawn);
            return;
        }
        self.phase = Phase::Dawn;
        self.after_dawn_death_flow();
    }

    /// 天亮死讯处理完后的统一流向：第 1 晚刀死的遗言 → 首次发言（可能触发警长竞选）。
    fn after_dawn_death_flow(&mut self) {
        let queue: Vec<Seat> = if self.day == 1 && self.first_night_words {
            self.day_deaths
                .iter()
                .filter(|d| d.cause == DeathCause::Knife)
                .map(|d| d.seat)
                .filter(|s| self.player(*s).is_some_and(|p| !p.left))
                .collect()
        } else {
            Vec::new()
        };
        if !self.begin_last_words(queue, LastWordsResume::DayFlow, "请死者留遗言") {
            self.enter_first_speaking();
        }
    }

    /// 进入遗言阶段；禁用遗言或队列为空时返回 false。
    fn begin_last_words(&mut self, queue: Vec<Seat>, resume: LastWordsResume, text: &str) -> bool {
        if !self.last_words_enabled {
            return false;
        }
        let queue: Vec<Seat> = queue
            .into_iter()
            .filter(|s| self.player(*s).is_some_and(|p| !p.left))
            .collect();
        if queue.is_empty() {
            return false;
        }
        self.last_words = queue;
        self.speaker = self.last_words.first().copied();
        self.phase = Phase::LastWords;
        self.last_words_resume = resume;
        self.emit(Visibility::Public, "last_words", text);
        true
    }

    /// 遗言队列结束：有猎人待办则进入其开枪窗口，否则按来源续接白天或入夜。
    fn after_last_words(&mut self) {
        let resume = self.last_words_resume;
        self.last_words.clear();
        self.speaker = None;
        if let Some(hunter) = self.pending_hunter {
            if let Some(res) = self.check_win().filter(|r| *r == GameResult::GoodWin) {
                self.finish(res);
                return;
            }
            self.phase = Phase::Dawn;
            self.emit(
                Visibility::Seat(hunter),
                "hunter_prompt",
                "你已留完遗言：私聊机器人 /shoot 座位 带走一人，或 /pass 放弃",
            );
            return;
        }
        if let Some(res) = self.check_win() {
            self.finish(res);
            return;
        }
        match resume {
            LastWordsResume::Exile => self.enter_night_after_day(),
            LastWordsResume::DayFlow => self.enter_first_speaking(),
        }
    }

    fn do_hunter_shoot(&mut self, seat: Seat, target: Option<Seat>) -> Result<(), GameError> {
        if self.pending_hunter != Some(seat) {
            return Err(self.fail(Phase::Dawn));
        }
        // 放逐猎人必须先说完遗言，遗言阶段不能越过（C2）。
        if self.phase == Phase::LastWords {
            return Err(GameError::Refused(
                "猎人遗言还没说完，暂时不能开枪".to_string(),
            ));
        }
        // 狼队已经全灭时好人胜是终局，不必等开枪（A-8）；狼胜要等开枪后再判（C6）。
        if let Some(res) = self.check_win().filter(|r| *r == GameResult::GoodWin) {
            self.finish(res);
            return Ok(());
        }
        // 死因必须是允许开枪的那种：`settle::can_hunter_shoot` 是规则的一部分，
        // 不能只在设置 `pending_hunter` 的地方判一次（A-12）。
        let cause = settle::primary_cause(&self.deaths, seat).unwrap_or(DeathCause::Shot);
        if !settle::hunter_may_shoot(cause, self.hunter_poison_shoot) {
            return Err(GameError::NotAble(seat));
        }
        if self.role_of(seat) != Some(Role::Hunter) {
            return Err(GameError::WrongRole {
                actual: self.role_of(seat).unwrap_or(Role::Villager),
            });
        }
        if let Some(t) = target {
            let victim = self.player(t).ok_or(GameError::InvalidTarget(t))?;
            if !victim.alive || victim.left || t == seat {
                return Err(GameError::InvalidTarget(t));
            }
            if let Some(p) = self.players.iter_mut().find(|p| p.seat == t) {
                p.alive = false;
                p.can_vote = false;
            }
            self.day_deaths.push(Death {
                seat: t,
                cause: DeathCause::Shot,
            });
            self.emit(
                Visibility::Public,
                "hunter",
                format!("{seat} 号猎人开枪，带走 {t} 号"),
            );
        } else {
            self.emit(
                Visibility::Public,
                "hunter",
                format!("{seat} 号猎人没有开枪"),
            );
        }
        self.pending_hunter = None;
        // 胜负判定要等开枪、警徽处理都完成（RULES §6）。这里先处理警徽，
        // 无警徽时由 `finish_hunter_shot` 判定。
        if let Some(s) = self
            .sheriff
            .filter(|s| self.player(*s).is_none_or(|p| !p.alive))
        {
            self.begin_badge(s, BadgeResume::Shoot);
            return Ok(());
        }
        self.finish_hunter_shot();
        Ok(())
    }

    /// 猎人开枪/放弃且警徽处理完后：判胜负并按来源续接流程。
    fn finish_hunter_shot(&mut self) {
        if let Some(res) = self.check_win() {
            self.finish(res);
            return;
        }
        if let Some(hunter) = self.pending_hunter {
            // 其他猎人待办（例如警徽移交给猎人后）仍以门控为准。
            self.phase = Phase::Dawn;
            self.speaker = None;
            self.emit(Visibility::Seat(hunter), "hunter_prompt", "请处理猎人开枪");
            return;
        }
        match self.hunter_resume {
            HunterResume::Exile => self.enter_night_after_day(),
            HunterResume::DayFlow => self.after_dawn_death_flow(),
        }
    }

    /// 按 A1 配置生成发言顺序：警长左/右手边起绕圈，否则座位升序。
    fn ordered_speaking_seats(&self) -> Vec<Seat> {
        let alive = self.alive_seats();
        let Some(sheriff) = self.sheriff else {
            return alive;
        };
        match self.sheriff_order {
            SheriffOrder::RunOrder => alive,
            SheriffOrder::Left => {
                let start = alive
                    .iter()
                    .copied()
                    .find(|s| *s > sheriff)
                    .or_else(|| alive.first().copied());
                rotate_order(&alive, start, true)
            }
            SheriffOrder::Right => {
                let start = alive
                    .iter()
                    .copied()
                    .rev()
                    .find(|s| *s < sheriff)
                    .or_else(|| alive.last().copied());
                rotate_order(&alive, start, false)
            }
        }
    }

    fn enter_first_speaking(&mut self) {
        if self.day == 1 && self.sheriff_enabled && !self.sheriff_done {
            self.enter_sheriff_run();
            return;
        }
        self.speaking = self.ordered_speaking_seats();
        self.speaker = self.speaking.first().copied();
        if self.speaker.is_some() {
            self.phase = Phase::Speaking;
            let seat = self.speaker.unwrap_or_default();
            self.emit(Visibility::Public, "speaking", format!("请 {seat} 号发言"));
        } else {
            self.enter_voting();
        }
    }

    fn next_speaker(&mut self) {
        let Some(idx) = self
            .speaker
            .and_then(|s| self.speaking.iter().position(|x| *x == s))
        else {
            // 当前发言权被退群/清理后，优先继续队列里的下一位，而不是整轮跳过（C7）。
            if let Some(next) = self
                .speaking
                .iter()
                .copied()
                .find(|s| self.player(*s).is_some_and(|p| p.alive && !p.left))
            {
                self.speaker = Some(next);
                self.emit(Visibility::Public, "speaking", format!("请 {next} 号发言"));
            } else {
                self.advance_after_speaking();
            }
            return;
        };
        match self.speaking.get(idx + 1).copied() {
            Some(seat) => {
                self.speaker = Some(seat);
                self.emit(Visibility::Public, "speaking", format!("请 {seat} 号发言"));
            }
            None => {
                self.speaker = None;
                self.advance_after_speaking();
            }
        }
    }

    fn advance_after_speaking(&mut self) {
        if self.phase == Phase::PkSpeaking {
            self.enter_pk_voting();
        } else {
            self.enter_voting();
        }
    }

    // ---- 警长竞选（第 1 天）----

    fn enter_sheriff_run(&mut self) {
        self.sheriff_candidates.clear();
        self.speaker = None;
        self.phase = Phase::SheriffRun;
        self.emit(
            Visibility::Public,
            "sheriff",
            "👑 警长竞选开始：存活玩家发送 /sheriff 上警（再发一次退水）",
        );
    }

    fn do_sheriff_run(&mut self, seat: Seat, run: bool) -> Result<(), GameError> {
        if self.phase != Phase::SheriffRun {
            return Err(self.fail(Phase::SheriffRun));
        }
        let player = self.player(seat).ok_or(GameError::UnknownSeat(seat))?;
        if !player.alive || player.left {
            return Err(GameError::NotAble(seat));
        }
        let present = self.sheriff_candidates.contains(&seat);
        if run && !present {
            self.sheriff_candidates.push(seat);
            self.sheriff_candidates.sort_unstable();
            self.emit(Visibility::Public, "sheriff", format!("{seat} 号上警"));
        } else if !run && present {
            self.sheriff_candidates.retain(|s| *s != seat);
            self.emit(Visibility::Public, "sheriff", format!("{seat} 号退水"));
        }
        Ok(())
    }

    fn close_sheriff_run(&mut self) {
        if self.sheriff_candidates.is_empty() {
            self.sheriff_done = true;
            self.emit(Visibility::Public, "sheriff", "无人上警，本局没有警长");
            self.enter_first_speaking();
            return;
        }
        self.speaker = self.sheriff_candidates.first().copied();
        self.phase = Phase::SheriffSpeech;
        let seat = self.speaker.unwrap_or_default();
        self.emit(
            Visibility::Public,
            "sheriff",
            format!("请 {seat} 号竞选发言（其余人保持安静）"),
        );
    }

    fn next_sheriff_speaker(&mut self) {
        let Some(idx) = self
            .speaker
            .and_then(|s| self.sheriff_candidates.iter().position(|x| *x == s))
        else {
            if let Some(next) = self
                .sheriff_candidates
                .iter()
                .copied()
                .find(|s| self.player(*s).is_some_and(|p| p.alive && !p.left))
            {
                self.speaker = Some(next);
                self.emit(
                    Visibility::Public,
                    "sheriff",
                    format!("请 {next} 号竞选发言（其余人保持安静）"),
                );
            } else {
                self.enter_sheriff_voting();
            }
            return;
        };
        match self.sheriff_candidates.get(idx + 1).copied() {
            Some(seat) => {
                self.speaker = Some(seat);
                self.emit(
                    Visibility::Public,
                    "sheriff",
                    format!("请 {seat} 号竞选发言（其余人保持安静）"),
                );
            }
            None => {
                self.speaker = None;
                self.enter_sheriff_voting();
            }
        }
    }

    fn enter_sheriff_voting(&mut self) {
        self.vote_session += 1;
        self.votes.clear();
        self.speaker = None;
        self.phase = Phase::SheriffVoting;
        self.emit(
            Visibility::Public,
            "sheriff",
            "警长选举投票：请投给候选人（候选人不可投票）",
        );
    }

    fn close_sheriff_voting(&mut self) {
        let tally = vote::weighted_tally(&self.votes, None, vote::VOTE_UNIT);
        match vote::decide(&tally) {
            Outcome::Exiled(seat) if self.sheriff_candidates.contains(&seat) => {
                self.sheriff = Some(seat);
                self.emit(
                    Visibility::Public,
                    "sheriff",
                    format!("👑 {seat} 号当选警长（票权 1.5）"),
                );
            }
            _ => {
                self.emit(
                    Visibility::Public,
                    "sheriff",
                    "警长选举平票/无人投票，本局没有警长",
                );
            }
        }
        self.sheriff_done = true;
        self.enter_first_speaking();
    }

    // ---- 移交警徽 ----

    fn begin_badge(&mut self, from: Seat, resume: BadgeResume) -> bool {
        self.badge_resume = Some(resume);
        if self.badge_mode == BadgeMode::Transfer && self.badge_auto {
            let next = self
                .alive_seats()
                .into_iter()
                .find(|s| *s != from && *s > from)
                .or_else(|| self.alive_seats().into_iter().find(|s| *s != from));
            match next {
                Some(t) => {
                    self.sheriff = Some(t);
                    self.emit(
                        Visibility::Public,
                        "sheriff",
                        format!("{from} 号警长死亡，警徽自动移交给 {t} 号"),
                    );
                }
                None => {
                    self.sheriff = None;
                    self.emit(
                        Visibility::Public,
                        "sheriff",
                        format!("{from} 号警长死亡，无存活玩家可移交，警徽作废"),
                    );
                }
            }
            self.after_badge();
            return false;
        }
        if self.badge_mode == BadgeMode::Destroy {
            self.sheriff = None;
            self.emit(
                Visibility::Public,
                "sheriff",
                format!("{from} 号警长死亡，警徽按规则被撕毁"),
            );
            self.after_badge();
            return false;
        }
        self.pending_badge = Some(from);
        self.speaker = Some(from);
        self.phase = Phase::Badge;
        self.emit(
            Visibility::Public,
            "sheriff",
            format!("{from} 号警长死亡：发送 /badge 座位 移交，或 /badge 0 撕毁（超时自动撕毁）"),
        );
        true
    }

    fn do_badge_transfer(&mut self, from: Seat, to: Option<Seat>) -> Result<(), GameError> {
        if self.phase != Phase::Badge || self.pending_badge != Some(from) {
            return Err(self.fail(Phase::Badge));
        }
        if let Some(t) = to {
            let target = self.player(t).ok_or(GameError::InvalidTarget(t))?;
            if !target.alive || target.left || t == from {
                return Err(GameError::InvalidTarget(t));
            }
            self.sheriff = Some(t);
            self.emit(
                Visibility::Public,
                "sheriff",
                format!("👑 警徽移交给 {t} 号"),
            );
        } else {
            self.sheriff = None;
            self.emit(Visibility::Public, "sheriff", "警徽被撕毁");
        }
        self.pending_badge = None;
        self.after_badge();
        Ok(())
    }

    fn badge_timeout(&mut self) {
        if self.pending_badge.is_none() {
            // 兜底：没有待移交对象时不能把局面永久留在 Badge（C4）。
            if self.phase == Phase::Badge {
                let resume = self.badge_resume.take();
                if let Some(resume) = resume {
                    self.after_badge_resume(resume);
                } else {
                    self.speaker = None;
                    self.enter_first_speaking();
                }
            }
            return;
        }
        let resume = self.badge_resume.take();
        self.sheriff = None;
        self.pending_badge = None;
        self.emit(Visibility::Public, "sheriff", "警徽未移交，已撕毁");
        match resume {
            // 超时只决定「警徽撕毁」，不决定「回到哪」：回到哪由进入时记下的
            // `badge_resume` 决定，否则放逐警长的下午会被整段跳进夜里（A-5）。
            Some(resume) => self.after_badge_resume(resume),
            None => self.after_badge(),
        }
    }

    fn after_badge_resume(&mut self, resume: BadgeResume) {
        match resume {
            BadgeResume::Dawn => self.after_dawn_death_flow(),
            BadgeResume::Exile(seat) => {
                let can_speak = self.player(seat).is_some_and(|p| !p.left);
                if can_speak
                    && self.begin_last_words(vec![seat], LastWordsResume::Exile, "请被放逐者留遗言")
                {
                    return;
                }
                if let Some(hunter) = self.pending_hunter {
                    self.phase = Phase::Dawn;
                    self.speaker = None;
                    self.emit(
                        Visibility::Seat(hunter),
                        "hunter_prompt",
                        "你被放逐了：私聊机器人 /shoot 座位 带走一人，或 /pass 放弃",
                    );
                } else {
                    self.enter_night_after_day();
                }
            }
            BadgeResume::Shoot => self.finish_hunter_shot(),
            BadgeResume::Night => self.enter_night_after_day(),
        }
    }

    fn after_badge(&mut self) {
        if let Some(resume) = self.badge_resume.take() {
            self.after_badge_resume(resume);
        }
    }

    /// 狼人自爆：白天（发言/投票）阶段发动，自爆者立即出局，本日直接入夜。
    fn do_self_explode(&mut self, seat: Seat) -> Result<(), GameError> {
        if !matches!(
            self.phase,
            Phase::Speaking | Phase::PkSpeaking | Phase::Voting | Phase::PkVoting
        ) {
            return Err(self.fail(Phase::Speaking));
        }
        if !self.self_explode_enabled {
            return Err(GameError::SelfExplodeDisabled);
        }
        self.reject_while_pending()?;
        let player = self.player(seat).ok_or(GameError::UnknownSeat(seat))?;
        if !player.alive || player.left {
            return Err(GameError::NotAble(seat));
        }
        if player.role != Role::Wolf {
            return Err(GameError::WrongRole {
                actual: player.role,
            });
        }
        if let Some(p) = self.players.iter_mut().find(|p| p.seat == seat) {
            p.alive = false;
            p.can_vote = false;
        }
        self.emit(
            Visibility::Public,
            "explode",
            format!("{seat} 号狼人自爆！本日发言与投票中止，直接入夜"),
        );
        self.speaker = None;
        self.last_words.clear();
        self.votes.clear();
        self.pk.clear();
        // 自爆者是警长：先处理警徽（超时/撕毁），再入夜。
        if self.sheriff == Some(seat) {
            self.begin_badge(seat, BadgeResume::Night);
        } else {
            self.enter_night_after_day();
        }
        Ok(())
    }

    fn enter_voting(&mut self) {
        self.vote_session += 1;
        self.votes.clear();
        self.speaker = None;
        self.phase = Phase::Voting;
        self.emit(Visibility::Public, "voting", "请投票（可用 /vote 或按钮）");
    }

    fn enter_pk_voting(&mut self) {
        let active: Vec<Seat> = self
            .pk
            .iter()
            .copied()
            .filter(|s| self.player(*s).is_some_and(|p| p.alive && !p.left))
            .collect();
        if active.is_empty() {
            self.enter_night_after_day();
            return;
        }
        self.pk = active;
        self.vote_session += 1;
        self.votes.clear();
        self.speaker = None;
        self.phase = Phase::PkVoting;
        self.emit(
            Visibility::Public,
            "voting",
            "PK 投票开始，请在 PK 候选人中选择",
        );
    }

    // ---- 投票 ----

    fn do_vote(&mut self, seat: Seat, target: Option<Seat>) -> Result<(), GameError> {
        if !matches!(
            self.phase,
            Phase::Voting | Phase::PkVoting | Phase::SheriffVoting
        ) {
            return Err(self.fail(Phase::Voting));
        }
        self.reject_while_pending()?;
        let player = self.player(seat).ok_or(GameError::UnknownSeat(seat))?;
        if !player.alive || player.left || !player.can_vote {
            return Err(GameError::NotAble(seat));
        }
        if self.phase == Phase::SheriffVoting && self.sheriff_candidates.contains(&seat) {
            // 候选人不能投票（避免自票/操纵）。
            return Err(GameError::NotAble(seat));
        }
        if self.phase == Phase::PkVoting && self.pk.contains(&seat) {
            // PK 当事人也不能投票：否则能给自己或对手补票制造二次平票（J-3）。
            return Err(GameError::NotAble(seat));
        }
        if let Some(t) = target {
            let victim = self.player(t).ok_or(GameError::InvalidTarget(t))?;
            if !victim.alive || victim.left || t == seat {
                return Err(GameError::InvalidTarget(t));
            }
            if self.phase == Phase::PkVoting && !self.pk.contains(&t) {
                return Err(GameError::InvalidTarget(t));
            }
            if self.phase == Phase::SheriffVoting && !self.sheriff_candidates.contains(&t) {
                return Err(GameError::InvalidTarget(t));
            }
        }
        if target.is_none() && !self.allow_abstain {
            return Err(GameError::Refused("本局不允许弃票".to_string()));
        }
        if let Some(existing) = self.votes.iter_mut().find(|v| v.seat == seat) {
            existing.target = target;
        } else {
            self.votes.push(Vote { seat, target });
        }
        Ok(())
    }

    fn close_voting(&mut self) {
        // 先公示票型（投票人 → 目标；弃票单独列出），再做结算。
        if !self.votes.is_empty() {
            let mut lines = Vec::new();
            for vote in &self.votes {
                match vote.target {
                    Some(target) => lines.push(format!("{}→{}", vote.seat, target)),
                    None => lines.push(format!("{}→弃票", vote.seat)),
                }
            }
            self.emit(
                Visibility::Public,
                "vote_detail",
                format!("票型：{}", lines.join("、")),
            );
        }
        let tallies = vote::weighted_tally(&self.votes, self.sheriff, self.sheriff_weight);
        match vote::decide(&tallies) {
            Outcome::Exiled(seat) => {
                self.emit(Visibility::Public, "vote", format!("{seat} 号被放逐"));
                self.exile(seat);
            }
            Outcome::Pk(candidates) => {
                if self.pk_round == 0 && !self.pk_enabled {
                    self.emit(Visibility::Public, "vote", "本日平票，无人出局（PK 关闭）");
                    self.enter_night_after_day();
                } else if self.pk_round == 0 {
                    self.pk_round = 1;
                    self.enter_pk_speaking(candidates);
                } else {
                    match self.pk_tie {
                        PkTie::NoExile => {
                            self.emit(Visibility::Public, "vote", "PK 再次平票，本日无人出局");
                            self.enter_night_after_day();
                        }
                        PkTie::Random => {
                            // 用本次平票的候选集（不是上一轮的 `self.pk`），并采用
                            // 种子派生的确定性选择，避免同一历史因墙钟变出两种结果（C12）。
                            let candidates: Vec<Seat> = candidates
                                .into_iter()
                                .filter(|s| self.player(*s).is_some_and(|p| p.alive && !p.left))
                                .collect();
                            if candidates.is_empty() {
                                self.enter_night_after_day();
                                return;
                            }
                            let pick =
                                candidates[self.deterministic_pick(candidates.len(), b"pk-tie")];
                            self.emit(
                                Visibility::Public,
                                "vote",
                                format!("PK 再次平票，随机放逐 {pick} 号"),
                            );
                            self.exile(pick);
                        }
                    }
                }
            }
            Outcome::NoExile => {
                self.emit(Visibility::Public, "vote", "本日无人出局");
                self.enter_night_after_day();
            }
        }
    }

    /// 由对局状态派生的确定性下标：同一 seed + 同一动作历史总得到同一结果。
    fn deterministic_pick(&self, len: usize, salt: &[u8]) -> usize {
        let mut seed = self.seed;
        for (i, byte) in salt.iter().enumerate() {
            seed ^= u64::from(*byte) << (8 * (i % 8));
        }
        seed ^= u64::from(self.day).rotate_left(17)
            ^ self.vote_session.rotate_left(33)
            ^ self.seq.rotate_left(49)
            ^ (self.history.len() as u64).rotate_left(23);
        SplitMix64::new(seed).pick_index(len)
    }

    fn enter_pk_speaking(&mut self, candidates: Vec<Seat>) {
        let candidates: Vec<Seat> = candidates
            .into_iter()
            .filter(|s| self.player(*s).is_some_and(|p| p.alive && !p.left))
            .collect();
        if candidates.is_empty() {
            self.enter_night_after_day();
            return;
        }
        let list = candidates
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join("、");
        self.emit(
            Visibility::Public,
            "pk",
            format!("平票：{list} 号进入 PK 发言"),
        );
        self.pk = candidates;
        self.speaking = self.pk.clone();
        self.speaker = self.speaking.first().copied();
        self.phase = Phase::PkSpeaking;
        self.votes.clear();
    }

    fn exile(&mut self, seat: Seat) {
        let Some(player) = self.player(seat).copied() else {
            self.enter_night_after_day();
            return;
        };
        if !player.alive || player.left {
            // 已退群/已出局者不能被再次放逐（C5）。
            self.enter_night_after_day();
            return;
        }
        if self.idiot_reveal_enabled && player.role == Role::Idiot && !player.idiot_revealed {
            if let Some(p) = self.players.iter_mut().find(|p| p.seat == seat) {
                p.idiot_revealed = true;
                p.can_vote = false;
            }
            self.emit(
                Visibility::Public,
                "idiot",
                format!("{seat} 号翻牌是白痴，存活但失去投票权"),
            );
            self.enter_night_after_day();
            return;
        }
        if let Some(p) = self.players.iter_mut().find(|p| p.seat == seat) {
            p.alive = false;
            p.can_vote = false;
        }
        self.day_deaths.push(Death {
            seat,
            cause: DeathCause::Exile,
        });
        if player.role == Role::Hunter {
            self.pending_hunter = Some(seat);
            self.hunter_resume = HunterResume::Exile;
        }
        if self.sheriff == Some(seat) {
            // 快路径在 `begin_badge` 内部已经续接；无论是否挂起都返回。
            self.begin_badge(seat, BadgeResume::Exile(seat));
            return;
        }
        if self.begin_last_words(vec![seat], LastWordsResume::Exile, "请被放逐者留遗言") {
            return;
        }
        if let Some(hunter) = self.pending_hunter {
            self.phase = Phase::Dawn;
            self.speaker = None;
            self.emit(
                Visibility::Seat(hunter),
                "hunter_prompt",
                "你被放逐了：私聊机器人 /shoot 座位 带走一人，或 /pass 放弃",
            );
        } else {
            self.enter_night_after_day();
        }
    }

    fn enter_night_after_day(&mut self) {
        if let Some(res) = self.check_win() {
            self.finish(res);
            return;
        }
        self.begin_night();
    }

    fn check_win(&self) -> Option<GameResult> {
        let alive: Vec<Role> = self
            .players
            .iter()
            .filter(|p| p.alive && !p.left)
            .map(|p| p.role)
            .collect();
        match win::check_win(&alive, self.board.win) {
            Some(Faction::Good) => Some(GameResult::GoodWin),
            Some(Faction::Wolf) => Some(GameResult::WolfWin),
            None => None,
        }
    }

    fn finish(&mut self, result: GameResult) {
        self.result = Some(result);
        self.phase = Phase::Finished;
        // 终局 = 所有挂起动作作废；只清两个字段会让展示层看到自相矛盾的终局态（A-13）。
        self.speaker = None;
        self.speaking.clear();
        self.last_words.clear();
        self.votes.clear();
        self.pk.clear();
        self.pk_round = 0;
        self.pending_hunter = None;
        self.pending_badge = None;
        self.badge_resume = None;
        self.sheriff_candidates.clear();
        self.night = NightBuffer::default();
        self.night_stage = NightStage::Done;
        self.emit(Visibility::Public, "win", result.zh());
    }
}

/// 把存活座位按 `start` 起点旋转：正序（座位号递增）或倒序（递减）绕圈。
fn rotate_order(alive: &[Seat], start: Option<Seat>, ascending: bool) -> Vec<Seat> {
    let Some(start) = start else {
        return alive.to_vec();
    };
    let Some(pos) = alive.iter().position(|s| *s == start) else {
        return alive.to_vec();
    };
    if ascending {
        alive[pos..]
            .iter()
            .chain(alive[..pos].iter())
            .copied()
            .collect()
    } else {
        let mut out: Vec<Seat> = alive[..=pos].iter().rev().copied().collect();
        out.extend(alive[pos + 1..].iter().rev().copied());
        out
    }
}

#[cfg(test)]
mod witch_legal_actions_tests {
    use super::*;
    use crate::board::by_id;

    fn boot() -> GameState {
        let mut s = GameState::new(by_id("nine").expect("nine"), 99);
        for seat in 1..=9 {
            s.apply(Action::Join { seat }).expect("join");
        }
        s.apply(Action::Start { seed: 5 }).expect("start");
        s
    }

    fn seat_of(s: &GameState, role: Role) -> Seat {
        s.players
            .iter()
            .find(|p| p.alive && p.role == role)
            .map(|p| p.seat)
            .expect("role present")
    }

    fn assert_pass_advance(s: &GameState, seat: Seat) {
        let legal = s.legal_actions(seat);
        assert!(legal.contains(&Action::Pass { seat }));
        assert!(legal.contains(&Action::Advance));
    }

    #[test]
    fn witch_heal_legal_action_edges() {
        let mut s = boot();
        let witch = seat_of(&s, Role::Witch);
        let victim = seat_of(&s, Role::Villager);
        s.night_stage = NightStage::WitchSave;

        // 无刀口。
        s.night.knife = None;
        assert!(
            !s.legal_actions(witch)
                .iter()
                .any(|a| matches!(a, Action::WitchHeal { .. }))
        );
        assert_pass_advance(&s, witch);

        // 有刀口且默认首夜可自救。
        s.night.knife = Some(witch);
        assert!(
            s.legal_actions(witch)
                .contains(&Action::WitchHeal { seat: witch })
        );

        // 不能自救。
        s.self_save_first_night = false;
        assert!(
            !s.legal_actions(witch)
                .iter()
                .any(|a| matches!(a, Action::WitchHeal { .. }))
        );
        assert_pass_advance(&s, witch);
        s.self_save_any = true;
        assert!(
            s.legal_actions(witch)
                .contains(&Action::WitchHeal { seat: witch })
        );
        s.self_save_any = false;

        // 解药已用 / 本夜已救。
        s.night.knife = Some(victim);
        s.heal_used = true;
        assert!(
            !s.legal_actions(witch)
                .iter()
                .any(|a| matches!(a, Action::WitchHeal { .. }))
        );
        s.heal_used = false;
        s.night.saved = true;
        assert!(
            !s.legal_actions(witch)
                .iter()
                .any(|a| matches!(a, Action::WitchHeal { .. }))
        );

        // 刀口目标必须仍存活（退群者不能被救）。
        s.night.saved = false;
        s.players
            .iter_mut()
            .find(|p| p.seat == victim)
            .expect("victim")
            .left = true;
        assert!(
            !s.legal_actions(witch)
                .iter()
                .any(|a| matches!(a, Action::WitchHeal { .. }))
        );
        assert_pass_advance(&s, witch);
    }

    #[test]
    fn witch_poison_legal_action_edges() {
        let mut s = boot();
        let witch = seat_of(&s, Role::Witch);
        let other = seat_of(&s, Role::Villager);
        s.night_stage = NightStage::WitchPoison;

        // 毒药已用。
        s.poison_used = true;
        assert!(
            !s.legal_actions(witch)
                .iter()
                .any(|a| matches!(a, Action::WitchPoison { .. }))
        );
        assert_pass_advance(&s, witch);

        // 同夜已救且不允许双开。
        s.poison_used = false;
        s.night.saved = true;
        assert!(
            !s.legal_actions(witch)
                .iter()
                .any(|a| matches!(a, Action::WitchPoison { .. }))
        );
        assert_pass_advance(&s, witch);

        // 允许双开时出现目标，但绝不能是自己。
        s.both_potions_same_night = true;
        let legal = s.legal_actions(witch);
        assert!(legal.contains(&Action::WitchPoison {
            seat: witch,
            target: other
        }));
        assert!(!legal.iter().any(|a| matches!(
            a,
            Action::WitchPoison { target, .. } if *target == witch
        )));
    }
}
