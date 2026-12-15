//! 房间（一场对局）的 actor 循环。
//!
//! 线程模型：每个群一个 `Room`，跑在独立阻塞线程上；teloxide 的 async 任务只负责
//! 把 [`RoomCmd`] 投递进来、把 [`Table`] 的输出发出去（`Table` 内部通过 [`BotPort`] 同步发）。
//! 这样「同步主持层」与「async IO」彻底分离，见 `crates/tg/src/telegram.rs` 的模块注释。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use werewolf_core::{Action, BadgeMode, Board, DeadlineKind, GameRules, Phase, Seat, SheriffOrder};
use werewolf_store::{GameRuntime, Snapshot, Store};
use werewolf_tg::{
    AdminPlayerPolicy, BotPort, ChatId, Command, CommandOutcome, GroupMessageKind, HandleMessage,
    MessageId, PollId, PollPlan, RestoreMode, Table, TableEffect, TableShadow, UnmuteScope, UserId,
    VoiceSnapshot, commands,
};

use crate::ai::AiRunner;

/// 投递给房间的消息。
#[derive(Clone, Debug)]
pub enum RoomCmd {
    /// 群里的一条文本消息（`is_admin` 由 async 侧查 `getChatMember` 后透传）。
    Text {
        /// 发送者。
        user: UserId,
        /// 是否为群管理员（决定 `/start`、`/kick` 权限）。
        is_admin: bool,
        /// 原文。
        text: String,
    },
    /// 面板操作台下发的一条管理员命令（等价于管理员在群里发这行字）。
    Admin {
        /// 原文，如 `/werewolf end`。
        text: String,
    },
    /// 一条 `PollAnswer`。
    PollAnswer {
        /// 收到答案的 Poll 消息 id（旧局/旧会话的答案必须拒绝，D3）。
        poll_id: PollId,
        /// 投票者。
        user: UserId,
        /// 选中的选项下标（空 = 撤票）。
        choices: Vec<usize>,
    },
    /// 内联按钮投票（选项超过 10 时）。
    CallbackVote {
        /// 点击者。
        user: UserId,
        /// 投给的座位。
        target: Seat,
        /// 投票会话号（旧局/旧轮次按钮点击必须失效，D3）。
        session: Option<u64>,
        /// 开局局次（P4：核心 vote_session 在换局后重置，必须另带全局代际）。
        round: u64,
    },
    /// 玩家私聊发来的一条文本（夜间 /kill、/check 等指令走这里）。
    PrivateText {
        /// 发送者。
        user: UserId,
        /// 原文。
        text: String,
    },
    /// 玩家私聊了 Bot（确认私聊通道可达；开局预检用）。
    DmReachable {
        /// 玩家。
        user: UserId,
    },
    /// 警长竞选按钮（上警/退水）。
    SheriffButton {
        /// 点击者。
        user: UserId,
        /// `true` = 上警，`false` = 退水。
        run: bool,
    },
    /// 深链入座（私聊 `/start join_<chat>_<seat>`）。
    JoinLink {
        /// 玩家。
        user: UserId,
        /// 指定座位（`None` 自动分配）。
        seat: Option<Seat>,
        /// 是否为群管理员/群主（P11：所有入座入口统一策略）。
        is_admin: bool,
    },
    /// 群里的一条任意类型消息（P6/P7：文字、说明文字、媒体、贴纸、Poll……）。
    GroupMessage {
        /// 发送者。
        user: UserId,
        /// 是否为群管理员（决定命令权限与豁免）。
        is_admin: bool,
        /// 消息 id（违规删除用）。
        message_id: MessageId,
        /// 消息类型。
        kind: GroupMessageKind,
        /// 文本或说明文字；媒体/贴纸可能为 `None`。
        text: Option<String>,
    },
    /// 有成员退群（`left_chat_member`）。
    ///
    /// 局中退群=弃权：座位释放、**立刻**收走发言权并推进阶段，
    /// 不再等他发言/行动把整局拖到超时。
    MemberLeft {
        /// 退群的用户。
        user: UserId,
    },
    /// 优雅关闭。
    Close,
}

/// 房间对一条消息的处理结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoomReply {
    /// 命令处理完毕（回复已由主持层私聊发出）。
    Command(CommandOutcome),
    /// 深链入座成功。
    Seated(Seat),
    /// 深链入座被拒（原因已私聊）。
    SeatRefused(String),
    /// 投票被接受。
    VoteAccepted,
    /// 投票被拒。
    VoteRejected,
    /// 投票/按钮被拒（附中文原因）。
    VoteRejectedWith(String),
    /// 私聊通道确认。
    DmOk,
    /// 警长竞选按钮已处理。
    SheriffButtonOk,
    /// 房间关闭。
    Closed,
    /// 计时器到点、自动推进了一个阶段。
    TimedOut(String),
    /// 群消息通过发言闸门（未删除）。
    MessageAllowed {
        /// 本轮剩余条数。
        remaining: Option<u8>,
    },
    /// 群消息被发言闸门拦下（已删除或仅私聊提醒）。
    MessageRejected {
        /// 对同一玩家的累计违规次数（配额用尽时可能为 `None`）。
        warnings: Option<u8>,
    },
}

/// 各阶段的时长（秒）；由 `Config` 派生，测试里可以整体调小。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timings {
    /// 夜晚行动窗口。
    pub night_sec: u64,
    /// 投票窗口。
    pub voting_sec: u64,
    /// 白天每名存活玩家的讨论时长（整段 = 该值 × 存活人数）。
    pub speech_sec: u64,
    /// 遗言窗口。
    pub last_words_sec: u64,
    /// 状态板最短刷新间隔（毫秒）；0 = 每次阶段变化/命令都刷新。
    pub board_ms: u64,
    /// 倒计时播报点（秒）：剩余时间到点后群里播报一次「还剩 N 秒」；0 = 关闭。
    pub announce_sec: u64,
}

impl Timings {
    /// 从配置构造：`night.action_timeout_sec`、`vote.duration_sec`、
    /// `speech.duration_sec`、`last_words.duration_sec`。
    #[must_use]
    pub fn from_config(config: &crate::config::Config) -> Self {
        Timings {
            night_sec: u64::from(config.night.action_timeout_sec),
            voting_sec: u64::from(config.vote.duration_sec),
            speech_sec: u64::from(config.speech.duration_sec),
            last_words_sec: u64::from(config.last_words.duration_sec),
            board_ms: config.bot.state_board_edit_interval_ms,
            announce_sec: u64::from(config.vote.announce_countdown_at),
        }
    }

    /// 所有阶段都用同一个时长（测试、压测用）。
    #[must_use]
    pub const fn uniform(sec: u64) -> Self {
        Timings {
            night_sec: sec,
            voting_sec: sec,
            speech_sec: sec,
            last_words_sec: sec,
            board_ms: 0,
            announce_sec: 0,
        }
    }
}

impl Default for Timings {
    fn default() -> Self {
        Timings::uniform(120)
    }
}

/// 单局配置冻结快照的 schema 版本（R1/D8）。
pub const GAME_CONFIG_SCHEMA: u32 = 1;

/// 一局开局时冻结的完整配置（R1/D8）。
///
/// 恢复时**只**使用这份快照，不再用当前 `config.toml` 覆盖任何规则。
/// 无法解析/版本不认识/缺字段时必须拒绝自动续局。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedGameConfig {
    /// schema 版本。
    pub schema: u32,
    /// 板子（含角色与胜负条件）。
    pub board: PersistedBoard,
    /// 天数上限。
    pub max_days: u32,
    /// 完整规则。
    pub rules: GameRules,
    /// 各阶段时限。
    pub timings: Timings,
    /// 每轮发言条数上限。
    pub max_messages: u8,
    /// 投票介质（`auto` / `poll` / `buttons`）。
    pub vote_mode: String,
    /// 管理员入座策略。
    pub admin_player_policy: AdminPlayerPolicy,
    /// 发言窗口权限范围（`text_only` / `text_media`）。
    pub unmute_scope: String,
    /// 终局/大厅权限恢复模式（`chat_default` / `snapshot`）。
    pub restore_mode: String,
    /// 超限/非发言消息是否撤回。
    pub enforce_delete: bool,
    /// 机器人语言（当前固定 zh-CN；随快照冻结）。
    pub language: String,
}

/// 可持久化的板子副本（`Board` 的 `&'static str` 字段不能直接 Deserialize）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedBoard {
    /// 稳定 ID。
    pub id: String,
    /// 中文名。
    pub name: String,
    /// 角色列表。
    pub roles: Vec<werewolf_core::Role>,
    /// 胜负条件。
    pub win: werewolf_core::WinCondition,
}

impl From<&Board> for PersistedBoard {
    fn from(board: &Board) -> Self {
        Self {
            id: board.id.to_string(),
            name: board.name.to_string(),
            roles: board.roles.clone(),
            win: board.win,
        }
    }
}

impl PersistedGameConfig {
    /// 从配置构造一份默认冻结快照（未应用 `RoomSetup` 的规则）。
    #[must_use]
    pub fn from_base(
        board: Board,
        max_days: u32,
        timings: Timings,
        admin_player_policy: AdminPlayerPolicy,
    ) -> Self {
        Self {
            schema: GAME_CONFIG_SCHEMA,
            board: PersistedBoard::from(&board),
            max_days,
            rules: GameRules::default(),
            timings,
            max_messages: werewolf_core::voice::DEFAULT_MAX_MESSAGES,
            vote_mode: "auto".to_string(),
            admin_player_policy,
            unmute_scope: "text_only".to_string(),
            restore_mode: "chat_default".to_string(),
            enforce_delete: true,
            language: "zh-CN".to_string(),
        }
    }

    /// 投票介质（解析失败返回 `None`，恢复必须拒绝）。
    #[must_use]
    pub fn parsed_vote_mode(&self) -> Option<werewolf_tg::VoteMode> {
        match self.vote_mode.as_str() {
            "auto" => Some(werewolf_tg::VoteMode::Auto),
            "poll" => Some(werewolf_tg::VoteMode::Poll),
            "buttons" => Some(werewolf_tg::VoteMode::Buttons),
            _ => None,
        }
    }

    /// 权限范围（解析失败返回 `None`）。
    #[must_use]
    pub fn parsed_unmute_scope(&self) -> Option<UnmuteScope> {
        match self.unmute_scope.as_str() {
            "text_only" => Some(UnmuteScope::TextOnly),
            "text_media" => Some(UnmuteScope::TextMedia),
            _ => None,
        }
    }

    /// 权限恢复模式（解析失败返回 `None`）。
    #[must_use]
    pub fn parsed_restore_mode(&self) -> Option<RestoreMode> {
        match self.restore_mode.as_str() {
            "chat_default" => Some(RestoreMode::ChatDefault),
            "snapshot" => Some(RestoreMode::Snapshot),
            _ => None,
        }
    }
}

/// 恢复一局所需的数据（从 `werewolf_store` 读出来、解码完成后）。
#[derive(Clone, Debug)]
pub struct RestoreData {
    /// 板子。
    pub board: Board,
    /// 天数上限。
    pub max_days: u32,
    /// 座位 → 用户。
    pub users: BTreeMap<Seat, UserId>,
    /// 动作历史。
    pub actions: Vec<Action>,
    /// 夜间结算规则（`guard.*`）。
    pub night_rules: werewolf_core::NightRules,
    /// PK 再平票处理（`vote.pk_tie_result`）。
    pub pk_tie: werewolf_core::PkTie,
    /// 每轮发言条数上限（`speech.max_messages_per_turn`）。
    pub max_messages: u8,
    /// 女巫/猎人细则（`witch.*` / `hunter.*`）。
    pub side_rules: werewolf_core::SideRules,
    /// 最近一局的 game_id（恢复后继续写同一行）。
    pub game_id: String,
    /// 投票介质（`vote.mode`）。
    pub vote_mode: werewolf_tg::VoteMode,
    /// AI 占用的座位（崩溃恢复后必须还原，否则 AI 座位凭空消失）。
    pub ai_seats: Vec<Seat>,
    /// 冻结的开局配置；`None` 仅用于旧测试手工构造（生产恢复必须为 `Some`）。
    pub config: Option<PersistedGameConfig>,
    /// 运行时元数据（`exempt` / `dm_ok` / `dm_preflight`，R2）。
    pub runtime: Option<GameRuntime>,
    /// 开局前权限快照（R7；用户 id → 快照；未配置 snapshot 时为空）。
    pub voice_snapshots: BTreeMap<UserId, VoiceSnapshot>,
    /// 开局时权限读取失败、按群默认降级的用户（R7）。
    pub snapshot_missing_users: BTreeSet<UserId>,
}

/// 持久化配置：一个共享的 store + 可选的恢复数据。
#[derive(Clone)]
pub struct Persist {
    /// 数据库句柄。
    pub store: Arc<Store>,
    /// 启动时恢复一局（`None` = 新开一局）。
    pub restore: Option<RestoreData>,
}

/// 群消息违规审计记录（R15：每累计三次记录一条；只审计、不处罚）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageAudit {
    /// 违规用户。
    pub user: UserId,
    /// 该用户累计违规次数（3、6、9……）。
    pub warnings: u8,
    /// 当前阶段中文名（便于排障）。
    pub phase: &'static str,
}

/// 一场对局。
pub struct Room<P: BotPort> {
    table: Table<P>,
    persist: Option<Persist>,
    /// 本局冻结配置（R1/D8）。
    game_config: PersistedGameConfig,
    /// 配置快照是否已写入 `game_configs`。
    config_persisted: bool,
    /// 已落库的最大事件 seq（避免重复写）。
    events_persisted: u64,
    timings: Timings,
    /// 当前阶段的起点（阶段签名变化时重置）。
    started: Instant,
    /// 本阶段是否已播报倒计时（阶段/发言人变化时复位）。
    /// 已播报倒计时的「阶段键」：同一键只播一次（夜内按夜段细分）。
    countdown_announced: Option<PhaseStamp>,
    /// 当前阶段的手动延长量（`/werewolf extend`，阶段变化时清零）。
    time_offset: Duration,
    /// 暂停时的剩余时长（`/werewolf pause`）；`None` 表示计时正在走。
    paused: Option<Duration>,
    /// 阶段签名：阶段 + 天数，用来判断阶段是否变化。
    /// (阶段, 天数, 夜段, 当前发言者, 投票会话号)；任何一项变化都视为新窗口（D7/C8）。
    stamp: PhaseStamp,
    /// 上一次刷新状态板的时刻。
    board_at: Instant,
    /// 上一次写入状态板的文本；相同文本不发编辑（避免 TG「message is not modified」）。
    last_board: Option<String>,
    /// AI 玩家驱动（未配置 AI 时为 `None`）。
    ai: Option<AiRunner>,
    ai_max_fill: usize,
    ai_host_narration: bool,
    ai_review: bool,
    narrated: BTreeSet<(u32, Phase)>,
    reviewed: bool,
    /// 是否在开局时用 AI 补满空位。
    ai_fill: bool,
    /// 本局发言文本（AI 的公开上下文；人类发言与 AI 代发都记在这里）。
    speech_log: Vec<String>,
    /// 本局唯一的 game_id（`{chat}-{毫秒时间戳}`）；换局时更换，多局历史互不覆盖。
    game_id: String,
    /// 已同步到的开局序号（`Table::round_no`）。
    round_no: u64,
    /// 已私聊提醒过发言的 (天数, 座位)；换人/换天自动重新提醒。
    announced_speaker: Option<(u32, Seat)>,
    /// 已私聊提醒过的开票 (天数, 阶段)。
    announced_vote: Option<(u32, Phase, u64)>,
    /// 已私聊播报过「第 N 夜开始」的天数（每夜一次，避免刷屏）。
    announced_night: Option<u32>,
    /// 本轮启动是否已做过一次「按真实状态对齐禁言」。
    voice_reconciled: bool,
    /// 本房间是否来自快照恢复（首拍禁言策略不同）。
    restored: bool,
    /// 群消息违规审计记录（R15）。
    audits: Vec<MessageAudit>,
    /// 异步 AI worker（`spawn_room` 路径）；同步测试/直连 Room 仍用 `ai`。
    ai_worker: Option<AiWorker>,
    ai_job_seq: u64,
    ai_inflight: Option<AiInflight>,
    /// 某个桌面视图已经驱动过且没有产生动作，避免 0 效果结果反复重派。
    ai_drive_quiet: Option<AiView>,
    /// 计时到点正在等 AI 猎人开枪，结果落地后继续 tick。
    ai_tick_pending: bool,
    /// 上一任务被丢弃，下一次派单让 worker 回滚去重标记。
    ai_rollback_pending: bool,
}

/// 计时/阶段签名（D7：夜段、投票会话、发言人变化都算新段）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PhaseStamp {
    phase: Phase,
    day: u32,
    night_stage: werewolf_core::NightStage,
    speaker: Option<Seat>,
    vote_session: u64,
}

/// 异步 AI 结果应用前必须匹配的桌面视图。
#[derive(Clone, Debug, PartialEq, Eq)]
struct AiView {
    game_id: String,
    round_no: u64,
    stamp: PhaseStamp,
    poll_open: bool,
    history_len: usize,
    speech_len: usize,
    votes: usize,
}

/// 异步 AI 任务类型。
#[derive(Clone, Copy, Debug)]
enum AiJobKind {
    Drive,
    Narrate { day: u32, phase: Phase },
    Review,
    Hunter { seat: Seat },
}

/// 投递给 AI worker 的单个任务（输入是桌面影子，不接触 Telegram）。
struct AiJob {
    id: u64,
    view: AiView,
    game_id: String,
    kind: AiJobKind,
    speech_log: Vec<String>,
    shadow: TableShadow,
    /// worker 在上一任务被丢弃时回滚去重标记，避免重票/重行动。
    rollback: bool,
}

/// worker 计算结果。
struct AiResult {
    id: u64,
    view: AiView,
    kind: AiJobKind,
    outcome: AiOutcome,
}

enum AiOutcome {
    Drive { effects: Vec<TableEffect> },
    Narrate(Option<String>),
    Review(Option<String>),
    Hunter(Option<Seat>),
}

struct AiWorker {
    tx: Sender<AiJob>,
    handle: JoinHandle<()>,
}

