//! B1 夜间与 PK 计票回归（C10–C12）。

use werewolf_core::{
    Action, GameError, GameState, NightStage, Phase, PkTie, Role, Seat, Visibility, board::by_id,
};

fn boot(id: &str, seed: u64) -> GameState {
    let board = by_id(id).expect("内置板子");
    let mut state = GameState::new(board, 30);
    for seat in 1..=state.board().seats() {
        state.apply(Action::Join { seat }).expect("入座");
    }
    state.apply(Action::Start { seed }).expect("开局");
    state
}

fn role_seats(state: &GameState, role: Role) -> Vec<Seat> {
    state
        .players()
        .iter()
        .filter(|p| p.alive && !p.left && p.role == role)
        .map(|p| p.seat)
        .collect()
}

fn role_seat(state: &GameState, role: Role) -> Seat {
    role_seats(state, role)
        .into_iter()
        .next()
        .expect("角色存在")
}

fn advance_to(state: &mut GameState, target: Phase) {
    for _ in 0..200 {
        if state.phase() == target {
            return;
        }
        assert_ne!(
            state.phase(),
            Phase::Finished,
            "推进到 {target:?} 前意外终局"
        );
        state.apply(Action::Advance).expect("推进");
    }
    panic!("推进不到 {target:?}，当前 {:?}", state.phase());
}

fn advance_to_next_night(state: &mut GameState) {
    let day = state.day();
    for _ in 0..200 {
        if state.phase() == Phase::Night && state.day() > day {
            return;
        }
        state.apply(Action::Advance).expect("推进到下一夜");
    }
    panic!("推进不到下一夜");
}

fn advance_to_stage(state: &mut GameState, stage: NightStage) {
    for _ in 0..30 {
        if state.night_stage() == stage {
            return;
        }
        state.apply(Action::Advance).expect("夜段推进");
    }
    panic!("推进不到夜段 {stage:?}，当前 {:?}", state.night_stage());
}

/// C10：三只狼必须都完成动作才结算；一狼先投不定刀；平票默认取最早被提名目标。
#[test]
fn c10_all_wolves_vote_and_earliest_nomination_wins_tie() {
    let mut state = boot("nine", 7);
    assert_eq!(state.phase(), Phase::Night);
    assert_eq!(state.night_stage(), NightStage::Wolf);

    let wolves = role_seats(&state, Role::Wolf);
    let targets = role_seats(&state, Role::Villager);
    assert_eq!(wolves.len(), 3, "九人板应有 3 狼");
    assert!(targets.len() >= 3, "九人板应有至少 3 民");

    state
        .apply(Action::WolfKill {
            seat: wolves[0],
            target: Some(targets[2]),
        })
        .expect("第一只狼投票");
    assert_eq!(
        state.night_stage(),
        NightStage::Wolf,
        "第一只狼投票后不能直接结算/进入预言家段"
    );
    state
        .apply(Action::WolfKill {
            seat: wolves[1],
            target: Some(targets[0]),
        })
        .expect("第二只狼投票");
    assert_eq!(
        state.night_stage(),
        NightStage::Wolf,
        "第二只狼投票后仍应等待最后一只狼"
    );
    state
        .apply(Action::WolfKill {
            seat: wolves[2],
            target: Some(targets[1]),
        })
        .expect("第三只狼投票");
    assert_ne!(
        state.night_stage(),
        NightStage::Wolf,
        "全部狼完成动作后才结算狼段"
    );
    assert_eq!(
        state.night().knife,
        Some(targets[2]),
        "三目标各一票时默认应取最早被提名的目标 {}（不是最小座位 {}），实际 {:?}",
        targets[2],
        targets[0],
        state.night().knife
    );
}

/// C10：全部狼弃权才是空刀；空刀不能伪造女巫可救目标。
#[test]
fn c10_all_wolves_pass_is_empty_knife() {
    let mut state = boot("nine", 7);
    for wolf in role_seats(&state, Role::Wolf) {
        state
            .apply(Action::WolfKill {
                seat: wolf,
                target: None,
            })
            .expect("狼弃权");
    }
    assert_eq!(state.night().knife, None, "全狼弃权应为空刀");
    assert_ne!(state.night_stage(), NightStage::Wolf);
    assert_ne!(
        state.night_stage(),
        NightStage::WitchSave,
        "没有刀口时不应给女巫制造解药段"
    );
}

/// C11：守卫连守不再报错；本次守护无效，但守卫段正常结束并给守卫提示。
#[test]
fn c11_guard_repeat_is_invalid_but_settles_and_hints() {
    let mut state = boot("twelve_guard", 7);
    let guard = role_seat(&state, Role::Guard);
    let target = role_seat(&state, Role::Villager);
    assert_eq!(state.night_stage(), NightStage::Guard);
    state
        .apply(Action::GuardProtect {
            seat: guard,
            target,
        })
        .expect("第一夜守护");
    advance_to_next_night(&mut state);
    assert_eq!(state.day(), 2);
    assert_eq!(state.night_stage(), NightStage::Guard);

    let before = state.events().len();
    state
        .apply(Action::GuardProtect {
            seat: guard,
            target,
        })
        .expect("第二夜连守应被接受但无效，不能返回 Err");
    assert_eq!(
        state.night().guard,
        None,
        "连续两夜守同一人时本次守护必须无效（按未守护结算）"
    );
    assert_ne!(
        state.night_stage(),
        NightStage::Guard,
        "即使守护无效，也必须结束守卫段"
    );
    let new_events = &state.events()[before..];
    assert!(
        new_events.iter().any(|e| {
            matches!(e.visibility, Visibility::Seat(seat) if seat == guard)
                && (e.text.contains("无效")
                    || e.text.contains("连续")
                    || e.text.contains("不能连守"))
        }),
        "连守无效应私聊提示守卫：{new_events:?}"
    );
}

