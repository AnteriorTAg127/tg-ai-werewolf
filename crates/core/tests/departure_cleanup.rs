//! 退群清理：走掉的人不能在牌桌上留下**悬空引用**。
//!
//! 历史事故族：`/leave` 只把 `left` 置 true，`pending_hunter` / `pending_badge` /
//! `sheriff` / 上警名单 / PK 名单 / 票箱 里还留着他的座位号。只要轮到那个分支，
//! `advance` 就会一直回「等 N 号行动」，而 N 号人已经不在了 —— 整局卡死到超时。

use werewolf_core::{Action, GameState, Phase, board::by_id};

fn nine(seed: u64) -> GameState {
    let mut state = GameState::new(by_id("nine").expect("nine 板子"), 99);
    for seat in 1..=9 {
        state.apply(Action::Join { seat }).expect("入座");
    }
    state.apply(Action::Start { seed }).expect("开局");
    state
}

/// 空过夜内所有分段，结算到天亮。
fn settle_night(state: &mut GameState) {
    let mut guard = 0;
    while state.phase() == Phase::Night {
        state.apply(Action::Advance).expect("夜段推进");
        guard += 1;
        assert!(guard < 12, "夜段推进死循环");
    }
}

/// 白天：让当前发言人逐个 `/end`，进入投票再全员弃票，直到进入下一夜或终局。
fn run_day(state: &mut GameState) {
    let mut guard = 0;
    while matches!(
        state.phase(),
        Phase::Speaking | Phase::PkSpeaking | Phase::LastWords | Phase::Voting | Phase::PkVoting
    ) {
        if state.phase() == Phase::Voting || state.phase() == Phase::PkVoting {
            state.apply(Action::Advance).expect("关票");
        } else {
            state.apply(Action::Advance).expect("结束发言");
        }
        guard += 1;
        assert!(guard < 60, "白天推进死循环");
    }
}

/// 局中退群后，夜间流程仍必须能跑完。
#[test]
fn leaving_mid_game_does_not_wedge_the_night() {
    let mut state = nine(7);
    state
        .apply(Action::Leave { seat: 3 })
        .expect("局中退群应被接受");
    assert!(
        state.player(3).is_some_and(|p| !p.alive && p.left),
        "退群者必须被标成弃权/出局"
    );
    settle_night(&mut state);
    assert_ne!(state.phase(), Phase::Night, "退群不该卡在夜里");
}

/// 退群者如果正是发言人：发言权必须立刻转走，不能等他 `/end`。
#[test]
fn leaving_while_speaking_releases_the_mic() {
    let mut state = nine(11);
    settle_night(&mut state);
    run_day(&mut state);
    settle_night(&mut state);
    let speaker = state.speaker();
    if let Some(seat) = speaker {
        state.apply(Action::Leave { seat }).expect("退群");
        assert!(state.speaker() != Some(seat), "退群者不能继续占着发言权");
    }
}

/// 退群不该产生「幽灵票」：此后每一天都还能推进（不会永远停在投票）。
#[test]
fn leaving_does_not_stall_voting_across_days() {
    let mut state = nine(13);
    state.set_max_days(6);
    state.apply(Action::Leave { seat: 5 }).expect("退群");
    let mut days = 0;
    // 满编 9 人板在「全员空过」的极端下会把每个白天都耗光，天数上限 12，
    // 这里跑到 20 轮仍不收场才算真卡死。
    while !state.phase().is_terminal() && days < 20 {
        if state.phase() == Phase::Night {
            settle_night(&mut state);
        } else {
            run_day(&mut state);
        }
        days += 1;
    }
    // 必须收场（胜负或 `max_days` 平局），绝不能无限循环。
    assert!(
        state.phase().is_terminal(),
        "有人退群后仍必须能靠天数上限收场，实际 {:?}（跑了 {days} 天）",
        state.phase()
    );
}
