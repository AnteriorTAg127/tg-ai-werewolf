//! 整局流程：脚本驱动 9/12 人局，覆盖夜晚结算、白天发言投票、PK、猎人开枪、
//! 白痴翻牌、`max_days` 平局与 P1 回放一致性（`docs/TESTVECTORS.md` §7）。

use werewolf_core::{
    Action, Board, DeathCause, GameResult, GameState, NightStage, Phase, Role, Seat, Visibility,
    board::by_id,
};

fn nine(seed: u64) -> GameState {
    let mut state = GameState::new(by_id("nine").expect("nine 板子"), 99);
    for seat in 1..=9 {
        state.apply(Action::Join { seat }).expect("入座");
    }
    state.apply(Action::Start { seed }).expect("开局");
    state
}

fn role_seats(state: &GameState, role: Role) -> Vec<Seat> {
    state
        .players()
        .iter()
        .filter(|p| p.role == role)
        .map(|p| p.seat)
        .collect()
}

fn alive_with_role(state: &GameState, role: Role) -> Vec<Seat> {
    state
        .players()
        .iter()
        .filter(|p| p.alive && p.role == role)
        .map(|p| p.seat)
        .collect()
}

/// 空过夜内所有分段（守卫→狼→预言家→女巫），直接结算到天亮。
fn settle_night(state: &mut GameState) {
    let mut guard = 0;
    while state.phase() == Phase::Night {
        state.apply(Action::Advance).expect("夜段推进");
        guard += 1;
        assert!(guard < 10, "夜段推进卡住");
    }
}

/// 推进到下一个阶段（遇到猎人门控就放弃开枪）。
fn pump(state: &mut GameState) -> bool {
    match state.phase() {
        Phase::Finished => false,
        Phase::Dawn | Phase::LastWords if state.pending_hunter().is_some() => {
            let hunter = state.pending_hunter().expect("pending hunter");
            state
                .apply(Action::HunterShoot {
                    seat: hunter,
                    target: None,
                })
                .expect("放弃开枪");
            true
        }
        _ => state.apply(Action::Advance).is_ok(),
    }
}

#[test]
fn wolves_win_by_wiping_villagers_while_days_abstain() {
    let mut state = nine(7);
    assert_eq!(state.phase(), Phase::Night);
    assert_eq!(state.day(), 1);

    let mut guard = 0;
    while state.result().is_none() && guard < 120 {
        guard += 1;
        match state.phase() {
            Phase::Night => {
                if state.night_stage() == NightStage::Wolf {
                    let wolves = alive_with_role(&state, Role::Wolf);
                    let target = alive_with_role(&state, Role::Villager).first().copied();
                    if let (Some(&wolf), Some(target)) = (wolves.first(), target) {
                        state
                            .apply(Action::WolfKill {
                                seat: wolf,
                                target: Some(target),
                            })
                            .expect("狼刀村民");
                    }
                }
                assert!(pump(&mut state));
            }
            Phase::Speaking | Phase::PkSpeaking => {
                assert!(state.speaker().is_some(), "发言阶段必须放行某个人");
                assert!(pump(&mut state));
            }
            Phase::Voting | Phase::PkVoting => {
                // 全员弃票 → 本日无人出局。
                assert!(pump(&mut state));
            }
            _ => {
                assert!(pump(&mut state));
            }
        }
    }

    assert_eq!(
        state.result(),
        Some(GameResult::WolfWin),
        "村民侧全灭 → 狼胜"
    );
    assert_eq!(state.phase(), Phase::Finished);
    assert!(alive_with_role(&state, Role::Villager).is_empty());
    // 局终后一切发言权收回。
    assert_eq!(state.speaker(), None);
}

#[test]
fn night_deaths_keep_secret_and_first_night_last_words() {
    let mut state = nine(11);
    let wolves = alive_with_role(&state, Role::Wolf);
    let victim = alive_with_role(&state, Role::Villager)[0];
    state
        .apply(Action::WolfKill {
            seat: wolves[0],
            target: Some(victim),
        })
        .expect("刀人");
    settle_night(&mut state);

    let deaths = state.day_deaths().to_vec();
    assert_eq!(deaths.len(), 1);
    assert_eq!(deaths[0].seat, victim);
    assert_eq!(deaths[0].cause, DeathCause::Knife);
    // 首夜死者有遗言（默认配置）→ 进入 LastWords 且只放行死者。
    assert_eq!(state.phase(), Phase::LastWords);
    assert_eq!(state.speaker(), Some(victim));
    let public_text: Vec<String> = state
        .events()
        .iter()
        .filter(|e| matches!(e.visibility, Visibility::Public))
        .map(|e| e.text.clone())
        .collect();
    assert!(
        public_text.iter().any(|t| t.contains("昨夜")),
        "天亮公告必须存在"
    );
    assert!(
        public_text.iter().all(|t| !t.contains("刀")),
        "公告不得泄露死因"
    );
}

