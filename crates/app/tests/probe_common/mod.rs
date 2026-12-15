//! 行为验证探针的公共脚手架（`probe_*.rs` 共用）。
//!
//! 目标：用「真实用户操作序列」驱动 `Room`，而不是直接摸引擎内部状态。
//! 所有断言都表达**正确的产品行为**，不为通过而弱化。

#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use werewolf_ai::MockProvider;
use werewolf_app::room::{AiSetup, Room, Timings};
use werewolf_app::{AdminPlayerPolicy, RoomCmd, RoomReply};
use werewolf_core::{Board, Phase};
use werewolf_store::Store;
use werewolf_tg::CommandOutcome;
use werewolf_tg::port::{BotPort, ChatId, MessageId, PollId, UserId};

/// 记录所有出站调用的假 Bot（含群消息、私聊、禁言、撤回、投票）。
#[derive(Clone, Default)]
pub struct RecordingBot {
    pub texts: Arc<Mutex<Vec<String>>>,
    pub privates: Arc<Mutex<Vec<(UserId, String)>>>,
    pub restricts: Arc<Mutex<Vec<(UserId, bool)>>>,
    pub deletes: Arc<Mutex<Vec<MessageId>>>,
    pub polls: Arc<Mutex<Vec<String>>>,
    pub next_id: Arc<Mutex<i64>>,
}

impl RecordingBot {
    fn bump(&self) -> i64 {
        let mut id = self.next_id.lock().expect("lock");
        *id += 1;
        *id
    }

    pub fn texts(&self) -> Vec<String> {
        self.texts.lock().expect("lock").clone()
    }

    pub fn privates(&self) -> Vec<(UserId, String)> {
        self.privates.lock().expect("lock").clone()
    }

    /// 发给某人的私聊文本。
    pub fn private_to(&self, user: UserId) -> Vec<String> {
        self.privates()
            .into_iter()
            .filter(|(u, _)| *u == user)
            .map(|(_, t)| t)
            .collect()
    }

    /// 群里最近一条公开消息。
    pub fn last_text(&self) -> Option<String> {
        self.texts().last().cloned()
    }

    pub fn texts_containing(&self, needle: &str) -> Vec<String> {
        self.texts()
            .into_iter()
            .filter(|t| t.contains(needle))
            .collect()
    }

    pub fn privates_containing(&self, needle: &str) -> Vec<(UserId, String)> {
        self.privates()
            .into_iter()
            .filter(|(_, t)| t.contains(needle))
            .collect()
    }
}

impl BotPort for RecordingBot {
    fn send_text(&mut self, _chat: ChatId, text: &str) -> Option<MessageId> {
        self.texts.lock().expect("lock").push(text.to_string());
        Some(self.bump())
    }
    fn send_private(&mut self, user: UserId, text: &str) -> bool {
        self.privates
            .lock()
            .expect("lock")
            .push((user, text.to_string()));
        true
    }
    fn restrict_text(&mut self, _chat: ChatId, user: UserId, can_speak: bool) -> bool {
        self.restricts.lock().expect("lock").push((user, can_speak));
        true
    }

    fn delete_message(&mut self, _chat: ChatId, message_id: MessageId) {
        self.deletes.lock().expect("lock").push(message_id);
    }
    fn create_poll(&mut self, _chat: ChatId, question: &str, _options: &[String]) -> PollId {
        self.polls.lock().expect("lock").push(question.to_string());
        self.bump()
    }
    fn stop_poll(&mut self, _chat: ChatId, _poll_id: PollId) {}
    fn message_confirmed(&self, message_id: Option<MessageId>) -> bool {
        // 明确实现：判言/发言窗口的「我真的发出去了吗」检查在测试里必须走真分支
        // （默认实现也是这个语义，显式写出来避免 trait 默认值悄悄变化）。
        message_id.is_some()
    }
}

/// 全 0 计时：每个阶段窗口立刻过期，`tick_if_due` 一步一推进。
pub fn fast_timings() -> Timings {
    Timings {
        night_sec: 0,
        voting_sec: 0,
        speech_sec: 0,
        last_words_sec: 0,
        board_ms: 0,
        announce_sec: 0,
    }
}

/// 长窗口计时：阶段不会自己过期，方便观察「暂停/延长」而不被心跳推进干扰。
pub fn slow_timings() -> Timings {
    Timings {
        night_sec: 3600,
        voting_sec: 3600,
        speech_sec: 3600,
        last_words_sec: 3600,
        board_ms: 0,
        announce_sec: 0,
    }
}

pub fn board(id: &str) -> Board {
    werewolf_core::by_id(id).unwrap_or_else(|| panic!("内置板子 {id} 应存在"))
}