struct AiInflight {
    id: u64,
    view: AiView,
}

/// 房间线程与 AI worker 共用的事件（命令与 AI 结果都唤醒房间）。
enum RoomEvent {
    Cmd(RoomCmd),
    Ai(AiResult),
}

impl<P: BotPort> Room<P> {
    /// 本局唯一的 `game_id`（AI 轨迹与复盘都按它落库）。
    #[must_use]
    pub fn game_id(&self) -> &str {
        &self.game_id
    }
}

/// 生成一局唯一的 game_id（时间戳 + 进程内自增序号，避免同一毫秒内碰撞）。
fn new_game_id(chat: ChatId) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{chat}-{ms}-{seq}")
}

fn vote_mode_name(mode: werewolf_tg::VoteMode) -> &'static str {
    match mode {
        werewolf_tg::VoteMode::Auto => "auto",
        werewolf_tg::VoteMode::Poll => "poll",
        werewolf_tg::VoteMode::Buttons => "buttons",
    }
}

fn unmute_scope_name(scope: UnmuteScope) -> &'static str {
    match scope {
        UnmuteScope::TextOnly => "text_only",
        UnmuteScope::TextMedia => "text_media",
    }
}

fn restore_mode_name(mode: RestoreMode) -> &'static str {
    match mode {
        RestoreMode::ChatDefault => "chat_default",
        RestoreMode::Snapshot => "snapshot",
    }
}

impl<P: BotPort> Room<P> {
    /// 用板子、群、端口创建大厅（尚未开局）。
    #[must_use]
    pub fn new(board: Board, chat: ChatId, admin_policy: AdminPlayerPolicy, port: P) -> Self {
        Room::with_timings(board, chat, admin_policy, port, Timings::default())
    }

    /// 同 [`Room::new`]，但指定各阶段时长。
    #[must_use]
    pub fn with_timings(
        board: Board,
        chat: ChatId,
        admin_policy: AdminPlayerPolicy,
        port: P,
        timings: Timings,
    ) -> Self {
        let mut table = Table::new(board, 0, chat, port);
        table.set_admin_policy(admin_policy);
        // 生产路径开启“开局前私聊预检”：每个真人座位都必须先私聊过 Bot。
        table.set_dm_preflight(true);
        let stamp = PhaseStamp {
            phase: table.state().phase(),
            day: table.state().day(),
            night_stage: table.state().night_stage(),
            speaker: table.speaker(),
            vote_session: table.state().vote_spec().map_or(0, |spec| spec.session),
        };
        let game_config = PersistedGameConfig::from_base(
            table.state().board().clone(),
            table.state().max_days(),
            timings,
            admin_policy,
        );
        Room {
            table,
            persist: None,
            game_config,
            config_persisted: false,
            events_persisted: 0,
            timings,
            started: Instant::now(),
            countdown_announced: None,
            time_offset: Duration::ZERO,
            paused: None,
            stamp,
            board_at: Instant::now() - Duration::from_millis(timings.board_ms),
            last_board: None,
            ai: None,
            ai_max_fill: 0,
            ai_host_narration: false,
            ai_review: false,
            narrated: BTreeSet::new(),
            reviewed: false,
            ai_fill: false,
            speech_log: Vec::new(),
            game_id: new_game_id(chat),
            round_no: 0,
            announced_speaker: None,
            announced_vote: None,
            announced_night: None,
            voice_reconciled: false,
            restored: false,
            audits: Vec::new(),
            ai_worker: None,
            ai_job_seq: 0,
            ai_inflight: None,
            ai_drive_quiet: None,
            ai_tick_pending: false,
            ai_rollback_pending: false,
        }
    }

    /// 处理一条消息；返回 `None` 表示该关闭房间。
    pub fn handle(&mut self, cmd: RoomCmd) -> Option<RoomReply> {
        // 面板操作台：以“管理员在群里发这句话”的形式复用同一条命令链路。
        let cmd = match cmd {
            RoomCmd::Admin { text } => RoomCmd::Text {
                user: 0,
                is_admin: true,
                text,
            },
            other => other,
        };
        let reply = self.handle_inner(cmd);
        self.settle();
        self.persist();
        reply
    }

    /// A7：下一次倒计时提醒的时刻（暂停/已播报/未配置/无期限时为 `None`）。
    ///
    /// 提醒点 = `deadline - announce_sec`；若阶段时长本身不超过 announce_sec，
    /// 该时刻已落在进入窗口之前，返回 `now`，进入窗口立即播报一次。
    #[must_use]
    pub fn reminder_at(&self) -> Option<Instant> {
        if self.timings.announce_sec == 0 || self.paused.is_some() {
            return None;
        }
        if self.countdown_announced == Some(self.phase_stamp()) {
            return None;
        }
        let deadline = self.deadline()?;
        let lead = Duration::from_secs(self.timings.announce_sec);
        Some(deadline.checked_sub(lead).unwrap_or_else(Instant::now))
    }

    /// 房间线程下一次需要醒来的最早时刻（期限、提醒点、状态板刷新）。
    #[must_use]
    pub fn next_wake(&self) -> Instant {
        let now = Instant::now();
        // 大厅没有状态板，`maybe_refresh_board` 会直接返回；状态板文本未变化时
        // 也会跳过 Telegram 编辑。两者都必须在“下一次醒来”里体现，否则
        // board_at 永远停在过去，run_loop 会以 0 超时无限空转吃满一个 CPU 核。
        let board_interval = Duration::from_millis(self.timings.board_ms);
        let board = if self.table.state().phase() == Phase::Lobby || board_interval.is_zero() {
            now + BOARD_TICK
        } else {
            (self.board_at + board_interval).max(now)
        };
        let mut wake = board;
        if self.paused.is_none() {
            if let Some(deadline) = self.deadline() {
                wake = wake.min(deadline);
            }
        }
        if let Some(reminder) = self.reminder_at() {
            wake = wake.min(reminder);
        }
        // 异步 AI 在途时，若期限/状态板已到点，不返回 now 造成 0 超时忙等；
        // AI 结果到达会通过事件通道立刻唤醒，这里只是兜底轮询（含 worker 崩溃自检）。
        if self.ai_inflight.is_some() && wake <= now {
            wake = now + Duration::from_millis(50);
        }
        wake
    }

    /// 计时器心跳：只有真正到点才推进阶段；未到点时只刷新状态板。
    ///
    /// 修复「限时 120 秒，实际十几秒就过」：房间线程每 15 秒醒来一次刷板，
    /// 旧实现醒来就调用 [`Room::tick`] 无条件推进阶段，导致所有阶段最多存活 15 秒。
    pub fn tick_if_due(&mut self) -> Option<RoomReply> {
        self.check_ai_worker();
        self.reconcile_voice_once();
        let due = self.paused.is_none()
            && self
                .deadline()
                .is_some_and(|deadline| deadline <= Instant::now());
        if !due {
            // A7：倒计时提醒在“到达 announce 点”时发；`run_loop` 会把唤醒点
            // 精确放到 deadline - announce_sec，所以这里每拍都可以安全尝试（幂等）。
            self.announce_countdown();
            // 「AI 兜底节拍」：AI 是唯一的自动行动者，一旦某次决策被拒
            // （LLM 超时、阶段竞态），旧实现只等阶段边界再驱动，整局就卡在
            // 「等他行动/发言/投票」上。这里每到心跳都补一次，且与 deadline 无关。
            if self.ai_worker.is_some() {
                // 异步路径：只派单（返回 0）；结果到达后由事件循环应用并 settle。
                // 在途/已驱动过的视图由 schedule_ai_job/drive_ai 自身去重。
                self.drive_ai();
            } else if self.ai.is_some() && self.drive_ai() > 0 {
                self.sync_stamp();
                self.maybe_refresh_board(true);
            }
            self.refresh_board_if_due();
            return None;
        }
        self.tick()
    }

    /// 统一收尾（A2）：播报 → 开票 → 驱动 AI → 同步阶段，循环直到稳定。
    ///
    /// 关键点：`auto_open_poll` 必须在 `drive_ai` 之前；AI 发言推进到投票阶段后，
    /// 同一拍内必须先开票，AI 才投得出票，不会卡在“轮到他投票但票箱没开”。
    fn settle(&mut self) {
        // 新局切换必须在任何 drive_ai 之前完成（AI 去重键、trace 序号都按新局重置）。
        self.sync_round();
        for _ in 0..64 {
            let before = self.phase_stamp();
            self.announce_night_context();
            self.announce_speaker();
            self.announce_vote();
            self.auto_open_poll();
            let acted = self.drive_ai();
            self.narrate();
            self.review_if_finished();
            self.sync_stamp();
            if acted == 0 && self.phase_stamp() == before {
                break;
            }
        }
        self.maybe_refresh_board(true);
        // P8：终局是核心事件，但解散权限是宿主职责。周期结算/每拍都过同一入口，
        // 不记忆“已做过”，让中途失败的恢复由下一拍/停机重来。
        if self.table.state().phase() == Phase::Finished {
            let released = self.table.apply_finished_permissions();
            if released > 0 {
                tracing::info!(released, "终局：已恢复群默认发言权限");
            }
        }
        self.persist();
    }

    fn phase_stamp(&self) -> PhaseStamp {
        let state = self.table.state();
        PhaseStamp {
            phase: state.phase(),
            day: state.day(),
            night_stage: state.night_stage(),
            speaker: self.table.speaker(),
            vote_session: state.vote_spec().map_or(0, |spec| spec.session),
        }
    }

    /// 启动后第一次心跳时，按**真实状态**把禁言对齐一次。
    ///
    /// 为什么需要：进程崩溃/断电重启时，上一轮可能刚下发禁言、还没走到解禁，
    /// VoiceEngine 的记忆也随进程消失（`enter` 会以为「大家都还被禁」，于是不重发）。
    /// 这里不看记忆、全部重发一遍：该解的解、该禁的禁，把 Telegram 的残留状态清零。
    /// 只在每轮启动后做一次，正常运行时零额外开销。
    fn reconcile_voice_once(&mut self) {
        if self.voice_reconciled {
            return;
        }
        self.voice_reconciled = true;
        if self.restored {
            // 崩溃恢复：只解禁，不按阶段重新禁言。否则「启动兜底刚解完 → 首拍又全禁」，
            // Finished 态没人 `/unlock-all` 就会永久禁言。
            let released = self.table.release_all_on_restore();
            // 放开之后立刻按阶段**收权**——此时 phase 仍是来时的阶段（我们是先解禁再收权，
            // 顺序不再是「先全禁再解禁」，不会出现解了又禁回去的死循环）。
            let (muted, freed) = self.table.reconcile_voice();
            tracing::info!(
                muted,
                freed,
                released,
                "恢复态首拍：先全量解禁，再按阶段收权"
            );
            return;
        }
        let (muted, freed) = self.table.reconcile_voice();
        tracing::info!(muted, freed, "启动禁言纠偏完成（按真实状态重发全部权限）");
    }

    /// AI 猎人：超时即按 AI 决策开枪（失败则放弃），保证局能继续。
    ///
    /// 异步 worker 模式只派单并返回 `true`；派单失败（worker 已退出）时退回
    /// 同步默认策略并返回 `false`，让 `tick` 可以继续推进。
    fn ai_shoot_or_pass(&mut self, hunter: Seat) -> bool {
        if self.ai_worker.is_some() {
            if self.schedule_ai_job(AiJobKind::Hunter { seat: hunter }) {
                return true;
            }
            if self.ai_worker.is_some() {
                // 有在途任务：等待其结果后再继续 tick。
                return true;
            }
        }
        // 先让 AI 自己选人（有模型就按模型，失败再按稳定伪随机挑一个存活者）；
        // 旧实现固定带走座位号最小的活人，线上等于「AI 猎人必刀 1 号」。
        let target = match self.ai.as_mut() {
            Some(ai) => {
                let store = self.persist.as_ref().map(|p| p.store.clone());
                let game_id = self.game_id.clone();
                ai.hunter_shot(
                    &self.table,
                    hunter,
                    store.as_deref(),
                    &game_id,
                    &self.speech_log,
                )
            }
            None => self
                .table
                .state()
                .alive_seats()
                .into_iter()
                .find(|seat| *seat != hunter),
        };
        let action = werewolf_core::Action::HunterShoot {
            seat: hunter,
            target,
        };
        if let Err(err) = self.table.act(None, action) {
            tracing::warn!(hunter, ?err, "AI 猎人开枪失败，改为放弃");
            let _ = self.table.act(
                None,
                werewolf_core::Action::HunterShoot {
                    seat: hunter,
                    target: None,
                },
            );
        }
        false
    }