#[test]
fn hunter_shot_gate_after_knife() {
    let mut state = nine(3);
    let hunter = role_seats(&state, Role::Hunter)[0];
    let wolf = alive_with_role(&state, Role::Wolf)[0];
    state
        .apply(Action::WolfKill {
            seat: wolf,
            target: Some(hunter),
        })
        .expect("刀猎人");
    settle_night(&mut state);

    assert_eq!(state.pending_hunter(), Some(hunter), "被刀猎人被门控");
    assert_eq!(state.phase(), Phase::Dawn);
    // 未开枪前不能推进流程。
    assert!(
        state.apply(Action::Advance).is_err(),
        "猎人未选择前流程被门控"
    );

    state
        .apply(Action::HunterShoot {
            seat: hunter,
            target: Some(wolf),
        })
        .expect("开枪");
    assert_eq!(state.pending_hunter(), None);
    let dead_wolf = state.player(wolf).expect("狼人");
    assert!(!dead_wolf.alive, "被带走的狼人死亡");
    assert_eq!(
        state
            .day_deaths()
            .iter()
            .filter(|d| d.cause == DeathCause::Shot)
            .count(),
        1
    );
}

#[test]
fn idiot_flips_once_then_dies_on_second_exile() {
    let board: Board = by_id("twelve").expect("十二人局");
    let mut state = GameState::new(board, 99);
    for seat in 1..=12 {
        state.apply(Action::Join { seat }).expect("入座");
    }
    state.apply(Action::Start { seed: 5 }).expect("开局");
    let idiot = role_seats(&state, Role::Idiot)[0];

    // 第一夜不刀人，直接进白天。
    state.apply(Action::Advance).expect("平安夜");
    while state.phase() != Phase::Voting {
        assert!(pump(&mut state), "推进到投票");
    }
    // 除白痴外全员投他。
    for seat in state.alive_seats() {
        if seat != idiot {
            let _ = state.apply(Action::Vote {
                seat,
                target: Some(idiot),
            });
        }
    }
    state.apply(Action::Advance).expect("开票");
    let flipped = state.player(idiot).expect("白痴");
    assert!(flipped.alive, "白痴翻牌不死");
    assert!(flipped.idiot_revealed);
    assert!(!flipped.can_vote, "翻牌后永久失去投票权");
    assert_eq!(state.result(), None);

    // 第二夜 → 第二天再投他：直接死。
    while state.phase() != Phase::Voting {
        if state.result().is_some() {
            break;
        }
        assert!(pump(&mut state));
    }
    for seat in state.alive_seats() {
        if seat != idiot {
            let _ = state.apply(Action::Vote {
                seat,
                target: Some(idiot),
            });
        }
    }
    state.apply(Action::Advance).expect("第二次开票");
    let second = state.player(idiot).expect("白痴");
    if state.result().is_none() {
        assert!(!second.alive, "二次放逐直接死亡，不再翻牌");
    }
}

#[test]
fn max_days_reaches_draw() {
    let mut state = GameState::new(by_id("nine").expect("nine"), 2);
    for seat in 1..=9 {
        state.apply(Action::Join { seat }).expect("入座");
    }
    state.apply(Action::Start { seed: 13 }).expect("开局");
    let mut guard = 0;
    while state.result().is_none() && guard < 80 {
        guard += 1;
        assert!(pump(&mut state), "持续推进");
    }
    assert_eq!(state.result(), Some(GameResult::Draw));
    assert_eq!(state.phase(), Phase::Finished);
}

#[test]
fn replay_reproduces_state_exactly() {
    let mut state = nine(21);
    let mut guard = 0;
    while state.result().is_none() && guard < 60 {
        guard += 1;
        let wolves = alive_with_role(&state, Role::Wolf);
        if state.phase() == Phase::Night {
            if let Some(victim) = alive_with_role(&state, Role::Villager).first().copied() {
                let _ = state.apply(Action::WolfKill {
                    seat: wolves[0],
                    target: Some(victim),
                });
            }
        }
        assert!(pump(&mut state));
    }

    let replayed = GameState::replay(state.board().clone(), 99, state.history());
    assert_eq!(replayed.phase(), state.phase());
    assert_eq!(replayed.day(), state.day());
    assert_eq!(replayed.result(), state.result());
    assert_eq!(replayed.players(), state.players());
    assert_eq!(
        replayed.events().len(),
        state.events().len(),
        "事件序列长度一致（同一局面、同一播报）"
    );
}
