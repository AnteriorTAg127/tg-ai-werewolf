//! 审计 A-1 / A-4 / A-9 / A-13 的回归：大厅期与「挂起」期间的动作门控。

use werewolf_core::{Action, DeathCause, GameError, GameState, Phase, Role, Seat, board};

fn lobby(id: &str) -> GameState {
    let board = board::by_id(id).expect("内置板子");
    let mut state = GameState::new(board, 7);
    for seat in 1..=state.board().seats() {
        state.apply(Action::Join { seat }).expect("入座");
    }
    state
}

fn role_seat(state: &GameState, role: Role) -> Seat {
    (1..=state.board().seats())
        .find(|s| state.player(*s).map(|p| p.role) == Some(role))
        .unwrap_or_else(|| panic!("找不到 {role:?}"))
}

/// A-1：大厅里 `Draw` 必须被拒，且大厅还能正常开局。
#[test]
fn draw_in_lobby_is_rejected() {
    let mut state = lobby("six");
    let err = state.apply(Action::Draw).expect_err("大厅不能平局");
    assert!(matches!(err, GameError::StalePhase { .. }), "{err:?}");
    assert_eq!(state.phase(), Phase::Lobby);
    state
        .apply(Action::Start { seed: 3 })
        .expect("大厅仍可开局");
}

/// A-13：终局后所有挂起字段清空，展示层不会看到「终局了还欠开枪」。
#[test]
fn finish_clears_pending_state() {
    let mut state = lobby("six");
    state.apply(Action::Start { seed: 9 }).expect("开局");
    state.apply(Action::Draw).expect("局内可以平局");
    assert_eq!(state.phase(), Phase::Finished);
    assert_eq!(state.pending_hunter(), None);
    assert_eq!(state.pending_badge(), None);
    assert_eq!(state.speaker(), None);
}

/// A-9：已死座位不能被投出去（否则会出现「尸体遗言/尸体开枪」）。
#[test]
fn vote_for_dead_seat_is_rejected() {
    // 手工造一个死人：6 人板开一局，然后用夜晚的刀口把某个人写死。
    let mut state = lobby("six");
    state.apply(Action::Start { seed: 5 }).expect("开局");
    let wolf = role_seat(&state, Role::Wolf);
    let victim = (1..=6).find(|s| *s != wolf).expect("有别人");

    // 夜里狼刀 victim，其余夜段用 Advance 跳过（没人行动）。
    let _ = state.apply(Action::WolfKill {
        seat: wolf,
        target: Some(victim),
    });
    for _ in 0..10 {
        if state.phase() != Phase::Night {
            break;
        }
        let _ = state.apply(Action::Advance);
    }
    if state.player(victim).is_some_and(|p| p.alive) {
        return; // 被救/被守：本用例不适用
    }

    // 推进到投票。
    for _ in 0..40 {
        match state.phase() {
            Phase::Voting => break,
            Phase::Night | Phase::Finished | Phase::Lobby => break,
            _ => {
                let _ = state.apply(Action::Advance);
            }
        }
    }
    assert_eq!(state.phase(), Phase::Voting, "应当进入投票");
    let voter = (1..=6)
        .find(|s| state.player(*s).is_some_and(|p| p.alive && p.can_vote))
        .expect("有可投票者");
    if voter == victim {
        return;
    }
    let err = state
        .apply(Action::Vote {
            seat: voter,
            target: Some(victim),
        })
        .expect_err("不能投已经死了的人");
    assert!(matches!(err, GameError::InvalidTarget(_)), "{err:?}");
    let _ = DeathCause::Shot;
}
