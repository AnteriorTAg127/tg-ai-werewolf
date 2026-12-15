//! 多局连打压力测试：大厅 → 打一局 → `/start` 再来 → ……
//! 不变量：任何时刻最多 1 人可发言；每局历史/事件各自独立；不 panic。

use std::sync::Arc;

use werewolf_app::RoomCmd;
use werewolf_app::room::{Room, Timings};
use werewolf_core::{Phase, Seat};
use werewolf_store::Store;
use werewolf_tg::{BotPort, ChatId, MessageId, PollId, UserId};

const CHAT: ChatId = -100_777;

#[derive(Clone, Debug, Default)]
struct WatchingBot {
    speakable: std::collections::HashMap<UserId, bool>,
}

impl BotPort for WatchingBot {
    fn send_text(&mut self, _chat: ChatId, _text: &str) -> Option<MessageId> {
        Some(1)
    }
    fn send_private(&mut self, _user: UserId, _text: &str) -> bool {
        true
    }
    fn restrict_text(&mut self, _chat: ChatId, user: UserId, can_speak: bool) -> bool {
        self.speakable.insert(user, can_speak);
        true
    }

    fn delete_message(&mut self, _chat: ChatId, _message_id: MessageId) {}
    fn create_poll(&mut self, _chat: ChatId, _q: &str, _o: &[String]) -> PollId {
        1
    }
    fn stop_poll(&mut self, _chat: ChatId, _poll: PollId) {}
}

fn user_of(seat: Seat) -> UserId {
    7000 + UserId::from(seat)
}

fn drive_once(room: &mut Room<WatchingBot>, bot: &WatchingBot, rng: &mut u64) {
    *rng = rng
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let roll = (*rng >> 33) as usize;
    let seat = (roll % 6 + 1) as Seat;
    let text = match roll % 8 {
        0 => "状态".to_string(),
        1 => "随便聊聊".to_string(),
        2 => format!("/vote {seat}"),
        3 => "/sheriff".to_string(),
        4 => "1".to_string(),
        5 => format!("/werewolf extend {}", 1 + roll % 5),
        6 => "/help".to_string(),
        _ => String::new(),
    };
    let _ = room.handle(RoomCmd::Text {
        user: user_of(seat),
        is_admin: roll % 31 == 0,
        text,
    });
    assert_active_speakable(room, bot);
}

/// Lobby/Finished 允许全员放开（P8 终局恢复群默认）；活动阶段仍必须 ≤1 人可发言。
fn assert_active_speakable(room: &Room<WatchingBot>, bot: &WatchingBot) {
    let p = room.table().state().phase();
    if matches!(p, Phase::Lobby | Phase::Finished) {
        return;
    }
    let speaking = bot.speakable.values().filter(|v| **v).count();
    assert!(speaking <= 1, "活动阶段（{p:?}）可发言人数 = {speaking}");
}

#[test]
fn multiple_rounds_soak() {
    for seed in 0..12u64 {
        let store = Arc::new(Store::open_in_memory().expect("store"));
        let bot = WatchingBot::default();
        let mut room = Room::with_timings(
            werewolf_core::board::by_id("six").expect("six"),
            CHAT,
            werewolf_app::AdminPlayerPolicy::Reject,
            bot.clone(),
            Timings::uniform(600),
        );
        room.attach(Arc::clone(&store));
        for seat in 1..=6 {
            room.table_mut().seat(seat, user_of(seat)).expect("入座");
            room.table_mut().note_dm(user_of(seat));
        }
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xDEAD_BEEF;
        let mut rounds = 0;
        for _ in 0..3 {
            // 开一局（满员后普通玩家也能开）。
            room.handle(RoomCmd::Text {
                user: user_of(1),
                is_admin: true,
                text: "/start".to_string(),
            });
            assert_ne!(
                room.table().state().phase(),
                Phase::Lobby,
                "开局失败 seed={seed}"
            );
            rounds += 1;
            for _ in 0..400 {
                if room.table().state().phase() == Phase::Finished {
                    break;
                }
                drive_once(&mut room, &bot, &mut rng);
            }
            // 到点/推进兜底：确保这一局能结束。
            for _ in 0..200 {
                if room.table().state().phase() == Phase::Finished {
                    break;
                }
                room.tick();
                let _ = room.handle(RoomCmd::Text {
                    user: user_of(1),
                    is_admin: true,
                    text: "/werewolf finish".to_string(),
                });
                assert_active_speakable(&room, &bot);
            }
        }
        let history = store.for_chat(CHAT).expect("历史");
        assert_eq!(history.len(), rounds, "每局一行 seed={seed}");
        for row in &history {
            assert!(!row.game_id.is_empty());
            let events = store.events(&row.game_id).expect("events");
            assert!(
                !events.is_empty(),
                "每局都要有事件：{} seed={seed}",
                row.game_id
            );
        }
        // P8：终局应恢复群默认（全部可发言），不再把玩家永久禁言。
        assert!(
            bot.speakable.values().all(|v| *v),
            "终局应恢复全部玩家的群默认发言权 seed={seed}"
        );
    }
}
