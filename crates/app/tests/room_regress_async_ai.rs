//! Room 异步 AI 回归：LLM 请求阻塞时，群内指令与计时推进不受影响。

mod probe_common;

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use probe_common::{RecordingBot, board, slow_timings};
use werewolf_ai::provider::ProviderError;
use werewolf_ai::{ChatRequest, ChatResponse, Provider};
use werewolf_app::room::{AiSetup, Persist, RoomSetup, Timings, spawn_room};
use werewolf_app::{AdminPlayerPolicy, RoomCmd};
use werewolf_store::Store;
use werewolf_tg::{RestoreMode, UnmuteScope, VoteMode};

#[derive(Default)]
struct GateState {
    entered: bool,
    released: bool,
}

struct Gate {
    state: Mutex<GateState>,
    cv: Condvar,
}

impl Gate {
    fn new() -> Self {
        Self {
            state: Mutex::new(GateState::default()),
            cv: Condvar::new(),
        }
    }

    fn wait_entered(&self, timeout: Duration) -> bool {
        let mut state = self.state.lock().expect("lock");
        let deadline = Instant::now() + timeout;
        loop {
            if state.entered {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self.cv.wait_timeout(state, deadline - now).expect("wait");
            state = next;
        }
    }

    fn release(&self) {
        let mut state = self.state.lock().expect("lock");
        state.released = true;
        self.cv.notify_all();
    }
}

/// 第一次 complete 会卡在闸门上，模拟线上 LLM 慢请求/超时。
struct GatedProvider {
    gate: Arc<Gate>,
}

impl Provider for GatedProvider {
    fn name(&self) -> &str {
        "gated-test"
    }

    fn complete(&mut self, _request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        let mut state = self.gate.state.lock().expect("lock");
        state.entered = true;
        self.gate.cv.notify_all();
        while !state.released {
            state = self.gate.cv.wait(state).expect("wait");
        }
        drop(state);
        Ok(ChatResponse::new(
            r#"{"speech":"异步AI发言","vote":null,"target":null,"action":"skip"}"#,
        ))
    }
}

fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if check() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn setup(provider: Box<dyn Provider + Send>, fill: bool) -> RoomSetup {
    RoomSetup {
        ai: Some(AiSetup {
            provider,
            fill,
            max_fill: 6,
            host_narration: false,
            review: false,
            demo: false,
        }),
        sheriff: None,
        enforce_delete: false,
        allow_abstain: false,
        pk_enabled: false,
        night_rules: werewolf_core::NightRules::default(),
        pk_tie: werewolf_core::PkTie::default(),
        max_messages: 3,
        side_rules: werewolf_core::SideRules::default(),
        vote_mode: VoteMode::default(),
        max_days: 0,
        last_words_enabled: false,
        first_night_words: false,
        wolf_tie_break: werewolf_core::WolfTieBreak::default(),
        seer_no_repeat: false,
        idiot_reveal_enabled: false,
        unmute_scope: UnmuteScope::TextOnly,
        restore_mode: RestoreMode::ChatDefault,
        language: "zh-CN".to_string(),
    }
}

/// 永远返回合法的跳过/发言：让全 AI 房间能完整跑完一局。
struct AlwaysProvider;

impl Provider for AlwaysProvider {
    fn name(&self) -> &str {
        "always-test"
    }

