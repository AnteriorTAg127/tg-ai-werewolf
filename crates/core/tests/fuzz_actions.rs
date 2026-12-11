//! 随机动作序列的健壮性回归：固定种子 xorshift，把「合法/非法动作」混着打，
//! 只要求引擎**不 panic、状态自洽**；非法动作必须返回 `Err` 而不是破坏状态。
//!
//! 覆盖：九人/十二人 × 警长开/关，含竞选、开枪、徽章、投票、推进与乱序动作。

use werewolf_core::{Action, BadgeMode, GameState, Phase, Seat, board::by_id, vote::VOTE_UNIT};

/// 64 位 xorshift，测试内固定种子，可复现。
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[test]
fn random_action_storm_keeps_state_consistent() {
    // 默认 48 个种子进 CI；`WEREWOLF_FUZZ_SEEDS=500` 可做长时间浸泡测试。
    let seeds: u64 = std::env::var("WEREWOLF_FUZZ_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(48);
    for seed in 1..=seeds {
        let board = if seed % 2 == 0 { "nine" } else { "twelve" };
        let board = by_id(board).expect("board");
        let seats = board.seats();
        let mut state = GameState::new(board, 99);
        if seed % 3 != 0 {
            state.set_sheriff(seed % 2 == 0, BadgeMode::Transfer, VOTE_UNIT * 3 / 2);
        }
        for seat in 1..=seats {
            state.apply(Action::Join { seat }).expect("入座");
        }
        state.apply(Action::Start { seed }).expect("开局");

        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for step in 0..400 {
            let seat: Seat = 1 + Seat::try_from(rng.below(u64::from(seats))).expect("座位");
            let target_seat: Seat = 1 + Seat::try_from(rng.below(u64::from(seats))).expect("座位");
            let target: Option<Seat> = Some(target_seat);
            let action = match rng.below(15) {
                0 => Action::Advance,
                1 => Action::WolfKill { seat, target },
                2 => Action::SeerCheck {
                    seat,
                    target: target_seat,
                },
                3 => Action::WitchHeal { seat },
                4 => Action::WitchPoison {
                    seat,
                    target: target_seat,
                },
                5 => Action::GuardProtect {
                    seat,
                    target: target_seat,
                },
                6 => Action::HunterShoot { seat, target },
                7 => Action::Vote { seat, target },
                8 => Action::SheriffRun { seat, run: true },
                9 => Action::SheriffRun { seat, run: false },
                10 => Action::BadgeTransfer {
                    from: seat,
                    to: target,
                },
                11 => Action::BadgeTransfer {
                    from: seat,
                    to: None,
                },
                12 => Action::SelfExplode { seat },
                13 => Action::Join { seat },
                _ => Action::Start { seed },
            };
            // 非法动作必须安全失败；合法动作继续推进。
            let _ = state.apply(action);

            if step % 50 == 0 {
                check_invariants(&state, seats, seed, step);
            }
            if state.phase() == Phase::Finished {
                break;
            }
        }
        check_invariants(&state, seats, seed, 400);
        if state.phase() == Phase::Finished {
            assert!(state.result().is_some(), "seed {seed}: 终局必须有结果");
        } else {
            assert!(state.day() <= 100, "seed {seed}: 天数失控 {}", state.day());
        }
    }
}

fn check_invariants(state: &GameState, seats: Seat, seed: u64, step: usize) {
    let players = state.players();
    assert_eq!(players.len(), usize::from(seats), "seed {seed} step {step}");
    let mut seen = std::collections::BTreeSet::new();
    for p in players {
        assert!(p.seat >= 1 && p.seat <= seats, "seed {seed} step {step}");
        assert!(seen.insert(p.seat), "seed {seed} step {step}: 座位重复");
    }
    let alive = state.alive_seats();
    assert!(
        alive.iter().all(|s| seen.contains(s)),
        "seed {seed} step {step}: 存活座位越界"
    );
    if let Some(sheriff) = state.sheriff() {
        assert!(seen.contains(&sheriff), "seed {seed} step {step}: 警长越界");
    }
    assert!(
        !state.phase().is_terminal() || state.result().is_some(),
        "seed {seed} step {step}: finished 但无结果"
    );
}
