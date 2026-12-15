//! `vote.pk_tie_result` 的接线测试：PK 再次平票时，`no_exile` 与 `random` 的行为差异。

use werewolf_core::GameError;
use werewolf_core::{Action, GameState, Phase, PkTie, Seat, board::by_id};

fn twelve() -> GameState {
    let mut state = GameState::new(by_id("twelve_guard").expect("twelve_guard"), 99);
    for seat in 1..=12 {
        state.apply(Action::Join { seat }).expect("入座");
    }
    state.apply(Action::Start { seed: 7 }).expect("开局");
    state
}

/// 把状态推进到 `Voting`（只按 Advance，不产生死亡）。
fn advance_to(state: &mut GameState, phase: Phase) {
    for _ in 0..80 {
        if state.phase() == phase {
            return;
        }
        state.apply(Action::Advance).expect("推进");
    }
    panic!("未能推进到 {phase:?}，当前 {:?}", state.phase());
}

/// 12 人 6:6 平票 → PK → 再次 6:6 平票；返回（第一次平票的两个候选人）。
fn double_tie(state: &mut GameState) -> (Seat, Seat) {
    advance_to(state, Phase::Voting);
    let alive: Vec<Seat> = state
        .players()
        .iter()
        .filter(|p| p.alive)
        .map(|p| p.seat)
        .collect();
    let (a, b) = (alive[0], alive[1]);
    let others: Vec<Seat> = alive
        .iter()
        .copied()
        .filter(|s| *s != a && *s != b)
        .collect();
    for (i, seat) in others.iter().enumerate() {
        let target = if i < 5 { a } else { b };
        state
            .apply(Action::Vote {
                seat: *seat,
                target: Some(target),
            })
            .expect("票");
    }
    // 候选人互投：a→b、b→a，合计 6:6。
    state
        .apply(Action::Vote {
            seat: a,
            target: Some(b),
        })
        .expect("票");
    state
        .apply(Action::Vote {
            seat: b,
            target: Some(a),
        })
        .expect("票");
    state.apply(Action::Advance).expect("关票");
    advance_to(state, Phase::PkVoting);
    let pk: Vec<Seat> = state.pk_candidates().to_vec();
    assert_eq!(pk.len(), 2);
    // PK 轮：仍 6:6。
    let alive: Vec<Seat> = state
        .players()
        .iter()
        .filter(|p| p.alive)
        .map(|p| p.seat)
        .collect();
    let others: Vec<Seat> = alive
        .iter()
        .copied()
        .filter(|s| *s != pk[0] && *s != pk[1])
        .collect();
    for (i, seat) in others.iter().enumerate() {
        let target = if i < 5 { pk[0] } else { pk[1] };
        state
            .apply(Action::Vote {
                seat: *seat,
                target: Some(target),
            })
            .expect("PK 票");
    }
    // PK 当事人不能投票（否则能给自己补票造二次平票，J-3）。
    for seat in [pk[0], pk[1]] {
        assert_eq!(
            state.apply(Action::Vote {
                seat,
                target: Some(if seat == pk[0] { pk[1] } else { pk[0] }),
            }),
            Err(GameError::NotAble(seat)),
            "PK 当事人 {seat} 号不应能投票"
        );
    }
    state.apply(Action::Advance).expect("关 PK 票");
    (pk[0], pk[1])
}

#[test]
fn pk_tie_no_exile_keeps_everyone() {
    let mut state = twelve();
    state.set_pk_tie(PkTie::NoExile);
    double_tie(&mut state);
    let dead: Vec<Seat> = state
        .players()
        .iter()
        .filter(|p| !p.alive)
        .map(|p| p.seat)
        .collect();
    assert!(dead.is_empty(), "no_exile：不应有人出局，实际 {dead:?}");
}

#[test]
fn pk_tie_random_exiles_one_candidate() {
    let mut state = twelve();
    state.set_pk_tie(PkTie::Random);
    let (a, b) = double_tie(&mut state);
    let dead: Vec<Seat> = state
        .players()
        .iter()
        .filter(|p| !p.alive)
        .map(|p| p.seat)
        .collect();
    assert_eq!(dead.len(), 1, "random：恰好一人出局，实际 {dead:?}");
    assert!(
        dead[0] == a || dead[0] == b,
        "random：出局者必须是 PK 候选人"
    );
}
