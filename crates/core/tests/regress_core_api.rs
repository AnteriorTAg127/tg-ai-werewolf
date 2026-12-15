//! A10/R9 回归：AI 调度所需的合法动作/待行动者 API，以及终局后重置回合。

use werewolf_core::{Action, GameState, NightStage, Phase, Role, SideRules, board::by_id};

fn boot() -> GameState {
    let mut s = GameState::new(by_id("nine").expect("nine"), 99);
    for seat in 1..=9 {
        s.apply(Action::Join { seat }).expect("join");
    }
    s.apply(Action::Start { seed: 5 }).expect("start");
    s
}

#[test]
fn pending_actors_and_legal_actions_track_wolf_stage() {
    let mut s = boot();
    assert_eq!(s.night_stage(), NightStage::Wolf);
    let wolves: Vec<u8> = s
        .players()
        .iter()
        .filter(|p| p.alive && p.role == Role::Wolf)
        .map(|p| p.seat)
        .collect();
    assert_eq!(s.pending_actors(), wolves, "初始等待所有存活狼人");
    let first = wolves[0];
    let legal = s.legal_actions(first);
    assert!(legal.contains(&Action::Pass { seat: first }));
    assert!(legal.contains(&Action::WolfKill {
        seat: first,
        target: None
    }));
    assert!(legal.contains(&Action::Advance));
    let targets = s.legal_targets(first);
    assert!(!targets.is_empty());
    assert!(targets.iter().all(|t| !wolves.contains(t)), "不能刀队友");
    assert!(!targets.contains(&first));

    s.apply(Action::WolfKill {
        seat: first,
        target: Some(targets[0]),
    })
    .expect("first wolf");
    assert!(!s.pending_actors().contains(&first), "已行动狼不再待办");
    for w in &wolves[1..] {
        s.apply(Action::Pass { seat: *w }).expect("pass wolf");
    }
    assert_eq!(s.night_stage(), NightStage::Seer, "全部狼弃权也推进");
    let seer = s
        .players()
        .iter()
        .find(|p| p.alive && p.role == Role::Seer)
        .map(|p| p.seat)
        .expect("seer");
    assert_eq!(s.pending_actors(), vec![seer]);
    assert!(s.legal_actions(seer).contains(&Action::Pass { seat: seer }));
}

#[test]
fn legal_actions_are_empty_for_unrelated_or_dead_seats() {
    let mut s = boot();
    let seer = s
        .players()
        .iter()
        .find(|p| p.role == Role::Seer)
        .map(|p| p.seat)
        .expect("seer");
    // 狼人段里预言家没有可选动作。
    assert!(s.legal_actions(seer).is_empty());
    let victim = s
        .players()
        .iter()
        .find(|p| p.role == Role::Villager)
        .map(|p| p.seat)
        .expect("villager");
    s.apply(Action::Leave { seat: victim }).expect("leave");
    assert!(s.legal_actions(victim).is_empty());
    assert!(s.legal_targets(victim).is_empty());
}

#[test]
fn finished_reset_is_the_only_way_back_to_lobby() {
    let mut s = boot();
    assert!(s.reset_for_next_round().is_err(), "进行中不能重置回合");
    s.apply(Action::Draw).expect("draw");
    assert_eq!(s.phase(), Phase::Finished);
    assert!(s.events().iter().any(|e| e.text.contains("平局")));
    s.reset_for_next_round().expect("reset");
    assert_eq!(s.phase(), Phase::Lobby);
    assert_eq!(s.day(), 0);
    assert_eq!(s.players().len(), 9);
    assert!(s.events().is_empty(), "重置后不能保留上一局事件");
    // Join 仅 Lobby：离座后可重新入座，能再次开局。
    s.apply(Action::Leave { seat: 1 }).expect("lobby leave");
    s.apply(Action::Join { seat: 1 }).expect("lobby join");
    s.apply(Action::Start { seed: 6 }).expect("restart");
    assert_eq!(s.phase(), Phase::Night);
}

fn role_seat(s: &GameState, role: Role) -> u8 {
    s.players()
        .iter()
        .find(|p| p.alive && p.role == role)
        .map(|p| p.seat)
        .expect("role present")
}

fn advance_to_night_stage(s: &mut GameState, stage: NightStage) {
    let mut guard = 0;
    while s.phase() == Phase::Night && s.night_stage() != stage {
        s.apply(Action::Advance).expect("advance night");
        guard += 1;
        assert!(guard < 8, "night stage stuck");
    }
    assert_eq!(s.night_stage(), stage);
}

fn assert_pass_and_advance(s: &GameState, seat: u8) {
    let legal = s.legal_actions(seat);
    assert!(
        legal.contains(&Action::Pass { seat }),
        "Pass must remain legal"
    );
    assert!(
        legal.contains(&Action::Advance),
        "Advance must remain legal"
    );
}