    fn complete(&mut self, _request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        Ok(ChatResponse::new(
            r#"{"speech":"异步AI发言","vote":null,"target":null,"action":"skip"}"#,
        ))
    }
}

#[test]
fn async_ai_room_finishes_a_full_game() {
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let chat = -9_200_003;
    let (handle, join) = spawn_room(
        board("six"),
        chat,
        AdminPlayerPolicy::Reject,
        Timings::uniform(0),
        RecordingBot::default(),
        Some(Persist {
            store: Arc::clone(&store),
            restore: None,
        }),
        setup(Box::new(AlwaysProvider), true),
    );
    assert!(handle.send(RoomCmd::Admin {
        text: "/start".to_string(),
    }));
    let finished = wait_until(Duration::from_secs(10), || {
        store
            .latest_for_chat(chat)
            .ok()
            .flatten()
            .is_some_and(|s| s.phase == "finished")
    });
    handle.close();
    let _ = join.join();
    assert!(finished, "异步 AI 房间没有在 10s 内跑完一局");
}

#[test]
fn blocked_llm_does_not_block_room_commands() {
    let gate = Arc::new(Gate::new());
    let bot = RecordingBot::default();
    let chat = -9_200_001;
    let (handle, join) = spawn_room(
        board("six"),
        chat,
        AdminPlayerPolicy::Reject,
        slow_timings(),
        bot.clone(),
        None,
        setup(
            Box::new(GatedProvider {
                gate: Arc::clone(&gate),
            }),
            true,
        ),
    );
    assert!(handle.send(RoomCmd::Admin {
        text: "/start".to_string(),
    }));
    let entered = gate.wait_entered(Duration::from_secs(3));
    let sent = handle.send(RoomCmd::Admin {
        text: "/help".to_string(),
    });
    let help_seen = wait_until(Duration::from_secs(2), || {
        bot.texts_containing("可用命令")
            .iter()
            .any(|t| t.contains("/help"))
    });
    gate.release();
    handle.close();
    let _ = join.join();
    assert!(entered, "AI worker 未收到首个请求（补位/开局/派单短路）");
    assert!(sent, "房间线程提前退出，/help 未投递");
    assert!(
        help_seen,
        "LLM 请求阻塞期间 /help 没有响应；房间线程被同步 AI 阻塞"
    );
}

#[test]
fn blocked_llm_does_not_block_timers() {
    let gate = Arc::new(Gate::new());
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let bot = RecordingBot::default();
    let chat = -9_200_002;
    let timings = Timings {
        night_sec: 1,
        voting_sec: 1,
        speech_sec: 1,
        last_words_sec: 1,
        board_ms: 0,
        announce_sec: 0,
    };
    let (handle, join) = spawn_room(
        board("six"),
        chat,
        AdminPlayerPolicy::Reject,
        timings,
        bot.clone(),
        Some(Persist {
            store: Arc::clone(&store),
            restore: None,
        }),
        setup(
            Box::new(GatedProvider {
                gate: Arc::clone(&gate),
            }),
            true,
        ),
    );
    assert!(handle.send(RoomCmd::Admin {
        text: "/start".to_string(),
    }));
    let entered = gate.wait_entered(Duration::from_secs(3));
    let advanced = wait_until(Duration::from_secs(6), || {
        store
            .latest_for_chat(chat)
            .ok()
            .flatten()
            .is_some_and(|s| s.phase != "lobby" && s.phase != "night")
    });
    gate.release();
    handle.close();
    let _ = join.join();
    assert!(entered, "AI worker 未收到首个请求");
    assert!(
        advanced,
        "LLM 请求阻塞期间计时器没有推进；状态快照仍停在夜晚"
    );
}

#[test]
fn blocked_llm_does_not_block_admin_commands() {
    let gate = Arc::new(Gate::new());
    let bot = RecordingBot::default();
    let chat = -9_200_004;
    let (handle, join) = spawn_room(
        board("six"),
        chat,
        AdminPlayerPolicy::Reject,
        slow_timings(),
        bot.clone(),
        None,
        setup(
            Box::new(GatedProvider {
                gate: Arc::clone(&gate),
            }),
            true,
        ),
    );
    // 一名真人管理员入座，AI 补满其余座位；开局后的首个 AI 请求被闸门卡住。
    let admin_user = 6_001;
    assert!(handle.send(RoomCmd::JoinLink {
        user: admin_user,
        seat: Some(1),
        is_admin: true,
    }));
    assert!(handle.send(RoomCmd::Text {
        user: admin_user,
        is_admin: true,
        text: "/start".to_string(),
    }));
    let entered = gate.wait_entered(Duration::from_secs(3));

    // HTTP/面板管理命令复用的入口：`/werewolf end`、`/werewolf pause`、`/unlock-all`。
    assert!(handle.send(RoomCmd::Text {
        user: admin_user,
        is_admin: true,
        text: "/werewolf end".to_string(),
    }));
    let end_seen = wait_until(Duration::from_secs(2), || {
        bot.privates_containing("现在不是发言阶段").len() == 1
    });
    assert!(handle.send(RoomCmd::Admin {
        text: "/unlock-all".to_string(),
    }));
    let unlock_seen = wait_until(Duration::from_secs(2), || {
        !bot.texts_containing("已解除").is_empty()
    });
    let private_before = bot.private_to(admin_user).len();
    assert!(handle.send(RoomCmd::Text {
        user: admin_user,
        is_admin: false,
        text: "/pass".to_string(),
    }));
    let pass_seen = wait_until(Duration::from_secs(2), || {
        bot.private_to(admin_user).len() > private_before
    });

    gate.release();
    handle.close();
    let _ = join.join();
    assert!(entered, "AI worker 未收到首个请求");
    assert!(end_seen, "LLM 阻塞期间 /werewolf end 没有得到即时回执");
    assert!(unlock_seen, "LLM 阻塞期间 /unlock-all 没有得到即时回执");
    assert!(pass_seen, "LLM 阻塞期间 /pass 没有得到即时回执");
}
