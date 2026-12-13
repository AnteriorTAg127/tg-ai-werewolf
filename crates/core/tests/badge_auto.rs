//! A2：警徽自动移交（下一位存活座位）。

use werewolf_core::{Action, BadgeMode, GameState, Phase, Role, Seat, board::by_id};

fn state() -> GameState {
    let mut s = GameState::new(by_id("six").expect("six"), 99);
    s.set_sheriff(true, BadgeMode::Transfer, 1500);
    s.set_sheriff_badge_auto(true);
    for seat in 1..=6 {
        s.apply(Action::Join { seat }).expect("入座");
    }
    s.apply(Action::Start { seed: 5 }).expect("开局");
    s
}

fn elect(s: &mut GameState, candidate: Seat) {
    // 夜内现在按段推进（守卫→狼→预言家→女巫），空过所有夜段直到天亮/警长竞选。
    let mut guard = 0;
    while s.phase() != Phase::SheriffRun {
        s.apply(Action::Advance).expect("推进到警长竞选");
        guard += 1;
        assert!(guard < 20, "phase={:?}", s.phase());
    }
    s.apply(Action::SheriffRun {
        seat: candidate,
        run: true,
    })
    .expect("上警");
    let mut guard = 0;
    while s.phase() != Phase::SheriffVoting {
        s.apply(Action::Advance).expect("竞选推进");
        guard += 1;
        assert!(guard < 20);
    }
    for seat in 1..=6 {
        if seat != candidate {
            s.apply(Action::Vote {
                seat,
                target: Some(candidate),
            })
            .expect("投票");
        }
    }
    s.apply(Action::Advance).expect("开票");
    assert_eq!(s.sheriff(), Some(candidate));
}

#[test]
fn badge_auto_transfers_to_next_alive_without_badge_phase() {
    let mut s = state();
    let wolf = s
        .players()
        .iter()
        .find(|p| p.alive && p.role == Role::Wolf)
        .expect("狼")
        .seat;
    elect(&mut s, wolf);
    let mut guard = 0;
    while s.phase() != Phase::Speaking {
        s.apply(Action::Advance).expect("推进");
        guard += 1;
        assert!(guard < 30, "phase={:?}", s.phase());
    }
    let expected = (1..=6)
        .map(|k| (wolf + k - 1) % 6 + 1)
        .find(|seat| *seat != wolf)
        .expect("继任者");
    s.apply(Action::SelfExplode { seat: wolf }).expect("自爆");
    assert_eq!(s.phase(), Phase::Night, "自动移交后直接入夜，不弹警徽阶段");
    assert_eq!(s.sheriff(), Some(expected), "应自动移交给下一位存活座位");
}

#[test]
fn order_left_starts_from_sheriff_left() {
    let mut s = state();
    s.set_sheriff_order(werewolf_core::SheriffOrder::Left);
    elect(&mut s, 5);
    let mut seen = Vec::new();
    let mut guard = 0;
    while s.phase() == Phase::Speaking {
        seen.extend(s.speaker());
        s.apply(Action::Advance).expect("下一位");
        guard += 1;
        assert!(guard < 20);
    }
    assert_eq!(seen, vec![6, 1, 2, 3, 4, 5]);
}

#[test]
fn order_right_starts_from_sheriff_right() {
    let mut s = state();
    s.set_sheriff_order(werewolf_core::SheriffOrder::Right);
    elect(&mut s, 5);
    let mut seen = Vec::new();
    let mut guard = 0;
    while s.phase() == Phase::Speaking {
        seen.extend(s.speaker());
        s.apply(Action::Advance).expect("下一位");
        guard += 1;
        assert!(guard < 20);
    }
    assert_eq!(seen, vec![4, 3, 2, 1, 6, 5]);
}

#[test]
fn badge_destroy_still_resumes_the_day_flow() {
    let mut s = GameState::new(by_id("six").expect("six"), 99);
    s.set_sheriff(true, BadgeMode::Destroy, 1500);
    for seat in 1..=6 {
        s.apply(Action::Join { seat }).expect("入座");
    }
    s.apply(Action::Start { seed: 5 }).expect("开局");
    let wolf = s
        .players()
        .iter()
        .find(|p| p.alive && p.role == Role::Wolf)
        .expect("狼")
        .seat;
    elect(&mut s, wolf);
    let mut guard = 0;
    while s.phase() != Phase::Speaking {
        s.apply(Action::Advance).expect("推进");
        guard += 1;
        assert!(guard < 30, "phase={:?}", s.phase());
    }
    s.apply(Action::SelfExplode { seat: wolf }).expect("自爆");
    assert_eq!(s.phase(), Phase::Night, "撕毁警徽后应正常入夜");
    assert_eq!(s.sheriff(), None);
}