#[test]
fn witch_heal_legal_action_respects_self_save_and_double_potion_rules() {
    // 女巫被刀、关闭首夜自救：WitchHeal 不可合法，但 Pass/Advance 仍在。
    let mut s = boot();
    let witch = role_seat(&s, Role::Witch);
    let wolf = role_seat(&s, Role::Wolf);
    s.set_side_rules(SideRules {
        self_save_first_night: false,
        ..SideRules::default()
    });
    s.apply(Action::WolfKill {
        seat: wolf,
        target: Some(witch),
    })
    .expect("wolf kill witch");
    advance_to_night_stage(&mut s, NightStage::WitchSave);
    assert!(
        !s.legal_actions(witch)
            .iter()
            .any(|a| matches!(a, Action::WitchHeal { .. })),
        "不能自救时不应给出 WitchHeal"
    );
    assert_pass_and_advance(&s, witch);

    // 默认首夜可自救：同一局面下 WitchHeal 应合法。
    let mut s = boot();
    let witch = role_seat(&s, Role::Witch);
    let wolf = role_seat(&s, Role::Wolf);
    s.apply(Action::WolfKill {
        seat: wolf,
        target: Some(witch),
    })
    .expect("wolf kill witch");
    advance_to_night_stage(&mut s, NightStage::WitchSave);
    assert!(
        s.legal_actions(witch)
            .contains(&Action::WitchHeal { seat: witch }),
        "默认首夜允许自救"
    );

    // 同一夜已救、禁止双开：解药段之后的毒药动作不合法。
    let mut s = boot();
    let witch = role_seat(&s, Role::Witch);
    let wolf = role_seat(&s, Role::Wolf);
    let victim = role_seat(&s, Role::Villager);
    s.apply(Action::WolfKill {
        seat: wolf,
        target: Some(victim),
    })
    .expect("wolf kill");
    advance_to_night_stage(&mut s, NightStage::WitchSave);
    s.apply(Action::WitchHeal { seat: witch }).expect("heal");
    assert_eq!(s.night_stage(), NightStage::WitchPoison);
    let legal = s.legal_actions(witch);
    assert!(
        !legal
            .iter()
            .any(|a| matches!(a, Action::WitchPoison { .. })),
        "同夜已救且不允许双开时不应给出 WitchPoison"
    );
    assert_pass_and_advance(&s, witch);

    // 开启同夜双药：同一局面下仍可毒，且绝不能毒自己。
    let mut s = boot();
    let witch = role_seat(&s, Role::Witch);
    let wolf = role_seat(&s, Role::Wolf);
    let victim = role_seat(&s, Role::Villager);
    s.set_side_rules(SideRules {
        both_potions_same_night: true,
        ..SideRules::default()
    });
    s.apply(Action::WolfKill {
        seat: wolf,
        target: Some(victim),
    })
    .expect("wolf kill");
    advance_to_night_stage(&mut s, NightStage::WitchSave);
    s.apply(Action::WitchHeal { seat: witch }).expect("heal");
    assert_eq!(s.night_stage(), NightStage::WitchPoison);
    let legal = s.legal_actions(witch);
    assert!(
        legal
            .iter()
            .any(|a| matches!(a, Action::WitchPoison { target: t, .. } if *t != witch)),
        "允许双药时应该能毒别人"
    );
    assert!(
        !legal
            .iter()
            .any(|a| matches!(a, Action::WitchPoison { target: t, .. } if *t == witch)),
        "毒药不能选自己"
    );
    assert_pass_and_advance(&s, witch);
}

#[test]
fn witch_poison_legal_action_excludes_self_and_stays_available_without_knife() {
    // 空刀：夜段跳过解药直接到毒药；毒药仍应合法，且不能选自己。
    let mut s = boot();
    let witch = role_seat(&s, Role::Witch);
    advance_to_night_stage(&mut s, NightStage::WitchPoison);
    let legal = s.legal_actions(witch);
    assert!(
        legal
            .iter()
            .any(|a| matches!(a, Action::WitchPoison { .. }))
    );
    assert!(legal.iter().all(|a| match a {
        Action::WitchPoison { target: t, .. } => *t != witch,
        _ => true,
    }));
    assert_pass_and_advance(&s, witch);

    // 有正常刀口时同样不能把女巫自己列为毒药目标。
    let mut s = boot();
    let witch = role_seat(&s, Role::Witch);
    let wolf = role_seat(&s, Role::Wolf);
    let victim = role_seat(&s, Role::Villager);
    s.apply(Action::WolfKill {
        seat: wolf,
        target: Some(victim),
    })
    .expect("wolf kill");
    advance_to_night_stage(&mut s, NightStage::WitchSave);
    s.apply(Action::Advance).expect("skip heal");
    assert_eq!(s.night_stage(), NightStage::WitchPoison);
    let legal = s.legal_actions(witch);
    assert!(
        legal
            .iter()
            .any(|a| matches!(a, Action::WitchPoison { .. }))
    );
    assert!(legal.iter().all(|a| match a {
        Action::WitchPoison { target: t, .. } => *t != witch,
        _ => true,
    }));
    assert_pass_and_advance(&s, witch);
}
