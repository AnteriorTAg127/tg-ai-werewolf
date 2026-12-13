//! 警长竞选与警徽移交（`docs/RULES.md` §7/§10；配置 `[sheriff]`）。

use werewolf_core::{
    Action, BadgeMode, GameState, Phase, Role, Seat, board::by_id, vote::VOTE_UNIT,
};

fn nine_with_sheriff(seed: u64, mode: BadgeMode) -> GameState {
    let mut state = GameState::new(by_id("nine").expect("nine"), 99);
    state.set_sheriff(true, mode, VOTE_UNIT * 3 / 2);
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

/// 刀完之后空过夜内各段，直到天亮。
fn settle_night(state: &mut GameState) {
    let mut guard = 0;
    while state.phase() == Phase::Night {
        state.apply(Action::Advance).expect("夜段推进");
        guard += 1;
        assert!(guard < 10, "夜段推进卡住");
    }
}

/// 推进到下一次“开始竞选发言”的边界：天亮死讯处理完 → 第 1 天首次发言前插入竞选。
fn advance_to_sheriff_run(state: &mut GameState) {
    while state.phase() != Phase::SheriffRun {
        match state.phase() {
            Phase::Dawn | Phase::LastWords if state.pending_hunter().is_some() => {
                let hunter = state.pending_hunter().expect("hunter");
                let _ = state
                    .apply(Action::HunterShoot {
                        seat: hunter,
                        target: None,
                    })
                    .expect("放弃开枪");
            }
            Phase::Finished => panic!("提前终局"),
            _ => {
                let _ = state.apply(Action::Advance).expect("推进");
            }
        }
    }
}

#[test]
fn election_picks_sheriff_and_short_vote_is_weighted() {
    let mut state = nine_with_sheriff(7, BadgeMode::Transfer);
    advance_to_sheriff_run(&mut state);
    assert_eq!(state.phase(), Phase::SheriffRun);
    assert!(state.sheriff().is_none());

    // 2、5 上警
    for seat in [2, 5] {
        state
            .apply(Action::SheriffRun { seat, run: true })
            .expect("上警");
    }
    assert_eq!(state.sheriff_candidates(), [2, 5]);

    state.apply(Action::Advance).expect("advance");
    assert_eq!(state.phase(), Phase::SheriffSpeech);
    assert_eq!(state.speaker(), Some(2));
    assert!(state.apply(Action::Advance).is_ok());
    assert_eq!(state.speaker(), Some(5));
    assert!(state.apply(Action::Advance).is_ok());
    assert_eq!(state.phase(), Phase::SheriffVoting);

    // 候选人不能投票
    assert!(
        state
            .apply(Action::Vote {
                seat: 2,
                target: Some(5)
            })
            .is_err()
    );
    // 只能投候选人
    assert!(
        state
            .apply(Action::Vote {
                seat: 1,
                target: Some(4)
            })
            .is_err()
    );
    // 5 号 4 票 > 2 号 3 票
    for (seat, target) in [(1, 2), (3, 2), (4, 2), (6, 5), (7, 5), (8, 5), (9, 5)] {
        state
            .apply(Action::Vote {
                seat,
                target: Some(target),
            })
            .expect("投票");
    }
    assert!(state.apply(Action::Advance).is_ok());
    assert_eq!(state.sheriff(), Some(5));
    assert_eq!(state.phase(), Phase::Speaking);

    // 走完发言进入放逐投票
    while state.phase() == Phase::Speaking {
        state.apply(Action::Advance).expect("发言推进");
    }
    assert_eq!(state.phase(), Phase::Voting);
    // 3 号 vs 5 号持平 3000:3000，警长（5 号）投 3 → 3 号 4500 胜出
    for (seat, target) in [(1, 3), (2, 3), (4, 3), (3, 5), (6, 5), (7, 5), (5, 3)] {
        state
            .apply(Action::Vote {
                seat,
                target: Some(target),
            })
            .expect("投票");
    }
    let events = state.apply(Action::Advance).expect("结算");
    assert!(
        events.iter().any(|e| e.text.contains("3 号被放逐")),
        "{events:?}"
    );
}

#[test]
fn badge_is_transferred_when_sheriff_dies_at_night() {
    let mut state = nine_with_sheriff(11, BadgeMode::Transfer);
    advance_to_sheriff_run(&mut state);

    // 用一个村民当候选人（避免猎人/白痴影响后续流程）
    let candidate = *role_seats(&state, Role::Villager)
        .first()
        .expect("九人板有村民");
    state
        .apply(Action::SheriffRun {
            seat: candidate,
            run: true,
        })
        .expect("上警");
    state.apply(Action::Advance).expect("进入竞选发言");
    state.apply(Action::Advance).expect("进入警长投票");
    for seat in state.alive_seats() {
        if seat != candidate {
            state
                .apply(Action::Vote {
                    seat,
                    target: Some(candidate),
                })
                .expect("投候选人");
        }
    }
    state.apply(Action::Advance).expect("开票");
    assert_eq!(state.sheriff(), Some(candidate));

    // 走完第 1 天：发言 → 无人投票放逐 → 夜间
    while state.phase() == Phase::Speaking {
        state.apply(Action::Advance).expect("发言推进");
    }
    assert_eq!(state.phase(), Phase::Voting);
    state.apply(Action::Advance).expect("无人出局");
    assert_eq!(state.phase(), Phase::Night);
    assert_eq!(state.day(), 2);

    // 狼刀警长
    let wolf = *role_seats(&state, Role::Wolf).first().expect("狼");
    state
        .apply(Action::WolfKill {
            seat: wolf,
            target: Some(candidate),
        })
        .expect("刀警长");
    settle_night(&mut state);
    assert_eq!(state.phase(), Phase::Badge);
    assert_eq!(state.pending_badge(), Some(candidate));

    let heir = state
        .alive_seats()
        .into_iter()
        .find(|s| *s != candidate)
        .expect("有继任者");
    state
        .apply(Action::BadgeTransfer {
            from: candidate,
            to: Some(heir),
        })
        .expect("移交警徽");
    assert_eq!(state.sheriff(), Some(heir));
    assert_ne!(state.phase(), Phase::Badge);
}

#[test]
fn badge_is_destroyed_when_configured() {
    let mut state = nine_with_sheriff(13, BadgeMode::Destroy);
    advance_to_sheriff_run(&mut state);
    let candidate = *role_seats(&state, Role::Villager).first().expect("村民");
    state
        .apply(Action::SheriffRun {
            seat: candidate,
            run: true,
        })
        .expect("上警");
    state.apply(Action::Advance).expect("竞选发言");
    state.apply(Action::Advance).expect("警长投票");
    for seat in state.alive_seats() {
        if seat != candidate {
            state
                .apply(Action::Vote {
                    seat,
                    target: Some(candidate),
                })
                .expect("投票");
        }
    }
    state.apply(Action::Advance).expect("开票");
    assert_eq!(state.sheriff(), Some(candidate));

    while state.phase() == Phase::Speaking {
        state.apply(Action::Advance).expect("发言推进");
    }
    state.apply(Action::Advance).expect("无人出局");
    let wolf = *role_seats(&state, Role::Wolf).first().expect("狼");
    state
        .apply(Action::WolfKill {
            seat: wolf,
            target: Some(candidate),
        })
        .expect("刀警长");
    settle_night(&mut state);
    assert!(state.sheriff().is_none(), "撕毁模式不进入移交阶段");
    assert_ne!(state.phase(), Phase::Badge);
}

#[test]
fn no_candidates_skips_election() {
    let mut state = nine_with_sheriff(17, BadgeMode::Transfer);
    advance_to_sheriff_run(&mut state);
    state.apply(Action::Advance).expect("无人上警");
    assert!(state.sheriff().is_none());
    assert_eq!(state.phase(), Phase::Speaking);
}
