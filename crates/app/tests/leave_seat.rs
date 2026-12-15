//! 离座回归：大厅能走人、**终局之后也能走人**。
//!
//! 事故背景：`/leave` 只看 `Phase::Lobby`，而终局后大厅是空的（`EmptyLobby`），
//! 于是打完一局的人被永久锁在座位上，开新一局也走不掉（用户实测反馈）。

use std::sync::Arc;

use werewolf_ai::MockProvider;
use werewolf_app::room::{AiSetup, Room, Timings};
use werewolf_app::{AdminPlayerPolicy, RoomCmd, RoomReply};
use werewolf_core::Phase;
use werewolf_store::Store;
use werewolf_tg::commands::CommandOutcome;
use werewolf_tg::port::{ChatId, PollId, UserId};

#[derive(Debug, Default)]
struct RecordingBot;

impl werewolf_tg::BotPort for RecordingBot {
    fn send_text(&mut self, _chat: ChatId, _text: &str) -> Option<werewolf_tg::MessageId> {
        Some(1)
    }
    fn send_private(&mut self, _user: UserId, _text: &str) -> bool {
        true
    }
    fn restrict_text(&mut self, _chat: ChatId, _user: UserId, _can_speak: bool) -> bool {
        true
    }

    fn delete_message(&mut self, _chat: ChatId, _message_id: werewolf_tg::MessageId) {}
    fn create_poll(&mut self, _chat: ChatId, _question: &str, _options: &[String]) -> PollId {
        1
    }
    fn stop_poll(&mut self, _chat: ChatId, _poll_id: PollId) {}
}

fn timings() -> Timings {
    Timings {
        night_sec: 0,
        voting_sec: 0,
        speech_sec: 0,
        last_words_sec: 0,
        board_ms: 0,
        announce_sec: 0,
    }
}

fn room(chat: i64) -> Room<RecordingBot> {
    let mut room = Room::with_timings(
        werewolf_core::by_id("nine").expect("nine"),
        chat,
        AdminPlayerPolicy::Reject,
        RecordingBot,
        timings(),
    );
    room.attach(Arc::new(Store::open_in_memory().expect("store")));
    room.enable_ai(AiSetup {
        provider: Box::new(MockProvider::new(std::iter::empty::<&'static str>())),
        fill: false,
        max_fill: 9,
        host_narration: false,
        review: false,
        demo: true,
    });
    room.table_mut().set_dm_preflight(false);
    room
}

fn cmd(user: i64, text: &str) -> RoomCmd {
    RoomCmd::Text {
        user,
        is_admin: true,
        text: text.to_string(),
    }
}

fn outcome(reply: Option<RoomReply>) -> CommandOutcome {
    match reply {
        Some(RoomReply::Command(o)) => o,
        other => panic!("期望命令回执，实际 {other:?}"),
    }
}

#[test]
fn player_can_leave_after_game_finished() {
    let mut room = room(-900);
    // 1 号真人，其余交给演示局 AI 补位。
    assert!(room.table_mut().join_as_player(101, Some(1)).is_ok());
    assert_eq!(room.table().seat_of(101), Some(1));

    let started = outcome(room.handle(cmd(101, "/werewolf demo")));
    assert!(matches!(started, CommandOutcome::Ok(_)), "{started:?}");
    assert_ne!(room.table().state().phase(), Phase::Lobby);

    // 跑完一局（计时器全 0，AI 自己推）。
    let mut iterations = 0;
    while !room.table().state().phase().is_terminal() && iterations < 600 {
        iterations += 1;
        room.tick();
    }
    assert!(
        room.table().state().phase().is_terminal(),
        "应在 600 tick 内结束"
    );
    assert_eq!(room.table().state().phase(), Phase::Finished);

    // 关键断言：终局之后仍然能离座。
    let left = outcome(room.handle(cmd(101, "/leave")));
    assert!(
        matches!(left, CommandOutcome::Ok(_)),
        "终局后必须能离座，实际 {left:?}"
    );
    assert_eq!(room.table().seat_of(101), None, "离座后座位空了");
}

#[test]
fn player_can_leave_in_lobby_and_rejoin() {
    let mut room = room(-901);
    assert!(room.table_mut().join_as_player(202, Some(2)).is_ok());
    let left = outcome(room.handle(cmd(202, "/leave")));
    assert!(matches!(left, CommandOutcome::Ok(_)), "{left:?}");
    assert_eq!(room.table().seat_of(202), None);
    // 走完还能再坐回来（自动分配到最小空位，不要求回到原座位）。
    assert!(room.table_mut().join_as_player(202, None).is_ok());
    assert_eq!(
        room.table().seat_of(202),
        Some(1),
        "2 号空出后自动坐最小空位"
    );
}

#[test]
fn leaving_mid_game_is_refused_with_reason() {
    let mut room = room(-902);
    assert!(room.table_mut().join_as_player(303, Some(3)).is_ok());
    let _ = room.handle(cmd(303, "/werewolf demo"));
    // `/werewolf demo` 会补满 AI；统一 settle 后 AI 的夜间动作/发言可以立刻推进，
    // 首个节拍前阶段可能已经到 Dawn/Speaking/Voting 等任意局中阶段。这里只要求
    // 不在大厅/终局，否则无法验证“局中拒绝离座”。
    let phase = room.table().state().phase();
    assert!(
        !matches!(phase, Phase::Lobby | Phase::Finished),
        "/werewolf demo 后应处于局中，实际 phase={phase:?}"
    );
    let refused = outcome(room.handle(cmd(303, "/leave")));
    assert!(matches!(refused, CommandOutcome::Refused(_)), "{refused:?}");
    assert_eq!(room.table().seat_of(303), Some(3), "局中离座被拒，座位还在");
}

/// 回归：AI 猎人被刀死后不能把整局卡在 Dawn。
///
/// 核心在 `pending_hunter` 存在时拒绝 `Advance`，而 AI 不会自己开枪；
/// 主持层必须在 tick 里代拍这一枪，否则 9 人局里一旦 AI 是猎人且首夜被刀，局就永远停住。
#[test]
fn ai_hunter_does_not_stall_the_game() {
    let mut room = room(-903);
    assert!(room.table_mut().join_as_player(404, Some(1)).is_ok());
    let started = outcome(room.handle(cmd(404, "/werewolf demo")));
    assert!(matches!(started, CommandOutcome::Ok(_)), "{started:?}");
    assert!(room.table().ai_seats().len() >= 8, "演示局应补满 AI");

    let mut iterations = 0;
    let mut stuck_at_dawn = 0;
    while !room.table().state().phase().is_terminal() && iterations < 900 {
        iterations += 1;
        if room.table().state().phase() == Phase::Dawn
            && room.table().state().pending_hunter().is_some()
        {
            stuck_at_dawn += 1;
            assert!(stuck_at_dawn < 5, "AI 猎人待开枪超过 5 拍：局被卡死在 Dawn");
        }
        room.tick();
    }
    assert!(
        room.table().state().phase().is_terminal(),
        "900 tick 内应结束（实际 {:?}）",
        room.table().state().phase()
    );
}
