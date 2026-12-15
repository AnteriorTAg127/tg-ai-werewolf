//! R7/R8：配置项进入 `GameRules` 后必须真正改变核心行为。

use werewolf_core::{
    Action, GameState, Phase, Role, Seat, Vote, WolfTieBreak, board::by_id, tally_wolf_votes,
};

fn state(board: &str, seed: u64) -> GameState {
    let board = by_id(board).expect("board");
    let count = board.roles.len();
    let mut state = GameState::new(board, 99);
    for seat in 1..=count as Seat {
        state.apply(Action::Join { seat }).expect("join");
    }
    state.apply(Action::Start { seed }).expect("start");
    state
}

fn alive(state: &GameState, role: Role) -> Vec<Seat> {
    state
        .players()
        .iter()
        .filter(|p| p.alive && p.role == role)
        .map(|p| p.seat)
        .collect()
}

fn settle_night(state: &mut GameState) {
    for _ in 0..12 {
        if state.phase() != Phase::Night {
            break;
        }
        state.apply(Action::Advance).expect("advance night");
    }
    assert_ne!(state.phase(), Phase::Night, "夜间必须结束");
}

#[test]
fn first_night_death_toggle_controls_last_words() {
    for first_night in [true, false] {
        let mut state = GameState::new(by_id("six").expect("six"), 99);
        state = state.with_first_night_words(first_night);
        for seat in 1..=6 {
            state.apply(Action::Join { seat }).expect("join");
        }
        state.apply(Action::Start { seed: 7 }).expect("start");
        let wolves = alive(&state, Role::Wolf);
        let victim = state
            .players()
            .iter()
            .find(|p| p.alive && p.role == Role::Villager)
            .expect("villager")
            .seat;
        for wolf in wolves {
            state
                .apply(Action::WolfKill {
                    seat: wolf,
                    target: Some(victim),
                })
                .expect("wolf kill");
        }
        settle_night(&mut state);
        if first_night {
            assert_eq!(
                state.phase(),
                Phase::LastWords,
                "首夜死亡有遗言时必须进入 LastWords"
            );
        } else {
            assert_ne!(
                state.phase(),
                Phase::LastWords,
                "first_night_death=false 时首夜死者不得进入遗言"
            );
        }
    }
}

#[test]
fn last_words_enabled_toggle_also_disables_first_night_words() {
    let mut state = GameState::new(by_id("six").expect("six"), 99);
    state.set_last_words_enabled(false);
    for seat in 1..=6 {
        state.apply(Action::Join { seat }).expect("join");
    }
    state.apply(Action::Start { seed: 7 }).expect("start");
    let wolves = alive(&state, Role::Wolf);
    let victim = state
        .players()
        .iter()
        .find(|p| p.alive && p.role == Role::Villager)
        .expect("villager")
        .seat;
    for wolf in wolves {
        state
            .apply(Action::WolfKill {
                seat: wolf,
                target: Some(victim),
            })
            .expect("wolf kill");
    }
    settle_night(&mut state);
    assert_ne!(
        state.phase(),
        Phase::LastWords,
        "last_words.enabled=false 时即使首夜死者也不得进入遗言"
    );
}

#[test]
fn wolf_tie_break_defaults_to_earliest_and_can_be_random() {
    let votes = vec![
        Vote {
            seat: 1,
            target: Some(5),
        },
        Vote {
            seat: 2,
            target: Some(2),
        },
    ];
    let earliest = tally_wolf_votes(&votes, WolfTieBreak::Earliest, 1, 1).expect("decision");
    assert_eq!(earliest.target, 5, "Earliest 取票序中最先被提名的目标");
    let random = (0..1000)
        .find_map(|seed| {
            let decision = tally_wolf_votes(&votes, WolfTieBreak::Random, seed, 1)?;
            (decision.target == 2).then_some(decision)
        })
        .expect("随机分支应能选到第二个目标");
    assert!(random.tie_broken);
    let state = state("six", 1);
    assert_eq!(
        state.rules().wolf_tie_break,
        WolfTieBreak::Earliest,
        "默认配置必须为 Earliest"
    );
}

#[test]
fn idiot_reveal_toggle_changes_exile_result() {
    for reveal in [true, false] {
        let mut state = GameState::new(by_id("twelve").expect("twelve"), 99);
        state.set_idiot_reveal_enabled(reveal);
        for seat in 1..=12 {
            state.apply(Action::Join { seat }).expect("join");
        }
        state.apply(Action::Start { seed: 5 }).expect("start");
        // 第一夜空过，进入白天投票。
        for _ in 0..200 {
            if state.phase() == Phase::Voting {
                break;
            }
            let _ = state.apply(Action::Advance);
        }
        assert_eq!(state.phase(), Phase::Voting);
        let idiot = alive(&state, Role::Idiot)
            .into_iter()
            .next()
            .expect("idiot");
        for seat in state.alive_seats() {
            if seat != idiot {
                let _ = state.apply(Action::Vote {
                    seat,
                    target: Some(idiot),
                });
            }
        }
        state.apply(Action::Advance).expect("close vote");
        let player = state.player(idiot).expect("idiot");
        assert_eq!(
            player.idiot_revealed, reveal,
            "idiot.reveal_enabled 必须决定是否翻牌"
        );
        assert_eq!(player.alive, reveal, "翻牌关闭时白痴应像普通村民一样被放逐");
    }
}
