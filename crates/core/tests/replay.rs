//! JSONL 回放夹具测试：`tests/fixtures/*.jsonl` → 期望结果。
//!
//! 夹具格式见 `docs/TESTVECTORS.md` §8。每条用例与 `tests/vectors.rs` 覆盖同一批
//! 规则点，但走「数据驱动」路径：数值与期望都写在 JSON 里，引擎改坏时这里先红。

use serde_json::Value;
use werewolf_core::board::{BoardError, WinCondition, validate};
use werewolf_core::role::{Faction, Role, Seat};
use werewolf_core::settle::{Death, DeathCause, NightRules, SameGuardAndSave, resolve_night};
use werewolf_core::view::{Perspective, Visibility};
use werewolf_core::vote::{Outcome, Vote, decide, resolve_pk, weighted_tally};
use werewolf_core::win::check_win;
use werewolf_core::wolf::{WolfTieBreak, tally_wolf_votes};

const NIGHT: &str = include_str!("fixtures/night.jsonl");
const VOTE: &str = include_str!("fixtures/vote.jsonl");
const WOLF: &str = include_str!("fixtures/wolf.jsonl");
const BOARD: &str = include_str!("fixtures/board.jsonl");
const WIN: &str = include_str!("fixtures/win.jsonl");
const VISIBILITY: &str = include_str!("fixtures/visibility.jsonl");

fn cases(src: &'static str) -> Vec<Value> {
    src.lines()
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with("//"))
        .map(|l| serde_json::from_str::<Value>(l).expect("夹具 JSON 必须逐行合法"))
        .collect()
}

fn id(case: &Value) -> &str {
    case["id"].as_str().expect("每条夹具需要 id")
}

fn opt_seat(v: &Value) -> Option<Seat> {
    v.as_u64().map(|n| n as Seat)
}

fn votes_of(v: &Value) -> Vec<Vote> {
    v.as_array()
        .expect("votes 必须是数组")
        .iter()
        .map(|pair| {
            let arr = pair.as_array().expect("每票是 [座位, 目标|null]");
            Vote {
                seat: arr[0].as_u64().expect("座位") as Seat,
                target: opt_seat(&arr[1]),
            }
        })
        .collect()
}

fn role_of(s: &str) -> Role {
    Role::from_id(s).unwrap_or_else(|| panic!("未知角色 {s}"))
}

fn win_of(s: &str) -> WinCondition {
    match s {
        "side" => WinCondition::Side,
        "city" => WinCondition::City,
        other => panic!("未知胜负条件 {other}"),
    }
}

fn board_err_tag(err: &BoardError) -> &'static str {
    match err {
        BoardError::Size(_) => "size",
        BoardError::Wolves(_) => "wolves",
        BoardError::DuplicateGod(_) => "duplicate_god",
        BoardError::NoGods => "no_gods",
        BoardError::NoVillagers => "no_villagers",
    }
}

fn death_json(deaths: &[Death]) -> Vec<Value> {
    deaths
        .iter()
        .map(|d| {
            let cause = match d.cause {
                DeathCause::Knife => "knife",
                DeathCause::Poison => "poison",
                DeathCause::Exile => "exile",
                DeathCause::Shot => "shot",
                DeathCause::Explode => "explode",
            };
            serde_json::json!({"seat": d.seat, "cause": cause})
        })
        .collect()
}

fn outcome_json(outcome: &Outcome) -> Value {
    match outcome {
        Outcome::Exiled(seat) => serde_json::json!({"outcome": "exiled", "seat": seat}),
        Outcome::Pk(seats) => serde_json::json!({"outcome": "pk", "seats": seats}),
        Outcome::NoExile => serde_json::json!({"outcome": "no_exile"}),
    }
}

#[test]
fn replay_night_settlement() {
    for case in cases(NIGHT) {
        let input = &case["input"];
        let rules = if case["kind"] == "night" {
            NightRules::default()
        } else {
            NightRules {
                same_guard_and_save: SameGuardAndSave::Alive,
                ..NightRules::default()
            }
        };
        let deaths = resolve_night(
            opt_seat(&input["knife"]),
            opt_seat(&input["guard"]),
            input["saved"].as_bool().unwrap_or(false),
            opt_seat(&input["poison"]),
            &rules,
        );
        assert_eq!(
            serde_json::json!(death_json(&deaths)),
            case["expect"]["deaths"],
            "{}",
            id(&case)
        );
    }
}