/// 搭一个可 tick 的局：`fill` = AI 补位开关，`demo` = 允许 `/werewolf demo`。
pub fn room_with(
    board_id: &str,
    chat: ChatId,
    timings: Timings,
    store: Option<Arc<Store>>,
    fill: bool,
    max_fill: usize,
    demo: bool,
) -> (Room<RecordingBot>, RecordingBot) {
    let bot = RecordingBot::default();
    let mut room = Room::with_timings(
        board(board_id),
        chat,
        AdminPlayerPolicy::Reject,
        bot.clone(),
        timings,
    );
    if let Some(store) = store {
        room.attach(store);
    }
    room.enable_ai(AiSetup {
        provider: Box::new(MockProvider::new(std::iter::empty::<&'static str>())),
        fill,
        max_fill: u8::try_from(max_fill.min(usize::from(u8::MAX))).unwrap_or(u8::MAX),
        host_narration: false,
        review: false,
        demo,
    });
    // 生产路径会做「开局前私聊预检」，测试里统一显式关掉，避免每个用例都 note_dm。
    room.table_mut().set_dm_preflight(false);
    (room, bot)
}

/// 6 个真人入座、关闭 AI 补位的房间：Night 停在真实计时窗口，不会被 AI 自动推进。
pub fn human_room(
    board_id: &str,
    chat: ChatId,
    timings: Timings,
) -> (Room<RecordingBot>, RecordingBot) {
    let (mut room, bot) = room_with(board_id, chat, timings, None, false, 0, false);
    let seats = board(board_id).seats();
    for seat in 1..=seats {
        let user = 7000 + i64::from(seat);
        let reply = room.handle(RoomCmd::JoinLink {
            user,
            seat: Some(seat),
            is_admin: false,
        });
        assert!(reply.is_some(), "入座 {seat} 应有回执");
        room.table_mut().note_dm(user);
    }
    (room, bot)
}

/// 常用组合：6 人板 + 内存库 + AI 补位（不启用演示局）。
pub fn six_room(chat: ChatId) -> (Room<RecordingBot>, RecordingBot, Arc<Store>) {
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let (room, bot) = room_with(
        "six",
        chat,
        fast_timings(),
        Some(Arc::clone(&store)),
        true,
        6,
        false,
    );
    (room, bot, store)
}

pub fn text(user: UserId, is_admin: bool, t: &str) -> RoomCmd {
    RoomCmd::Text {
        user,
        is_admin,
        text: t.to_string(),
    }
}

/// 玩家发命令（非管理员）。
pub fn say(user: UserId, t: &str) -> RoomCmd {
    text(user, false, t)
}

/// 管理员发命令。
pub fn admin(t: &str) -> RoomCmd {
    RoomCmd::Admin {
        text: t.to_string(),
    }
}

/// 面板命令（等价于 `user: 0, is_admin: true` 的群里发言）。
pub fn outcome(reply: Option<RoomReply>) -> CommandOutcome {
    match reply {
        Some(RoomReply::Command(o)) => o,
        other => panic!("期望 CommandOutcome，实际 {other:?}"),
    }
}

pub fn ok_text(reply: Option<RoomReply>) -> String {
    match outcome(reply) {
        CommandOutcome::Ok(t) => t,
        other => panic!("期望 Ok，实际 {other:?}"),
    }
}

pub fn refused_text(reply: Option<RoomReply>) -> String {
    match outcome(reply) {
        CommandOutcome::Refused(t) => t,
        other => panic!("期望 Refused，实际 {other:?}"),
    }
}

/// 断言一轮 tick 循环把局推进到结束；返回 tick 次数。
///
/// 投票阶段会等 1.05s 让 1 秒窗口真正过期（`Instant` 精度）。
pub fn run_until_finished(room: &mut Room<RecordingBot>, max_ticks: usize) -> usize {
    let mut ticks = 0;
    while !room.table().state().phase().is_terminal() && ticks < max_ticks {
        ticks += 1;
        if room.table().poll_open() {
            std::thread::sleep(Duration::from_millis(1_050));
        }
        room.tick_if_due();
        if room.deadline().is_some_and(|d| d > Instant::now()) {
            // 窗口还没到点（慢计时场景）：直接判定为卡住，交给断言报错。
            break;
        }
    }
    ticks
}

/// 只 tick `n` 次（每步等窗口过期），用来看中间状态。
pub fn ticks(room: &mut Room<RecordingBot>, n: usize) {
    for _ in 0..n {
        if room.table().poll_open() {
            std::thread::sleep(Duration::from_millis(1_050));
        }
        if room.deadline().is_none() {
            room.tick();
            continue;
        }
        std::thread::sleep(Duration::from_millis(1_050));
        room.tick_if_due();
    }
}

pub fn phase(room: &Room<RecordingBot>) -> Phase {
    room.table().state().phase()
}

/// 让 AI 补位并开局（管理员视角，等价线上 `/start`）。
pub fn start_with_ai(room: &mut Room<RecordingBot>) -> String {
    let reply = room.handle(admin("/start"));
    ok_text(reply)
}

/// 以 `user` 身份入座 `seat`，返回回执文本。
pub fn join(room: &mut Room<RecordingBot>, user: UserId, seat: Option<u8>) -> Option<RoomReply> {
    match seat {
        Some(s) => room.handle(say(user, &format!("/join {s}"))),
        None => room.handle(say(user, "/join")),
    }
}

// ---------------------------------------------------------------------------
// 时钟探针：Room 目前没有可注入的 Clock，只能靠真实时间 + 长窗口观察行为。
// 这里用 `deadline()` / `remaining_secs()` 的读数来推断「暂停是否冻结了计时」。
// ---------------------------------------------------------------------------

/// 像线上一样的窗口：夜间/投票 2 秒（够长到能暂停，够短到测试能等）。
pub fn human_timings() -> Timings {
    Timings {
        night_sec: 2,
        voting_sec: 2,
        speech_sec: 2,
        last_words_sec: 2,
        board_ms: 0,
        announce_sec: 0,
    }
}

/// 极慢窗口：暂停/延长的差值肉眼可见但不依赖亚秒精度。
pub fn huge_timings() -> Timings {
    Timings {
        night_sec: 600,
        voting_sec: 600,
        speech_sec: 600,
        last_words_sec: 600,
        board_ms: 0,
        announce_sec: 0,
    }
}

pub fn sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// 明确用 `tick()`（跳过 deadline 判定）推一步：用来区分
/// 「阶段机不动」与「心跳判定没到点」这两类完全不同的故障。
pub fn tick_now(room: &mut Room<RecordingBot>) -> Option<werewolf_app::RoomReply> {
    room.tick()
}

/// 只跑「计时器到点 → 自动推进」这一条链路，**不施加任何命令**。
///
/// 线上房间线程就是这么跑的（`tick_if_due` 每 15 秒醒一次），
/// 所以它能区分「命令链路把状态改坏的」与「定时推进自己坏掉的」。
pub fn run_ticks_only(room: &mut Room<RecordingBot>, max_ticks: usize) -> usize {
    let mut ticks = 0;
    while !room.table().state().phase().is_terminal() && ticks < max_ticks {
        ticks += 1;
        if room.table().poll_open() {
            sleep_ms(1_050);
        }
        room.tick_if_due();
    }
    ticks
}

/// 把局推进到指定阶段，最多 `max_ticks` 次。
///
/// **只走心跳**（等窗口真的到点再 `tick_if_due`），不插任何命令——
/// 这与线上房间线程的行为一致；「窗口为 0」的快计时也会被正确处理。
pub fn advance_until(room: &mut Room<RecordingBot>, want: &[Phase], max_ticks: usize) -> bool {
    let mut n = 0;
    while !want.contains(&room.table().state().phase()) && n < max_ticks {
        if room.table().state().phase().is_terminal() {
            return false;
        }
        n += 1;
        let wait = room
            .deadline()
            .map(|d| d.saturating_duration_since(Instant::now()))
            .unwrap_or_default();
        if room.table().poll_open() {
            // 投票窗口按整秒计时，必须真的等过期。
            std::thread::sleep(Duration::from_millis(1_050));
        } else if wait > Duration::ZERO {
            std::thread::sleep(wait + Duration::from_millis(50));
        }
        room.tick_if_due();
    }
    want.contains(&room.table().state().phase())
}

/// 直接推进到「进行中」的夜晚（跳过 Sheriff* / Speaking 等前置阶段）。
pub fn advance_to_night(room: &mut Room<RecordingBot>, max_ticks: usize) -> bool {
    advance_until(room, &[Phase::Night], max_ticks)
}

/// 座位 → 用户（测试里统一用 `100 + seat` 注册）。
pub fn seat_user(room: &Room<RecordingBot>, seat: u8) -> UserId {
    room.table()
        .users()
        .iter()
        .find(|(s, _)| **s == seat)
        .map(|(_, user)| *user)
        .unwrap_or_else(|| 100 + i64::from(seat))
}

/// 填满 6 座真人（用户 = 100 + seat）。
pub fn fill_six_humans(room: &mut Room<RecordingBot>) {
    for seat in 1..=6_u8 {
        join(room, 100 + i64::from(seat), Some(seat));
    }
}