    /// 当前局面的快照行（持久化 / 测试用）。
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        let state = self.table.state();
        Snapshot {
            game_id: self.game_id.clone(),
            chat: self.table.chat_id(),
            board_id: state.board().id.to_string(),
            phase: serde_json::to_value(state.phase())
                .ok()
                .and_then(|value| value.as_str().map(ToString::to_string))
                .unwrap_or_else(|| "unknown".to_string()),
            max_days: state.max_days(),
            day: state.day(),
            actions: serde_json::to_string(state.history()).unwrap_or_else(|_| "[]".to_string()),
            alive: serde_json::to_string(&state.alive_seats()).unwrap_or_else(|_| "[]".to_string()),
            roles: serde_json::to_string(
                &state
                    .players()
                    .iter()
                    .map(|p| (p.seat, p.role.zh()))
                    .collect::<std::collections::BTreeMap<u8, &str>>(),
            )
            .unwrap_or_else(|_| "{}".to_string()),
            votes: serde_json::to_string(&self.table.current_votes())
                .unwrap_or_else(|_| "[]".to_string()),
            users: serde_json::to_string(self.table.users()).unwrap_or_else(|_| "{}".to_string()),
            ai_seats: serde_json::to_string(self.table.ai_seats())
                .unwrap_or_else(|_| "[]".to_string()),
            deadline_at: self.deadline().map(|d| {
                let now = std::time::SystemTime::now();
                let left = d.saturating_duration_since(std::time::Instant::now());
                let deadline = now + left;
                deadline
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|v| i64::try_from(v.as_secs()).unwrap_or(i64::MAX))
                    .unwrap_or(0)
            }),
            sheriff: self.table.state().sheriff(),
            winner: self.table.state().result().map(|r| {
                match r {
                    werewolf_core::GameResult::GoodWin => "good",
                    werewolf_core::GameResult::WolfWin => "wolf",
                    werewolf_core::GameResult::Draw => "draw",
                }
                .to_string()
            }),
        }
    }

    /// 设置超限/非发言消息是否撤回。
    pub fn set_enforce_delete(&mut self, enabled: bool) {
        self.table.set_enforce_delete(enabled);
    }

    /// 设置是否允许弃票。
    pub fn set_allow_abstain(&mut self, allowed: bool) {
        self.table.set_allow_abstain(allowed);
    }

    /// 配置警长竞选（`[sheriff]` 配置透传；开局前调用）。
    pub fn set_sheriff(&mut self, enabled: bool, badge: BadgeMode, weight: u32) {
        self.table.set_sheriff(enabled, badge, weight);
    }

    /// 配置警长发言顺序（A1）。
    pub fn set_sheriff_order(&mut self, order: SheriffOrder) {
        self.table.set_sheriff_order(order);
    }

    /// 配置警徽自动移交（A2）。
    pub fn set_sheriff_badge_auto(&mut self, auto: bool) {
        self.table.set_sheriff_badge_auto(auto);
    }

    /// 挂载持久化（测试/嵌入方用；`spawn_room` 内部走 `Persist` 参数）。
    pub fn attach(&mut self, store: Arc<Store>) {
        self.persist = Some(Persist {
            store,
            restore: None,
        });
        self.events_persisted = 0;
    }

    /// 最近战绩文本（本群，最多 `limit` 局，含进行中）。
    fn history_text(&self, limit: usize) -> String {
        let Some(persist) = &self.persist else {
            return "本群未开启持久化（`persist.enabled`），查不到战绩。".to_string();
        };
        let rows = match persist.store.for_chat(self.table.chat_id()) {
            Ok(rows) => rows,
            Err(err) => return format!("读取战绩失败：{err}"),
        };
        if rows.is_empty() {
            return "本群还没有对局记录。".to_string();
        }
        let total = rows.len();
        let shown = limit.min(total);
        let mut out = format!("📜 本群最近 {shown} 局（共 {total} 局）\n");
        for (idx, row) in rows.iter().take(shown).enumerate() {
            let n = total - idx;
            let board = werewolf_core::board::by_id(&row.board_id)
                .map_or_else(|| "自定义".to_string(), |b| b.name.to_string());
            let winner = match row.winner.as_deref() {
                Some("good") => "好人胜",
                Some("wolf") => "狼人胜",
                Some("draw") => "平局",
                _ => "进行中",
            };
            out.push_str(&format!(
                "· 第{n}局 · {board} · {} 天 · {winner}\n",
                row.day
            ));
        }
        out.trim_end().to_string()
    }

    fn persist(&mut self) {
        let Some(persist) = &self.persist else {
            return;
        };
        // 报名阶段还没人入座：不写库（否则每次启动都留一行 0 人快照，
        // 面板/健康检查会显示一个幽灵房）。
        //
        // 但**恢复出来的局**例外：那一行是上次进程留下的，用户从 actions 重放得不到
        // `Table.users`，若在这里短路，库里那行就永远停在旧值（僵尸行，F/D-3）。
        // `Table::restore` 不重建 users，所以恢复出的局即使已经开打，`users` 也是空的；
        // 只有「恢复出的 Lobby」才算真正的幽灵行。
        if self.table.state().phase() == Phase::Lobby && self.table.users().is_empty() {
            if !self.restored {
                return;
            }
            // 恢复局没人了：直接把这行标记掉，不再重复写。
            self.restored = false;
        }
        let snapshot = self.snapshot();
        if let Err(err) = persist.store.save(&snapshot) {
            tracing::warn!(%err, game = snapshot.game_id, "保存快照失败");
            return;
        }
        let game_id = snapshot.game_id;
        if !self.config_persisted {
            match serde_json::to_string(&self.game_config) {
                Ok(json) => {
                    match persist
                        .store
                        .save_game_config(&game_id, self.game_config.schema, &json)
                    {
                        Ok(_) => self.config_persisted = true,
                        Err(err) => tracing::warn!(%err, game = %game_id, "保存冻结配置失败"),
                    }
                }
                Err(err) => tracing::warn!(%err, "序列化冻结配置失败"),
            }
        }
        let exempt_seats: Vec<u8> = self
            .table
            .users()
            .iter()
            .filter(|(_, user)| self.table.exempt_users().contains(user))
            .map(|(seat, _)| *seat)
            .collect();
        let runtime = GameRuntime {
            exempt_seats,
            dm_ok_users: self.table.dm_ok_users().iter().copied().collect(),
            dm_preflight: Some(self.table.dm_preflight()),
            voice_snapshots: self
                .table
                .voice_snapshots()
                .iter()
                .filter_map(|(user, snapshot)| match serde_json::to_value(snapshot) {
                    Ok(value) => Some((user.to_string(), value)),
                    Err(err) => {
                        tracing::warn!(%err, user, "序列化权限快照失败");
                        None
                    }
                })
                .collect(),
            snapshot_missing_users: self
                .table
                .snapshot_missing_users()
                .iter()
                .copied()
                .collect(),
            round_no: self.table.round_no(),
            speech_log: self.speech_log.clone(),
        };
        if let Err(err) = persist.store.save_game_runtime(&game_id, &runtime) {
            tracing::warn!(%err, game = %game_id, "保存运行时元数据失败");
        }
        if self.events_persisted == 0 {
            self.events_persisted = persist.store.max_event_seq(&game_id).unwrap_or(0);
        }
        for event in self.table.state().events() {
            if event.seq <= self.events_persisted {
                continue;
            }
            let payload = serde_json::to_string(event).unwrap_or_default();
            if let Err(err) = persist.store.append_event(&game_id, event.seq, &payload) {
                tracing::warn!(%err, game = %game_id, seq = event.seq, "写事件失败");
                return;
            }
            self.events_persisted = event.seq;
        }
    }

    /// 按最小间隔刷新状态板；`force` 用于阶段变化。
    fn maybe_refresh_board(&mut self, force: bool) {
        // 报名阶段不刷板；由人发起 `/join`、`/start`，机器人在开局前保持静默。
        if self.table.state().phase() == Phase::Lobby {
            return;
        }
        let due = self.board_at.elapsed() >= Duration::from_millis(self.timings.board_ms);
        if !(force || due) {
            return;
        }
        let window = self.phase_window();
        let text = self.board_with_status();
        // 倒计时按分钟呈现：每分钟一次编辑即可；相同文本直接跳过，避免 TG 报 not modified。
        if self.last_board.as_deref() == Some(text.as_str()) {
            // 文本没变也要推进刷新时间；否则 next_wake 会一直返回过去时刻。
            self.board_at = Instant::now();
            return;
        }
        self.table.refresh_board(window);
        self.last_board = Some(text);
        self.board_at = Instant::now();
    }

    /// 空闲时按节拍刷新状态板（倒计时不掉帧）；阶段变化仍由各动作触发强制刷新。
    pub fn refresh_board_if_due(&mut self) {
        self.maybe_refresh_board(false);
    }

    /// 立刻发送/刷新状态板（大厅阶段不发，避免机器人自己刷群）。
    pub fn show_board(&mut self) {
        if self.table.state().phase() == Phase::Lobby {
            return;
        }
        let window = self.phase_window();
        let text = self.board_with_status();
        self.table.refresh_board(window);
        self.last_board = Some(text);
        self.board_at = Instant::now();
    }

    /// 用动作历史新建一个已恢复的房间（替换牌桌，不做原地交换）。
    #[must_use]
    pub fn restored(
        timings: Timings,
        admin_policy: AdminPlayerPolicy,
        chat: ChatId,
        port: P,
        data: RestoreData,
    ) -> Self {
        let game_id = data.game_id.clone();
        let game_config = data.config.clone().unwrap_or_else(|| {
            let rules = GameRules {
                night_rules: data.night_rules,
                pk_tie: data.pk_tie,
                side_rules: data.side_rules,
                ..Default::default()
            };
            PersistedGameConfig {
                schema: GAME_CONFIG_SCHEMA,
                board: PersistedBoard::from(&data.board),
                max_days: data.max_days,
                rules,
                timings,
                max_messages: data.max_messages,
                vote_mode: vote_mode_name(data.vote_mode).to_string(),
                admin_player_policy: admin_policy,
                unmute_scope: "text_only".to_string(),
                restore_mode: "chat_default".to_string(),
                enforce_delete: true,
                language: "zh-CN".to_string(),
            }
        });
        let frozen_timings = game_config.timings;
        let admin_policy = game_config.admin_player_policy;
        let vote_mode = game_config.parsed_vote_mode().unwrap_or(data.vote_mode);
        let unmute_scope = game_config
            .parsed_unmute_scope()
            .unwrap_or(UnmuteScope::TextOnly);
        let restore_mode = game_config
            .parsed_restore_mode()
            .unwrap_or(RestoreMode::ChatDefault);
        let runtime = data.runtime.clone().unwrap_or_default();
        let exempt: BTreeSet<UserId> = runtime
            .exempt_seats
            .iter()
            .filter_map(|seat| data.users.get(seat).copied())
            .collect();
        let dm_ok: BTreeSet<UserId> = runtime.dm_ok_users.iter().copied().collect();
        let dm_preflight = runtime.dm_preflight.unwrap_or(true);
        let mut table = Table::restore(
            werewolf_tg::TableRestore {
                board: data.board,
                max_days: data.max_days,
                rules: game_config.rules.clone(),
                night_rules: data.night_rules,
                pk_tie: data.pk_tie,
                chat,
                users: data.users,
                max_messages: data.max_messages,
                side_rules: data.side_rules,
                vote_mode,
                ai_seats: data.ai_seats.iter().copied().collect(),
                exempt,
                dm_ok,
                dm_preflight,
                admin_policy,
                unmute_scope,
                restore_mode,
                voice_snapshots: data.voice_snapshots,
                snapshot_missing: data.snapshot_missing_users,
                round_no: runtime.round_no.max(1),
            },
            &data.actions,
            port,
        );
        table.set_admin_policy(admin_policy);
        if let Some(scope) = game_config.parsed_unmute_scope() {
            table.set_unmute_scope(scope);
        }
        if let Some(mode) = game_config.parsed_restore_mode() {
            table.set_restore_mode(mode);
        }
        table.set_enforce_delete(game_config.enforce_delete);
        let round_no = table.round_no();
        let stamp = PhaseStamp {
            phase: table.state().phase(),
            day: table.state().day(),
            night_stage: table.state().night_stage(),
            speaker: table.speaker(),
            vote_session: table.state().vote_spec().map_or(0, |spec| spec.session),
        };
        tracing::info!(
            phase = table.state().phase().zh(),
            day = table.state().day(),
            "已从快照恢复对局"
        );
        let mut room = Room {
            table,
            persist: None,
            game_config,
            config_persisted: true,
            events_persisted: 0,
            timings: frozen_timings,
            started: Instant::now(),
            countdown_announced: None,
            time_offset: Duration::ZERO,
            paused: None,
            stamp,
            board_at: Instant::now() - Duration::from_millis(frozen_timings.board_ms),
            last_board: None,
            ai: None,
            ai_max_fill: 0,
            ai_host_narration: false,
            ai_review: false,
            narrated: BTreeSet::new(),
            reviewed: false,
            ai_fill: false,
            speech_log: runtime.speech_log.clone(),
            game_id,
            // 恢复的是“进行中的第 1 局”，不能当成第 0 局——否则第一次 handle
            // 就会误判换局、把 game_id 换掉，历史行被拆成两行。
            round_no,
            announced_speaker: None,
            announced_vote: None,
            announced_night: None,
            voice_reconciled: false,
            restored: true,
            audits: Vec::new(),
            ai_worker: None,
            ai_job_seq: 0,
            ai_inflight: None,
            ai_drive_quiet: None,
            ai_tick_pending: false,
            ai_rollback_pending: false,
        };
        // 恢复构造完成即对齐一次：先回群默认、再按当前阶段收权，不等首拍，
        // 避免 run_loop 启动后 15 秒内玩家仍带着旧限制（P9/R1）。
        room.reconcile_voice_once();
        room
    }

    /// 冻结本局配置（R1/D8）：此后任何阶段计时/规则/票制都读快照，
    /// 不再读运行中的 `config.toml`。
    fn freeze_game_config(
        &mut self,
        admin_policy: AdminPlayerPolicy,
        timings: Timings,
        setup: &RoomSetup,
    ) {
        self.game_config = PersistedGameConfig {
            schema: GAME_CONFIG_SCHEMA,
            board: PersistedBoard::from(self.table.state().board()),
            max_days: self.table.state().max_days().max(1),
            rules: self.table.rules().clone(),
            timings,
            max_messages: setup.max_messages,
            vote_mode: vote_mode_name(setup.vote_mode).to_string(),
            admin_player_policy: admin_policy,
            unmute_scope: unmute_scope_name(setup.unmute_scope).to_string(),
            restore_mode: restore_mode_name(setup.restore_mode).to_string(),
            enforce_delete: setup.enforce_delete,
            language: setup.language.clone(),
        };
        self.timings = timings;
        self.config_persisted = false;
        self.persist();
    }

    /// 装配 AI：provider、补位上限（`ai.fill_empty_seats` / `ai.max_fill`）、
    /// 法官播报（`ai.host_narration`）、复盘（`ai.review`）与演示局开关（`ai.demo_mode`）。
    pub fn enable_ai(&mut self, setup: AiSetup) {
        tracing::info!(
            provider = setup.provider.name(),
            fill = setup.fill,
            max_fill = setup.max_fill,
            narration = setup.host_narration,
            review = setup.review,
            demo = setup.demo,
            "AI 已启用（AI 座位无 Telegram 用户，禁言与私聊自动跳过）"
        );
        self.ai = Some(AiRunner::new(setup.provider));
        self.ai_fill = setup.fill;
        self.ai_max_fill = usize::from(setup.max_fill.max(1));
        self.ai_host_narration = setup.host_narration;
        self.ai_review = setup.review;
        self.table.set_demo_allowed(setup.demo);
    }

    /// 异步 AI 结果校验用的桌面视图。
    fn ai_view(&self) -> AiView {
        AiView {
            game_id: self.game_id.clone(),
            round_no: self.round_no,
            stamp: self.phase_stamp(),
            poll_open: self.table.poll_open(),
            history_len: self.table.state().history().len(),
            speech_len: self.speech_log.len(),
            votes: self.table.current_votes().len(),
        }
    }

    /// 抽查 worker 是否已异常退出；若在途任务永远等不到结果就丢弃它，
    /// 避免房间每 50ms 空转或永久卡在等 AI。
    fn check_ai_worker(&mut self) {
        let finished = self
            .ai_worker
            .as_ref()
            .is_some_and(|worker| worker.handle.is_finished());
        if finished && self.ai_inflight.is_some() {
            tracing::warn!("AI worker 已退出，丢弃在途任务并停用异步 AI");
            self.ai_worker = None;
            self.ai_inflight = None;
            self.ai_rollback_pending = false;
            self.ai_tick_pending = false;
            self.ai_drive_quiet = None;
        }
    }

    /// 派一个 AI 任务给 worker；已有在途任务或未配置 worker 时返回 `false`。
    fn schedule_ai_job(&mut self, kind: AiJobKind) -> bool {
        if self.ai_inflight.is_some() {
            return false;
        }
        if self.ai_worker.is_none() {
            return false;
        }
        let view = self.ai_view();
        let id = self.ai_job_seq.wrapping_add(1);
        let job = AiJob {
            id,
            view: view.clone(),
            game_id: self.game_id.clone(),
            kind,
            speech_log: self.speech_log.clone(),
            shadow: self.table.shadow(),
            rollback: self.ai_rollback_pending,
        };
        let sent = self
            .ai_worker
            .as_ref()
            .is_some_and(|worker| worker.tx.send(job).is_ok());
        if !sent {
            tracing::warn!("AI worker 不可用，停用异步 AI");
            self.ai_worker = None;
            self.ai_rollback_pending = false;
            return false;
        }
        self.ai_job_seq = id;
        self.ai_rollback_pending = false;
        self.ai_inflight = Some(AiInflight { id, view });
        true
    }

    /// 在真实桌面上回放 AI 效果；先影子预检，整批全部可应用才动真实状态。
    fn apply_ai_effects(&mut self, effects: &[TableEffect]) -> bool {
        let mut probe = self.table.shadow();
        for effect in effects {
            if let Err(err) = probe.apply_effect(effect) {
                tracing::warn!(?err, "AI 效果影子预检失败，整批丢弃");
                return false;
            }
        }
        for effect in effects {
            if let TableEffect::Speech { seat, text } = effect {
                if let Err(err) = self.table.apply_effect(effect) {
                    tracing::warn!(?err, "AI 发言回放失败");
                    return false;
                }
                self.speech_log.push(format!("{seat} 号：{text}"));
            } else if let Err(err) = self.table.apply_effect(effect) {
                tracing::warn!(?err, "AI 效果回放失败");
                return false;
            }
        }
        true
    }

    /// 处理 worker 返回的结果：只有桌面视图完全未变才应用，否则整批丢弃并回滚。
    fn handle_ai_result(&mut self, result: AiResult) {
        let Some(inflight) = self.ai_inflight.as_ref() else {
            return;
        };
        if inflight.id != result.id || inflight.view != result.view {
            return;
        }
        self.ai_inflight = None;
        let current = self.ai_view();
        if current != result.view {
            tracing::info!(job = result.id, "AI 结果已过期，丢弃并回滚");
            self.ai_rollback_pending = true;
            self.ai_drive_quiet = None;
            self.ai_tick_pending = false;
            self.settle();
            self.persist();
            return;
        }
        let finish_tick = self.ai_tick_pending && matches!(result.kind, AiJobKind::Hunter { .. });
        self.ai_tick_pending = false;
        let applied = match result.kind {
            AiJobKind::Drive => {
                let effects = match result.outcome {
                    AiOutcome::Drive { effects } => effects,
                    _ => Vec::new(),
                };
                if effects.is_empty() {
                    self.ai_drive_quiet = Some(current);
                    true
                } else if self.apply_ai_effects(&effects) {
                    self.ai_drive_quiet = None;
                    true
                } else {
                    false
                }
            }
            AiJobKind::Narrate { day, phase } => {
                if let AiOutcome::Narrate(Some(text)) = result.outcome {
                    self.table.say(&format!("🎙 {text}"));
                }
                self.narrated.insert((day, phase));
                true
            }
            AiJobKind::Review => {
                if let AiOutcome::Review(Some(text)) = result.outcome {
                    self.table.say(&format!("🧠 复盘：{text}"));
                }
                self.reviewed = true;
                true
            }
            AiJobKind::Hunter { seat } => {
                let target = match result.outcome {
                    AiOutcome::Hunter(target) => target,
                    _ => None,
                };
                let action = werewolf_core::Action::HunterShoot { seat, target };
                if let Err(err) = self.table.act(None, action) {
                    tracing::warn!(seat, ?err, "AI 猎人开枪回放失败，改为放弃");
                    let _ = self.table.act(
                        None,
                        werewolf_core::Action::HunterShoot { seat, target: None },
                    );
                }
                true
            }
        };
        if !applied {
            tracing::info!(job = result.id, "AI 结果无法回放，丢弃并回滚");
            self.ai_rollback_pending = true;
            self.ai_drive_quiet = None;
            self.settle();
            self.persist();
            return;
        }
        if finish_tick {
            if self.tick().is_none() {
                self.settle();
            }
        } else {
            self.settle();
        }
        self.persist();
    }

    /// 状态板正文；暂停时在顶部标注冻结的剩余时间。
    fn board_with_status(&self) -> String {
        let base = self.table.render_board(self.phase_window());
        match self.paused {
            Some(remaining) => format!(
                "⏸ 计时已暂停：剩 {} 秒（/werewolf resume 继续，extend N 追加）
{base}",
                remaining.as_secs()
            ),
            None => base,
        }
    }

    /// 主持计时指令：`/extend N`（默认 60 秒）/ `/pause` / `/resume`（仅管理员）。
    ///
    /// 只处理显式斜杠命令；普通聊天里的 `pause`/`extend` 不是命令（A9）。
    fn try_timing_command(&mut self, text: &str, is_admin: bool) -> Option<RoomReply> {
        let cmd = parse_timing_command(text)?;
        if !is_admin {
            self.table.say("只有管理员可以调整计时。");
            return Some(RoomReply::Command(CommandOutcome::Ok(
                "需要管理员".to_string(),
            )));
        }
        match cmd {
            TimingCmd::Extend(arg) => {
                // 参数写错必须拒绝：早先 `unwrap_or(60)` 会让 `/extend abc` 静默加 60 秒。
                let secs = match arg {
                    None => 60,
                    Some(raw) => match raw.parse::<u64>() {
                        Ok(v) => v,
                        Err(_) => {
                            let msg = format!(
                                "/extend 后面要跟正整数秒数（当前收到 `{raw}`），例如 `/werewolf extend 60`。"
                            );
                            self.table.say(&msg);
                            return Some(RoomReply::Command(CommandOutcome::Refused(msg)));
                        }
                    },
                };
                if secs == 0 {
                    let msg = "延长秒数必须大于 0。".to_string();
                    self.table.say(&msg);
                    return Some(RoomReply::Command(CommandOutcome::Refused(msg)));
                }
                if self.phase_window().is_none() {
                    let msg = "当前阶段没有计时可延长。".to_string();
                    self.table.say(&msg);
                    return Some(RoomReply::Command(CommandOutcome::Refused(msg)));
                }
                let left = self.extend_time(secs);
                self.table
                    .say(&format!("⏱ 已延长 {secs} 秒（本阶段剩余约 {left} 秒）"));
                Some(RoomReply::Command(CommandOutcome::Ok(format!(
                    "延长 {secs} 秒"
                ))))
            }
            TimingCmd::Pause => {
                if matches!(self.table.state().phase(), Phase::Lobby | Phase::Finished) {
                    let msg = "当前阶段没有计时可暂停。".to_string();
                    self.table.say(&msg);
                    return Some(RoomReply::Command(CommandOutcome::Refused(msg)));
                }
                let paused = self.toggle_pause();
                if paused {
                    let left = self.remaining_secs();
                    self.table.say(&format!(
                        "⏸ 计时已暂停（冻结在 {left} 秒），`/werewolf resume` 继续"
                    ));
                } else {
                    self.table.say("▶ 计时已恢复");
                }
                Some(RoomReply::Command(CommandOutcome::Ok(if paused {
                    "暂停计时".to_string()
                } else {
                    "恢复计时".to_string()
                })))
            }
            TimingCmd::Resume => {
                if self.paused.is_some() {
                    self.toggle_pause();
                    self.table.say("▶ 计时已恢复");
                } else {
                    self.table.say("计时本来就在走。");
                }
                Some(RoomReply::Command(CommandOutcome::Ok(
                    "恢复计时".to_string(),
                )))
            }
        }
    }

    /// 开局前把空位补成 AI。
    ///
    /// 两个入口都要走：群里 `/start`（管理员）与**私聊 `/start`**（被禁言的玩家，唯一能
    /// 自主开局的通道）。补位后 `users + ai_seats == seats`，非管理员的开局门槛才满足。
    fn fill_ai_before_start(&mut self, text: &str) {
        // 终局后的空档同样适用：`/start` 会先 `reset_round` 回大厅，
        // 若不在这里补位，非管理员在终局后永远开不了新局。
        if !self.ai_fill
            || !matches!(self.table.state().phase(), Phase::Lobby | Phase::Finished)
            || !matches!(commands::parse(text), Some(Command::Start))
        {
            return;
        }
        match self.table.fill_with_ai(self.ai_max_fill) {
            Ok(0) => {}
            Ok(n) => tracing::info!(filled = n, "已用 AI 补满空位"),
            Err(err) => tracing::warn!(error = err.zh(), "AI 补位失败"),
        }
    }

    fn handle_inner(&mut self, cmd: RoomCmd) -> Option<RoomReply> {
        match cmd {
            // 已在 `handle` 里归一化成 `Text`，不会走到这里。
            RoomCmd::Admin { .. } => None,
            RoomCmd::Text {
                user,
                is_admin,
                text,
            } => self.handle_group_message(user, is_admin, 0, GroupMessageKind::Text, Some(text)),
            RoomCmd::GroupMessage {
                user,
                is_admin,
                message_id,
                kind,
                text,
            } => self.handle_group_message(user, is_admin, message_id, kind, text),
            RoomCmd::PollAnswer {
                poll_id,
                user,
                choices,
            } => Some(if self.table.record_poll_answer(poll_id, user, &choices) {
                RoomReply::VoteAccepted
            } else {
                RoomReply::VoteRejected
            }),
            RoomCmd::CallbackVote {
                user,
                target,
                session,
                round,
            } => Some(
                if self
                    .table
                    .record_button_vote_round(user, target, session, round)
                {
                    RoomReply::VoteAccepted
                } else {
                    RoomReply::VoteRejected
                },
            ),
            RoomCmd::PrivateText { user, text } => {
                // 未入座不是“关房”信号：回复用法并保持房间存活（A8）。
                if self.table.seat_of(user).is_none() {
                    self.table.say_private(
                        user,
                        "你还没有入座本局。请先通过群里的入座链接入座，再私聊 /start；/help 查看可用命令。",
                    );
                    return Some(RoomReply::Command(CommandOutcome::Refused(
                        "尚未入座：请先通过入座链接入座。".to_string(),
                    )));
                }
                if matches!(commands::parse(&text), Some(Command::History)) {
                    let card = self.history_text(8);
                    self.table.say_private(user, &card);
                    return Some(RoomReply::Command(CommandOutcome::Ok(card)));
                }
                self.fill_ai_before_start(&text);
                if commands::parse(&text).is_none() {
                    if let Some(hint) = commands::usage_for(&text) {
                        self.table.say_private(user, &format!("用法：{hint}"));
                        return Some(RoomReply::Command(CommandOutcome::Refused(
                            hint.to_string(),
                        )));
                    }
                }
                let outcome = self.table.run_command(user, false, &text);
                Some(RoomReply::Command(outcome))
            }
            RoomCmd::DmReachable { user } => {
                self.table.note_dm(user);
                Some(RoomReply::DmOk)
            }
            RoomCmd::SheriffButton { user, run } => {
                Some(match self.table.sheriff_button(user, run) {
                    Ok(()) => RoomReply::SheriffButtonOk,
                    Err(err) => RoomReply::VoteRejectedWith(err.zh()),
                })
            }
            RoomCmd::JoinLink {
                user,
                seat,
                is_admin,
            } => Some(
                match self.table.join_as_player_with_admin(user, seat, is_admin) {
                    Ok(seat) => {
                        self.table.note_dm(user);
                        RoomReply::Seated(seat)
                    }
                    Err(reason) => {
                        self.table.say_private(user, &reason);
                        RoomReply::SeatRefused(reason)
                    }
                },
            ),
            RoomCmd::MemberLeft { user } => {
                Some(RoomReply::Command(match self.table.member_left(user) {
                    Some(seat) => CommandOutcome::Ok(format!("{seat} 号已按退群（弃权）处理")),
                    // A8：退群事件找不到座位不是关房信号，只是无操作。
                    None => CommandOutcome::Ignore,
                }))
            }
            RoomCmd::Close => None,
        }
    }

    /// 群消息统一入口：命令先走命令链路；普通消息一律过发言闸门（P6/P7）。
    fn handle_group_message(
        &mut self,
        user: UserId,
        is_admin: bool,
        message_id: MessageId,
        kind: GroupMessageKind,
        text: Option<String>,
    ) -> Option<RoomReply> {
        let raw = text.clone().unwrap_or_default();
        if kind == GroupMessageKind::Text {
            if let Some(reply) = self.try_timing_command(&raw, is_admin) {
                return Some(reply);
            }
            if matches!(commands::parse(&raw), Some(Command::History)) {
                let card = self.history_text(8);
                self.table.say_private(user, &card);
                return Some(RoomReply::Command(CommandOutcome::Ok(
                    "📜 已私聊发你最近战绩。".to_string(),
                )));
            }
            if raw.trim_start().starts_with('/') {
                self.fill_ai_before_start(&raw);
                let outcome = self.table.run_command(user, is_admin, &raw);
                return Some(RoomReply::Command(outcome));
            }
        }
        match self.table.on_group_message(user, message_id, kind) {
            HandleMessage::Allowed { remaining } => {
                let speaker = self.table.state().speaker();
                if kind.is_text_candidate()
                    && speaker.is_some()
                    && self.table.seat_of(user) == speaker
                {
                    if let Some(body) = text.filter(|t| !t.trim().is_empty()) {
                        self.speech_log.push(format!(
                            "{} 号：{}",
                            speaker.unwrap_or_default(),
                            body.trim()
                        ));
                    }
                }
                Some(RoomReply::MessageAllowed { remaining })
            }
            HandleMessage::Muted { warnings } => {
                self.audit_warning(user, warnings);
                Some(RoomReply::MessageRejected {
                    warnings: Some(warnings),
                })
            }
            HandleMessage::NonText { warnings } => {
                self.audit_warning(user, warnings);
                Some(RoomReply::MessageRejected {
                    warnings: Some(warnings),
                })
            }
            HandleMessage::QuotaExhausted => Some(RoomReply::MessageRejected { warnings: None }),
        }
    }

    /// R15：对同一玩家每累计三次违规记一条审计（只记录、不处罚）。
    fn audit_warning(&mut self, user: UserId, warnings: u8) {
        if warnings > 0 && warnings % 3 == 0 {
            self.audits.push(MessageAudit {
                user,
                warnings,
                phase: self.table.state().phase().zh(),
            });
        }
    }

    /// 违规审计记录（测试/面板用）。
    #[must_use]
    pub fn audits(&self) -> &[MessageAudit] {
        &self.audits
    }

    /// 停机收尾：解除全部玩家禁言并落最后一版快照（Ctrl-C/Close/断连时调用）。
    pub fn shutdown(&mut self) {
        // P8：终局停机和正常结算走同一权限入口；未结束则强制解锁全部玩家。
        let released = if self.table.state().phase() == Phase::Finished {
            self.table.apply_finished_permissions()
        } else {
            self.table.unlock_all()
        };
        tracing::info!(released, "停机：已释放玩家限制");
        self.persist();
    }

    /// 阶段签名变化时重置计时起点。
    fn sync_stamp(&mut self) {
        let stamp = self.phase_stamp();
        self.sync_round();
        if stamp != self.stamp {
            self.stamp = stamp;
            self.started = Instant::now();
            self.countdown_announced = None;
            self.time_offset = Duration::ZERO;
            self.paused = None;
            self.ai_drive_quiet = None;
            self.ai_tick_pending = false;
        }
    }

    /// 换局（/start 成功开新一局）：换 game_id、清上一局的复盘/播报/发言簿。
    fn sync_round(&mut self) {
        if self.table.round_no() != self.round_no {
            self.round_no = self.table.round_no();
            self.game_id = new_game_id(self.table.chat_id());
            self.events_persisted = 0;
            self.config_persisted = false;
            self.reviewed = false;
            self.narrated.clear();
            self.speech_log.clear();
            self.last_board = None;
            self.announced_speaker = None;
            self.announced_vote = None;
            self.announced_night = None;
            self.countdown_announced = None;
            self.audits.clear();
            self.ai_drive_quiet = None;
            self.ai_tick_pending = false;
            self.ai_rollback_pending = false;
            if let Some(ai) = self.ai.as_mut() {
                ai.begin_game(&self.game_id);
            }
        }
    }

    /// 当前阶段自动结束的时刻；`None` 表示该阶段不设超时（大厅/结算/结束）。
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        if let Some(remaining) = self.paused {
            // 暂停时倒计时冻结在暂停那一刻。
            return Some(Instant::now() + remaining);
        }
        self.phase_window()
            .map(|secs| self.started + Duration::from_secs(secs) + self.time_offset)
    }

    /// 手动延长当前阶段（秒），返回延长后的剩余秒数；无时限阶段返回 0。
    pub fn extend_time(&mut self, secs: u64) -> u64 {
        let Some(window) = self.phase_window() else {
            return 0;
        };
        let extra = secs.clamp(1, 1800);
        if let Some(remaining) = self.paused {
            self.paused = Some(remaining + Duration::from_secs(extra));
        } else {
            self.time_offset += Duration::from_secs(extra);
        }
        let _ = window;
        self.remaining_secs()
    }

    /// 切换暂停/恢复；返回 `true` 表示当前已暂停。
    pub fn toggle_pause(&mut self) -> bool {
        if let Some(remaining) = self.paused.take() {
            // 恢复：把“剩余时长”折算回 offset，让 deadline 正好落在 now + remaining。
            let Some(window) = self.phase_window() else {
                return false;
            };
            let base = self.started + Duration::from_secs(window);
            let target = Instant::now() + remaining;
            self.time_offset = target.saturating_duration_since(base);
            false
        } else if let Some(deadline) = self.deadline() {
            let now = Instant::now();
            self.paused = Some(deadline.saturating_duration_since(now));
            true
        } else {
            false
        }
    }

    /// 当前阶段剩余秒数（无时限阶段为 0）。
    #[must_use]
    pub fn remaining_secs(&self) -> u64 {
        self.deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()).as_secs())
            .unwrap_or(0)
    }

    fn phase_window(&self) -> Option<u64> {
        // C8/C9：窗口以核心的「当前待办」为准，而不是粗略的 phase。
        // 夜晚按夜段（stamp 含 night_stage）各自计一窗；黎明待猎人/警徽时
        // 使用对应时长，而不是让 Dawn 借用白天发言时长。
        match self.table.state().next_deadline()? {
            DeadlineKind::Night => Some(self.timings.night_sec),
            DeadlineKind::Hunter => Some(self.timings.night_sec),
            DeadlineKind::Badge => Some(self.timings.last_words_sec),
            DeadlineKind::Speech => Some(self.timings.speech_sec),
            DeadlineKind::SheriffRun => Some(self.timings.speech_sec),
            DeadlineKind::Voting => Some(self.timings.voting_sec),
            DeadlineKind::Advance => Some(self.timings.speech_sec),
        }
    }

    /// 计时器到点：自动推进当前阶段（投票阶段先关票结算）。
    ///
    /// 返回被推进的阶段名；不设超时的阶段返回 `None`。
    pub fn tick(&mut self) -> Option<RoomReply> {
        if self.paused.is_some() {
            return None;
        }
        self.announce_countdown();
        // 猎人挂起（被刀/被毒/被放逐）时核心会拒绝 `Advance`，只有 `HunterShoot` 能解锁。
        // AI 猎人不会自己开枪（`AiRunner::drive` 只认 Night/Speaking/Vote 等），
        // 若这里不代为决定，整局会永久停在 Dawn/LastWords —— 实测踩到过。
        if let Some(hunter) = self.table.state().pending_hunter() {
            if self.table.is_ai(hunter) {
                if self.ai_worker.is_some() {
                    self.ai_tick_pending = true;
                    if self.ai_inflight.is_some() {
                        // 等手上的任务（可能是同阶段的 Drive）结束后再派 Hunter。
                        return None;
                    }
                    if self.ai_shoot_or_pass(hunter) {
                        return None;
                    }
                    self.ai_tick_pending = false;
                } else {
                    self.ai_shoot_or_pass(hunter);
                }
            } else if self.table.state().phase() != Phase::LastWords {
                // C9：真人猎人超时按默认「放弃」继续，不能让核心的
                // PendingHunter 拒绝 advance 后陷入 0ms 空转。
                let _ = self.table.act(None, Action::Pass { seat: hunter });
            }
        }
        let phase = self.table.state().phase();
        let result = match phase {
            Phase::Night
            | Phase::Dawn
            | Phase::LastWords
            | Phase::Speaking
            | Phase::PkSpeaking
            | Phase::SheriffRun
            | Phase::SheriffSpeech
            | Phase::Badge => self.table.advance(),
            Phase::Voting | Phase::PkVoting | Phase::SheriffVoting => {
                if self.table.poll_open() {
                    self.table.close_poll()
                } else {
                    self.table.advance()
                }
            }
            Phase::Lobby | Phase::Finished => return None,
        };
        match result {
            Ok(_events) => {
                self.settle();
                Some(RoomReply::TimedOut(phase.zh().to_string()))
            }
            Err(err) => {
                tracing::warn!(phase = phase.zh(), error = err.zh(), "计时器推进失败");
                if phase == Phase::Voting
                    || phase == Phase::PkVoting
                    || phase == Phase::SheriffVoting
                {
                    // P5：关票失败（校验/公示未完成）保留票箱，稍后重试，绝不强行推进。
                    self.time_offset += Duration::from_secs(1);
                }
                None
            }
        }
    }

    /// 入夜时给每个活着的真人私聊一条“现在该干什么”：第几夜、限时、超时规则。
    ///
    /// 之前夜间只有角色行动提示（`/check` 之类）单独飞过来，玩家不知道这是哪个阶段、
    /// 还有多久、错过了会怎样——这条播报补上上下文，每夜只发一次。
    fn announce_night_context(&mut self) {
        if self.table.state().phase() != Phase::Night {
            return;
        }
        let day = self.table.state().day().max(1);
        if self.announced_night == Some(day) {
            return;
        }
        self.announced_night = Some(day);
        let left = self.remaining_secs();
        let text = format!(
            "🌙 第 {day} 夜开始（每段限时 {left} 秒）。\n\
             今晚依次是：守卫 → 狼人 → 预言家 → 女巫（解药/毒药），轮到你时我会单独提示。\n\
             超时按「放弃」处理；不确定能做什么：发 /help 看命令，/my 看自己的身份。"
        );
        let alive = self.table.state().alive_seats();
        for seat in alive {
            if self.table.is_ai(seat) {
                continue;
            }
            if let Some(user) = self.table.users().get(&seat).copied() {
                self.table.say_private(user, &text);
            }
        }
    }

    /// 轮到某人说话/留遗言/移交警徽时私聊提醒（AI 座位跳过；换人/换天重新提醒）。
    fn announce_speaker(&mut self) {
        let state = self.table.state();
        let Some(seat) = state.speaker() else {
            self.announced_speaker = None;
            return;
        };
        let day = state.day();
        if self.announced_speaker == Some((day, seat)) {
            return;
        }
        self.announced_speaker = Some((day, seat));
        if self.table.is_ai(seat) {
            return;
        }
        let Some(user) = self.table.users().get(&seat).copied() else {
            return;
        };
        let secs = match state.phase() {
            Phase::LastWords => self.timings.last_words_sec,
            Phase::Badge => self.timings.night_sec, // 借用夜间上限做兜底，面板会显示真实倒计时
            _ => self.timings.speech_sec,
        };
        let text = match state.phase() {
            Phase::LastWords => {
                format!("📜 留遗言时间（第 {day} 天，{seat} 号）：直接在群里说，限时 {secs} 秒。")
            }
            Phase::Badge => {
                "🎖 你可以移交警徽：私聊 /werewolf badge 座位（或不操作，按配置销毁）。".to_string()
            }
            Phase::SheriffSpeech => format!(
                "🎖 上警发言轮到你（第 {day} 天，{seat} 号）：请在群里发言，限时 {secs} 秒。"
            ),
            _ => format!(
                "🎤 轮到你发言（第 {day} 天，{seat} 号）：请在群里直接发言，限时 {secs} 秒。"
            ),
        };
        self.table.say_private(user, &text);
    }

    /// 开票时私聊所有存活玩家（AI 跳过）：群里投票 + `/vote` 两种方式。
    fn announce_vote(&mut self) {
        let state = self.table.state();
        let phase = state.phase();
        if !matches!(
            phase,
            Phase::Voting | Phase::PkVoting | Phase::SheriffVoting
        ) {
            self.announced_vote = None;
            return;
        }
        let Some(spec) = state.vote_spec() else {
            self.announced_vote = None;
            return;
        };
        let key = (state.day(), phase, spec.session);
        if self.announced_vote == Some(key) {
            return;
        }
        self.announced_vote = Some(key);
        let day = state.day();
        let voting = matches!(phase, Phase::Voting | Phase::PkVoting);
        // 三种投票阶段都用投票窗口时长（Room 的 deadline() 同源）。
        let secs = self.timings.voting_sec;
        // P2：只私聊“本轮有投票资格”的玩家（合格选民），不能给被投票的候选人/
        // PK 当事人/上警候选人发「请点选项」；且 spec 必须仍属当前阶段。
        let targets: Vec<Seat> = state
            .alive_seats()
            .into_iter()
            .filter(|s| !self.table.is_ai(*s))
            .filter(|s| {
                state
                    .vote_spec_for(*s)
                    .is_some_and(|spec| spec.phase == phase)
            })
            .collect();
        for seat in targets {
            let Some(user) = self.table.users().get(&seat).copied() else {
                continue;
            };
            // 单入口（task-9）：每轮只会发出原生 Poll 或内联按钮之一，提示必须与
            // 实际入口一致。判定与 `Table::open_poll` 同源：auto/poll 且候选数不超
            // 平台上限才发原生投票，否则按钮；平台拒绝 Poll 时桌内会自动回退按钮。
            let native_poll = self.table.vote_mode() != werewolf_tg::VoteMode::Buttons
                && spec.targets.len() <= werewolf_tg::table::POLL_OPTION_LIMIT;
            let entry = if native_poll {
                "在群里的投票消息中点选项作答，或私聊 /vote 座位"
            } else {
                "点群里的投票按钮，或私聊 /vote 座位"
            };
            let text = if voting {
                format!("🗳 投票开始（第 {day} 天）：{entry}；本阶段群内禁言；限时 {secs} 秒。")
            } else {
                format!("🎖 上警投票开始：{entry}；本阶段群内禁言；限时 {secs} 秒。")
            };
            self.table.say_private(user, &text);
        }
    }

    /// 倒计时播报：剩余 ≤ `announce_sec` 时群里提醒一次（不改变任何时长）。
    fn announce_countdown(&mut self) {
        if self.timings.announce_sec == 0 || self.paused.is_some() {
            return;
        }
        // 与 A7 的窗口标记同源：夜段/发言人/投票会话变化即新窗口，每个窗口提醒一次。
        let key = self.phase_stamp();
        if self.countdown_announced == Some(key) {
            return;
        }
        let Some(deadline) = self.deadline() else {
            return;
        };
        let now = Instant::now();
        if deadline <= now {
            return;
        }
        let remaining = deadline - now;
        if remaining <= Duration::from_secs(self.timings.announce_sec) {
            self.countdown_announced = Some(key);
            let secs = remaining.as_secs().max(1);
            self.table.say(&format!("⏳ 还剩 {secs} 秒"));
        }
    }

    /// 阶段推进后的统一挂钩：自动开票、AI 行动、法官播报/复盘、状态板与持久化。
    #[cfg(test)]
    fn progress_hooks(&mut self) {
        self.settle();
    }

    /// 法官播报（`ai.host_narration`）：每个 (天,阶段) 只播一次；LLM 失败自动跳过。
    fn narrate(&mut self) {
        if !self.ai_host_narration {
            return;
        }
        // 只在“没有确定性提示文案”的阶段加氛围播报；发言/投票/竞选阶段已有
        // 明确提示，再插一句 LLM 播报只会把消息顺序搅乱（用户 2026-12-12 反馈）。
        match self.table.state().phase() {
            Phase::Night | Phase::Dawn => {}
            _ => return,
        }
        let stamp = (self.table.state().day(), self.table.state().phase());
        if self.ai_worker.is_some() {
            // 异步：结果落地才置完成标记（过期结果会被丢弃且不置标记）。
            if self.narrated.contains(&stamp) || self.ai_inflight.is_some() {
                return;
            }
            self.schedule_ai_job(AiJobKind::Narrate {
                day: stamp.0,
                phase: stamp.1,
            });
            return;
        }
        if !self.narrated.insert(stamp) {
            return;
        }
        let Some(ai) = self.ai.as_mut() else {
            return;
        };
        let store = self.persist.as_ref().map(|p| p.store.clone());
        let game_id = self.game_id.clone();
        let lines = self.speech_log.clone();
        if let Some(text) = ai.narrate(stamp.0, stamp.1, &lines, store.as_deref(), &game_id) {
            self.table.say(&format!("🎙 {text}"));
        }
    }

    /// 终局复盘（`ai.review`）：只做一次，结果入库（面板可读），并作为法官消息发出。
    fn review_if_finished(&mut self) {
        if self.reviewed || self.table.state().phase() != Phase::Finished {
            return;
        }
        if !self.ai_review {
            self.reviewed = true;
            return;
        }
        if self.ai_worker.is_some() {
            if self.ai_inflight.is_some() {
                return;
            }
            self.schedule_ai_job(AiJobKind::Review);
            return;
        }
        self.reviewed = true;
        let Some(ai) = self.ai.as_mut() else {
            return;
        };
        let store = self.persist.as_ref().map(|p| p.store.clone());
        let game_id = self.game_id.clone();
        if let Some(text) = ai.review(&self.table, store.as_deref(), &game_id) {
            self.table.say(&format!("🧠 复盘：{text}"));
        }
    }

    /// 让 AI 走一步；同步模式返回实际动作数，异步模式派单后返回 0。
    fn drive_ai(&mut self) -> usize {
        if self.ai_worker.is_some() {
            self.check_ai_worker();
            if self.ai_inflight.is_some() {
                return 0;
            }
            if matches!(self.table.state().phase(), Phase::Lobby | Phase::Finished) {
                return 0;
            }
            let view = self.ai_view();
            if self.ai_drive_quiet.as_ref() == Some(&view) {
                return 0;
            }
            self.schedule_ai_job(AiJobKind::Drive);
            return 0;
        }
        let Some(ai) = self.ai.as_mut() else {
            return 0;
        };
        let store = self.persist.as_ref().map(|p| p.store.clone());
        let game_id = self.game_id.clone();
        let acted = ai.drive(
            &mut self.table,
            store.as_deref(),
            &game_id,
            &mut self.speech_log,
        );
        if acted > 0 {
            tracing::debug!(acted, "AI 已行动");
        }
        acted
    }

    /// 进入投票阶段后自动开票（含平票后的 PK 轮）。
    fn auto_open_poll(&mut self) {
        let phase = self.table.state().phase();
        if !matches!(
            phase,
            Phase::Voting | Phase::PkVoting | Phase::SheriffVoting
        ) {
            return;
        }
        if self.table.poll_open() {
            if self.table.poll_in_phase(phase) {
                return;
            }
            // 上一阶段（如警长选举）没结算掉的残留票：丢弃，否则新阶段永远不会开票，
            // 群里只剩一句「请投票」而没有按钮/Poll。
            self.table.abort_poll();
        }
        // 牌桌 `open_poll` 已发送带问题/按钮/选项的消息，这里不再重复 say（P2）。
        let _ = self.table.open_poll();
    }

    /// 只读访问牌桌（测试、面板、持久化快照用）。
    #[must_use]
    pub fn table(&self) -> &Table<P> {
        &self.table
    }

    /// 可变访问牌桌（计时器、管理员面板用）。
    pub fn table_mut(&mut self) -> &mut Table<P> {
        &mut self.table
    }

    /// 发起当前阶段的 Poll（若有）；返回 `(poll id, 选项表)`。
    pub fn open_poll(&mut self) -> Option<(PollId, PollPlan)> {
        self.table.open_poll()
    }

    /// 关闭并结算当前 Poll。
    ///
    /// # Errors
    /// 无进行中的投票，或引擎拒绝结算。
    pub fn close_poll(
        &mut self,
    ) -> Result<Vec<werewolf_core::GameEvent>, werewolf_core::GameError> {
        self.table.close_poll()
    }
}