/// C11：预言家跨夜不能重复查验同一目标；被拒时不写查验结果、不消耗次数。
#[test]
fn c11_seer_cannot_recheck_same_target_across_nights() {
    let mut state = boot("twelve_guard", 7);
    let seer = role_seat(&state, Role::Seer);
    let target = role_seat(&state, Role::Villager);
    advance_to_stage(&mut state, NightStage::Seer);
    state
        .apply(Action::SeerCheck { seat: seer, target })
        .expect("第一夜查验");
    advance_to_next_night(&mut state);
    assert_eq!(state.day(), 2);
    advance_to_stage(&mut state, NightStage::Seer);
    let before = state.events().len();
    let err = state
        .apply(Action::SeerCheck { seat: seer, target })
        .expect_err("第二夜查同一目标应被拒绝");
    assert!(
        matches!(err, GameError::InvalidTarget(_)),
        "重复查验应返回非法目标错误，实际 {err:?}"
    );
    assert!(
        state.night().seer_checks.is_empty(),
        "被拒的查验不能写入新结果"
    );
    assert!(
        !state.events()[before..].iter().any(|e| e.kind == "seer"),
        "被拒的查验不能产生查验结果事件"
    );
}

/// C12：PK 再平票只从本轮平票子集抽人，不能抽到本轮已掉队的旧候选。
#[test]
fn c12_pk_random_uses_current_tie_subset() {
    for seed in [7, 11, 23, 42, 99, 123, 321, 555] {
        let (dead, candidates) = pk_random_case(seed);
        assert!(
            dead == candidates[0] || dead == candidates[1],
            "PK 再平票抽到的 {dead} 不在本轮平票子集 {:?} 内（旧候选包含 {}）",
            &candidates[..2],
            candidates[2]
        );
    }
}

/// C12：同一个 seed、同一串 Action 的 PK 随机结果必须可复现。
#[test]
fn c12_pk_random_is_deterministic_across_identical_runs() {
    for seed in [7, 11, 23, 42, 99] {
        let (first, _) = pk_random_case(seed);
        let (second, _) = pk_random_case(seed);
        assert_eq!(
            first, second,
            "同 seed/同历史下 PK 随机放逐结果必须一致（现场用了墙钟随机？）"
        );
    }
}

/// 构造：12 人首轮 3 人各 4 票 → PK；PK 轮 c0/c1 各 4 票、c2 1 票。
/// 返回（最终被放逐座位，首轮三名 PK 候选）。
fn pk_random_case(seed: u64) -> (Seat, Vec<Seat>) {
    let mut state = boot("twelve", seed);
    state.set_pk_tie(PkTie::Random);
    advance_to(&mut state, Phase::Voting);
    let candidates: Vec<Seat> = state
        .players()
        .iter()
        .filter(|p| p.alive && !p.left && p.role == Role::Villager)
        .take(3)
        .map(|p| p.seat)
        .collect();
    assert_eq!(candidates.len(), 3);
    let alive: Vec<Seat> = state
        .players()
        .iter()
        .filter(|p| p.alive && !p.left)
        .map(|p| p.seat)
        .collect();

    // 首轮：非候选人 9 人各给三个候选 3 票；三名候选人互投成环 → 4:4:4。
    for (i, seat) in alive
        .iter()
        .copied()
        .filter(|seat| !candidates.contains(seat))
        .enumerate()
    {
        state
            .apply(Action::Vote {
                seat,
                target: Some(candidates[i % 3]),
            })
            .expect("首轮票");
    }
    for i in 0..3 {
        state
            .apply(Action::Vote {
                seat: candidates[i],
                target: Some(candidates[(i + 1) % 3]),
            })
            .expect("候选互投");
    }
    state.apply(Action::Advance).expect("首轮关票");
    assert_eq!(state.phase(), Phase::PkSpeaking);
    assert_eq!(state.pk_candidates(), candidates.as_slice());
    advance_to(&mut state, Phase::PkVoting);

    // PK 轮：候选人不能投票，9 名非候选人投 4:4:1。
    let non_candidates: Vec<Seat> = alive
        .into_iter()
        .filter(|seat| !candidates.contains(seat))
        .collect();
    for (i, seat) in non_candidates.into_iter().enumerate() {
        let target = if i < 4 {
            candidates[0]
        } else if i < 8 {
            candidates[1]
        } else {
            candidates[2]
        };
        state
            .apply(Action::Vote {
                seat,
                target: Some(target),
            })
            .expect("PK 票");
    }
    state.apply(Action::Advance).expect("PK 关票");

    let dead: Vec<Seat> = state
        .players()
        .iter()
        .filter(|p| !p.alive)
        .map(|p| p.seat)
        .collect();
    assert_eq!(dead.len(), 1, "随机再平票应放逐一人，实际 {dead:?}");
    (dead[0], candidates)
}