#[test]
fn replay_votes() {
    for case in cases(VOTE) {
        if case["kind"] == "classify" {
            let input = &case["input"];
            let voters: Vec<Seat> = input["voters"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_u64().unwrap() as Seat)
                .collect();
            let targets: Vec<Seat> = input["targets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_u64().unwrap() as Seat)
                .collect();
            let (accepted, rejected) =
                werewolf_core::vote::classify(&votes_of(&input["votes"]), &voters, &targets);
            assert_eq!(
                accepted.len(),
                case["expect"]["accepted"].as_u64().unwrap() as usize,
                "{}",
                id(&case)
            );
            assert_eq!(
                rejected.len(),
                case["expect"]["rejected"].as_u64().unwrap() as usize,
                "{}",
                id(&case)
            );
            continue;
        }

        let input = &case["input"];
        let sheriff = opt_seat(&input["sheriff"]);
        let weight = input["weight"].as_u64().unwrap() as u32;
        let tally = weighted_tally(&votes_of(&input["votes"]), sheriff, weight);
        let mut outcome = decide(&tally);
        if let Some(rounds) = input.get("pk_rounds_left").and_then(|v| v.as_u64()) {
            outcome = resolve_pk(outcome, rounds as u8);
        }
        assert_eq!(outcome_json(&outcome), case["expect"], "{}", id(&case));
    }
}

#[test]
fn replay_wolf_tally() {
    for case in cases(WOLF) {
        let input = &case["input"];
        let mode = match input["tie"].as_str().unwrap() {
            "earliest" => WolfTieBreak::Earliest,
            "random" => WolfTieBreak::Random,
            other => panic!("未知平票策略 {other}"),
        };
        let decision = tally_wolf_votes(
            &votes_of(&input["votes"]),
            mode,
            input["seed"].as_u64().unwrap(),
            input["day"].as_u64().unwrap() as u32,
        );
        if let Some(any) = case["expect"]["target_any"].as_array() {
            let got = decision.expect("期望有刀口").target;
            let allowed: Vec<Seat> = any.iter().map(|v| v.as_u64().unwrap() as Seat).collect();
            assert!(
                allowed.contains(&got),
                "{} 刀口 {got} 不在 {allowed:?}",
                id(&case)
            );
            if let Some(broken) = case["expect"]["tie_broken"].as_bool() {
                assert_eq!(decision.unwrap().tie_broken, broken, "{}", id(&case));
            }
        } else {
            match case["expect"].get("target") {
                Some(Value::Null) => assert!(decision.is_none(), "{} 期望空刀", id(&case)),
                Some(target) => {
                    let expected = opt_seat(target).expect("target 必须是座位号");
                    let got = decision.expect("期望有刀口");
                    assert_eq!(got.target, expected, "{}", id(&case));
                    if let Some(broken) = case["expect"]["tie_broken"].as_bool() {
                        assert_eq!(got.tie_broken, broken, "{}", id(&case));
                    }
                }
                None => assert!(decision.is_some(), "{} 缺少期望值", id(&case)),
            }
        }
    }
}

#[test]
fn replay_board_validation() {
    for case in cases(BOARD) {
        let input = &case["input"];
        let roles: Vec<Role> = input["roles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| role_of(v.as_str().unwrap()))
            .collect();
        let win = win_of(input["win"].as_str().unwrap());
        let result = validate(&roles, win);
        let expect = &case["expect"];
        if expect["ok"].as_bool().unwrap() {
            assert!(result.is_ok(), "{} 期望合法，实际 {result:?}", id(&case));
        } else {
            let err = result.expect_err("期望非法");
            assert_eq!(
                board_err_tag(&err),
                expect["error"].as_str().unwrap(),
                "{}",
                id(&case)
            );
        }
    }
}

#[test]
fn replay_win_check() {
    for case in cases(WIN) {
        let input = &case["input"];
        let alive: Vec<Role> = input["alive"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| role_of(v.as_str().unwrap()))
            .collect();
        let got = check_win(&alive, win_of(input["win"].as_str().unwrap()));
        let expect = match case["expect"]["winner"].as_str() {
            None => None,
            Some("wolf") => Some(Faction::Wolf),
            Some("good") => Some(Faction::Good),
            Some(other) => panic!("未知胜方 {other}"),
        };
        assert_eq!(got, expect, "{}", id(&case));
    }
}

#[test]
fn replay_visibility() {
    for case in cases(VISIBILITY) {
        let input = &case["input"];
        let visibility = match &input["visibility"] {
            Value::String(s) if s == "public" => Visibility::Public,
            Value::String(s) if s == "wolves" => Visibility::Wolves,
            Value::String(s) if s == "judge" => Visibility::Judge,
            other => Visibility::Seat(other["seat"].as_u64().expect("seat") as Seat),
        };
        let perspective = match &input["perspective"] {
            Value::Null => Perspective::public(),
            Value::String(s) if s == "judge" => Perspective::judge(),
            other => Perspective::player(
                other["seat"].as_u64().expect("seat") as Seat,
                role_of(other["role"].as_str().expect("role")),
            ),
        };
        assert_eq!(
            perspective.can_see(visibility),
            case["expect"]["visible"].as_bool().unwrap(),
            "{}",
            id(&case)
        );
    }
}
