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

use werewolf_core::{Action, BadgeMode, Board, Phase, Seat, SheriffOrder};
use werewolf_store::{Snapshot, Store};
use werewolf_tg::{
    AdminPlayerPolicy, BotPort, ChatId, Command, CommandOutcome, PollId, PollPlan, Table, UserId,
    commands,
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
}

/// 各阶段的时长（秒）；由 `Config` 派生，测试里可以整体调小。
#[derive(Clone, Copy, Debug)]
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
}

/// 持久化配置：一个共享的 store + 可选的恢复数据。
#[derive(Clone)]
pub struct Persist {
    /// 数据库句柄。
    pub store: Arc<Store>,
    /// 启动时恢复一局（`None` = 新开一局）。
    pub restore: Option<RestoreData>,
}

/// 一场对局。
pub struct Room<P: BotPort> {
    table: Table<P>,
    persist: Option<Persist>,
    /// 已落库的最大事件 seq（避免重复写）。
    events_persisted: u64,
    timings: Timings,
    /// 当前阶段的起点（阶段签名变化时重置）。
    started: Instant,
    /// 本阶段是否已播报倒计时（阶段/发言人变化时复位）。
    /// 已播报倒计时的「阶段键」：同一键只播一次（夜内按夜段细分）。
    countdown_announced: Option<(u32, Phase, werewolf_core::NightStage, Option<Seat>)>,
    /// 当前阶段的手动延长量（`/werewolf extend`，阶段变化时清零）。
    time_offset: Duration,
    /// 暂停时的剩余时长（`/werewolf pause`）；`None` 表示计时正在走。
    paused: Option<Duration>,
    /// 阶段签名：阶段 + 天数，用来判断阶段是否变化。
    /// (阶段, 天数, 当前发言者)；任何一项变化都视为新窗口，重置计时。
    stamp: (Phase, u32, Option<Seat>),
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
    announced_vote: Option<(u32, Phase)>,
    /// 已私聊播报过「第 N 夜开始」的天数（每夜一次，避免刷屏）。
    announced_night: Option<u32>,
    /// 本轮启动是否已做过一次「按真实状态对齐禁言」。
    voice_reconciled: bool,
    /// 本房间是否来自快照恢复（首拍禁言策略不同）。
    restored: bool,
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
        let stamp = (table.state().phase(), table.state().day(), table.speaker());
        Room {
            table,
            persist: None,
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
        let before = self.stamp;
        let reply = self.handle_inner(cmd);
        self.drive_ai();
        self.sync_stamp();
        let changed = self.stamp != before;
        self.maybe_refresh_board(changed);
        self.announce_night_context();
        self.persist();
        reply
    }

