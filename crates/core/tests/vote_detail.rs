//! 投票结算前必须公示票型（参照 ASTR 插件的投票结果消息）。

use werewolf_core::{Action, GameState, Phase, Role, by_id};

#[test]
fn vote_detail_is_announced_before_result() {
    let mut state = GameState::new(by_id("six").expect("six"), 99);
    for seat in 1..=6 {
        state.apply(Action::Join { seat }).expect("入座");
    }
    state.apply(Action::Start { seed: 3 }).expect("开局");

    // 空过夜段 → 白天发言全部跳过 → 投票
    let mut guard = 0;
    while state.phase() == Phase::Night {
        state.apply(Action::Advance).expect("夜段推进");
        guard += 1;
        assert!(guard < 10);
    }
    while state.phase() == Phase::Speaking {
        state.apply(Action::Advance).expect("换发言");
    }
    assert_eq!(state.phase(), Phase::Voting);

    let alive: Vec<u8> = state
        .players()
        .iter()
        .filter(|p| p.alive)
        .map(|p| p.seat)
        .collect();
    // 除最后一人外都投第一人（制造明确放逐）。
    let target = alive[0];
    for &seat in &alive[1..] {
        if seat == target {
            continue;
        }
        state
            .apply(Action::Vote {
                seat,
                target: Some(target),
            })
            .expect("投票");
    }
    state.apply(Action::Advance).expect("结算");

    let detail = state
        .events()
        .iter()
        .find(|ev| ev.kind == "vote_detail")
        .expect("应有票型公示");
    assert!(detail.text.starts_with("票型："), "{}", detail.text);
    assert!(
        detail.text.contains("→"),
        "票型应含投票人→目标：{}",
        detail.text
    );
    assert!(
        state
            .players()
            .iter()
            .any(|p| p.role == Role::Wolf && !p.alive)
            || state.players().iter().filter(|p| p.alive).count() < alive.len(),
        "应有一人被放逐"
    );
}
