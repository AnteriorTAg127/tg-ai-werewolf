//! 审计 A-2 的回归：夜间跳过的分段不得向狼队/公屏泄漏「女巫是否存在、是否还有药」。

use werewolf_core::{Action, GameState, Phase, Visibility, board};

fn state_with(id: &str, seed: u64) -> GameState {
    let board = board::by_id(id).expect("内置板子");
    let mut state = GameState::new(board, 7);
    for seat in 1..=state.board().seats() {
        state.apply(Action::Join { seat }).expect("入座");
    }
    state.apply(Action::Start { seed }).expect("开局");
    state
}

/// 狼人在夜里看到的每一行都不能出现「女巫」。
#[test]
fn wolf_never_sees_witch_hints() {
    for seed in 0..24 {
        let state = state_with("nine", seed);
        let wolf_text = state
            .events()
            .iter()
            .filter(|ev| matches!(ev.visibility, Visibility::Wolves))
            .map(|ev| ev.text.clone())
            .collect::<Vec<_>>();
        assert!(!wolf_text.is_empty(), "狼队至少要收到自己的行动提示");
        for text in &wolf_text {
            assert!(
                !text.contains("女巫"),
                "seed={seed} 狼队收到了女巫相关事件：{text}"
            );
        }
    }
}

/// 公屏（Public）在夜里只能是「第 N 夜 · 某段」和天亮死讯。
#[test]
fn public_night_events_are_stage_only() {
    for seed in 0..24 {
        let state = state_with("nine", seed);
        let public = state
            .events()
            .iter()
            .filter(|ev| matches!(ev.visibility, Visibility::Public))
            .filter(|ev| ev.kind == "night_stage" || ev.kind == "night_prompt")
            .map(|ev| ev.text.clone())
            .collect::<Vec<_>>();
        for text in &public {
            assert!(
                !text.contains("预言家") && !text.contains("守卫") && !text.contains("女巫"),
                "seed={seed} 公屏泄漏了夜间角色：{text}"
            );
        }
        assert_eq!(state.phase(), Phase::Night);
    }
}
