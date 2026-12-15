//! 真人入座 + AI 补位的混合局（明天联调的主路径）：
//! 两个真人占 1/2 号，`/start` 触发 AI 补满 6 座，整局跑到结束；
//! 断言：AI 座椅 4 个、人类座位只被 human 自己操作、禁言只针对真人、
//! 终局后真人全部解禁。

use std::sync::{Arc, Mutex};

use werewolf_ai::MockProvider;
use werewolf_app::RoomCmd;
use werewolf_app::room::{AiSetup, Room, Timings};
use werewolf_core::Phase;
use werewolf_store::Store;
use werewolf_tg::port::{BotPort, ChatId, MessageId, PollId, UserId};

#[derive(Clone, Default)]
struct RecordingBot {
    restricts: Arc<Mutex<Vec<(UserId, bool)>>>,
}

impl BotPort for RecordingBot {
    fn send_text(&mut self, _chat: ChatId, _text: &str) -> Option<MessageId> {
        Some(1)
    }
    fn send_private(&mut self, _user: UserId, _text: &str) -> bool {
        true
    }
    fn restrict_text(&mut self, _chat: ChatId, user: UserId, can_speak: bool) -> bool {
        self.restricts.lock().expect("lock").push((user, can_speak));
        true
    }

    fn delete_message(&mut self, _chat: ChatId, _message_id: MessageId) {}
    fn create_poll(&mut self, _chat: ChatId, _question: &str, _options: &[String]) -> PollId {
        1
    }
    fn stop_poll(&mut self, _chat: ChatId, _poll_id: PollId) {}
}

#[test]
fn two_humans_plus_ai_fill_finish_and_humans_stay_muted() {
    let bot = RecordingBot::default();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let mut room = Room::with_timings(
        werewolf_core::by_id("six").expect("六人板"),
        -300,
        werewolf_app::AdminPlayerPolicy::Reject,
        bot.clone(),
        Timings {
            night_sec: 0,
            voting_sec: 1,
            speech_sec: 0,
            last_words_sec: 0,
            board_ms: 0,
            announce_sec: 0,
        },
    );
    room.attach(Arc::clone(&store));
    room.enable_ai(AiSetup {
        provider: Box::new(MockProvider::new(std::iter::empty::<&'static str>())),
        fill: true,
        max_fill: 6,
        host_narration: false,
        review: false,
        demo: false,
    });

    let h1 = 101_i64;
    let h2 = 102_i64;
    let _ = room.handle(RoomCmd::Text {
        user: h1,
        is_admin: false,
        text: "/join 1".to_string(),
    });
    let _ = room.handle(RoomCmd::Text {
        user: h2,
        is_admin: false,
        text: "/join 2".to_string(),
    });
    assert_eq!(room.table().users().len(), 2);
    // 生产路径要求“开局前私聊预检”，测试里显式标记两人私聊可达。
    room.table_mut().note_dm(h1);
    room.table_mut().note_dm(h2);

    // 非管理员点 /start：AI 补满 → 满员规则放行。
    let reply = room.handle(RoomCmd::Text {
        user: h1,
        is_admin: false,
        text: "/start".to_string(),
    });
    eprintln!("start reply = {reply:?}");
    assert!(reply.is_some(), "开局应有回执");
    assert_eq!(room.table().ai_seats().len(), 4, "四个空座由 AI 补齐");
    assert_eq!(room.table().users().len(), 2, "AI 座位不归属真实用户");
    assert!(!matches!(room.table().state().phase(), Phase::Lobby));

    // 跑到结束（规则回退 AI 保证每步都能给决策）。
    let mut iterations = 0;
    while !room.table().state().phase().is_terminal() && iterations < 400 {
        iterations += 1;
        if matches!(room.table().state().phase(), Phase::Voting) && room.table().poll_open() {
            std::thread::sleep(std::time::Duration::from_millis(1_050));
        }
        room.tick();
    }
    assert!(
        room.table().state().phase().is_terminal(),
        "混合局应能跑完，当前 {:?}",
        room.table().state().phase()
    );
    assert!(room.table().state().result().is_some(), "有胜负结果");

    let restricts = bot.restricts.lock().expect("lock").clone();
    assert!(
        restricts.iter().all(|(u, _)| *u == h1 || *u == h2),
        "只应对真人调用禁言，实际：{restricts:?}"
    );
    for human in [h1, h2] {
        let last = restricts
            .iter()
            .rev()
            .find(|(u, _)| *u == human)
            .map(|(_, can)| *can);
        assert_eq!(
            last,
            Some(false),
            "「默认禁言」下终局不应放开 {human}，实际：{restricts:?}"
        );
    }
}