/// 房间的外部句柄（async 侧持有）。
#[derive(Clone, Debug)]
pub struct RoomHandle {
    inner: Arc<RoomHandleInner>,
}

#[derive(Debug)]
struct RoomHandleInner {
    tx: Sender<RoomEvent>,
}

impl Drop for RoomHandleInner {
    fn drop(&mut self) {
        // 最后一个句柄释放即关闭房间（与旧的命令通道断开语义一致）。
        // AI worker 也持有事件发送端，不能依赖通道 Disconnected 判断句柄生命周期。
        let _ = self.tx.send(RoomEvent::Cmd(RoomCmd::Close));
    }
}

impl RoomHandle {
    fn from_sender(tx: Sender<RoomEvent>) -> Self {
        Self {
            inner: Arc::new(RoomHandleInner { tx }),
        }
    }

    /// 投递一条消息；房间线程已退出时返回 `false`。
    #[must_use]
    pub fn send(&self, cmd: RoomCmd) -> bool {
        self.inner.tx.send(RoomEvent::Cmd(cmd)).is_ok()
    }

    /// 面板操作台：以管理员身份执行一行命令（忽略失败）。
    pub fn admin(&self, text: impl Into<String>) -> bool {
        self.inner
            .tx
            .send(RoomEvent::Cmd(RoomCmd::Admin { text: text.into() }))
            .is_ok()
    }

