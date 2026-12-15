//! AI runner 回归：混合人类座位存在时，AI 夜间行动不被最小 AI 或人类座位卡住。

mod probe_common;

use std::sync::Arc;

use probe_common::{RecordingBot, board, slow_timings, start_with_ai};
use werewolf_ai::provider::ProviderError;
use werewolf_ai::{ChatRequest, ChatResponse, Provider};
use werewolf_app::AdminPlayerPolicy;
use werewolf_app::room::{AiSetup, Room};
use werewolf_core::{Role, Seat};
use werewolf_store::Store;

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

fn mixed_room(chat: i64) -> (Room<RecordingBot>, Arc<Store>) {
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let mut room = Room::with_timings(
        board("six"),
        chat,
        AdminPlayerPolicy::Reject,
        RecordingBot::default(),
        slow_timings(),
    );
    room.attach(Arc::clone(&store));
    room.table_mut().seat(1, 1001).expect("human seat 1");
    room.enable_ai(AiSetup {
        provider: Box::new(SkipProvider),
        fill: true,
        max_fill: 5,
        host_narration: false,
        review: false,
        demo: false,
    });
    room.table_mut().set_dm_preflight(false);
    (room, store)
}

#[test]
fn mixed_human_ai_night_all_ai_roles_still_act() {
    let mut found = false;
    for attempt in 0..40 {
        let (mut room, store) = mixed_room(-9300 - i64::from(attempt));
        let _ = start_with_ai(&mut room);
        let state = room.table().state();
        let human = state.player(1).expect("1 号真人").role;
        if human != Role::Villager {
            // 让人类当村民，夜间需要行动的狼/预言家/女巫就全是 AI，便于断言。
            continue;
        }
        let game_id = room.game_id().to_string();
        let traces = store.traces(&game_id).expect("traces");
        let seen: Vec<Seat> = traces
            .iter()
            .filter_map(|(_, payload)| serde_json::from_str::<serde_json::Value>(payload).ok())
            .filter_map(|v| v.get("seat").and_then(serde_json::Value::as_u64))
            .filter_map(|s| u8::try_from(s).ok())
            .collect();
        let ai_night: Vec<Seat> = state
            .players()
            .iter()
            .filter(|p| {
                p.seat != 1 && matches!(p.role, Role::Wolf | Role::Seer | Role::Witch | Role::Guard)
            })
            .map(|p| p.seat)
            .collect();
        assert!(!ai_night.is_empty());
        for seat in ai_night {
            assert!(
                seen.contains(&seat),
                "混合局中 AI {seat} 号没有夜间 trace；人类 1 号是村民时不该挡住 AI；traces={traces:?}"
            );
        }
        found = true;
        break;
    }
    assert!(found, "40 次随机开局都没有抽到 1 号人类村民");
}
