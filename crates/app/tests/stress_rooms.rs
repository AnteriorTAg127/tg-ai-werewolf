//! M6 压测：8/20 个群并发跑完六人局，验证线程隔离、SQLite WAL 并发写与收尾。
//!
//! 计时器全部置 0 → 每个房间按 `tick` 一路推进；玩家从命令入座、管理员 `/start`。
//! 断言：所有局在超时内 finished、事件都落库、房间线程干净退出。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use werewolf_app::{AdminPlayerPolicy, RoomCmd, Timings, room::Persist, spawn_room};
use werewolf_core::board::by_id;
use werewolf_store::Store;
use werewolf_tg::BotPort;
use werewolf_tg::port::{ChatId, MessageId, PollId, UserId};

#[derive(Default, Clone)]
struct CountingPort {
    calls: Arc<Mutex<Vec<String>>>,
}

impl BotPort for CountingPort {
    fn send_text(&mut self, _chat: ChatId, text: &str) -> Option<MessageId> {
        let mut calls = self.calls.lock().expect("lock");
        calls.push(text.to_string());
        Some(calls.len() as MessageId)
    }
    fn send_private(&mut self, _user: UserId, _text: &str) -> bool {
        true
    }
    fn restrict_text(&mut self, _chat: ChatId, _user: UserId, can_speak: bool) -> bool {
        self.calls.lock().expect("lock").push(if can_speak {
            "unmute".to_string()
        } else {
            "mute".to_string()
        });
        true
    }

    fn delete_message(&mut self, _chat: ChatId, _message_id: MessageId) {}
    fn create_poll(&mut self, _chat: ChatId, _question: &str, _options: &[String]) -> PollId {
        self.calls.lock().expect("lock").push("poll".to_string());
        1
    }
    fn stop_poll(&mut self, _chat: ChatId, _poll_id: PollId) {}
}

#[test]
fn eight_groups_run_concurrently() {
    run_groups(8, Duration::from_secs(30));
}

#[test]
fn twenty_groups_run_concurrently() {
    run_groups(20, Duration::from_secs(90));
}

/// 需要人肉浸泡时：`WEREWOLF_STRESS_GROUPS=200 cargo test --release -p werewolf-app --test stress_rooms -- --ignored`。
#[test]
#[ignore = "长浸泡：由 WEREWOLF_STRESS_GROUPS 控制规模，CI 不跑"]
fn soak_groups_from_env() {
    let n: usize = std::env::var("WEREWOLF_STRESS_GROUPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200);
    run_groups(n, Duration::from_secs(300));
}

fn run_groups(group_count: usize, budget: Duration) {
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let board = by_id("six").expect("six");
    let mut handles = Vec::new();
    for i in 0..group_count {
        let chat: ChatId = -10_000 - i as i64;
        let port = CountingPort::default();
        let (handle, join) = spawn_room(
            board.clone(),
            chat,
            AdminPlayerPolicy::Reject,
            Timings::uniform(0),
            port.clone(),
            Some(Persist {
                store: Arc::clone(&store),
                restore: None,
            }),
            werewolf_app::room::RoomSetup {
                max_days: 99,
                enforce_delete: true,
                allow_abstain: true,
                pk_enabled: true,
                night_rules: werewolf_core::NightRules::default(),
                pk_tie: werewolf_core::PkTie::default(),
                max_messages: 3,
                side_rules: werewolf_core::SideRules::default(),
                vote_mode: werewolf_tg::VoteMode::default(),
                ai: None,
                sheriff: None,
                last_words_enabled: true,
                first_night_words: true,
                wolf_tie_break: werewolf_core::WolfTieBreak::default(),
                seer_no_repeat: true,
                idiot_reveal_enabled: true,
                unmute_scope: werewolf_tg::UnmuteScope::TextOnly,
                restore_mode: werewolf_tg::RestoreMode::ChatDefault,
                language: "zh-CN".to_string(),
            },
        );
        for user in 1..=6 {
            // 生产路径开局前要求“私聊预检”；测试桩没有私聊，直接标记可达。
            let _ = handle.send(RoomCmd::DmReachable { user });
            assert!(handle.send(RoomCmd::Text {
                user,
                is_admin: false,
                text: "/join".to_string(),
            }));
        }
        assert!(handle.send(RoomCmd::Text {
            user: 99,
            is_admin: true,
            text: "/start".to_string(),
        }));
        handles.push((chat, handle, join, port));
    }

    let deadline = Instant::now() + budget;
    loop {
        let finished = handles
            .iter()
            .filter(|(chat, _, _, _)| {
                store
                    .latest_for_chat(*chat)
                    .map(|s| s.map(|s| s.phase == "finished").unwrap_or(false))
                    .unwrap_or(false)
            })
            .count();
        if finished == group_count {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "超时未全部结束（当前 {finished}/{group_count}）"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    for (chat, handle, join, port) in handles {
        handle.close();
        join.join().expect("房间线程不应 panic");
        let unmutes = port
            .calls
            .lock()
            .expect("lock")
            .iter()
            .filter(|c| *c == "unmute")
            .count();
        assert!(unmutes >= 6, "停机应解禁全员（实际 {unmutes}）：{chat}");
        let snap = store
            .latest_for_chat(chat)
            .expect("snapshot")
            .expect("有快照行");
        assert!(snap.actions.len() > 2, "动作历史应非空：{snap:?}");
        let game_id = snap.game_id.clone();
        let events = store.events(&game_id).expect("events");
        assert!(!events.is_empty(), "事件应落库：{chat}");
    }
}