    /// 投递 [`RoomCmd::Close`]（忽略失败）。
    pub fn close(&self) {
        let _ = self.inner.tx.send(RoomEvent::Cmd(RoomCmd::Close));
    }
}

/// AI 装配参数（`main` 构造 provider 后随房间一起传入）。
pub struct AiSetup {
    /// LLM provider。
    pub provider: Box<dyn werewolf_ai::Provider + Send>,
    /// 开局时是否用 AI 补空位。
    pub fill: bool,
    /// 单局最多补位。
    pub max_fill: u8,
    /// 法官播报。
    pub host_narration: bool,
    /// 局后复盘。
    pub review: bool,
    /// `/werewolf demo` 演示局。
    pub demo: bool,
}

/// 房间启动配置：AI 与警长规则（`[ai]`/`[sheriff]` 透传）。
pub struct RoomSetup {
    /// AI 玩家配置。
    pub ai: Option<AiSetup>,
    /// 警长配置。
    pub sheriff: Option<SheriffSetup>,
    /// 非发言/超限消息是否撤回（`speech.enforce_delete`）。
    pub enforce_delete: bool,
    /// 是否允许弃票（`vote.allow_abstain`）。
    pub allow_abstain: bool,
    /// 平票是否 PK（`vote.pk_enabled`）。
    pub pk_enabled: bool,
    /// 夜间结算规则（`guard.*`）。
    pub night_rules: werewolf_core::NightRules,
    /// PK 再平票处理（`vote.pk_tie_result`）。
    pub pk_tie: werewolf_core::PkTie,
    /// 每轮发言条数上限（`speech.max_messages_per_turn`）。
    pub max_messages: u8,
    /// 女巫/猎人细则（`witch.*` / `hunter.*`）。
    pub side_rules: werewolf_core::SideRules,
    /// 投票介质（`vote.mode`）。
    pub vote_mode: werewolf_tg::VoteMode,
    /// 天数上限（`game.max_days`）；0 按 1 处理。
    pub max_days: u32,
    /// 是否启用遗言。
    pub last_words_enabled: bool,
    /// 首夜死者是否有遗言。
    pub first_night_words: bool,
    /// 狼队平票裁定。
    pub wolf_tie_break: werewolf_core::WolfTieBreak,
    /// 预言家不可重复查验。
    pub seer_no_repeat: bool,
    /// 白痴翻牌。
    pub idiot_reveal_enabled: bool,
    /// 发言窗口权限范围。
    pub unmute_scope: UnmuteScope,
    /// 终局/大厅权限恢复模式。
    pub restore_mode: RestoreMode,
    /// 机器人语言。
    pub language: String,
}

/// 警长配置（`[sheriff]` 透传）。
#[derive(Debug, Clone, Copy)]
pub struct SheriffSetup {
    /// 是否启用。
    pub enabled: bool,
    /// 警徽处理。
    pub badge: BadgeMode,
    /// 票权（千分比）。
    pub weight: u32,
    /// A1 发言顺序。
    pub order: SheriffOrder,
    /// A2 警徽自动移交。
    pub badge_auto: bool,
}

/// 在独立线程上启动房间循环。
///
/// 线程在收到 [`RoomCmd::Close`] 或全部发送端释放后退出。
pub fn spawn_room<P>(
    board: Board,
    chat: ChatId,
    admin_policy: AdminPlayerPolicy,
    timings: Timings,
    port: P,
    persist: Option<Persist>,
    setup: RoomSetup,
) -> (RoomHandle, JoinHandle<()>)
where
    P: BotPort + Send + 'static,
{
    let (event_tx, event_rx) = mpsc::channel::<RoomEvent>();
    let handle = RoomHandle::from_sender(event_tx.clone());
    let join = std::thread::Builder::new()
        .name(format!("room-{chat}"))
        .spawn(move || {
            let restore = persist.as_ref().and_then(|p| p.restore.clone());
            let restored = restore.is_some();
            let mut room = match restore {
                Some(data) => Room::restored(timings, admin_policy, chat, port, data),
                None => Room::with_timings(board, chat, admin_policy, port, timings),
            };
            room.persist = persist;
            let mut setup = setup;
            if let Some(ai) = setup.ai.take() {
                let AiSetup {
                    provider,
                    fill,
                    max_fill,
                    host_narration,
                    review,
                    demo,
                } = ai;
                let provider_name = provider.name().to_string();
                room.ai_fill = fill;
                room.ai_max_fill = usize::from(max_fill.max(1));
                room.ai_host_narration = host_narration;
                room.ai_review = review;
                room.table.set_demo_allowed(demo);
                let store = room.persist.as_ref().map(|p| p.store.clone());
                room.ai_worker = Some(spawn_ai_worker(
                    provider,
                    store,
                    event_tx.clone(),
                    restored,
                    &room.game_id,
                ));
                tracing::info!(
                    provider = provider_name,
                    fill,
                    max_fill,
                    narration = host_narration,
                    review,
                    demo,
                    "AI 已启用（异步 worker）"
                );
            }
            if !restored {
                // 新局：把当前配置应用到牌桌，并冻结成完整规则快照（R1/D8）。
                room.set_enforce_delete(setup.enforce_delete);
                room.table.set_pk_enabled(setup.pk_enabled);
                room.set_allow_abstain(setup.allow_abstain);
                room.table.set_night_rules(setup.night_rules);
                room.table.set_pk_tie(setup.pk_tie);
                room.table.set_max_messages(setup.max_messages);
                room.table.set_side_rules(setup.side_rules);
                room.table.set_vote_mode(setup.vote_mode);
                room.table.set_max_days(setup.max_days);
                if let Some(sheriff) = setup.sheriff {
                    room.set_sheriff(sheriff.enabled, sheriff.badge, sheriff.weight);
                    room.set_sheriff_order(sheriff.order);
                    room.set_sheriff_badge_auto(sheriff.badge_auto);
                }
                let mut rules = room.table.rules().clone();
                rules.last_words_enabled = setup.last_words_enabled;
                rules.first_night_words = setup.first_night_words;
                rules.wolf_tie_break = setup.wolf_tie_break;
                rules.seer_no_repeat = setup.seer_no_repeat;
                rules.idiot_reveal_enabled = setup.idiot_reveal_enabled;
                room.table.set_game_rules(rules);
                room.table.set_unmute_scope(setup.unmute_scope);
                room.table.set_restore_mode(setup.restore_mode);
                room.freeze_game_config(admin_policy, timings, &setup);
            }
            // 大厅保持安静：机器人不主动在群里发状态板/提示。
            // 状态板在真正开局后才出现（用户 2026-12-12 反馈：不要一直刷群）。
            run_loop(&mut room, &event_rx);
        })
        .expect("无法创建房间线程");
    (handle, join)
}

/// 启动异步 AI worker。worker 只持 provider/store 与影子桌面，不接触 Telegram。
fn spawn_ai_worker(
    provider: Box<dyn werewolf_ai::Provider + Send>,
    store: Option<Arc<Store>>,
    event_tx: Sender<RoomEvent>,
    restored: bool,
    restored_game_id: &str,
) -> AiWorker {
    let (tx, rx) = mpsc::channel::<AiJob>();
    let restored_game_id = restored_game_id.to_string();
    let name = format!("ai-{restored_game_id}");
    let handle = std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            let mut runner = AiRunner::new(provider);
            let mut current_game: Option<String> = None;
            let mut marks_before = None;
            if restored {
                // 恢复态第一单之前先接上已有 trace 序号；后续换局也会触发 begin。
                runner.begin_game(&restored_game_id);
                runner.restore_trace_seq(store.as_deref(), &restored_game_id);
                current_game = Some(restored_game_id.clone());
            }
            while let Ok(job) = rx.recv() {
                if current_game.as_deref() != Some(job.game_id.as_str()) {
                    runner.begin_game(&job.game_id);
                    runner.restore_trace_seq(store.as_deref(), &job.game_id);
                    current_game = Some(job.game_id.clone());
                } else if job.rollback {
                    if let Some(marks) = marks_before.take() {
                        runner.restore_marks(marks);
                    }
                }
                let marks = runner.snapshot_marks();
                let mut speech_log = job.speech_log;
                let outcome = match job.kind {
                    AiJobKind::Drive => {
                        let mut shadow = job.shadow;
                        shadow.begin_effects();
                        runner.drive(&mut shadow, store.as_deref(), &job.game_id, &mut speech_log);
                        let effects = shadow.take_effects();
                        AiOutcome::Drive { effects }
                    }
                    AiJobKind::Narrate { day, phase } => AiOutcome::Narrate(runner.narrate(
                        day,
                        phase,
                        &speech_log,
                        store.as_deref(),
                        &job.game_id,
                    )),
                    AiJobKind::Review => AiOutcome::Review(runner.review(
                        &job.shadow,
                        store.as_deref(),
                        &job.game_id,
                    )),
                    AiJobKind::Hunter { seat } => AiOutcome::Hunter(runner.hunter_shot(
                        &job.shadow,
                        seat,
                        store.as_deref(),
                        &job.game_id,
                        &speech_log,
                    )),
                };
                marks_before = Some(marks);
                let result = AiResult {
                    id: job.id,
                    view: job.view,
                    kind: job.kind,
                    outcome,
                };
                if event_tx.send(RoomEvent::Ai(result)).is_err() {
                    break;
                }
            }
        })
        .expect("无法创建 AI worker 线程");
    AiWorker { tx, handle }
}

