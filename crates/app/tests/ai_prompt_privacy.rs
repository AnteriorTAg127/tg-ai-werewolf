//! 历史事故：`build_context` 的 `public_log` 直接取 `GameState::events()` 的**全部**事件文案，
//! 而 `GameEvent.text` 是法官视角文案——里面写着「狼人刀了 5 号」「预言家查验 3 号是狼人」。
//! 结果 AI 在自己的 prompt 里能读到别人的夜间私密信息（等于上帝视角）。
//!
//! 判定：AI 的 prompt 里只能出现群里真的公开过的内容。

mod probe_common;

use probe_common::*;
use werewolf_core::{Phase, Visibility};

/// 打到夜间，让守卫/狼/预言家/女巫都行动一次，事件流里必然含私密事件。
fn night_action_phase(room: &mut werewolf_app::Room<RecordingBot>) -> bool {
    let mut guard = 0;
    while !phase(room).is_terminal() && guard < 200 {
        guard += 1;
        if phase(room) == Phase::Night {
            return true;
        }
        if room.table().poll_open() {
            sleep_ms(1_050);
        } else if let Some(deadline) = room.deadline() {
            let wait = deadline.saturating_duration_since(std::time::Instant::now());
            if !wait.is_zero() {
                sleep_ms(u64::try_from(wait.as_millis()).unwrap_or(0) + 40);
            }
        }
        room.tick_if_due();
    }
    false
}

#[test]
fn ai_prompt_only_contains_public_events() {
    let (mut room, _bot) = room_with("six", -9100, human_timings(), None, true, 6, false);
    let _ = ok_text(room.handle(admin("/start")));
    assert!(night_action_phase(&mut room), "应能进入夜晚");

    let some_seat = room
        .table()
        .state()
        .alive_seats()
        .into_iter()
        .next()
        .expect("有活人");
    let alive = room.table().state().alive_seats();
    let ctx = werewolf_app::ai::build_context(room.table(), some_seat, &[], &alive);

    let private_texts: Vec<String> = room
        .table()
        .state()
        .events()
        .iter()
        .filter(|ev| !matches!(ev.visibility, Visibility::Public))
        .map(|ev| ev.text.clone())
        .collect();
    assert!(
        !private_texts.is_empty(),
        "本局应至少有一条私密事件，否则用例没有意义"
    );
    for text in &private_texts {
        assert!(
            !ctx.public_log.iter().any(|line| line == text),
            "AI prompt 混入了非公开事件：{text}"
        );
    }
    // 公开事件必须还在（否则 AI 失去推理依据）。
    assert!(
        ctx.public_log
            .iter()
            .any(|line| line.contains("天黑请闭眼")),
        "公开事件不应被一起过滤掉：{:?}",
        ctx.public_log
    );
}
