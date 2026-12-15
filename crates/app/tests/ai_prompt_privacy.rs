//! 历史事故：`build_context` 的 `public_log` 直接取 `GameState::events()` 的**全部**事件文案，
//! 而 `GameEvent.text` 是法官视角文案——里面写着「狼人刀了 5 号」「预言家查验 3 号是狼人」。
//! 结果 AI 在自己的 prompt 里能读到别人的夜间私密信息（等于上帝视角）。
//!
//! 判定：AI 的 prompt 里只能出现群里真的公开过的内容。

mod probe_common;

use probe_common::*;
use werewolf_core::Visibility;

/// 等到 AI 完成夜间动作产生私密事件；A2 之后 /start 的 settle 可能已经
/// 把阶段推进到白天/投票，所以按事件而不是按当前阶段判断。
fn has_private_events(room: &werewolf_app::Room<RecordingBot>) -> bool {
    room.table()
        .state()
        .events()
        .iter()
        .any(|ev| !matches!(ev.visibility, Visibility::Public))
}

#[test]
fn ai_prompt_only_contains_public_events() {
    let (mut room, _bot) = room_with("six", -9100, human_timings(), None, true, 6, false);
    let _ = ok_text(room.handle(admin("/start")));
    assert!(room.table().state().day() >= 1, "应已开局");
    assert!(
        has_private_events(&room),
        "AI 夜间动作应产生私密事件，否则用例没有意义"
    );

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
