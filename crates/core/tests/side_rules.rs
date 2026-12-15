//! `witch.*` / `hunter.*` 细则的接线测试。

use werewolf_core::{
    Action, GameError, GameState, NightStage, Role, Seat, SideRules, board::by_id,
};

const BOARD: &str = "twelve_guard";

fn state() -> GameState {
    let mut state = GameState::new(by_id(BOARD).expect(BOARD), 99);
    for seat in 1..=12 {
        state.apply(Action::Join { seat }).expect("入座");
    }
    state.apply(Action::Start { seed: 7 }).expect("开局");
    state
}

fn seat_of(state: &GameState, role: Role) -> Seat {
    state
        .players()
        .iter()
        .find(|p| p.alive && p.role == role)
        .expect("角色存在")
        .seat
}

fn to_stage(state: &mut GameState, stage: NightStage) {
    let mut guard = 0;
    while state.phase() == werewolf_core::Phase::Night && state.night_stage() != stage {
        state.apply(Action::Advance).expect("夜段推进");
        guard += 1;
        assert!(guard < 10, "夜段推进卡住");
    }
}

fn villager(state: &GameState) -> Seat {
    state
        .players()
        .iter()
        .find(|p| p.alive && p.role == Role::Villager)
        .expect("村民")
        .seat
}

#[test]
fn self_save_first_night_toggle() {
    let mut off = state();
    off.set_side_rules(SideRules {
        self_save_first_night: false,
        ..SideRules::default()
    });
    let witch = seat_of(&off, Role::Witch);
    to_stage(&mut off, NightStage::Wolf);
    off.apply(Action::WolfKill {
        seat: seat_of(&off, Role::Wolf),
        target: Some(witch),
    })
    .expect("刀女巫");
    to_stage(&mut off, NightStage::WitchSave);
    assert_eq!(
        off.apply(Action::WitchHeal { seat: witch }),
        Err(GameError::WitchLimit),
        "首夜自救被关闭时必须拒绝"
    );
    // 再换一局：默认开启 → 允许。
    let mut on = state();
    let witch = seat_of(&on, Role::Witch);
    to_stage(&mut on, NightStage::Wolf);
    on.apply(Action::WolfKill {
        seat: seat_of(&on, Role::Wolf),
        target: Some(witch),
    })
    .expect("刀女巫");
    to_stage(&mut on, NightStage::WitchSave);
    on.apply(Action::WitchHeal { seat: witch })
        .expect("默认首夜可自救");
}

#[test]
fn both_potions_toggle() {
    fn can_use_both(rules: SideRules) -> bool {
        let mut s = state();
        s.set_side_rules(rules);
        let witch = seat_of(&s, Role::Witch);
        let target = villager(&s);
        to_stage(&mut s, NightStage::Wolf);
        s.apply(Action::WolfKill {
            seat: seat_of(&s, Role::Wolf),
            target: Some(villager(&s)),
        })
        .expect("刀");
        to_stage(&mut s, NightStage::WitchSave);
        s.apply(Action::WitchHeal { seat: witch }).expect("救");
        s.apply(Action::WitchPoison {
            seat: witch,
            target,
        })
        .is_ok()
    }
    assert!(!can_use_both(SideRules::default()), "默认同夜不可双药");
    assert!(
        can_use_both(SideRules {
            both_potions_same_night: true,
            ..SideRules::default()
        }),
        "开启后同夜可双药"
    );
}

#[test]
fn hunter_poison_shoot_toggle() {
    fn pending_after_poison(rules: SideRules) -> Option<Seat> {
        let mut s = state();
        s.set_side_rules(rules);
        let hunter = seat_of(&s, Role::Hunter);
        to_stage(&mut s, NightStage::WitchPoison);
        s.apply(Action::WitchPoison {
            seat: seat_of(&s, Role::Witch),
            target: hunter,
        })
        .expect("毒猎人");
        s.pending_hunter()
    }
    assert_eq!(
        pending_after_poison(SideRules::default()),
        None,
        "默认被毒不可开枪"
    );
    // J-1：只断言「挂起了」不够——真正开枪必须成功，否则全房间永久停在 Dawn。
    for rules in [
        SideRules::default(),
        SideRules {
            hunter_poison_shoot: true,
            ..SideRules::default()
        },
    ] {
        let mut s = state();
        s.set_side_rules(rules);
        let hunter = seat_of(&s, Role::Hunter);
        to_stage(&mut s, NightStage::WitchPoison);
        s.apply(Action::WitchPoison {
            seat: seat_of(&s, Role::Witch),
            target: hunter,
        })
        .expect("毒猎人");
        if s.pending_hunter().is_none() {
            continue;
        }
        let victim = s
            .alive_seats()
            .into_iter()
            .find(|x| *x != hunter)
            .expect("活人");
        s.apply(Action::HunterShoot {
            seat: hunter,
            target: Some(victim),
        })
        .expect("挂了 pending_hunter 就必须能真开枪");
        assert!(s.pending_hunter().is_none(), "开枪后释放挂起");
    }
    assert!(
        pending_after_poison(SideRules {
            hunter_poison_shoot: true,
            ..SideRules::default()
        })
        .is_some(),
        "开启后被毒可开枪"
    );
}
