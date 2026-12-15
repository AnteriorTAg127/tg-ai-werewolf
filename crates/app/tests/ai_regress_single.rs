//! AI runner 回归：task-4 的 A1/A2/A3/A4/A5/A6（全 AI / 混合人类）。
//!
//! 这里走真实 `Room` 入口（`/start`、`tick_if_due`），不直接调用 AI runner，
//! 以覆盖 room 的 progress_hooks 与 core 的状态门。

mod probe_common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use probe_common::{
    RecordingBot, board, fast_timings, run_until_finished, say, slow_timings, start_with_ai,
};
use werewolf_ai::provider::ProviderError;
use werewolf_ai::{ChatRequest, ChatResponse, Provider};
use werewolf_app::AdminPlayerPolicy;
use werewolf_app::room::{AiSetup, Room, Timings, restore_from_store};
use werewolf_core::{Action, Phase, Role, Seat};
use werewolf_store::Store;

fn custom_room(
    board_id: &str,
    chat: i64,
    timings: Timings,
    provider: Box<dyn Provider + Send>,
) -> (Room<RecordingBot>, RecordingBot, Arc<Store>) {
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let bot = RecordingBot::default();
    let mut room = Room::with_timings(
        board(board_id),
        chat,
        AdminPlayerPolicy::Reject,
        bot.clone(),
        timings,
    );
    room.attach(Arc::clone(&store));
    room.enable_ai(AiSetup {
        provider,
        fill: true,
        max_fill: board(board_id).seats(),
        host_narration: false,
        review: false,
        demo: false,
    });
    room.table_mut().set_dm_preflight(false);
    (room, bot, store)
}