    /// 计时器心跳：只有真正到点才推进阶段；未到点时只刷新状态板。
    ///
    /// 修复「限时 120 秒，实际十几秒就过」：房间线程每 15 秒醒来一次刷板，
    /// 旧实现醒来就调用 [`Room::tick`] 无条件推进阶段，导致所有阶段最多存活 15 秒。
    pub fn tick_if_due(&mut self) -> Option<RoomReply> {
        self.reconcile_voice_once();
        let due = self
            .deadline()
            .is_some_and(|deadline| deadline <= Instant::now());
        if !due {
            // 「AI 兜底节拍」：AI 是唯一的自动行动者，一旦某次决策被拒
            // （LLM 超时、阶段竞态），旧实现只等阶段边界再驱动，整局就卡在
            // 「等他行动/发言/投票」上。这里每到心跳都补一次，且与 deadline 无关。
            if self.ai.is_some() && self.drive_ai() > 0 {
                self.sync_stamp();
                self.maybe_refresh_board(true);
            }
            self.refresh_board_if_due();
            return None;
        }
        self.tick()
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
    fn ai_shoot_or_pass(&mut self, hunter: Seat) {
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
        let mut table = Table::restore(
            werewolf_tg::TableRestore {
                board: data.board,
                max_days: data.max_days,
                night_rules: data.night_rules,
                pk_tie: data.pk_tie,
                chat,
                users: data.users,
                max_messages: data.max_messages,
                side_rules: data.side_rules,
                vote_mode: data.vote_mode,
                ai_seats: data.ai_seats.iter().copied().collect(),
            },
            &data.actions,
            port,
        );
        table.set_admin_policy(admin_policy);
        let round_no = table.round_no();
        let stamp = (table.state().phase(), table.state().day(), table.speaker());
        tracing::info!(
            phase = table.state().phase().zh(),
            day = table.state().day(),
            "已从快照恢复对局"
        );
        Room {
            table,
            persist: None,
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
            game_id,
            // 恢复的是“进行中的第 1 局”，不能当成第 0 局——否则第一次 handle
            // 就会误判换局、把 game_id 换掉，历史行被拆成两行。
            round_no,
            announced_speaker: None,
            announced_vote: None,
            announced_night: None,
            voice_reconciled: false,
            restored: true,
        }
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

    /// 主持计时指令：`extend N`（默认 60 秒）/ `pause` / `resume`（仅管理员）。
    fn try_timing_command(&mut self, text: &str, is_admin: bool) -> Option<RoomReply> {
        let trimmed = text.trim();
        let body = trimmed
            .strip_prefix("/werewolf")
            .unwrap_or(trimmed)
            .trim()
            .trim_start_matches('/')
            .to_lowercase();
        let mut parts = body.split_whitespace();
        let word = parts.next()?;
        if !matches!(word, "extend" | "pause" | "resume") {
            return None;
        }
        if !is_admin {
            self.table.say("只有管理员可以调整计时。");
            return Some(RoomReply::Command(CommandOutcome::Ok(
                "需要管理员".to_string(),
            )));
        }
        match word {
            "extend" => {
                // 参数写错必须拒绝：早先 `unwrap_or(60)` 会让 `/extend abc` 静默加 60 秒。
                let arg = parts.next();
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
                let left = self.extend_time(secs);
                self.table
                    .say(&format!("⏱ 已延长 {secs} 秒（本阶段剩余约 {left} 秒）"));
                Some(RoomReply::Command(CommandOutcome::Ok(format!(
                    "延长 {secs} 秒"
                ))))
            }
            "pause" => {
                if self.table.state().phase() == Phase::Lobby
                    || self.table.state().phase() == Phase::Finished
                {
                    return None;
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
            "resume" => {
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
            _ => None,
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
            } => {
                if let Some(reply) = self.try_timing_command(&text, is_admin) {
                    return Some(reply);
                }
                if matches!(commands::parse(&text), Some(Command::History)) {
                    let card = self.history_text(8);
                    self.table.say_private(user, &card);
                    return Some(RoomReply::Command(CommandOutcome::Ok(
                        "📜 已私聊发你最近战绩。".to_string(),
                    )));
                }
                self.fill_ai_before_start(&text);
                let outcome = self.table.run_command(user, is_admin, &text);
                let stamp_now = (
                    self.table.state().phase(),
                    self.table.state().day(),
                    self.table.speaker(),
                );
                if stamp_now != self.stamp {
                    self.progress_hooks();
                }
                if matches!(outcome, CommandOutcome::Ignore) {
                    if let Some(speaker) = self.table.speaker() {
                        self.speech_log
                            .push(format!("{speaker} 号：{}", text.trim()));
                    }
                }
                Some(RoomReply::Command(outcome))
            }
            RoomCmd::PollAnswer { user, choices } => {
                Some(if self.table.record_poll_answer(user, &choices) {
                    RoomReply::VoteAccepted
                } else {
                    RoomReply::VoteRejected
                })
            }
            RoomCmd::CallbackVote { user, target } => {
                Some(if self.table.record_button_vote(user, target) {
                    RoomReply::VoteAccepted
                } else {
                    RoomReply::VoteRejected
                })
            }
            RoomCmd::PrivateText { user, text } => {
                // 只处理“本局玩家”的私聊指令；非玩家不回应，避免多群房间串台。
                self.table.seat_of(user)?;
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
                let stamp_now = (
                    self.table.state().phase(),
                    self.table.state().day(),
                    self.table.speaker(),
                );
                if stamp_now != self.stamp {
                    self.progress_hooks();
                }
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
            RoomCmd::JoinLink { user, seat } => Some(match self.table.join_as_player(user, seat) {
                Ok(seat) => {
                    self.table.note_dm(user);
                    self.table.say_private(
                        user,
                        &format!(
                            "已入座 {seat} 号。\n\
                                 开局：私聊我发 /start（空位会自动由 AI 补齐，不用等满人）。\n\
                                 群里会被禁言，轮到你发言时才解禁；身份看 /my，规则看 /rules。"
                        ),
                    );
                    RoomReply::Seated(seat)
                }
                Err(reason) => {
                    self.table.say_private(user, &reason);
                    RoomReply::SeatRefused(reason)
                }
            }),
            RoomCmd::MemberLeft { user } => self.table.member_left(user).map(|seat| {
                RoomReply::Command(CommandOutcome::Ok(format!("{seat} 号已按退群（弃权）处理")))
            }),
            RoomCmd::Close => None,
        }
    }

    /// 停机收尾：解除全部玩家禁言并落最后一版快照（Ctrl-C/Close/断连时调用）。
    pub fn shutdown(&mut self) {
        let released = self.table.unlock_all();
        tracing::info!(released, "停机：已解除全部玩家禁言");
        self.persist();
    }

    /// 阶段签名变化时重置计时起点。
    fn sync_stamp(&mut self) {
        let stamp = (
            self.table.state().phase(),
            self.table.state().day(),
            self.table.speaker(),
        );
        // 换局（/start 成功开新一局）：换 game_id、清上一局的复盘/播报/发言簿。
        if self.table.round_no() != self.round_no {
            self.round_no = self.table.round_no();
            self.game_id = new_game_id(self.table.chat_id());
            self.events_persisted = 0;
            self.reviewed = false;
            self.narrated.clear();
            self.speech_log.clear();
            self.last_board = None;
        }
        if stamp != self.stamp {
            self.stamp = stamp;
            self.started = Instant::now();
            self.countdown_announced = None;
            self.time_offset = Duration::ZERO;
            self.paused = None;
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
        match self.table.state().phase() {
            Phase::Night => Some(self.timings.night_sec),
            Phase::Dawn => Some(self.timings.speech_sec),
            Phase::LastWords => Some(self.timings.last_words_sec),
            // 发言计时按“当前发言者”单独计时：换人即换窗口（见 `sync_stamp`）。
            Phase::Speaking => Some(self.timings.speech_sec),
            Phase::PkSpeaking => Some(self.timings.speech_sec),
            Phase::Voting | Phase::PkVoting | Phase::SheriffVoting => Some(self.timings.voting_sec),
            Phase::SheriffRun | Phase::SheriffSpeech => Some(self.timings.speech_sec),
            Phase::Badge => Some(self.timings.last_words_sec),
            Phase::Lobby | Phase::Finished => None,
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
                self.ai_shoot_or_pass(hunter);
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
                self.progress_hooks();
                self.announce_night_context();
                Some(RoomReply::TimedOut(phase.zh().to_string()))
            }
            Err(err) => {
                tracing::warn!(phase = phase.zh(), error = err.zh(), "计时器推进失败");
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
        let key = (state.day(), phase);
        if self.announced_vote == Some(key) {
            return;
        }
        self.announced_vote = Some(key);
        let day = state.day();
        let voting = matches!(phase, Phase::Voting | Phase::PkVoting);
        // 三种投票阶段都用投票窗口时长（Room 的 deadline() 同源）。
        let secs = self.timings.voting_sec;
        let targets: Vec<Seat> = state
            .alive_seats()
            .into_iter()
            .filter(|s| !self.table.is_ai(*s))
            .collect();
        for seat in targets {
            let Some(user) = self.table.users().get(&seat).copied() else {
                continue;
            };
            let text = if voting {
                format!(
                    "🗳 投票开始（第 {day} 天）：在群里点选项，或私聊 /vote 座位；限时 {secs} 秒。"
                )
            } else {
                format!("🎖 上警投票开始：在群里点选项，或私聊 /vote 座位；限时 {secs} 秒。")
            };
            self.table.say_private(user, &text);
        }
    }

    /// 倒计时播报：剩余 ≤ `announce_sec` 时群里提醒一次（不改变任何时长）。
    fn announce_countdown(&mut self) {
        if self.timings.announce_sec == 0 {
            return;
        }
        let key = (
            self.table.state().day(),
            self.table.state().phase(),
            self.table.state().night_stage(),
            self.table.state().speaker(),
        );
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
    fn progress_hooks(&mut self) {
        self.announce_speaker();
        self.announce_vote();
        self.auto_open_poll();
        self.drive_ai();
        self.narrate();
        self.review_if_finished();
        self.sync_stamp();
        self.maybe_refresh_board(true);
        self.persist();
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

    /// 让 AI 走一步；返回实际动作数。
    fn drive_ai(&mut self) -> usize {
        let Some(ai) = self.ai.as_mut() else {
            return 0;
        };
        let store = self.persist.as_ref().map(|p| p.store.clone());
        let game_id = self.game_id.clone();
        let acted = ai.drive(
            &mut self.table,
            store.as_deref(),
            &game_id,
            &self.speech_log,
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
        if let Some((_id, plan)) = self.table.open_poll() {
            self.table.say(plan.question());
        }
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
    tx: Sender<RoomCmd>,
}

impl RoomHandle {
    /// 投递一条消息；房间线程已退出时返回 `false`。
    #[must_use]
    pub fn send(&self, cmd: RoomCmd) -> bool {
        self.tx.send(cmd).is_ok()
    }

    /// 面板操作台：以管理员身份执行一行命令（忽略失败）。
    pub fn admin(&self, text: impl Into<String>) -> bool {
        self.tx.send(RoomCmd::Admin { text: text.into() }).is_ok()
    }

    /// 投递 [`RoomCmd::Close`]（忽略失败）。
    pub fn close(&self) {
        let _ = self.tx.send(RoomCmd::Close);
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
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name(format!("room-{chat}"))
        .spawn(move || {
            let restore = persist.as_ref().and_then(|p| p.restore.clone());
            let mut room = match restore {
                Some(data) => Room::restored(timings, admin_policy, chat, port, data),
                None => Room::with_timings(board, chat, admin_policy, port, timings),
            };
            room.persist = persist;
            if let Some(ai) = setup.ai {
                room.enable_ai(ai);
            }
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
            // 大厅保持安静：机器人不主动在群里发状态板/提示。
            // 状态板在真正开局后才出现（用户 2026-12-12 反馈：不要一直刷群）。
            run_loop(&mut room, &rx);
        })
        .expect("无法创建房间线程");
    (RoomHandle { tx }, handle)
}

/// 最长空转时间（没有计时器的阶段，一觉睡到有消息或关闭）。
const IDLE_WAIT: Duration = Duration::from_secs(86_400);
/// 空闲刷新节拍：15s 醒来一次，仅当状态板文本变化时才编辑。
const BOARD_TICK: Duration = Duration::from_secs(15);

fn run_loop<P: BotPort>(room: &mut Room<P>, rx: &Receiver<RoomCmd>) {
    loop {
        let wait = room
            .deadline()
            .map_or(IDLE_WAIT, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            })
            .min(BOARD_TICK);
        match rx.recv_timeout(wait) {
            Ok(cmd) => {
                if room.handle(cmd).is_none() {
                    break;
                }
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
    let board = werewolf_core::by_id(&snapshot.board_id)?;
    let actions: Vec<Action> = serde_json::from_str(&snapshot.actions).ok()?;
    let users: BTreeMap<Seat, UserId> = serde_json::from_str(&snapshot.users).ok()?;
    // 老快照没有 `ai_seats` 字段：解析失败按「没有 AI」处理，不阻断恢复。
    let ai_seats: Vec<Seat> = serde_json::from_str(&snapshot.ai_seats).unwrap_or_default();
    // 报名阶段没有任何玩家：无论 actions 里剩多少 join，都不恢复——
    // 否则会恢复出一个 0 人「幽灵房间」（曾因残留 join 动作污染过线上库）。
    if snapshot.phase == "lobby" && users.is_empty() {
        return None;
    }
    Some(RestoreData {
        board,
        max_days: snapshot.max_days,
        users,
        actions,
        night_rules: werewolf_core::NightRules::default(),
        pk_tie: werewolf_core::PkTie::default(),
        max_messages: werewolf_core::voice::DEFAULT_MAX_MESSAGES,
        side_rules: werewolf_core::SideRules::default(),
        vote_mode: werewolf_tg::VoteMode::default(),
        game_id: snapshot.game_id,
        ai_seats,
    })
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
        // 未入座：不处理（返回 None），避免多群房间串台。
        assert!(
            room.handle(RoomCmd::PrivateText {
                user: 777,
                text: "/my".to_string(),
            })
            .is_none()
        );
        assert_eq!(
            room.handle(RoomCmd::JoinLink {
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
                user: 501,
                seat: Some(3)
            }),
            Some(RoomReply::Seated(3))
        );
        assert_eq!(room.table().seat_of(501), Some(3));
        // 重复入座被拒。
        assert!(matches!(
            room.handle(RoomCmd::JoinLink {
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
                    user,
                    seat: Some(seat)
                }),
                Some(RoomReply::Seated(seat))
            );
        }
        assert!(room.table_mut().start(7).is_ok());
        assert!(matches!(
            room.handle(RoomCmd::JoinLink {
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
        // 狼人落刀 → 进入女巫·解药段，女巫收到「刀口 + /save」提示。
        room.handle(RoomCmd::PrivateText {
            user: 5000 + i64::from(wolf),
            text: format!("/kill {target}"),
        });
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
            let (tx, rx) = mpsc::channel();
            let handle = RoomHandle { tx };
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
}
