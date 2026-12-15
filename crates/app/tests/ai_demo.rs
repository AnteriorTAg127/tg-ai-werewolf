//! 全 AI 演示局：AI 补满 6 座，房子自己跑完一整局（`docs/PLAN.md` M4 验收）。
//!
//! provider 用空脚本的 `MockProvider`：每次调用都失败 → 引擎重试一次后走规则回退。
//! 这条测试证明「LLM 挂了也能打完一局、且每个决策都有 Trace 落库」。

use std::sync::Arc;

use werewolf_ai::MockProvider;
use werewolf_app::room::{AiSetup, Room, Timings};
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
    fn send_text(&mut self, _chat: ChatId, text: &str) -> Option<werewolf_tg::MessageId> {
        self.pub_texts.push(text.to_string());
        Some(self.pub_texts.len() as werewolf_tg::MessageId)
    }
    fn send_private(&mut self, _user: UserId, _text: &str) -> bool {
        true
    }
    fn restrict_text(&mut self, _chat: ChatId, _user: UserId, _can_speak: bool) -> bool {
        true
    }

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
            announce_sec: 0,
        },
    );
    room.attach(Arc::clone(&store));
    room.enable_ai(AiSetup {
        provider: Box::new(MockProvider::new(std::iter::empty::<&'static str>())),
        fill: true,
        max_fill: 6,
        host_narration: false,
        review: true,
        demo: false,
    });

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

    // 轨迹现在按**本局** game_id 落库（此前误用 chat_id，会让 ai_traces 变成孤儿行）。
    let traces = store.traces(room.game_id()).expect("traces");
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

#[test]
fn demo_mode_starts_all_ai_game() {
    let mut room = Room::with_timings(
        board_six(),
        -200,
        werewolf_app::AdminPlayerPolicy::Reject,
        RecordingBot::default(),
        Timings {
            night_sec: 0,
            voting_sec: 0,
            speech_sec: 0,
            last_words_sec: 0,
            board_ms: 0,
            announce_sec: 0,
        },
    );
    room.enable_ai(AiSetup {
        provider: Box::new(MockProvider::new(std::iter::empty::<&'static str>())),
        fill: true,
        max_fill: 6,
        host_narration: false,
        review: false,
        demo: true,
    });
    let reply = room.handle(RoomCmd::Text {
        user: 42,
        is_admin: true,
        text: "/werewolf demo".to_string(),
    });
    assert!(
        matches!(
            reply,
            Some(RoomReply::Command(
                werewolf_tg::commands::CommandOutcome::Ok(_)
            ))
        ),
        "演示局应有成功回执：{reply:?}"
    );
    // A2：全 0 计时下，`/werewolf demo` 后的 settle 会立即驱动 AI 把开局
    // 从 Night 推进到 Voting（并自动开票）；这里只验证真正开局成立，
    // 不再把「停在大厅/未开局」误当成预期。
    assert!(
        room.table().state().day() >= 1,
        "演示局应已开局（day >= 1），当前阶段 {:?}",
        room.table().state().phase()
    );
    assert_ne!(
        room.table().state().phase(),
        Phase::Lobby,
        "演示局不应停留在 Lobby"
    );
    assert_eq!(room.table().ai_seats().len(), 6);
}

#[test]
fn narration_uses_llm_text_and_falls_back_on_failure() {
    use werewolf_app::ai::AiRunner;
    let store = Store::open_in_memory().expect("store");
    // 成功：模型返回 JSON speech。
    let mut runner = AiRunner::new(Box::new(MockProvider::new([
        r#"{"speech":"夜幕降临，请闭眼。"}"#,
    ])));
    let text = runner
        .narrate(
            1,
            Phase::Night,
            &["1 号：晚上好".to_string()],
            Some(&store),
            "g-narrate",
        )
        .expect("播报");
    assert_eq!(text, "夜幕降临，请闭眼。");
    let traces = store.traces("g-narrate").expect("traces");
    assert_eq!(traces.len(), 1);
    assert!(traces[0].1.contains("narration"));

    // 失败：provider 报错 → None（主持层照发模板）。
    let mut broken = AiRunner::new(Box::new(MockProvider::new(
        std::iter::empty::<&'static str>(),
    )));
    assert!(
        broken
            .narrate(1, Phase::Night, &[], Some(&store), "g-none")
            .is_none()
    );
}

/// 群内夜间播报必须严格按 ASTR 顺序：狼 → 预言家 → 女巫解药 → 女巫毒药。
/// 九人板没有守卫，所以每夜的段序列固定；若局在夜里结束，允许只出现前缀。
#[test]
fn night_broadcast_order_matches_astr() {
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let mut room = Room::with_timings(
        werewolf_core::by_id("nine").expect("nine"),
        -300,
        werewolf_app::AdminPlayerPolicy::Reject,
        RecordingBot::default(),
        Timings {
            night_sec: 0,
            voting_sec: 0,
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
        max_fill: 9,
        host_narration: false,
        review: false,
        demo: false,
    });
    room.handle(RoomCmd::Text {
        user: 42,
        is_admin: true,
        text: "/start".to_string(),
    });

    let mut iterations = 0;
    while !room.table().state().phase().is_terminal() && iterations < 500 {
        iterations += 1;
        room.tick();
    }
    assert!(
        room.table().state().phase().is_terminal(),
        "应跑完一局（实际 phase={:?} iters={iterations} phase_secs 可能为 0 导致投票窗立即过期）",
        room.table().state().phase()
    );

    let expected = ["狼人行动", "预言家行动", "女巫·解药", "女巫·毒药"];
    let mut per_night: std::collections::BTreeMap<u32, Vec<usize>> =
        std::collections::BTreeMap::new();
    for text in room.table().port().pub_texts.iter() {
        // 只认「第 N 夜」，跳过同一文案族的「第 N 夜开始（每段限时…）」开场提示。
        let Some(rest) = text.strip_prefix("🌙 第 ") else {
            continue;
        };
        if rest.contains("夜开始") {
            continue;
        }
        let Some((day, tail)) = rest.split_once(' ') else {
            continue;
        };
        let Ok(day) = day.parse::<u32>() else {
            continue;
        };
        for (idx, name) in expected.iter().enumerate() {
            if tail.contains(name) {
                per_night.entry(day).or_default().push(idx);
            }
        }
    }
    assert!(!per_night.is_empty(), "至少经历一夜");
    for (day, idxs) in per_night {
        let mut sorted = idxs.clone();
        sorted.dedup();
        let strict = sorted.windows(2).all(|w| w[0] < w[1]);
        assert!(strict, "第 {day} 夜段顺序错乱：{idxs:?}");
        // 前缀必须从 0 开始（第一段一定是狼人）
        let mut uniq = idxs;
        uniq.dedup();
        assert_eq!(
            uniq.first().copied(),
            Some(0),
            "第 {day} 夜必须从狼人段开始"
        );
    }
}
