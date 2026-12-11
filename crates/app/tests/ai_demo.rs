//! 全 AI 演示局：AI 补满 6 座，房子自己跑完一整局（`docs/PLAN.md` M4 验收）。
//!
//! provider 用空脚本的 `MockProvider`：每次调用都失败 → 引擎重试一次后走规则回退。
//! 这条测试证明「LLM 挂了也能打完一局、且每个决策都有 Trace 落库」。

use std::sync::Arc;

use werewolf_ai::MockProvider;
use werewolf_app::room::{Room, Timings};
use werewolf_app::{RoomCmd, RoomReply};
use werewolf_core::Phase;
use werewolf_store::Store;
use werewolf_tg::port::{ChatId, PollId, UserId};

#[derive(Debug, Default)]
struct RecordingBot {
    pub_texts: Vec<String>,
    polls: Vec<String>,
}

impl werewolf_tg::BotPort for RecordingBot {
    fn send_text(&mut self, _chat: ChatId, text: &str) {
        self.pub_texts.push(text.to_string());
    }
    fn send_private(&mut self, _user: UserId, _text: &str) {}
    fn restrict_text(&mut self, _chat: ChatId, _user: UserId, _can_speak: bool) {}
    fn delete_message(&mut self, _chat: ChatId, _message_id: werewolf_tg::MessageId) {}
    fn create_poll(&mut self, _chat: ChatId, question: &str, _options: &[String]) -> PollId {
        self.polls.push(question.to_string());
        self.polls.len() as PollId
    }
    fn stop_poll(&mut self, _chat: ChatId, _poll_id: PollId) {}
}

fn board_six() -> werewolf_core::Board {
    werewolf_core::by_id("six").expect("内置六人板")
}

#[test]
fn all_ai_game_finishes_and_persists_traces() {
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let mut room = Room::with_timings(
        board_six(),
        -100,
        werewolf_app::AdminPlayerPolicy::Reject,
        RecordingBot::default(),
        Timings {
            night_sec: 0,
            voting_sec: 1,
            speech_sec: 0,
            last_words_sec: 0,
            board_ms: 0,
        },
    );
    room.attach(Arc::clone(&store));
    room.enable_ai(
        Box::new(MockProvider::new(std::iter::empty::<&'static str>())),
        true,
    );

    // 管理员开局：AI 补满空位后开始。
    let reply = room.handle(RoomCmd::Text {
        user: 42,
        is_admin: true,
        text: "/start".to_string(),
    });
    assert!(
        matches!(reply, Some(RoomReply::Command(_))),
        "开局命令有回执"
    );
    assert_eq!(room.table().state().board().seats(), 6);
    assert_eq!(room.table().ai_seats().len(), 6, "六座全部由 AI 补齐");
    assert!(!matches!(room.table().state().phase(), Phase::Lobby));

    // 让计时器推着局走；投票阶段等 1.1s 让窗口过期（AI 已在开票后立即投完）。
    let mut iterations = 0;
    while !room.table().state().phase().is_terminal() && iterations < 400 {
        iterations += 1;
        if matches!(
            room.table().state().phase(),
            Phase::Voting | Phase::PkVoting
        ) && room.table().poll_open()
        {
            std::thread::sleep(std::time::Duration::from_millis(1_050));
        }
        room.tick();
    }
    assert!(
        room.table().state().phase().is_terminal(),
        "AI 演示局应在 400 个 tick 内结束（当前 {:?}）",
        room.table().state().phase()
    );
    assert!(room.table().state().result().is_some(), "有胜负结果");

    let traces = store.traces("-100").expect("traces");
    assert!(!traces.is_empty(), "每个 AI 决策都要落 Trace");
    assert!(
        traces.iter().all(|(_, body)| body.contains("\"request\"")),
        "Trace 里有 prompt 原文（面板可回放）"
    );

    // 群里的公开文本不能出现私密提示词痕迹。
    let joined = room.table().port().pub_texts.join("\n");
    assert!(!joined.contains("狼队友"), "公开消息不泄露狼队友");
    assert!(!joined.contains("system_persona"), "不泄露 prompt 分层");
}