fn seat_from_system(system: &str) -> Option<Seat> {
    let rest = system.split_once("你是 ")?.1;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// 全阶段都给合法跳过/弃票的 provider。
#[derive(Default)]
struct SkipProvider;

impl Provider for SkipProvider {
    fn name(&self) -> &str {
        "skip-test"
    }

    fn complete(&mut self, _request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        Ok(ChatResponse::new(
            r#"{"speech":"本轮先过","vote":null,"target":null,"action":"skip"}"#,
        ))
    }
}

/// A1: 最小的 AI 座位不是夜间角色时，其他 AI 不能被他挡住。
#[test]
fn ai_night_does_not_stall_behind_lowest_seat_villager() {
    let mut found = false;
    for attempt in 0..40 {
        let (mut room, _bot, store) = custom_room(
            "twelve_guard",
            -9200 - i64::from(attempt),
            slow_timings(),
            Box::new(SkipProvider),
        );
        let _ = start_with_ai(&mut room);
        let state = room.table().state();
        let role = state.player(1).expect("1 号已入座").role;
        let game_id = room.game_id().to_string();
        if matches!(role, Role::Wolf | Role::Seer | Role::Witch | Role::Guard) {
            // 旧 bug 只有在「最小座位不是夜间角色」时才会卡死，换一个随机局。
            continue;
        }
        let traces = store.traces(&game_id).expect("traces");
        let mut seen: Vec<Seat> = traces
            .iter()
            .filter_map(|(_, payload)| serde_json::from_str::<serde_json::Value>(payload).ok())
            .filter_map(|v| v.get("seat").and_then(serde_json::Value::as_u64))
            .filter_map(|s| u8::try_from(s).ok())
            .collect();
        let night_roles: Vec<Seat> = state
            .players()
            .iter()
            .filter(|p| matches!(p.role, Role::Wolf | Role::Seer | Role::Witch | Role::Guard))
            .map(|p| p.seat)
            .collect();
        for seat in night_roles {
            assert!(
                seen.contains(&seat),
                "AI {seat} 号（{:?}）没有夜间 trace，夜段被最小座位卡住了；traces={traces:?}",
                state.player(seat).map(|p| p.role)
            );
        }
        assert!(!seen.is_empty());
        seen.sort_unstable();
        found = true;
        break;
    }
    assert!(found, "40 次随机开局都没有抽到 1 号非夜间角色");
}

/// A2: AI 最后发言推进到投票阶段后，必须由 settle/钩子重建 poll。
#[test]
fn ai_last_speech_advances_to_voting_and_opens_poll() {
    let (mut room, _bot, _store) =
        custom_room("six", -9210, fast_timings(), Box::new(SkipProvider));
    let _ = start_with_ai(&mut room);
    let mut guard = 0;
    while !matches!(
        room.table().state().phase(),
        Phase::Voting | Phase::PkVoting
    ) && !room.table().state().phase().is_terminal()
        && guard < 2_000
    {
        guard += 1;
        room.tick_if_due();
    }
    assert!(
        matches!(
            room.table().state().phase(),
            Phase::Voting | Phase::PkVoting
        ),
        "未进入投票阶段，phase={:?}",
        room.table().state().phase()
    );
    assert!(
        room.table().poll_open(),
        "AI 发言推进到 {:?} 后没有重建投票 poll",
        room.table().state().phase()
    );
}

/// A3: 第二局复用同一个 AiRunner，去重集合必须清空。
#[test]
fn ai_second_game_has_fresh_actions() {
    let (mut room, _bot, store) = custom_room("six", -9220, fast_timings(), Box::new(SkipProvider));
    let _ = start_with_ai(&mut room);
    let first_game = room.game_id().to_string();
    let ticks = run_until_finished(&mut room, 4_000);
    assert!(
        room.table().state().phase().is_terminal(),
        "第一局没有结束，ticks={ticks} phase={:?}",
        room.table().state().phase()
    );
    assert!(
        !store.traces(&first_game).expect("first traces").is_empty(),
        "第一局没有 AI trace"
    );

    let _ = start_with_ai(&mut room);
    let second_game = room.game_id().to_string();
    assert_ne!(first_game, second_game);
    let traces = store.traces(&second_game).expect("second traces");
    assert!(
        !traces.is_empty(),
        "第二局没有任何 AI trace：去重集合/代际没有随新局清空"
    );
    assert!(
        traces
            .iter()
            .any(|(_, payload)| payload.contains("轮到你发言")),
        "第二局 AI 没有再次发言：{traces:?}"
    );
    assert!(
        traces
            .iter()
            .any(|(_, payload)| payload.contains("投票阶段")),
        "第二局 AI 没有再次投票：{traces:?}"
    );
}

/// A4: 非法目标重试后必须有界地落到合法动作，不能每轮重新问。
#[test]
fn ai_illegal_night_target_retries_once_then_falls_back() {
    struct BadTargetProvider {
        wolf_calls: Arc<AtomicUsize>,
    }
    impl Provider for BadTargetProvider {
        fn name(&self) -> &str {
            "bad-target-test"
        }
        fn complete(&mut self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
            if request.user.contains("决定今晚刀谁") {
                self.wolf_calls.fetch_add(1, Ordering::SeqCst);
                return Ok(ChatResponse::new(
                    r#"{"speech":"刀 99","vote":null,"target":99,"action":"kill"}"#,
                ));
            }
            Ok(ChatResponse::new(
                r#"{"speech":"本轮先过","vote":null,"target":null,"action":"skip"}"#,
            ))
        }
    }

    let wolf_calls = Arc::new(AtomicUsize::new(0));
    let (mut room, _bot, store) = custom_room(
        "six",
        -9230,
        slow_timings(),
        Box::new(BadTargetProvider {
            wolf_calls: Arc::clone(&wolf_calls),
        }),
    );
    let _ = start_with_ai(&mut room);
    let calls = wolf_calls.load(Ordering::SeqCst);
    assert_eq!(calls, 4, "2 狼各应只初始+重试一次，实际 {calls} 次");
    let traces = store.traces(room.game_id()).expect("traces");
    let rejected = traces
        .iter()
        .filter(|(_, payload)| payload.contains("\"source\":\"validation_rejected\""))
        .count();
    assert!(rejected >= 4, "非法目标应留下拒绝轨迹，实际 {rejected}");
}

/// A5: 显式 `vote:null` 是弃票，不能被 target/action 覆盖成有效票。
#[test]
fn ai_explicit_null_vote_is_abstain_not_target() {
    struct NullVoteProvider {
        seen_votes: Arc<Mutex<Vec<String>>>,
    }
    impl Provider for NullVoteProvider {
        fn name(&self) -> &str {
            "null-vote-test"
        }
        fn complete(&mut self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
            if request.user.contains("投票阶段") {
                self.seen_votes
                    .lock()
                    .expect("lock")
                    .push(request.user.clone());
                let seat = seat_from_system(&request.system).unwrap_or(1);
                let target = if seat == 6 { 1 } else { 6 };
                return Ok(ChatResponse::new(format!(
                    r#"{{"speech":"弃票","vote":null,"target":{target},"action":"kill"}}"#
                )));
            }
            Ok(ChatResponse::new(
                r#"{"speech":"本轮先过","vote":null,"target":null,"action":"skip"}"#,
            ))
        }
    }

    let seen_votes = Arc::new(Mutex::new(Vec::new()));
    let (mut room, bot, _store) = custom_room(
        "six",
        -9240,
        Timings {
            night_sec: 0,
            voting_sec: 3_600,
            ..fast_timings()
        },
        Box::new(NullVoteProvider {
            seen_votes: Arc::clone(&seen_votes),
        }),
    );
    let _ = start_with_ai(&mut room);
    let mut guard = 0;
    while !room.table().poll_open() && !room.table().state().phase().is_terminal() && guard < 2_000
    {
        guard += 1;
        room.tick_if_due();
    }
    assert!(room.table().poll_open(), "没有进入投票或没有开票");
    // 再给 AI 一次驱动机会（投票窗口未到期，tick_if_due 会走兜底节拍）。
    room.tick_if_due();
    assert_eq!(
        seen_votes.lock().expect("lock").len(),
        6,
        "显式 vote:null 应被接受为弃票，不能触发二次重问（每 AI 只应请求一次）"
    );
    room.table_mut().close_poll().expect("close_poll");
    // PollVotes 用“未投”表示弃票；显式 null 不应留下任何目标票。
    // 若 target/action 覆盖了 null，close_poll 会发出带 `投票结果：...→座位` 的消息。
    let results = bot.texts_containing("投票结果：");
    assert!(
        results.is_empty(),
        "显式弃票被 target/action 覆盖成了真人票：{results:?}"
    );
}

/// A6: AI 发言进入共享 speech_log，后面的 AI 能听到。
#[test]
fn ai_speeches_are_heard_by_later_ai() {
    struct CaptureSpeechProvider {
        speech_requests: Arc<Mutex<Vec<String>>>,
    }
    impl Provider for CaptureSpeechProvider {
        fn name(&self) -> &str {
            "capture-speech-test"
        }
        fn complete(&mut self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
            if request.user.contains("轮到你发言") {
                self.speech_requests
                    .lock()
                    .expect("lock")
                    .push(format!("{}\n{}", request.system, request.user));
                return Ok(ChatResponse::new(r#"{"speech":"AI测试发言"}"#));
            }
            Ok(ChatResponse::new(
                r#"{"speech":"本轮先过","vote":null,"target":null,"action":"skip"}"#,
            ))
        }
    }

    let speech_requests = Arc::new(Mutex::new(Vec::new()));
    let (mut room, _bot, _store) = custom_room(
        "six",
        -9250,
        fast_timings(),
        Box::new(CaptureSpeechProvider {
            speech_requests: Arc::clone(&speech_requests),
        }),
    );
    let _ = start_with_ai(&mut room);
    let mut guard = 0;
    while speech_requests.lock().expect("lock").len() < 2
        && !room.table().state().phase().is_terminal()
        && guard < 2_000
    {
        guard += 1;
        room.tick_if_due();
    }
    let requests = speech_requests.lock().expect("lock").clone();
    assert!(
        requests.len() >= 2,
        "AI 发言请求不足 2 条：{}",
        requests.len()
    );
    assert!(
        requests[1].contains("号：AI测试发言"),
        "第二位 AI 的 prompt 读不到第一位 AI 的发言：{}",
        requests[1]
    );
}

/// A6：AI 发言记录跨重启保存。模拟一局里 AI 1、2 号先发言、3 号真人停住；
/// 落库重启后，3 号真人补一句，下一位 AI 的 prompt 必须同时看到旧 AI 与旧真人发言。
#[test]
fn ai_transcript_survives_restart_into_next_prompt() {
    struct TranscriptProvider {
        speech_requests: Arc<Mutex<Vec<String>>>,
    }
    impl Provider for TranscriptProvider {
        fn name(&self) -> &str {
            "transcript-test"
        }
        fn complete(&mut self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
            if request.user.contains("轮到你发言") {
                self.speech_requests
                    .lock()
                    .expect("lock")
                    .push(format!("{}\n{}", request.system, request.user));
                return Ok(ChatResponse::new(r#"{"speech":"AI测试发言"}"#));
            }
            Ok(ChatResponse::new(
                r#"{"speech":"本轮先过","vote":null,"target":null,"action":"skip"}"#,
            ))
        }
    }

    let mut last_err = String::new();
    for attempt in 0..80i64 {
        let chat = -9300 - attempt;
        let store = Arc::new(Store::open_in_memory().expect("store"));
        let speech_requests = Arc::new(Mutex::new(Vec::new()));
        let mut room = Room::with_timings(
            board("six"),
            chat,
            AdminPlayerPolicy::Reject,
            RecordingBot::default(),
            fast_timings(),
        );
        room.attach(Arc::clone(&store));
        for seat in [3u8, 5u8] {
            let user = 3000 + i64::from(seat);
            room.table_mut().seat(seat, user).expect("seat human");
            room.table_mut().note_dm(user);
        }
        room.enable_ai(AiSetup {
            provider: Box::new(TranscriptProvider {
                speech_requests: Arc::clone(&speech_requests),
            }),
            fill: true,
            max_fill: board("six").seats(),
            host_narration: false,
            review: false,
            demo: false,
        });
        room.table_mut().set_dm_preflight(false);
        let _ = start_with_ai(&mut room);

        // 真人有夜间行动时替他选第一个合法动作；目标是让夜晚走完、
        // 停在 3 号真人的白昼发言，从而恰好捕获 1、2 号两条旧 AI 发言。
        let mut reached = false;
        for _ in 0..120 {
            let state = room.table().state();
            if state.phase() == Phase::Speaking && room.table().speaker() == Some(3) {
                reached = true;
                break;
            }
            if [1u8, 2, 3]
                .iter()
                .any(|seat| !state.player(*seat).is_some_and(|player| player.alive))
            {
                break;
            }
            let plans: Vec<(Seat, Action)> = {
                let state = room.table().state();
                state
                    .pending_actors()
                    .into_iter()
                    .filter(|seat| *seat == 3 || *seat == 5)
                    .filter_map(|seat| {
                        state
                            .legal_actions(seat)
                            .into_iter()
                            .next()
                            .map(|action| (seat, action))
                    })
                    .collect()
            };
            for (seat, action) in plans {
                let _ = room.table_mut().act(Some(seat), action);
            }
            room.tick();
        }
        if !reached {
            last_err = format!("chat {chat}: 未停在 3 号真人发言");
            continue;
        }
        let old_requests = speech_requests.lock().expect("lock").clone();
        if old_requests.len() < 2 {
            last_err = format!("chat {chat}: 3 号前只有 {} 条 AI 发言", old_requests.len());
            continue;
        }

        let game_id = room.game_id().to_string();
        let runtime = store
            .game_runtime(&game_id)
            .expect("read runtime")
            .expect("runtime exists");
        assert!(
            runtime
                .speech_log
                .iter()
                .any(|line| line.contains("AI测试发言")),
            "落库的发言簿丢了 AI 发言：{:?}",
            runtime.speech_log
        );
        let data = restore_from_store(&store, chat).expect("进行中的局应可恢复");
        assert!(
            data.runtime
                .as_ref()
                .is_some_and(|rt| rt.speech_log.iter().any(|line| line.contains("AI测试发言"))),
            "RestoreData 没带出旧发言"
        );
        drop(room);

        let restored_requests = Arc::new(Mutex::new(Vec::new()));
        let mut restored = Room::restored(
            fast_timings(),
            AdminPlayerPolicy::Reject,
            chat,
            RecordingBot::default(),
            data,
        );
        restored.attach(Arc::clone(&store));
        restored.enable_ai(AiSetup {
            provider: Box::new(TranscriptProvider {
                speech_requests: Arc::clone(&restored_requests),
            }),
            fill: true,
            max_fill: board("six").seats(),
            host_narration: false,
            review: false,
            demo: false,
        });
        restored.table_mut().set_dm_preflight(false);
        let user3 = 3003;
        let _ = restored.handle(say(user3, "人类三号补充"));
        let mut guard = 0;
        while restored_requests.lock().expect("lock").is_empty()
            && !restored.table().state().phase().is_terminal()
            && guard < 80
        {
            guard += 1;
            restored.tick();
        }
        let new_requests = restored_requests.lock().expect("lock").clone();
        assert!(
            !new_requests.is_empty(),
            "重启后下一位 AI 没有发言请求（phase={:?}）",
            restored.table().state().phase()
        );
        let prompt = &new_requests[0];
        assert!(
            prompt.contains("AI测试发言"),
            "恢复后的 AI prompt 看不到旧 AI 发言：{prompt}"
        );
        assert!(
            prompt.contains("人类三号补充"),
            "恢复后的 AI prompt 看不到旧真人发言：{prompt}"
        );
        return;
    }
    panic!("A6 重启恢复测试没有找到可用局面：{last_err}");
}
