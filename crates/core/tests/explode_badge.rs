//! 自爆者是警长：先走警徽移交，再入夜（`BadgeResume::Night`）。

use werewolf_core::{Action, BadgeMode, GameState, Phase, Role, Seat, board::by_id};

fn state() -> GameState {
    let mut s = GameState::new(by_id("six").expect("six"), 99);
    s.set_sheriff(true, BadgeMode::Transfer, 1500);
    for seat in 1..=6 {
        s.apply(Action::Join { seat }).expect("入座");
    }
    s.apply(Action::Start { seed: 5 }).expect("开局");
    s
}

fn seat_of(s: &GameState, role: Role) -> Seat {
    s.players()
        .iter()
        .find(|p| p.alive && p.role == role)
        .expect("角色")
        .seat
}

fn elect_sheriff(s: &mut GameState, candidate: Seat) {
    // 夜内按段推进：空过守卫/狼/预言家/女巫各段，直到天亮后的警长竞选。
    let mut night = 0;
    while s.phase() != Phase::SheriffRun {
        s.apply(Action::Advance).expect("推进到警长竞选");
        night += 1;
        assert!(night < 20, "夜段推进卡住：{:?}", s.phase());
    }
    s.apply(Action::SheriffRun {
        seat: candidate,
        run: true,
    })
    .expect("上警");
    // 报名阶段结束 → 竞选发言 → 投票。
    let mut guard = 0;
    while s.phase() != Phase::SheriffVoting {
        s.apply(Action::Advance).expect("推进竞选");
        guard += 1;
        assert!(guard < 20, "竞选流程卡住：{:?}", s.phase());
    }
    for seat in 1..=6 {
        if seat != candidate {
            s.apply(Action::Vote {
                seat,
                target: Some(candidate),
            })
            .expect("投警长");
        }
    }
    s.apply(Action::Advance).expect("关闭警长投票");
    assert_eq!(s.sheriff(), Some(candidate), "候选人应当选");
}

#[test]
fn exploded_sheriff_transfers_badge_then_night() {
    let mut s = state();
    let wolf = seat_of(&s, Role::Wolf);
    elect_sheriff(&mut s, wolf);
    // 进入白天发言并让警长自爆。
    let mut guard = 0;
    while s.phase() != Phase::Speaking {
        s.apply(Action::Advance).expect("进入发言");
        guard += 1;
        assert!(guard < 30, "未进入发言：{:?}", s.phase());
    }
    s.apply(Action::SelfExplode { seat: wolf }).expect("自爆");
    assert_eq!(s.phase(), Phase::Badge, "警长自爆应先进入警徽阶段");
    assert_eq!(s.pending_badge(), Some(wolf));
    let heir = s
        .players()
        .iter()
        .find(|p| p.alive && p.role == Role::Villager)
        .expect("村民")
        .seat;
    s.apply(Action::BadgeTransfer {
        from: wolf,
        to: Some(heir),
    })
    .expect("移交警徽");
    assert_eq!(s.sheriff(), Some(heir), "警徽应移交给继任者");
    assert_eq!(s.phase(), Phase::Night, "处理完警徽后直接入夜");
    assert!(
        !s.players()
            .iter()
            .find(|p| p.seat == wolf)
            .expect("玩家")
            .alive
    );
}
