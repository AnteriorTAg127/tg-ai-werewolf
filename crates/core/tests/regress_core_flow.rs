//! B1 核心流程回归（C1–C7）。
//!
//! 这些用例按 `docs/RULES.md` 和已批准的 `docs/修复方案-45项核验.md` 写，
//! 使用公开的 `Action`/`GameState` 接口，不依赖实现细节或私有字段。

use werewolf_core::{
    Action, BadgeMode, Board, GameResult, GameState, NightStage, Phase, Role, Seat, WinCondition,
    board::by_id,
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

fn boot_custom(roles: Vec<Role>, seed: u64) -> GameState {
    let seats = roles.len();
    let board = Board {
        id: "regress-flow",
        name: "回归板子",
        roles,
        win: WinCondition::Side,
    };
    let mut state = GameState::new(board, 30);
    for seat in 1..=seats as u8 {
        state.apply(Action::Join { seat }).expect("入座");
    }
    state.apply(Action::Start { seed }).expect("开局");
    state
}

fn boot_sheriff(id: &str, mode: BadgeMode, auto: bool, seed: u64) -> GameState {
    let board = by_id(id).expect("内置板子");
    let mut state = GameState::new(board, 30);
    state.set_sheriff(true, mode, 1500);
    state.set_sheriff_badge_auto(auto);
    for seat in 1..=state.board().seats() {
        state.apply(Action::Join { seat }).expect("入座");
    }
    state.apply(Action::Start { seed }).expect("开局");
    state
}

fn role_seat(state: &GameState, role: Role) -> Seat {
    state
        .players()
        .iter()
        .find(|p| p.alive && !p.left && p.role == role)
        .expect("角色存在")
        .seat
}

fn role_seats(state: &GameState, role: Role) -> Vec<Seat> {
    state
        .players()
        .iter()
        .filter(|p| p.alive && !p.left && p.role == role)
        .map(|p| p.seat)
        .collect()
}

fn advance_to(state: &mut GameState, target: Phase) {
    for _ in 0..200 {
        if state.phase() == target {
            return;
        }
        assert_ne!(
            state.phase(),
            Phase::Finished,
            "推进到 {target:?} 前意外终局，当前 {:?}",
            state.result()
        );
        state.apply(Action::Advance).expect("推进");
    }
    panic!("推进不到 {target:?}，当前 {:?}", state.phase());
}

fn vote_all_to(state: &mut GameState, target: Seat) {
    let voters: Vec<Seat> = state
        .players()
        .iter()
        .filter(|p| p.alive && !p.left && p.can_vote && p.seat != target)
        .map(|p| p.seat)
        .collect();
    for seat in voters {
        state
            .apply(Action::Vote {
                seat,
                target: Some(target),
            })
            .expect("投票");
    }
}

fn elect_sheriff(state: &mut GameState, candidate: Seat) {
    advance_to(state, Phase::SheriffRun);
    state
        .apply(Action::SheriffRun {
            seat: candidate,
            run: true,
        })
        .expect("上警");
    advance_to(state, Phase::SheriffVoting);
    for seat in state.alive_seats() {
        if seat == candidate {
            continue;
        }
        state
            .apply(Action::Vote {
                seat,
                target: Some(candidate),
            })
            .expect("投候选人");
    }
    state.apply(Action::Advance).expect("开票");
    assert_eq!(state.sheriff(), Some(candidate), "候选应当选");
}

/// C1：放逐遗言结束后必须直接进入下一夜，不能重新开白天发言和再一次投票。
#[test]
fn c1_exile_last_words_go_directly_to_next_night() {
    let mut state = boot("nine", 7);
    advance_to(&mut state, Phase::Voting);
    let target = role_seat(&state, Role::Villager);
    let day = state.day();
    vote_all_to(&mut state, target);
    state.apply(Action::Advance).expect("关票");
    assert_eq!(state.phase(), Phase::LastWords, "被放逐者应有遗言窗口");

    let before = state.events().len();
    state.apply(Action::Advance).expect("结束遗言");
    assert_eq!(
        state.phase(),
        Phase::Night,
        "放逐遗言后必须直接入夜，实际 {:?}",
        state.phase()
    );
    assert_eq!(state.day(), day + 1, "入夜后应进入下一日");
    let new_events = &state.events()[before..];
    assert!(
        !new_events
            .iter()
            .any(|e| e.kind == "speaking" || e.kind == "voting" || e.kind == "vote"),
        "放逐遗言后不能重开白天发言/投票：{new_events:?}"
    );
}

/// C2：被放逐猎人必须先遗言，再开枪；开枪后直接回流程下一夜，不能接回旧发言队列。
#[test]
fn c2_exiled_hunter_speaks_before_shooting_then_night() {
    let mut state = boot("nine", 7);
    advance_to(&mut state, Phase::Voting);
    let hunter = role_seat(&state, Role::Hunter);
    let day = state.day();
    vote_all_to(&mut state, hunter);
    state.apply(Action::Advance).expect("关票");

    assert_eq!(state.phase(), Phase::LastWords, "被放逐猎人先进入遗言");
    assert_eq!(state.speaker(), Some(hunter));
    assert_eq!(state.pending_hunter(), Some(hunter));

    assert!(
        state
            .apply(Action::HunterShoot {
                seat: hunter,
                target: None,
            })
            .is_err(),
        "猎人必须先说完遗言，不能在遗言窗口提前开枪"
    );
    assert_eq!(state.pending_hunter(), Some(hunter));

    state.apply(Action::Advance).expect("遗言结束");
    assert_eq!(state.pending_hunter(), Some(hunter), "遗言后仍等待猎人开枪");
    assert_eq!(
        state.phase(),
        Phase::Dawn,
        "遗言之后应停在等待开枪的阶段，实际 {:?}",
        state.phase()
    );
    assert_eq!(state.speaker(), None, "遗言窗口已关闭");

    state
        .apply(Action::HunterShoot {
            seat: hunter,
            target: None,
        })
        .expect("遗言后可以放弃开枪");
    assert_eq!(
        state.phase(),
        Phase::Night,
        "放逐猎人开枪/放弃后应直接入夜，实际 {:?}",
        state.phase()
    );
    assert_eq!(state.day(), day + 1, "入夜后进入下一日");
}

/// C3：警徽快路径（撕毁/自动移交）已处理完毕，调用方不能再次设置遗言或重复播报。
#[test]
fn c3_badge_destroy_fast_path_announces_last_words_once() {
    let mut state = boot_sheriff("nine", BadgeMode::Destroy, false, 7);
    let sheriff = role_seat(&state, Role::Villager);
    elect_sheriff(&mut state, sheriff);
    advance_to(&mut state, Phase::Voting);
    vote_all_to(&mut state, sheriff);
    let events = state.apply(Action::Advance).expect("关票");
    let last_words = events.iter().filter(|e| e.kind == "last_words").count();
    assert_eq!(
        last_words, 1,
        "警徽撕毁快路径后只应设置一次遗言窗口：{events:?}"
    );
    assert_eq!(state.phase(), Phase::LastWords);
    assert_eq!(state.speaker(), Some(sheriff));
}

/// C3：自动移交也是快路径，不能把已经结束的警徽处理当成“未处理”。
#[test]
fn c3_badge_auto_fast_path_announces_last_words_once() {
    let mut state = boot_sheriff("nine", BadgeMode::Transfer, true, 11);
    let sheriff = role_seat(&state, Role::Villager);
    elect_sheriff(&mut state, sheriff);
    advance_to(&mut state, Phase::Voting);
    vote_all_to(&mut state, sheriff);
    let events = state.apply(Action::Advance).expect("关票");
    let last_words = events.iter().filter(|e| e.kind == "last_words").count();
    assert_eq!(
        last_words, 1,
        "警徽自动移交快路径后只应设置一次遗言窗口：{events:?}"
    );
    assert_eq!(state.phase(), Phase::LastWords);
}

/// C4：警长在 Badge 阶段退群，待办被取消后必须沿原续点继续，不能永久停在 Badge。
#[test]
fn c4_sheriff_leaving_badge_resumes_day_flow() {
    let mut state = boot_custom(
        vec![
            Role::Wolf,
            Role::Villager,
            Role::Villager,
            Role::Seer,
            Role::Hunter,
        ],
        7,
    );
    state.set_sheriff(true, BadgeMode::Transfer, 1500);
    let sheriff = role_seat(&state, Role::Villager);
    elect_sheriff(&mut state, sheriff);

    advance_to(&mut state, Phase::Voting);
    state.apply(Action::Advance).expect("无人投票进入夜晚");
    assert_eq!(state.phase(), Phase::Night);
    assert_eq!(state.day(), 2);

    let wolf = role_seat(&state, Role::Wolf);
    state
        .apply(Action::WolfKill {
            seat: wolf,
            target: Some(sheriff),
        })
        .expect("刀警长");
    advance_to(&mut state, Phase::Badge);
    assert_eq!(state.pending_badge(), Some(sheriff));

    state
        .apply(Action::Leave { seat: sheriff })
        .expect("警长退群");
    assert_eq!(state.pending_badge(), None, "退群应取消警徽待办");
    assert_eq!(
        state.phase(),
        Phase::Speaking,
        "警徽待办取消后应沿 Dawn 续点回到白天流程，实际 {:?}",
        state.phase()
    );

    // 不借助主持人 Draw，流程也必须能继续到下一夜。
    advance_to(&mut state, Phase::Voting);
    state.apply(Action::Advance).expect("无人投票");
    assert_eq!(state.phase(), Phase::Night);
}

/// C5：投票对象在关票前离场，指向他的票必须失效，不能把一个已离场者放逐。
#[test]
fn c5_left_target_is_not_exiled_by_stale_votes() {
    let mut state = boot("nine", 7);
    advance_to(&mut state, Phase::Voting);
    let target = role_seat(&state, Role::Villager);
    vote_all_to(&mut state, target);
    state
        .apply(Action::Leave { seat: target })
        .expect("目标离场");

    let events = state.apply(Action::Advance).expect("关票");
    assert_eq!(state.phase(), Phase::Night, "本次应无人出局后入夜");
    assert!(
        !events
            .iter()
            .any(|e| e.kind == "vote" && e.text.contains(&format!("{target} 号被放逐"))),
        "已离场者不能被放逐：{events:?}"
    );
}

/// C5：夜间死亡结算只处理仍在局内的玩家；已离场者不能产生死亡记录。
#[test]
fn c5_left_night_target_is_not_in_dawn_deaths() {
    // 单狼小局，避免该用例依赖 C10 的多狼集票修复。
    let mut state = boot_custom(
        vec![
            Role::Wolf,
            Role::Villager,
            Role::Villager,
            Role::Villager,
            Role::Seer,
            Role::Hunter,
        ],
        7,
    );
    let victim = role_seat(&state, Role::Villager);
    let wolf = role_seat(&state, Role::Wolf);
    state
        .apply(Action::WolfKill {
            seat: wolf,
            target: Some(victim),
        })
        .expect("狼刀");
    state
        .apply(Action::Leave { seat: victim })
        .expect("受害者离场");

    let mut guard = 0;
    while state.phase() == Phase::Night {
        state.apply(Action::Advance).expect("夜段推进");
        guard += 1;
        assert!(guard < 20, "夜间流程卡住");
    }
    assert!(
        state.day_deaths().iter().all(|d| d.seat != victim),
        "已离场者不应出现在天亮死亡名单：{:?}",
        state.day_deaths()
    );
}

/// C6：最后一个神猎人夜间死亡时不能先判狼胜吞掉枪；猎人开枪打死最后一只狼后应好人胜。
#[test]
fn c6_hunter_shot_resolves_before_final_wolf_win() {
    let mut state = boot_custom(
        vec![
            Role::Wolf,
            Role::Villager,
            Role::Villager,
            Role::Seer,
            Role::Hunter,
        ],
        7,
    );
    let wolf = role_seat(&state, Role::Wolf);
    let seer = role_seat(&state, Role::Seer);
    let hunter = role_seat(&state, Role::Hunter);

    // 第 1 夜杀预言家，保留猎人作为最后一个神。
    state
        .apply(Action::WolfKill {
            seat: wolf,
            target: Some(seer),
        })
        .expect("刀预言家");
    advance_to(&mut state, Phase::Voting);
    state.apply(Action::Advance).expect("无人出局");
    assert_eq!(state.phase(), Phase::Night);
    assert_eq!(state.day(), 2);

    // 第 2 夜杀最后的神猎人：不能立刻判狼胜，必须先给猎人开枪窗口。
    state
        .apply(Action::WolfKill {
            seat: wolf,
            target: Some(hunter),
        })
        .expect("刀猎人");
    assert_eq!(
        state.pending_hunter(),
        Some(hunter),
        "最后的神猎人死亡必须保留开枪窗口"
    );
    assert_ne!(
        state.phase(),
        Phase::Finished,
        "猎人开枪前不能提前终局：{:?}",
        state.result()
    );

    state
        .apply(Action::HunterShoot {
            seat: hunter,
            target: Some(wolf),
        })
        .expect("猎人开枪");
    assert_eq!(
        state.result(),
        Some(GameResult::GoodWin),
        "狼被枪杀后好人胜"
    );
    assert!(!state.player(wolf).expect("狼").alive, "枪杀目标应死亡");
}

/// C7：当前普通发言者退群，应直接轮到下一位，不能把空 speaker 当成本轮结束。
#[test]
fn c7_current_speaker_leave_advances_to_next_speaker() {
    let mut state = boot("nine", 7);
    advance_to(&mut state, Phase::Speaking);
    let speaker = state.speaker().expect("有发言者");
    let alive = state.alive_seats();
    let expected = *alive
        .iter()
        .find(|seat| **seat > speaker)
        .unwrap_or_else(|| alive.first().expect("有存活者"));

    state
        .apply(Action::Leave { seat: speaker })
        .expect("发言者退群");
    assert_eq!(state.phase(), Phase::Speaking, "不能跳过剩余发言");
    assert_eq!(
        state.speaker(),
        Some(expected),
        "退群后应轮到下一位存活者，实际 {:?}",
        state.speaker()
    );
}

/// C7：上警候选人发言中退群，应轮到下一名候选人，不能直接进入上警投票。
#[test]
fn c7_sheriff_speaker_leave_advances_to_next_candidate() {
    let mut state = boot_sheriff("nine", BadgeMode::Transfer, false, 7);
    advance_to(&mut state, Phase::SheriffRun);
    let candidates: Vec<Seat> = state.alive_seats().into_iter().take(2).collect();
    for seat in &candidates {
        state
            .apply(Action::SheriffRun {
                seat: *seat,
                run: true,
            })
            .expect("上警");
    }
    advance_to(&mut state, Phase::SheriffSpeech);
    assert_eq!(state.speaker(), Some(candidates[0]));
    state
        .apply(Action::Leave {
            seat: candidates[0],
        })
        .expect("候选人退群");
    assert_eq!(state.phase(), Phase::SheriffSpeech);
    assert_eq!(
        state.speaker(),
        Some(candidates[1]),
        "上警发言应轮到下一名候选人"
    );
}

/// C5：狼队已经投给某人的刀票，在该目标退群后不能再参与夜间刀口平票。
#[test]
fn c5_left_night_target_is_removed_from_wolf_tally() {
    let mut state = boot_custom(
        vec![
            Role::Wolf,
            Role::Wolf,
            Role::Villager,
            Role::Seer,
            Role::Hunter,
        ],
        7,
    );
    let wolves = role_seats(&state, Role::Wolf);
    let victim = role_seat(&state, Role::Villager);
    let other = role_seat(&state, Role::Seer);

    state
        .apply(Action::WolfKill {
            seat: wolves[0],
            target: Some(victim),
        })
        .expect("第一只狼投给将离场者");
    state
        .apply(Action::Leave { seat: victim })
        .expect("夜间目标退群");
    state
        .apply(Action::WolfKill {
            seat: wolves[1],
            target: Some(other),
        })
        .expect("第二只狼投给其他人");

    let mut guard = 0;
    while state.phase() == Phase::Night {
        state.apply(Action::Advance).expect("夜段推进");
        guard += 1;
        assert!(guard < 20, "夜间流程卡住");
    }
    assert!(
        state.day_deaths().iter().any(|d| d.seat == other),
        "离场目标的旧刀票不应让另一名目标逃过一刀：{:?}",
        state.day_deaths()
    );
}

/// C5：已投过票的狼退群后，它的刀票也必须失效，不能继续参与平票。
#[test]
fn c5_left_wolf_vote_is_removed_from_wolf_tally() {
    let mut state = boot_custom(
        vec![
            Role::Wolf,
            Role::Wolf,
            Role::Villager,
            Role::Seer,
            Role::Hunter,
        ],
        7,
    );
    let wolves = role_seats(&state, Role::Wolf);
    let victim = role_seat(&state, Role::Villager);
    let other = role_seat(&state, Role::Seer);

    state
        .apply(Action::WolfKill {
            seat: wolves[0],
            target: Some(victim),
        })
        .expect("退群狼先投票");
    state
        .apply(Action::Leave { seat: wolves[0] })
        .expect("狼退群");
    state
        .apply(Action::WolfKill {
            seat: wolves[1],
            target: Some(other),
        })
        .expect("剩余狼投票");

    let mut guard = 0;
    while state.phase() == Phase::Night {
        state.apply(Action::Advance).expect("夜段推进");
        guard += 1;
        assert!(guard < 20, "夜间流程卡住");
    }
    assert!(
        state.day_deaths().iter().any(|d| d.seat == other),
        "退群狼的旧刀票不应继续生效：{:?}",
        state.day_deaths()
    );
}

/// C2/C5：被放逐猎人留完遗言、尚在开枪窗口时退群，应取消开枪并直接入夜。
#[test]
fn c5_left_exiled_hunter_cancels_shot_and_enters_night() {
    let mut state = boot("nine", 7);
    advance_to(&mut state, Phase::Voting);
    let hunter = role_seat(&state, Role::Hunter);
    vote_all_to(&mut state, hunter);
    state.apply(Action::Advance).expect("关票");
    assert_eq!(state.phase(), Phase::LastWords);
    state.apply(Action::Advance).expect("猎人遗言结束");
    assert_eq!(state.phase(), Phase::Dawn);
    assert_eq!(state.pending_hunter(), Some(hunter));

    state
        .apply(Action::Leave { seat: hunter })
        .expect("猎人退群");
    assert_eq!(
        state.phase(),
        Phase::Night,
        "取消放逐猎人开枪后必须直接入夜，实际 {:?}",
        state.phase()
    );
    assert_eq!(state.pending_hunter(), None);
}

/// C5/B1：夜间猎人与警长同死，猎人先在 Dawn 等待开枪，随后退群；
/// 取消猎人窗口后必须继续处理已死警长的警徽，不能直接续接白天而吞掉移交。
#[test]
fn b1_left_night_hunter_continues_dead_sheriff_badge() {
    let mut state = boot_sheriff("nine", BadgeMode::Transfer, false, 7);
    let sheriff = role_seat(&state, Role::Villager);
    elect_sheriff(&mut state, sheriff);
    advance_to(&mut state, Phase::Voting);
    state
        .apply(Action::Advance)
        .expect("无人投票，第一天平安入夜");
    assert_eq!(state.phase(), Phase::Night);

    let hunter = role_seat(&state, Role::Hunter);
    let witch = role_seat(&state, Role::Witch);
    for seat in role_seats(&state, Role::Wolf) {
        state
            .apply(Action::WolfKill {
                seat,
                target: Some(hunter),
            })
            .expect("狼刀猎人");
    }
    let mut guard = 0;
    while state.night_stage() != NightStage::WitchPoison {
        state.apply(Action::Advance).expect("推进夜段");
        guard += 1;
        assert!(guard < 10, "夜间夜段推进卡住");
    }
    state
        .apply(Action::WitchPoison {
            seat: witch,
            target: sheriff,
        })
        .expect("女巫毒警长");
    assert_eq!(state.phase(), Phase::Dawn);
    assert_eq!(state.pending_hunter(), Some(hunter));
    assert_eq!(
        state.pending_badge(),
        None,
        "同夜死亡的警徽应暂时让位给猎人开枪窗口"
    );

    state
        .apply(Action::Leave { seat: hunter })
        .expect("猎人 Dawn 退群");
    assert_eq!(state.pending_hunter(), None);
    assert_eq!(
        state.pending_badge(),
        Some(sheriff),
        "取消猎人窗口后必须接上已死警长的警徽处理"
    );
    assert_eq!(
        state.phase(),
        Phase::Badge,
        "应停在警徽阶段而不是跳过移交，实际 {:?}",
        state.phase()
    );

    let next_sheriff = state
        .alive_seats()
        .into_iter()
        .find(|seat| *seat != sheriff)
        .expect("有存活玩家可接警徽");
    state
        .apply(Action::BadgeTransfer {
            from: sheriff,
            to: Some(next_sheriff),
        })
        .expect("移交警徽");
    assert_eq!(state.sheriff(), Some(next_sheriff));
    assert_eq!(
        state.phase(),
        Phase::Speaking,
        "警徽处理完后应续接白天发言，实际 {:?}",
        state.phase()
    );
}