/// 最长空转时间（没有计时器的阶段，一觉睡到有消息或关闭）。
/// 空闲刷新节拍：15s 醒来一次，仅当状态板文本变化时才编辑。
const BOARD_TICK: Duration = Duration::from_secs(15);

fn run_loop<P: BotPort>(room: &mut Room<P>, rx: &Receiver<RoomEvent>) {
    loop {
        // A7：按「期限 / 提醒点 / 状态板节拍」中最早者唤醒，提醒不会等到过期才补发。
        let wait = room
            .next_wake()
            .saturating_duration_since(Instant::now())
            .min(BOARD_TICK);
        match rx.recv_timeout(wait) {
            Ok(RoomEvent::Cmd(cmd)) => {
                if room.handle(cmd).is_none() {
                    break;
                }
            }
            Ok(RoomEvent::Ai(result)) => {
                room.handle_ai_result(result);
            }
            Err(RecvTimeoutError::Timeout) => {
                room.tick_if_due();
            }
            Err(RecvTimeoutError::Disconnected) => {
                room.handle(RoomCmd::Close);
                break;
            }
        }
    }
    room.shutdown();
}

/// 从快照库恢复某个群的未完成局；没有或已结束则 `None`。
#[must_use]
pub fn restore_from_store(store: &werewolf_store::Store, chat: ChatId) -> Option<RestoreData> {
    let snapshot = store.latest_for_chat(chat).ok()??;
    if snapshot.phase == "finished" {
        return None;
    }
    // R1/D8：只按开局冻结的完整配置恢复；缺行、版本不认识、字段不认识/缺失都拒绝。
    let row = store.game_config(&snapshot.game_id).ok().flatten()?;
    if row.schema_version != GAME_CONFIG_SCHEMA {
        tracing::warn!(
            game = %snapshot.game_id,
            schema = row.schema_version,
            "冻结配置版本不认识，拒绝自动续局"
        );
        return None;
    }
    let config: PersistedGameConfig = match serde_json::from_str(&row.config_json) {
        Ok(config) => config,
        Err(err) => {
            tracing::warn!(game = %snapshot.game_id, %err, "冻结配置无法解析，拒绝自动续局");
            return None;
        }
    };
    let board = werewolf_core::by_id(&config.board.id)?;
    // 板子内容必须与冻结快照一致，不能拿同名但被改动的新板子继续旧局。
    if board.roles != config.board.roles || board.win != config.board.win {
        tracing::warn!(game = %snapshot.game_id, "板子定义与冻结配置不一致，拒绝自动续局");
        return None;
    }
    // 枚举字段解析失败同样视为配置损坏，拒绝猜测。
    let vote_mode = config.parsed_vote_mode()?;
    config.parsed_unmute_scope()?;
    config.parsed_restore_mode()?;
    let mut actions: Vec<Action> = serde_json::from_str(&snapshot.actions).ok()?;
    let users: BTreeMap<Seat, UserId> = serde_json::from_str(&snapshot.users).ok()?;
    // 老快照没有 `ai_seats` 字段：解析失败按「没有 AI」处理，不阻断恢复。
    let ai_seats: Vec<Seat> = serde_json::from_str(&snapshot.ai_seats).unwrap_or_default();
    // 报名阶段没有任何玩家：无论 actions 里剩多少 join，都不恢复——
    // 否则会恢复出一个 0 人「幽灵房间」（曾因残留 join 动作污染过线上库）。
    if snapshot.phase == "lobby" && users.is_empty() {
        return None;
    }
    // R9 换局后核心直接构造大厅座位，不再产生 Join 动作；若第二局中途崩溃，
    // 持久化的 actions 只有 Start/夜间动作。恢复时先按座位表补回合法的 Join，
    // 否则 replay_strict 会在 Start 前报“座位不存在”，整局静默丢失。
    if !actions
        .iter()
        .any(|action| matches!(action, Action::Join { .. }))
        && (!users.is_empty() || !ai_seats.is_empty())
    {
        let mut seats: BTreeSet<Seat> = users.keys().copied().collect();
        seats.extend(ai_seats.iter().copied());
        let mut prefix: Vec<Action> = seats
            .into_iter()
            .map(|seat| Action::Join { seat })
            .collect();
        prefix.append(&mut actions);
        actions = prefix;
    }
    // R1：严格回放；任一历史动作非法/规则不一致就拒绝，绝不静默跳过。
    let state = match werewolf_core::GameState::replay_strict(
        board.clone(),
        config.max_days,
        &config.rules,
        &actions,
    ) {
        Ok(state) => state,
        Err(err) => {
            tracing::warn!(game = %snapshot.game_id, %err, "历史动作回放失败，拒绝自动续局");
            return None;
        }
    };
    // 回放结果必须与持久化快照一致，否则拒绝自动续局（防止半写/篡改）。
    let phase = serde_json::to_value(state.phase())
        .ok()
        .and_then(|value| value.as_str().map(ToString::to_string))
        .unwrap_or_else(|| "unknown".to_string());
    if phase != snapshot.phase
        || state.day() != snapshot.day
        || config.max_days != snapshot.max_days
    {
        tracing::warn!(
            game = %snapshot.game_id,
            %phase,
            snapshot_phase = %snapshot.phase,
            day = state.day(),
            snapshot_day = snapshot.day,
            "回放结果与快照不一致，拒绝自动续局"
        );
        return None;
    }
    let runtime = match store.game_runtime(&snapshot.game_id) {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::warn!(
                game = %snapshot.game_id,
                %err,
                "运行时元数据损坏，拒绝自动续局"
            );
            return None;
        }
    };
    // R7：权限快照损坏时必须拒绝续局，不能把“读不出来”当成“无个体限制”。
    let (voice_snapshots, snapshot_missing_users) = match runtime.as_ref() {
        Some(runtime) => {
            let mut snapshots = BTreeMap::new();
            for (raw_user, value) in &runtime.voice_snapshots {
                let Ok(user) = raw_user.parse::<UserId>() else {
                    tracing::warn!(
                        game = %snapshot.game_id,
                        raw_user,
                        "权限快照的用户 id 非法，拒绝自动续局"
                    );
                    return None;
                };
                let Ok(snapshot) = serde_json::from_value::<VoiceSnapshot>(value.clone()) else {
                    tracing::warn!(
                        game = %snapshot.game_id,
                        user,
                        "权限快照损坏，拒绝自动续局"
                    );
                    return None;
                };
                snapshots.insert(user, snapshot);
            }
            let missing: BTreeSet<UserId> =
                runtime.snapshot_missing_users.iter().copied().collect();
            (snapshots, missing)
        }
        None => (BTreeMap::new(), BTreeSet::new()),
    };
    Some(RestoreData {
        board,
        max_days: config.max_days,
        users,
        actions,
        night_rules: config.rules.night_rules,
        pk_tie: config.rules.pk_tie,
        max_messages: config.max_messages,
        side_rules: config.rules.side_rules,
        vote_mode,
        game_id: snapshot.game_id,
        ai_seats,
        config: Some(config),
        runtime,
        voice_snapshots,
        snapshot_missing_users,
    })
}

/// 计时类命令的显式解析结果。
enum TimingCmd {
    /// `/extend [秒]`；`Some(raw)` 表示参数原样保留，由调用方校验。
    Extend(Option<String>),
    /// `/pause`。
    Pause,
    /// `/resume`。
    Resume,
}

