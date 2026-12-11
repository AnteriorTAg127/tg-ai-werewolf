//! 狼人自爆（`wolf.self_explode_enabled`，A30）：白天发言/投票阶段自爆 → 本日直接入夜。

use werewolf_core::{Action, GameError, GameState, Phase, Role, Seat, SideRules, board::by_id};

fn state() -> GameState {
    let mut s = GameState::new(by_id("six").expect("six"), 99);
    for seat in 1..=6 {
        s.apply(Action::Join { seat }).expect("入座");
    }
    s.apply(Action::Start { seed: 3 }).expect("开局");
    s
}

fn seat_of(s: &GameState, role: Role) -> Seat {
    s.players()
        .iter()
        .find(|p| p.alive && p.role == role)
        .expect("角色存在")
        .seat
}

fn to_speaking(s: &mut GameState) {
    s.apply(Action::Advance).expect("天亮");
    s.apply(Action::Advance).expect("发言");
    assert_eq!(s.phase(), Phase::Speaking);
}

#[test]
fn wolf_explodes_and_night_falls() {
    let mut s = state();
    let wolf = seat_of(&s, Role::Wolf);
    to_speaking(&mut s);
    let day = s.day();
    s.apply(Action::SelfExplode { seat: wolf }).expect("自爆");
    assert_eq!(s.phase(), Phase::Night, "自爆后直接入夜");
    assert_eq!(s.day(), day + 1, "入夜后进入下一天");
    assert!(
        !s.players()
            .iter()
            .find(|p| p.seat == wolf)
            .expect("玩家")
            .alive,
        "自爆者出局"
    );
    assert!(
        s.events()
            .iter()
            .any(|e| e.text.contains("自爆") && e.text.contains("入夜")),
        "应有公开自爆播报"
    );
}

#[test]
fn explode_rejected_at_night_and_by_non_wolf() {
    let mut s = state();
    let wolf = seat_of(&s, Role::Wolf);
    assert_eq!(
        s.apply(Action::SelfExplode { seat: wolf }),
        Err(GameError::StalePhase {
            expected: Phase::Speaking,
            actual: Phase::Night
        })
    );
    to_speaking(&mut s);
    let villager = s
        .players()
        .iter()
        .find(|p| p.alive && p.role == Role::Villager)
        .expect("村民")
        .seat;
    assert!(matches!(
        s.apply(Action::SelfExplode { seat: villager }),
        Err(GameError::WrongRole { .. })
    ));
}

#[test]
fn explode_disabled_by_config() {
    let mut s = state();
    s.set_side_rules(SideRules {
        self_explode_enabled: false,
        ..SideRules::default()
    });
    let wolf = seat_of(&s, Role::Wolf);
    to_speaking(&mut s);
    assert_eq!(
        s.apply(Action::SelfExplode { seat: wolf }),
        Err(GameError::SelfExplodeDisabled)
    );
    assert!(
        s.players()
            .iter()
            .find(|p| p.seat == wolf)
            .expect("玩家")
            .alive
    );
}
