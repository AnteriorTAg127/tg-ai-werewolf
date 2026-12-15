//! 牌表层随机驱动（不是核心状态机 fuzz）：把「人类乱按」模拟出来——
//! 乱入座、乱发命令、乱退水、乱开枪、乱投票，验证：
//! 1) 命令层不 panic；2) 快照相位始终合法；3) 任何时刻最多一个人可发言。
//!
//! 固定种子（xorshift），失败可复现；600 个种子约 1.5 秒跑完，进常规测试集。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use werewolf_app::AdminPlayerPolicy;
use werewolf_app::RoomCmd;
use werewolf_app::room::{Room, Timings};
use werewolf_tg::port::{ChatId, PollId, UserId};

#[derive(Debug, Default)]
struct Shared {
    texts: Vec<String>,
    /// 每个用户的当前发言权限；禁言矩阵的核心不变量就看它。
    speakable: HashMap<UserId, bool>,
}

#[derive(Clone, Default)]
struct WatchingBot(Arc<Mutex<Shared>>);

impl werewolf_tg::BotPort for WatchingBot {
    fn send_text(&mut self, _chat: ChatId, text: &str) -> Option<werewolf_tg::MessageId> {
        let mut shared = self.0.lock().expect("bot");
        shared.texts.push(text.to_string());
        Some(shared.texts.len() as werewolf_tg::MessageId)
    }
    fn send_private(&mut self, _user: UserId, _text: &str) -> bool {
        true
    }
    fn restrict_text(&mut self, _chat: ChatId, user: UserId, can_speak: bool) -> bool {
        let mut shared = self.0.lock().expect("bot");
        shared.speakable.insert(user, can_speak);
        true
    }

    fn delete_message(&mut self, _chat: ChatId, _message_id: werewolf_tg::MessageId) {}
    fn create_poll(&mut self, _chat: ChatId, _question: &str, _options: &[String]) -> PollId {
        1
    }
    fn stop_poll(&mut self, _chat: ChatId, _poll_id: PollId) {}
}

/// 确定性伪随机（xorshift），避免引入 rand 依赖。
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

const COMMANDS: &[&str] = &[
    "1",
    "2",
    "5",
    "9",
    "12",
    "/start",
    "/pass",
    "/vote 3",
    "/vote 9",
    "/vote 12",
    "/kill 2",
    "/save",
    "/check 4",
    "/poison 3",
    "/guard 5",
    "/explode",
    "/sheriff 1",
    "/sheriff 0",
    "/badge 2",
    "/badge 0",
    "/shoot 3",
    "/werewolf status",
    "/unlock-all",
    "/help",
    "/my",
    "/j",
    "/leave",
    "/kick 3",
    "/demo",
    "/werewolf extend 30",
    "/pause",
    "/resume",
    "随便说点什么",
    "8",
];

fn board_for(rng: &mut Rng) -> werewolf_core::Board {
    let ids = ["six", "nine", "twelve", "twelve_guard"];
    werewolf_core::by_id(ids[rng.below(ids.len() as u64) as usize]).expect("内置板子")
}

/// Lobby/Finished 允许全员放开；活动阶段仍必须 ≤1 人可发言。
fn assert_active_speakable(room: &Room<WatchingBot>, bot: &WatchingBot) {
    let phase = room.table().state().phase();
    if matches!(
        phase,
        werewolf_core::Phase::Lobby | werewolf_core::Phase::Finished
    ) {
        return;
    }
    let shared = bot.0.lock().expect("bot");
    let now = shared.speakable.values().filter(|v| **v).count();
    assert!(
        now <= 1,
        "活动阶段（{phase:?}）禁言矩阵被破坏：{now} 人可发言"
    );
}

#[test]
fn random_humans_never_panic_table() {
    for seed in 1..=600u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let board = board_for(&mut rng);
        let bot = WatchingBot::default();
        let mut room = Room::with_timings(
            board,
            -1000 - seed as i64,
            if rng.below(2) == 0 {
                AdminPlayerPolicy::Reject
            } else {
                AdminPlayerPolicy::Allow
            },
            bot.clone(),
            Timings {
                night_sec: 1,
                voting_sec: 1,
                speech_sec: 1,
                last_words_sec: 1,
                board_ms: 0,
                announce_sec: 0,
            },
        );
        for _ in 0..24 {
            let user = 100 + rng.below(14) as i64;
            if rng.below(4) == 0 {
                let _ = room.handle(RoomCmd::JoinLink {
                    user,
                    seat: Some(1 + rng.below(12) as u8),
                    is_admin: false,
                });
                assert_active_speakable(&room, &bot);
            } else {
                let text = COMMANDS[rng.below(COMMANDS.len() as u64) as usize];
                let _ = room.handle(RoomCmd::Text {
                    user,
                    is_admin: rng.below(5) == 0,
                    text: text.to_string(),
                });
                assert_active_speakable(&room, &bot);
            }
        }
        for _ in 0..400 {
            room.tick();
            if rng.below(3) == 0 {
                let user = 100 + rng.below(14) as i64;
                let text = COMMANDS[rng.below(COMMANDS.len() as u64) as usize];
                let _ = room.handle(RoomCmd::Text {
                    user,
                    is_admin: rng.below(6) == 0,
                    text: text.to_string(),
                });
            }
            assert_active_speakable(&room, &bot);
        }
        let snap = room.snapshot();
        assert!(!snap.phase.is_empty(), "seed={seed} 快照相位为空");
    }
}