/// 只接受显式斜杠命令（`/pause`、`/werewolf pause` 等）。
///
/// 不带斜杠的普通聊天词（如 `pause`）永远不是计时命令（A9）。
fn parse_timing_command(text: &str) -> Option<TimingCmd> {
    let mut tokens = text.split_whitespace();
    let head = tokens.next()?;
    let head = head.strip_prefix('/')?;
    let head = head.split('@').next().unwrap_or(head).to_ascii_lowercase();
    let (name, arg) = if head == "werewolf" {
        let name = tokens.next()?.to_ascii_lowercase();
        (name, tokens.next())
    } else {
        (head, tokens.next())
    };
    match name.as_str() {
        "extend" => Some(TimingCmd::Extend(arg.map(ToString::to_string))),
        "pause" => Some(TimingCmd::Pause),
        "resume" => Some(TimingCmd::Resume),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use werewolf_tg::{BotPort, ChatId, MessageId, PollId};

    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Call {
        Text(ChatId, String),
        Private(UserId, String),
        Restrict(ChatId, UserId, bool),
        Delete(ChatId, MessageId),
        Poll(String),
        StopPoll(PollId),
        Board(String),
        Edit(MessageId, String),
    }

    #[derive(Clone, Default)]
    struct RecordingBot {
        calls: Arc<Mutex<Vec<Call>>>,
    }

    impl RecordingBot {
        fn calls(&self) -> Vec<Call> {
            self.calls.lock().expect("lock").clone()
        }
    }

    impl BotPort for RecordingBot {
        fn send_text(&mut self, chat: ChatId, text: &str) -> Option<MessageId> {
            let mut calls = self.calls.lock().expect("lock");
            calls.push(Call::Text(chat, text.to_string()));
            Some(calls.len() as MessageId)
        }
        fn send_private(&mut self, user: UserId, text: &str) -> bool {
            self.calls
                .lock()
                .expect("lock")
                .push(Call::Private(user, text.to_string()));
            true
        }
        fn restrict_text(&mut self, chat: ChatId, user: UserId, can_speak: bool) -> bool {
            self.calls
                .lock()
                .expect("lock")
                .push(Call::Restrict(chat, user, can_speak));
            true
        }
        fn delete_message(&mut self, chat: ChatId, message_id: MessageId) {
            self.calls
                .lock()
                .expect("lock")
                .push(Call::Delete(chat, message_id));
        }
        fn send_board(&mut self, _chat: ChatId, text: &str) -> Option<MessageId> {
            self.calls
                .lock()
                .expect("lock")
                .push(Call::Board(text.to_string()));
            Some(1000)
        }
        fn edit_text(&mut self, _chat: ChatId, message_id: MessageId, text: &str) {
            self.calls
                .lock()
                .expect("lock")
                .push(Call::Edit(message_id, text.to_string()));
        }
        fn create_poll(&mut self, _chat: ChatId, question: &str, _options: &[String]) -> PollId {
            self.calls
                .lock()
                .expect("lock")
                .push(Call::Poll(question.to_string()));
            42
        }
        fn stop_poll(&mut self, _chat: ChatId, poll_id: PollId) {
            self.calls
                .lock()
                .expect("lock")
                .push(Call::StopPoll(poll_id));
        }
    }

    #[test]
    fn empty_lobby_snapshot_is_not_restored() {
        let store = werewolf_store::Store::open_in_memory().expect("store");
        let snap = werewolf_store::Snapshot {
            game_id: "1".to_string(),
            chat: 1,
            board_id: "six".to_string(),
            phase: "lobby".to_string(),
            max_days: 1,
            day: 0,
            sheriff: None,
            actions: "[]".to_string(),
            users: "{}".to_string(),
            deadline_at: None,
            alive: "[]".to_string(),
            roles: "{}".to_string(),
            votes: "[]".to_string(),
            winner: None,
            ai_seats: "[]".to_string(),
        };
        store.save(&snap).expect("save");
        assert!(
            restore_from_store(&store, 1).is_none(),
            "空报名名单不应被恢复"
        );
    }

    #[test]
    fn lobby_next_wake_is_not_an_immediate_spin() {
        let bot = RecordingBot::default();
        let timings = Timings {
            night_sec: 60,
            voting_sec: 60,
            speech_sec: 60,
            last_words_sec: 60,
            board_ms: 3_000,
            announce_sec: 0,
        };
        let room = Room::with_timings(
            werewolf_core::by_id("six").expect("six"),
            -101,
            AdminPlayerPolicy::Reject,
            bot,
            timings,
        );
        let before = Instant::now();
        assert!(
            room.next_wake() > before + Duration::from_secs(1),
            "大厅没有状态板，不能以 0 超时唤醒房间线程"
        );
    }

    #[test]
    fn unchanged_board_still_advances_refresh_time() {
        let bot = RecordingBot::default();
        let timings = Timings {
            night_sec: 60,
            voting_sec: 60,
            speech_sec: 60,
            last_words_sec: 60,
            board_ms: 0,
            announce_sec: 0,
        };
        let mut room = Room::with_timings(
            werewolf_core::by_id("six").expect("six"),
            -102,
            AdminPlayerPolicy::Reject,
            bot,
            timings,
        );
        for seat in 1..=6 {
            let user = 7000 + i64::from(seat);
            room.table_mut().seat(seat, user).expect("入座");
            room.table_mut().note_dm(user);
        }
        room.table_mut().start(7).expect("开局");
        room.last_board = Some(room.board_with_status());
        room.board_at = Instant::now() - Duration::from_secs(1);
        let before = room.board_at;
        room.maybe_refresh_board(false);
        assert!(room.board_at > before, "文本未变时也要推进 board_at");
    }

    #[test]
    fn countdown_announced_once_per_phase() {
        let bot = RecordingBot::default();
        let timings = Timings {
            night_sec: 1,
            voting_sec: 0,
            speech_sec: 0,
            last_words_sec: 0,
            board_ms: 0,
            announce_sec: 30,
        };
        let mut room = Room::with_timings(
            werewolf_core::by_id("nine").expect("nine"),
            -100,
            AdminPlayerPolicy::Reject,
            bot.clone(),
            timings,
        );
        for seat in 1..=9 {
            let user = 1000 + i64::from(seat);
            room.table_mut().seat(seat, user).expect("入座");
            room.table_mut().note_dm(user);
        }
        room.table_mut().start(7).expect("开局");
        let count = |bot: &RecordingBot| {
            bot.calls()
                .iter()
                .filter(|c| matches!(c, Call::Text(_, t) if t.contains("还剩")))
                .count()
        };
        room.tick();
        assert_eq!(count(&bot), 1, "剩余 1 秒应播报一次");
        room.tick();
        assert_eq!(count(&bot), 2, "每进入一个夜段最多播报一次");
    }

    #[test]
    fn second_round_gets_new_game_id() {
        let bot = RecordingBot::default();
        let mut room = Room::with_timings(
            werewolf_core::by_id("nine").expect("nine"),
            -100,
            AdminPlayerPolicy::Reject,
            bot,
            Timings::uniform(1_000),
        );
        for seat in 1..=9 {
            let user = 1000 + i64::from(seat);
            room.table_mut().seat(seat, user).expect("入座");
            room.table_mut().note_dm(user);
        }
        room.table_mut().start(7).expect("开局");
        let wolf = room
            .table()
            .state()
            .players()
            .iter()
            .find(|p| p.role == werewolf_core::Role::Wolf)
            .map(|p| p.seat)
            .expect("有狼");
        let mut guard = 0;
        while room.table().state().phase() != Phase::Finished && guard < 200 {
            guard += 1;
            if let Some(victim) = room
                .table()
                .state()
                .players()
                .iter()
                .find(|p| p.alive && p.role != werewolf_core::Role::Wolf)
                .map(|p| p.seat)
            {
                let _ = room.table_mut().act(
                    None,
                    Action::WolfKill {
                        seat: wolf,
                        target: Some(victim),
                    },
                );
            }
            let _ = room.table_mut().act(None, Action::Advance);
        }
        assert_eq!(room.table().state().phase(), Phase::Finished, "应打完一局");
        let first = room.snapshot().game_id;
        room.handle(RoomCmd::Text {
            user: 1,
            is_admin: true,
            text: "/start".to_string(),
        });
        assert_eq!(room.table().state().phase(), Phase::Night, "再开一局");
        let second = room.snapshot().game_id;
        assert_ne!(first, second, "第二局必须换 game_id，否则历史互相覆盖");
    }

    #[test]
    fn seated_player_can_start_from_private_chat_with_ai_fill() {
        // 回归：入座即禁言 → 群里打不出 /start；玩家必须在私聊里能开局，AI 补齐空位。
        let bot = RecordingBot::default();
        let mut room = Room::new(
            werewolf_core::by_id("nine").expect("nine"),
            -100,
            AdminPlayerPolicy::Reject,
            bot.clone(),
        );
        room.ai_fill = true;
        room.ai_max_fill = 12; // 9 人板，全部空位可补
        assert_eq!(
            room.handle(RoomCmd::JoinLink {
                is_admin: false,
                user: 501,
                seat: None
            }),
            Some(RoomReply::Seated(1))
        );
        let reply = room.handle(RoomCmd::PrivateText {
            user: 501,
            text: "/start".to_string(),
        });
        assert!(
            matches!(reply, Some(RoomReply::Command(CommandOutcome::Ok(_)))),
            "{reply:?}"
        );
        assert_ne!(
            room.table().state().phase(),
            Phase::Lobby,
            "私聊 /start 应该真的开局"
        );
        assert_eq!(
            room.table().ai_seats().len(),
            8,
            "1 个真人 + 8 个 AI 补满 9 座"
        );
        // 开局面板：入夜要给玩家上下文（第几夜/限时/超时规则），不能只有角色提示。
        let calls = bot.calls();
        assert!(
            calls.iter().any(|c| matches!(c, Call::Private(501, t)
                if t.contains("第 1 夜开始") && t.contains("限时"))),
            "缺少入夜上下文播报：{calls:?}"
        );
    }

    #[test]
    fn heartbeat_does_not_advance_before_deadline() {
        // 回归：房间线程 15 秒醒来刷板，旧实现顺手 tick() → 120 秒的发言窗口 15 秒就没了。
        let bot = RecordingBot::default();
        let mut room = Room::new(
            werewolf_core::by_id("six").expect("six"),
            -100,
            AdminPlayerPolicy::Reject,
            bot.clone(),
        );
        room.ai_fill = true;
        room.ai_max_fill = 12;
        let _ = room.handle(RoomCmd::JoinLink {
            is_admin: false,
            user: 701,
            seat: None,
        });
        let _ = room.handle(RoomCmd::PrivateText {
            user: 701,
            text: "/start".to_string(),
        });
        let phase = room.table().state().phase();
        assert_eq!(phase, Phase::Night, "开局即夜晚");
        room.tick_if_due();
        assert_eq!(
            room.table().state().phase(),
            phase,
            "未到点的心跳只刷板，不能推进阶段"
        );
        // 把开始时间拨回 121 秒前（夜晚窗口 120 秒）：到点后才允许推进。
        let stage_before = room.table().state().night_stage();
        room.started -= Duration::from_secs(121);
        assert!(room.tick_if_due().is_some(), "到点应推进");
        let stage_after = room.table().state().night_stage();
        assert!(
            room.table().state().phase() != phase || stage_after != stage_before,
            "到点应推进夜段（或离开夜晚）"
        );
    }

    #[test]
    fn missing_seat_replies_usage_instead_of_silence() {
        let bot = RecordingBot::default();
        let mut room = Room::new(
            werewolf_core::by_id("six").expect("six"),
            -100,
            AdminPlayerPolicy::Reject,
            bot.clone(),
        );
        assert_eq!(
            room.handle(RoomCmd::JoinLink {
                is_admin: false,
                user: 601,
                seat: None
            }),
            Some(RoomReply::Seated(1))
        );
        let reply = room.handle(RoomCmd::PrivateText {
            user: 601,
            text: "/check".to_string(),
        });
        assert!(
            matches!(reply, Some(RoomReply::Command(CommandOutcome::Refused(_)))),
            "{reply:?}"
        );
        let calls = bot.calls();
        assert!(
            calls
                .iter()
                .any(|c| matches!(c, Call::Private(601, t) if t.contains("/check 座位"))),
            "缺参数时应回用法：{calls:?}"
        );
    }

    #[test]
    fn private_text_reaches_seated_player_only() {
        let bot = RecordingBot::default();
        let mut room = Room::new(
            werewolf_core::by_id("nine").expect("nine"),
            -100,
            AdminPlayerPolicy::Reject,
            bot.clone(),
        );
        // 未入座：回一句引导，但不能返回 None（None = 关房，A8）。
        assert!(
            room.handle(RoomCmd::PrivateText {
                user: 777,
                text: "/my".to_string(),
            })
            .is_some(),
            "未入座私聊必须留在房间里处理，不能把房间关掉"
        );
        assert!(
            bot.calls()
                .iter()
                .any(|c| matches!(c, Call::Private(777, t) if t.contains("还没有入座"))),
            "未入座应收到引导"
        );
        assert_eq!(
            room.handle(RoomCmd::JoinLink {
                is_admin: false,
                user: 501,
                seat: None
            }),
            Some(RoomReply::Seated(1))
        );
        let reply = room.handle(RoomCmd::PrivateText {
            user: 501,
            text: "/my".to_string(),
        });
        assert!(
            matches!(reply, Some(RoomReply::Command(CommandOutcome::Ok(_)))),
            "{reply:?}"
        );
        assert!(
            bot.calls()
                .iter()
                .any(|c| matches!(c, Call::Private(501, t) if t.contains("身份"))),
            "身份卡应私聊给本人"
        );
    }

    #[test]
    fn deep_link_seats_then_commands_work() {
        let bot = RecordingBot::default();
        let mut room = Room::new(
            werewolf_core::by_id("nine").expect("nine"),
            -100,
            AdminPlayerPolicy::Reject,
            bot.clone(),
        );
        assert_eq!(
            room.handle(RoomCmd::JoinLink {
                is_admin: false,
                user: 501,
                seat: Some(3)
            }),
            Some(RoomReply::Seated(3))
        );
        assert_eq!(room.table().seat_of(501), Some(3));
        // 重复入座被拒。
        assert!(matches!(
            room.handle(RoomCmd::JoinLink {
                is_admin: false,
                user: 501,
                seat: Some(4)
            }),
            Some(RoomReply::SeatRefused(_))
        ));
        // 开局后深链拒绝。
        for (user, seat) in [
            (502, 1),
            (503, 2),
            (504, 4),
            (505, 5),
            (506, 6),
            (507, 7),
            (508, 8),
            (509, 9),
        ] {
            assert_eq!(
                room.handle(RoomCmd::JoinLink {
                    is_admin: false,
                    user,
                    seat: Some(seat)
                }),
                Some(RoomReply::Seated(seat))
            );
        }
        assert!(room.table_mut().start(7).is_ok());
        assert!(matches!(
            room.handle(RoomCmd::JoinLink {
                is_admin: false,
                user: 510,
                seat: None
            }),
            Some(RoomReply::SeatRefused(_))
        ));
        let private = bot
            .calls()
            .into_iter()
            .filter(|c| matches!(c, Call::Private(user, _) if *user == 501))
            .count();
        // 入座回执 + 重复入座原因 + 开局身份卡（开局瞬间下发）。
        assert_eq!(
            private, 4,
            "入座回执 + 重复入座原因 + 身份卡 + 入夜上下文播报都应私聊"
        );
    }

    fn nine_board() -> Board {
        werewolf_core::by_id("nine").expect("九人板")
    }

    #[test]
    fn night_prompts_reach_roles_and_witch_gets_knife() {
        let bot = RecordingBot::default();
        let mut room = Room::with_timings(
            werewolf_core::board::by_id("six").expect("六人局"),
            CHAT,
            AdminPlayerPolicy::Reject,
            bot.clone(),
            Timings::uniform(600),
        );
        for seat in 1..=6 {
            room.table_mut()
                .seat(seat, 5000 + i64::from(seat))
                .expect("入座");
            room.table_mut().note_dm(5000 + i64::from(seat));
        }
        room.handle(RoomCmd::Text {
            user: 5000,
            is_admin: true,
            text: "/start".to_string(),
        });
        assert_eq!(room.table.state().phase(), Phase::Night, "开局即夜晚");
        let role_of = |seat: Seat| room.table.state().player(seat).expect("玩家").role;
        let wolf = (1..=6)
            .find(|s| role_of(*s) == werewolf_core::Role::Wolf)
            .expect("狼");
        let witch = (1..=6)
            .find(|s| role_of(*s) == werewolf_core::Role::Witch)
            .expect("女巫");
        let target = (1..=6)
            .find(|s| role_of(*s) != werewolf_core::Role::Wolf && *s != witch)
            .expect("可刀目标");
        let calls = bot.calls();
        let saw = |user: UserId, needle: &str| {
            calls
                .iter()
                .any(|c| matches!(c, Call::Private(u, t) if *u == user && t.contains(needle)))
        };
        assert!(saw(5000 + i64::from(wolf), "队友"), "狼人收到队友列表");
        // 狼人落刀 → 全部存活狼都行动后才汇总结算（C10），进入女巫·解药段。
        let wolves: Vec<Seat> = (1..=6)
            .filter(|s| role_of(*s) == werewolf_core::Role::Wolf)
            .collect();
        for w in &wolves {
            room.handle(RoomCmd::PrivateText {
                user: 5000 + i64::from(*w),
                text: format!("/kill {target}"),
            });
        }
        assert_eq!(
            room.table.state().night().knife,
            Some(target),
            "刀口应落在 {target} 号"
        );
        let calls = bot.calls();
        assert!(
            calls.iter().any(|c| matches!(c, Call::Private(u, t)
                if *u == 5000 + i64::from(witch) && t.contains(&format!("{target} 号被狼人刀了")))),
            "女巫应收到刀口"
        );
        // 推进到女巫·解药段：这条提示带刀口与 /save。
        room.tick();
        let calls = bot.calls();
        assert!(
            calls.iter().any(|c| matches!(c, Call::Private(u, t)
                if *u == 5000 + i64::from(witch) && t.contains("/save"))),
            "女巫在解药段收到 /save 提示"
        );
    }

    #[test]
    fn speaking_turn_sends_private_reminder() {
        let bot = RecordingBot::default();
        let mut room = Room::with_timings(
            werewolf_core::board::by_id("six").expect("六人局"),
            CHAT,
            AdminPlayerPolicy::Reject,
            bot.clone(),
            Timings::uniform(600),
        );
        for seat in 1..=6 {
            room.table_mut()
                .seat(seat, 5000 + i64::from(seat))
                .expect("入座");
            room.table_mut().note_dm(5000 + i64::from(seat));
        }
        room.handle(RoomCmd::Text {
            user: 5000,
            is_admin: true,
            text: "/start".to_string(),
        });
        for _ in 0..5 {
            if room.table.state().phase() == Phase::Speaking {
                break;
            }
            room.table_mut().advance().expect("推进阶段");
            room.progress_hooks();
        }
        assert_eq!(
            room.table.state().phase(),
            Phase::Speaking,
            "应推进到白天发言"
        );
        let speaker = room.table.state().speaker().expect("发言人");
        let calls = bot.calls();
        assert!(
            calls.iter().any(|c| matches!(c, Call::Private(u, t)
                if *u == 5000 + i64::from(speaker) && t.contains("轮到你发言"))),
            "{speaker} 号应收到发言私聊提醒"
        );
    }

    #[test]
    fn vote_open_reminds_alive_players() {
        let bot = RecordingBot::default();
        let mut room = Room::with_timings(
            werewolf_core::board::by_id("six").expect("六人局"),
            CHAT,
            AdminPlayerPolicy::Reject,
            bot.clone(),
            Timings::uniform(600),
        );
        for seat in 1..=6 {
            room.table_mut()
                .seat(seat, 5000 + i64::from(seat))
                .expect("入座");
            room.table_mut().note_dm(5000 + i64::from(seat));
        }
        room.handle(RoomCmd::Text {
            user: 5000,
            is_admin: true,
            text: "/start".to_string(),
        });
        for _ in 0..10 {
            if room.table.state().phase() == Phase::Voting {
                break;
            }
            room.table_mut().advance().expect("推进阶段");
            room.progress_hooks();
        }
        assert_eq!(room.table.state().phase(), Phase::Voting, "应推进到投票");
        let alive = room.table.state().alive_seats();
        let calls = bot.calls();
        for seat in &alive {
            let user = 5000 + i64::from(*seat);
            assert!(
                calls.iter().any(
                    |c| matches!(c, Call::Private(u, t) if *u == user && t.contains("投票开始"))
                ),
                "{seat} 号应收到投票提醒"
            );
        }
    }

    #[test]
    fn vote_announcement_matches_single_entry() {
        for (mode, expected, forbidden) in [
            (
                werewolf_tg::VoteMode::Auto,
                "在群里的投票消息中点选项作答，或私聊 /vote 座位",
                "投票按钮",
            ),
            (
                werewolf_tg::VoteMode::Buttons,
                "点群里的投票按钮，或私聊 /vote 座位",
                "投票消息中点选项作答",
            ),
        ] {
            let bot = RecordingBot::default();
            let mut room = Room::with_timings(
                werewolf_core::board::by_id("six").expect("六人局"),
                CHAT,
                AdminPlayerPolicy::Reject,
                bot.clone(),
                Timings::uniform(600),
            );
            room.table_mut().set_vote_mode(mode);
            for seat in 1..=6 {
                room.table_mut()
                    .seat(seat, 5000 + i64::from(seat))
                    .expect("入座");
                room.table_mut().note_dm(5000 + i64::from(seat));
            }
            room.handle(RoomCmd::Text {
                user: 5000,
                is_admin: true,
                text: "/start".to_string(),
            });
            for _ in 0..10 {
                if room.table.state().phase() == Phase::Voting {
                    break;
                }
                room.table_mut().advance().expect("推进阶段");
                room.progress_hooks();
            }
            assert_eq!(room.table.state().phase(), Phase::Voting, "应推进到投票");
            let alive = room.table.state().alive_seats();
            let calls = bot.calls();
            for seat in &alive {
                let user = 5000 + i64::from(*seat);
                assert!(
                    calls.iter().any(|c| matches!(c, Call::Private(u, t)
                        if *u == user && t.contains(expected) && !t.contains(forbidden))),
                    "模式 {mode:?} 下 {seat} 号的投票提醒应符合单入口文案"
                );
            }
        }
    }

    #[test]
    fn history_command_lists_recent_games() {
        let store = Arc::new(Store::open_in_memory().expect("store"));
        let bot = RecordingBot::default();
        let mut room = Room::with_timings(
            werewolf_core::board::by_id("six").expect("六人局"),
            CHAT,
            AdminPlayerPolicy::Reject,
            bot.clone(),
            Timings::uniform(600),
        );
        room.attach(Arc::clone(&store));
        for seat in 1..=6 {
            room.table_mut()
                .seat(seat, 5000 + i64::from(seat))
                .expect("入座");
            room.table_mut().note_dm(5000 + i64::from(seat));
        }
        room.handle(RoomCmd::Text {
            user: 5000,
            is_admin: true,
            text: "/start".to_string(),
        });
        room.persist();
        room.handle(RoomCmd::Text {
            user: 5001,
            is_admin: false,
            text: "/history".to_string(),
        });
        let calls = bot.calls();
        assert!(
            calls.iter().any(|c| matches!(c, Call::Private(u, t)
                if *u == 5001 && t.contains("本群最近 1 局") && t.contains("进行中"))),
            "应私聊战绩：{calls:?}"
        );
        assert!(
            store.for_chat(CHAT).is_ok_and(|rows| rows.len() == 1),
            "库里应有一局"
        );
    }

    #[test]
    fn lobby_stays_silent_until_game_starts() {
        // 用户要求：机器人不要在大厅刷群，由玩家主动 /join、管理 /start。
        let bot = RecordingBot::default();
        let mut room = Room::with_timings(
            werewolf_core::board::by_id("six").expect("six"),
            CHAT,
            AdminPlayerPolicy::Reject,
            bot.clone(),
            Timings::uniform(60),
        );
        for seat in 1..=6 {
            room.handle(RoomCmd::JoinLink {
                is_admin: false,
                user: 100 + i64::from(seat),
                seat: Some(seat),
            });
        }
        // 空闲 tick、刷新、普通消息都不应该产生任何群消息。
        room.tick();
        room.refresh_board_if_due();
        room.handle(RoomCmd::Text {
            user: 101,
            is_admin: false,
            text: "状态".to_string(),
        });
        assert!(
            bot.calls()
                .iter()
                .all(|call| !matches!(call, Call::Board(_) | Call::Edit(_, _))),
            "大厅阶段不应发送/编辑状态板"
        );
        // 开局之后才出现状态板。
        room.handle(RoomCmd::Text {
            user: ADMIN,
            is_admin: true,
            text: "/start".to_string(),
        });
        assert_eq!(room.table().state().phase(), Phase::Night);
        assert!(
            bot.calls()
                .iter()
                .any(|call| matches!(call, Call::Board(_) | Call::Edit(_, _))),
            "开局后应出现状态板"
        );
    }

    const CHAT: ChatId = -100;
    const ADMIN: UserId = 999;

    #[test]
    fn default_room_is_not_capped_at_one_day() {
        // 回归：`Room::with_timings` 用 `Table::new(board, 0, ..)`，核心把 0 夹成 1，
        // 于是新开一局打完第 1 夜就 `day > max_days` → 直接判平局。
        // 生产路径必须把 `RoomSetup.max_days`（config.game.max_days）灌进牌桌。
        let bot = RecordingBot::default();
        let mut room = Room::with_timings(
            werewolf_core::by_id("six").expect("six"),
            -100,
            AdminPlayerPolicy::Reject,
            bot,
            Timings::uniform(1),
        );
        room.table.set_max_days(99);
        for seat in 1..=6 {
            let _ = room.handle(RoomCmd::JoinLink {
                is_admin: false,
                user: 800 + i64::from(seat),
                seat: Some(seat),
            });
        }
        room.handle(RoomCmd::Text {
            user: ADMIN,
            is_admin: true,
            text: "/start".to_string(),
        });
        assert_eq!(room.table().state().phase(), Phase::Night);
        for _ in 0..80 {
            if room.table().state().result().is_some() {
                break;
            }
            room.tick();
        }
        assert!(
            room.table().state().result().is_none(),
            "第 1 天结束不该判胜负，实际 {:?}",
            room.table().state().result()
        );
        assert!(room.table().state().day() >= 2, "应能进入第 2 夜");
    }

    #[test]
    fn timers_advance_to_voting_and_open_poll() {
        let bot = RecordingBot::default();
        let mut room = Room::with_timings(
            nine_board(),
            CHAT,
            AdminPlayerPolicy::Reject,
            bot.clone(),
            Timings::uniform(60),
        );
        for seat in 1..=9 {
            let reply = room.handle(RoomCmd::JoinLink {
                is_admin: false,
                user: 100 + i64::from(seat),
                seat: Some(seat),
            });
            assert!(matches!(reply, Some(RoomReply::Seated(_))), "seat {seat}");
        }
        room.handle(RoomCmd::Text {
            user: ADMIN,
            is_admin: true,
            text: "/start".to_string(),
        });
        assert_eq!(room.table().state().phase(), Phase::Night);
        assert!(room.deadline().is_some(), "夜晚应当有时限");
        assert!(
            bot.calls()
                .iter()
                .any(|call| matches!(call, Call::Board(_))),
            "开局后应发状态板"
        );

        for _ in 0..12 {
            if room.table().state().phase() == Phase::Voting {
                break;
            }
            room.tick();
        }
        assert_eq!(room.table().state().phase(), Phase::Voting);
        assert!(room.table().poll_open(), "进入投票阶段应自动开票");
        assert!(bot.calls().iter().any(|call| matches!(call, Call::Poll(_))));
        assert!(
            bot.calls()
                .iter()
                .any(|call| matches!(call, Call::Edit(1000, _))),
            "阶段推进应原地编辑状态板"
        );
        let board = room.table().render_board(Some(60));
        for role in ["预言家", "女巫", "守卫", "村民"] {
            assert!(!board.contains(role), "状态板泄漏身份：{role}");
        }
    }

    #[test]
    fn close_stops_loop_and_text_commands_reach_table() {
        let bot = RecordingBot::default();
        let (handle, join) = {
            let board = werewolf_core::by_id("six").expect("six");
            let (tx, rx) = mpsc::channel::<RoomEvent>();
            let handle = RoomHandle::from_sender(tx);
            let join = std::thread::spawn(move || {
                let mut room = Room::new(
                    board,
                    -7,
                    AdminPlayerPolicy::Reject,
                    RecordingBot::default(),
                );
                run_loop(&mut room, &rx);
            });
            (handle, join)
        };
        assert!(handle.send(RoomCmd::Text {
            user: 1,
            is_admin: false,
            text: "/help".to_string()
        }));
        handle.close();
        join.join().expect("房间线程退出");
        // 线程退出后 send 失败。
        assert!(!handle.send(RoomCmd::Close));
        drop(bot);
    }

    #[test]
    fn poll_answers_need_an_open_poll() {
        let bot = RecordingBot::default();
        let mut room = Room::new(
            werewolf_core::by_id("nine").expect("nine"),
            -100,
            AdminPlayerPolicy::Reject,
            bot,
        );
        assert_eq!(
            room.handle(RoomCmd::PollAnswer {
                poll_id: 0,
                user: 1,
                choices: vec![0]
            }),
            Some(RoomReply::VoteRejected)
        );
    }

    #[test]
    fn speaking_window_is_per_speaker_not_whole_phase() {
        // 9 人，发言 60s：说话窗口必须是 60s，而不是 60*存活人数。
        let bot = RecordingBot::default();
        let mut room = Room::with_timings(
            nine_board(),
            CHAT,
            AdminPlayerPolicy::Reject,
            bot,
            Timings::uniform(60),
        );
        for seat in 1..=9 {
            let _ = room.handle(RoomCmd::JoinLink {
                is_admin: false,
                user: 100 + i64::from(seat),
                seat: Some(seat),
            });
        }
        let _ = room.handle(RoomCmd::Text {
            user: ADMIN,
            is_admin: true,
            text: "/start".to_string(),
        });
        for _ in 0..12 {
            if room.table().state().phase() == Phase::Speaking {
                break;
            }
            room.tick();
        }
        assert_eq!(room.table().state().phase(), Phase::Speaking);
        let deadline = room.deadline().expect("发言阶段有时间窗");
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            left <= Duration::from_secs(61),
            "发言窗口应为单人时长（约 60s），实际剩余 {left:?}"
        );
    }

    #[test]
    fn corrupt_snapshot_is_ignored_instead_of_panicking() {
        use werewolf_store::Snapshot;
        let store = werewolf_store::Store::open_in_memory().expect("store");
        let base = Snapshot {
            game_id: "-100".to_string(),
            chat: -100,
            board_id: "nine".to_string(),
            phase: "night".to_string(),
            max_days: 99,
            day: 1,
            actions: "[{\"broken\": true".to_string(),
            users: "{}".to_string(),
            deadline_at: None,
            alive: "[]".to_string(),
            roles: "{}".to_string(),
            votes: "[]".to_string(),
            sheriff: None,
            winner: None,
            ai_seats: "[]".to_string(),
        };
        // 1) 动作用 JSON 截断：不恢复、按新局处理（不能让 Bot 起不来）。
        store.save(&base).expect("save corrupt actions");
        assert!(restore_from_store(&store, -100).is_none());
        // 2) 未知板子 id：同样忽略。
        let mut unknown_board = base.clone();
        unknown_board.board_id = "not_a_board".to_string();
        unknown_board.actions = "[]".to_string();
        store.save(&unknown_board).expect("save unknown board");
        assert!(restore_from_store(&store, -100).is_none());
        // 3) 已结束的局不再恢复。
        let mut finished = base.clone();
        finished.phase = "finished".to_string();
        finished.actions = "[]".to_string();
        store.save(&finished).expect("save finished");
        assert!(restore_from_store(&store, -100).is_none());
        // 3.5) 空报名单 + 残留 join 动作：不恢复（幽灵房间回归）。
        let mut ghost = base.clone();
        ghost.phase = "lobby".to_string();
        ghost.actions = r#"[{"kind":"join","seat":1}]"#.to_string();
        ghost.users = "{}".to_string();
        store.save(&ghost).expect("save ghost lobby");
        assert!(
            restore_from_store(&store, -100).is_none(),
            "0 人报名不漏幽灵"
        );

        // 4) 正常快照仍能恢复（对照组）。
        let mut healthy = base.clone();
        healthy.actions = "[]".to_string();
        healthy.users = "{}".to_string();
        healthy.phase = "lobby".to_string();
        healthy.day = 0;
        store.save(&healthy).expect("save healthy");
        // 空大厅残留按新局处理，这里放一个真实入座动作验证可恢复。
        healthy.actions = r#"[{"kind":"join","seat":1}]"#.to_string();
        healthy.users = r#"{"1":101}"#.to_string();
        store.save(&healthy).expect("save seats");
        let cfg = PersistedGameConfig::from_base(
            werewolf_core::by_id("nine").expect("nine"),
            99,
            Timings::uniform(60),
            AdminPlayerPolicy::Reject,
        );
        store
            .save_game_config(
                &healthy.game_id,
                cfg.schema,
                &serde_json::to_string(&cfg).expect("cfg json"),
            )
            .expect("save config");
        let restored = restore_from_store(&store, -100).expect("正常快照应恢复");
        assert_eq!(restored.users.len(), 1);
        assert_eq!(restored.actions.len(), 1);
    }

    #[test]
    fn timing_commands_extend_pause_and_resume() {
        const ADMIN: i64 = 9001;
        let bot = RecordingBot::default();
        let mut room = Room::with_timings(
            werewolf_core::by_id("nine").expect("nine"),
            -100,
            AdminPlayerPolicy::Reject,
            bot.clone(),
            Timings::uniform(120),
        );
        room.table.set_dm_preflight(false);
        for seat in 1..=9 {
            let _ = room.handle(RoomCmd::JoinLink {
                is_admin: false,
                user: 100 + i64::from(seat),
                seat: Some(seat),
            });
        }
        let _ = room.handle(RoomCmd::Text {
            user: ADMIN,
            is_admin: true,
            text: "/start".to_string(),
        });
        assert_eq!(room.table().state().phase(), Phase::Night);

        let before = room.remaining_secs();
        let _ = room.handle(RoomCmd::Text {
            user: ADMIN,
            is_admin: true,
            text: "/werewolf extend 30".to_string(),
        });
        let after = room.remaining_secs();
        assert!(
            after >= before + 25,
            "extend 应把时限推后：{before}s → {after}s"
        );

        let _ = room.handle(RoomCmd::Text {
            user: ADMIN,
            is_admin: true,
            text: "/pause".to_string(),
        });
        let frozen = room.remaining_secs();
        std::thread::sleep(Duration::from_millis(60));
        assert!(room.tick().is_none(), "暂停期间 tick 不应推进阶段");
        let still = room.remaining_secs();
        assert!(
            frozen.abs_diff(still) <= 1,
            "暂停应冻结倒计时：{frozen}s → {still}s"
        );
        // 状态板要在暂停时明确标注（玩家看板就知道是被主持冻住了，而不是 Bot 卡死）。
        room.show_board();
        let board = format!("{:?}", *bot.calls.lock().expect("bot"));
        assert!(board.contains("计时已暂停"), "暂停时状态板应标注：{board}");

        let _ = room.handle(RoomCmd::Text {
            user: ADMIN,
            is_admin: true,
            text: "/resume".to_string(),
        });
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            room.remaining_secs() <= frozen,
            "恢复后倒计时应继续走：{}s（冻结时 {frozen}s）",
            room.remaining_secs()
        );

        // 非管理员：不改变计时，只提示。
        let left = room.remaining_secs();
        let _ = room.handle(RoomCmd::Text {
            user: 777,
            is_admin: false,
            text: "/pause".to_string(),
        });
        assert!(
            room.remaining_secs() >= left.saturating_sub(1),
            "非管理员不应改变计时"
        );
        assert!(
            bot.calls()
                .iter()
                .any(|c| matches!(c, Call::Text(_, t) if t.contains("只有管理员"))),
            "非管理员应收到权限提示"
        );
    }

    #[test]
    fn history_command_without_rows_says_empty() {
        let store = Arc::new(Store::open_in_memory().expect("store"));
        let bot = RecordingBot::default();
        let mut room = Room::with_timings(
            werewolf_core::board::by_id("six").expect("六人局"),
            CHAT,
            AdminPlayerPolicy::Reject,
            bot.clone(),
            Timings::uniform(600),
        );
        room.attach(Arc::clone(&store));
        room.handle(RoomCmd::Text {
            user: 5000,
            is_admin: true,
            text: "/history".to_string(),
        });
        let calls = bot.calls();
        assert!(
            calls
                .iter()
                .any(|c| matches!(c, Call::Private(_, t) if t.contains("还没有对局记录"))),
            "空库应回无记录：{calls:?}"
        );
    }

    #[test]
    fn reminder_point_wakes_before_deadline_and_pause_suppresses_it() {
        let bot = RecordingBot::default();
        let timings = Timings {
            night_sec: 60,
            voting_sec: 60,
            speech_sec: 60,
            last_words_sec: 60,
            board_ms: 60_000,
            announce_sec: 10,
        };
        let mut room = Room::with_timings(
            werewolf_core::by_id("six").expect("six"),
            CHAT,
            AdminPlayerPolicy::Reject,
            bot.clone(),
            timings,
        );
        for seat in 1..=6 {
            let user = 5000 + i64::from(seat);
            room.table_mut().seat(seat, user).expect("入座");
            room.table_mut().note_dm(user);
        }
        room.table_mut().start(7).expect("开局");
        let deadline = room.deadline().expect("夜段期限");
        let reminder = room.reminder_at().expect("提醒点");
        assert!(reminder < deadline, "提醒点应早于期限");
        assert!(
            room.next_wake() <= reminder + Duration::from_millis(2),
            "休眠必须按提醒点唤醒"
        );
        let count = |bot: &RecordingBot| {
            bot.calls()
                .iter()
                .filter(|c| matches!(c, Call::Text(_, t) if t.contains("还剩")))
                .count()
        };
        room.tick_if_due();
        assert_eq!(count(&bot), 0, "未到提醒点不播报");
        room.toggle_pause();
        assert!(room.reminder_at().is_none(), "暂停冻结倒计时，不应再排提醒");
        room.tick_if_due();
        assert_eq!(count(&bot), 0, "暂停期间不得播报");
        room.toggle_pause();
        let resumed = room.reminder_at().expect("恢复后重新排提醒");
        assert!(
            resumed <= room.deadline().expect("期限") - Duration::from_secs(9),
            "恢复后提醒点仍应在期限前约 announce_sec"
        );
        safe_pause_window_returns(&room);
    }

    fn safe_pause_window_returns<P: BotPort>(room: &Room<P>) {
        // 未到提醒窗口时 announce_countdown 必须无动作（上面的 count=0 已断言），
        // 这里只确认剩余时长仍大于 announce_sec，避免测试受调度抖动影响。
        assert!(room.remaining_secs() > room.timings.announce_sec);
    }

    #[test]
    fn short_window_announces_immediately_once() {
        let bot = RecordingBot::default();
        let timings = Timings {
            night_sec: 3,
            voting_sec: 3,
            speech_sec: 3,
            last_words_sec: 3,
            board_ms: 60_000,
            announce_sec: 10,
        };
        let mut room = Room::with_timings(
            werewolf_core::by_id("six").expect("six"),
            CHAT,
            AdminPlayerPolicy::Reject,
            bot.clone(),
            timings,
        );
        for seat in 1..=6 {
            let user = 5000 + i64::from(seat);
            room.table_mut().seat(seat, user).expect("入座");
            room.table_mut().note_dm(user);
        }
        room.table_mut().start(7).expect("开局");
        let reminder = room.reminder_at().expect("提醒点");
        assert!(
            reminder <= Instant::now() + Duration::from_millis(50),
            "窗口短于 announce_sec 时提醒点应已到"
        );
        room.tick_if_due();
        room.tick_if_due();
        let count = bot
            .calls()
            .iter()
            .filter(|c| matches!(c, Call::Text(_, t) if t.contains("还剩")))
            .count();
        assert_eq!(count, 1, "进入窗口立即提醒且只提醒一次");
    }

    #[test]
    fn plain_timing_words_are_not_intercepted_as_commands() {
        let bot = RecordingBot::default();
        let mut room = Room::with_timings(
            werewolf_core::by_id("six").expect("six"),
            CHAT,
            AdminPlayerPolicy::Reject,
            bot.clone(),
            Timings::uniform(600),
        );
        for seat in 1..=6 {
            let user = 5000 + i64::from(seat);
            room.table_mut().seat(seat, user).expect("入座");
            room.table_mut().note_dm(user);
        }
        room.table_mut().start(7).expect("开局");
        for _ in 0..8 {
            if room.table.state().phase() == Phase::Speaking {
                break;
            }
            room.tick();
        }
        assert_eq!(room.table.state().phase(), Phase::Speaking);
        let speaker = room.table.state().speaker().expect("发言人");
        let speaker_user = 5000 + i64::from(speaker);
        let reply = room.handle(RoomCmd::Text {
            user: speaker_user,
            is_admin: false,
            text: "pause".to_string(),
        });
        assert!(
            matches!(reply, Some(RoomReply::MessageAllowed { .. })),
            "管理员的普通词应作为普通发言处理，不能提前 return：{reply:?}"
        );
        assert!(room.paused.is_none(), "普通词 pause 不得暂停计时");
        assert!(
            room.speech_log.iter().any(|line| line.ends_with("pause")),
            "普通词应进入发言记录"
        );
        let other = 5000 + i64::from(if speaker == 1 { 2 } else { 1 });
        let _ = room.handle(RoomCmd::Text {
            user: other,
            is_admin: false,
            text: "resume".to_string(),
        });
        assert!(
            !bot.calls()
                .iter()
                .any(|c| matches!(c, Call::Text(_, t) if t.contains("只有管理员"))),
            "非管理员普通词不应收到权限提示"
        );
    }

    #[test]
    fn human_hunter_timeout_passes_instead_of_busy_loop() {
        use werewolf_core::{Action, GameState, Role};
        let board = werewolf_core::by_id("twelve_guard").expect("twelve_guard");
        let mut state = GameState::new(board.clone(), 99);
        for seat in 1..=12 {
            state.apply(Action::Join { seat }).expect("join");
        }
        state.apply(Action::Start { seed: 11 }).expect("start");
        let hunter = state
            .players()
            .iter()
            .find(|p| p.role == Role::Hunter)
            .expect("hunter")
            .seat;
        let wolf = state
            .players()
            .iter()
            .find(|p| p.role == Role::Wolf)
            .expect("wolf")
            .seat;
        let mut guard_stage = 0;
        while state.night_stage() != werewolf_core::NightStage::Wolf && guard_stage < 10 {
            state.apply(Action::Advance).expect("advance to wolf stage");
            guard_stage += 1;
        }
        assert_eq!(state.night_stage(), werewolf_core::NightStage::Wolf);
        state
            .apply(Action::WolfKill {
                seat: wolf,
                target: Some(hunter),
            })
            .expect("wolf kill");
        let mut guard = 0;
        while state.pending_hunter().is_none() && guard < 30 {
            state.apply(Action::Advance).expect("advance to hunter");
            guard += 1;
        }
        assert_eq!(
            state.pending_hunter(),
            Some(hunter),
            "夜间刀猎人后应挂起开枪"
        );
        assert_ne!(state.phase(), Phase::LastWords, "夜间猎人不在遗言窗口");
        let actions = state.history().to_vec();
        let users = (1..=12u8)
            .map(|seat| (seat, 8000 + i64::from(seat)))
            .collect();
        let mut room = Room::restored(
            Timings::uniform(600),
            AdminPlayerPolicy::Reject,
            CHAT,
            RecordingBot::default(),
            RestoreData {
                board,
                max_days: 99,
                users,
                actions,
                night_rules: werewolf_core::NightRules::default(),
                pk_tie: werewolf_core::PkTie::default(),
                max_messages: 3,
                side_rules: werewolf_core::SideRules::default(),
                game_id: "hunter-timeout".to_string(),
                vote_mode: werewolf_tg::VoteMode::default(),
                ai_seats: Vec::new(),
                config: None,
                runtime: None,
                voice_snapshots: BTreeMap::new(),
                snapshot_missing_users: BTreeSet::new(),
            },
        );
        room.tick();
        assert_eq!(
            room.table.state().pending_hunter(),
            None,
            "C9：真人猎人到点应默认放弃开枪，不能停在待开枪"
        );
    }

    #[test]
    fn non_text_and_quota_flow_audits_every_third_warning() {
        let bot = RecordingBot::default();
        let mut room = Room::with_timings(
            werewolf_core::by_id("six").expect("six"),
            CHAT,
            AdminPlayerPolicy::Reject,
            bot.clone(),
            Timings::uniform(600),
        );
        for seat in 1..=6 {
            let user = 5000 + i64::from(seat);
            room.table_mut().seat(seat, user).expect("入座");
            room.table_mut().note_dm(user);
        }
        room.table_mut().start(7).expect("开局");
        for _ in 0..8 {
            if room.table.state().phase() == Phase::Speaking {
                break;
            }
            room.tick();
        }
        let speaker = room.table.state().speaker().expect("发言人");
        let user = 5000 + i64::from(speaker);
        let reply = room.handle(RoomCmd::GroupMessage {
            user,
            is_admin: false,
            message_id: 11,
            kind: GroupMessageKind::Text,
            text: Some("我是好人".to_string()),
        });
        assert!(matches!(reply, Some(RoomReply::MessageAllowed { .. })));
        for message_id in 12..=14 {
            let reply = room.handle(RoomCmd::GroupMessage {
                user,
                is_admin: false,
                message_id,
                kind: GroupMessageKind::Sticker,
                text: None,
            });
            assert!(
                matches!(reply, Some(RoomReply::MessageRejected { .. })),
                "非文字不能当文字发言"
            );
        }
        assert!(
            bot.calls().iter().any(|c| matches!(c, Call::Delete(_, 12))),
            "enforce_delete 默认开启时非文字应删除"
        );
        assert_eq!(room.audits().len(), 1, "第 3 次违规记一条审计");
        assert_eq!(room.audits()[0].warnings, 3);
        room.shutdown();
        assert!(
            bot.calls()
                .iter()
                .any(|c| matches!(c, Call::Restrict(_, _, false)))
        );
    }
}
