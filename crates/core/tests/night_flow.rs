//! 夜间分段顺序回归：严格按 ASTR 插件顺序「守卫 → 狼人 → 预言家 → 女巫解药 → 女巫毒药」。

use werewolf_core::SideRules;
use werewolf_core::settle::{NightRules, SameGuardAndSave};
use werewolf_core::{Action, GameError, GameState, NightStage, Phase, Role, by_id};

fn boot(board: &str) -> GameState {
    let mut state = GameState::new(by_id(board).expect("board"), 99);
    let seats = by_id(board).expect("board").seats();
    for seat in 1..=seats {
        state.apply(Action::Join { seat }).expect("入座");
    }
    state.apply(Action::Start { seed: 7 }).expect("开局");
    // 顺序回归需要同一夜内「解药 + 毒药」都执行，放开限制。
    state.set_night_rules(NightRules {
        same_guard_and_save: SameGuardAndSave::Alive,
        guard_no_repeat: true,
    });
    state.set_side_rules(SideRules {
        both_potions_same_night: true,
        self_save_any: true,
        ..SideRules::default()
    });
    state
}

fn stage(state: &GameState) -> NightStage {
    state.night_stage()
}

fn seat_of(state: &GameState, role: Role) -> u8 {
    state
        .players()
        .iter()
        .find(|p| p.role == role && p.alive)
        .expect("role alive")
        .seat
}

/// C10 起狼刀要等所有存活狼人出手/弃权后才汇总，测试里逐个登记同一目标。
fn vote_all_wolves(state: &mut GameState, target: u8) {
    let wolves: Vec<u8> = state
        .players()
        .iter()
        .filter(|p| p.alive && p.role == Role::Wolf)
        .map(|p| p.seat)
        .collect();
    for seat in wolves {
        state
            .apply(Action::WolfKill {
                seat,
                target: Some(target),
            })
            .expect("wolf");
    }
}

#[test]
fn night_stage_order_matches_astr() {
    // twelve_guard：完整链条 守卫 → 狼 → 预 → 女巫解药 → 女巫毒药 → 天亮
    let mut state = boot("twelve_guard");
    assert_eq!(state.phase(), Phase::Night);
    assert_eq!(stage(&state), NightStage::Guard, "有守卫时第一段必须是守卫");

    let guard = seat_of(&state, Role::Guard);
    let wolf = seat_of(&state, Role::Wolf);
    let seer = seat_of(&state, Role::Seer);
    let witch = seat_of(&state, Role::Witch);
    let victim = state
        .players()
        .iter()
        .find(|p| p.alive && matches!(p.role, Role::Villager))
        .expect("villager")
        .seat;

    state
        .apply(Action::GuardProtect {
            seat: guard,
            target: victim,
        })
        .expect("guard");
    assert_eq!(stage(&state), NightStage::Wolf, "守卫段结束进入狼人段");

    state
        .apply(Action::WolfKill {
            seat: wolf,
            target: Some(victim),
        })
        .expect("first wolf");
    assert_eq!(stage(&state), NightStage::Wolf, "等其余狼人");
    vote_all_wolves(&mut state, victim);
    assert_eq!(stage(&state), NightStage::Seer, "狼刀后进入预言家段");

    state
        .apply(Action::SeerCheck {
            seat: seer,
            target: wolf,
        })
        .expect("seer");
    assert_eq!(stage(&state), NightStage::WitchSave, "查验后进入女巫解药段");

    state
        .apply(Action::WitchHeal { seat: witch })
        .expect("heal");
    assert_eq!(stage(&state), NightStage::WitchPoison, "解药后进入毒药段");

    state
        .apply(Action::WitchPoison {
            seat: witch,
            target: wolf,
        })
        .expect("poison");
    assert_eq!(stage(&state), NightStage::Done, "毒药后夜段结束");
    // 夜里有人死，天亮后会进入遗言/发言；只要离开 Night 即说明流程走完。
    assert_ne!(state.phase(), Phase::Night, "夜段走完应离开夜晚");
}

#[test]
fn wrong_stage_actions_are_rejected() {
    let mut state = boot("nine");
    // 九人局没有守卫：第一段直接是狼人。
    assert_eq!(stage(&state), NightStage::Wolf);

    let seer = seat_of(&state, Role::Seer);
    let wolf = seat_of(&state, Role::Wolf);
    let witch = seat_of(&state, Role::Witch);

    // 预言家在狼人段查验 → 拒绝
    let err = state
        .apply(Action::SeerCheck {
            seat: seer,
            target: wolf,
        })
        .expect_err("seer too early");
    assert!(
        matches!(
            err,
            GameError::WrongNightStage {
                expected: NightStage::Seer,
                actual: NightStage::Wolf
            }
        ),
        "{err:?}"
    );

    // 女巫在狼人段用药 → 拒绝
    let err = state
        .apply(Action::WitchHeal { seat: witch })
        .expect_err("witch too early");
    assert!(matches!(err, GameError::WrongNightStage { .. }), "{err:?}");

    // 狼人落刀 → 进入预言家段，此后不能再改刀
    let victim = seat_of(&state, Role::Villager);
    vote_all_wolves(&mut state, victim);
    let err = state
        .apply(Action::WolfKill {
            seat: wolf,
            target: None,
        })
        .expect_err("wolf knife locked");
    assert!(
        matches!(
            err,
            GameError::WrongNightStage {
                expected: NightStage::Wolf,
                actual: NightStage::Seer
            }
        ),
        "{err:?}"
    );
}

#[test]
fn skipping_missing_roles_keeps_order() {
    // six 板子没有守卫：守→狼 自动跳过，直接进狼人段。
    let state = boot("six");
    assert_eq!(stage(&state), NightStage::Wolf, "无守卫时跳过守卫段");

    // 女巫的药都用光后，两段都跳过，直入天亮。
    let mut state = boot("six");
    let wolf = seat_of(&state, Role::Wolf);
    let seer = seat_of(&state, Role::Seer);
    let witch = seat_of(&state, Role::Witch);
    let victim = seat_of(&state, Role::Villager);
    vote_all_wolves(&mut state, victim);
    state
        .apply(Action::SeerCheck {
            seat: seer,
            target: wolf,
        })
        .expect("seer");
    state
        .apply(Action::WitchHeal { seat: witch })
        .expect("heal");
    state
        .apply(Action::WitchPoison {
            seat: witch,
            target: wolf,
        })
        .expect("poison");
    assert_ne!(state.phase(), Phase::Night, "夜段走完应离开夜晚");
}
