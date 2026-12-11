//! 验收用例：逐条对应 `docs/TESTVECTORS.md` §1–§5。改动引擎时这些用例是硬门禁。

use werewolf_core::board::{BoardError, WinCondition, builtin, by_id, validate};
use werewolf_core::rng::SplitMix64;
use werewolf_core::role::{Faction, Role, Seat};
use werewolf_core::settle::{
    Death, DeathCause, NightRules, SameGuardAndSave, can_hunter_shoot, guard_allows, primary_cause,
    resolve_night,
};
use werewolf_core::vote::{
    DEFAULT_SHERIFF_WEIGHT, Outcome, VOTE_UNIT, Vote, classify, decide, resolve_pk, weighted_tally,
};
use werewolf_core::win::check_win;
use werewolf_core::wolf::{WolfTieBreak, tally_wolf_votes};

fn default_rules() -> NightRules {
    NightRules::default()
}

fn d(seat: Seat, cause: DeathCause) -> Death {
    Death { seat, cause }
}

// ── §1 夜间结算 ─────────────────────────────────────────────────────────────

#[test]
fn n01_simple_knife() {
    let deaths = resolve_night(Some(3), None, false, None, &default_rules());
    assert_eq!(deaths, vec![d(3, DeathCause::Knife)]);
}

#[test]
fn n02_potion_saves() {
    assert!(resolve_night(Some(3), None, true, None, &default_rules()).is_empty());
}

#[test]
fn n03_guard_saves() {
    assert!(resolve_night(Some(3), Some(3), false, None, &default_rules()).is_empty());
}

#[test]
fn n04_same_guard_and_save_dies() {
    // R1：同守同救仍死（默认 Die）
    let deaths = resolve_night(Some(3), Some(3), true, None, &default_rules());
    assert_eq!(deaths, vec![d(3, DeathCause::Knife)]);
}

#[test]
fn n04b_same_guard_and_save_alive_when_configured() {
    // 配置项 same_guard_and_save="alive" 时免疫
    let rules = NightRules {
        same_guard_and_save: SameGuardAndSave::Alive,
        ..default_rules()
    };
    assert!(resolve_night(Some(3), Some(3), true, None, &rules).is_empty());
}

#[test]
fn n05_guard_wrong_target_has_no_effect() {
    let deaths = resolve_night(Some(3), Some(5), false, None, &default_rules());
    assert_eq!(deaths, vec![d(3, DeathCause::Knife)]);
}

#[test]
fn n06_knife_and_poison_same_target_dies_once_as_knife() {
    // R3：刀毒同人只死一次，死因记刀
    let deaths = resolve_night(Some(3), None, false, Some(3), &default_rules());
    assert_eq!(deaths, vec![d(3, DeathCause::Knife)]);
    assert_eq!(primary_cause(&deaths, 3), Some(DeathCause::Knife));
}

#[test]
fn n07_two_deaths_knife_first() {
    let deaths = resolve_night(Some(3), None, false, Some(4), &default_rules());
    assert_eq!(
        deaths,
        vec![d(3, DeathCause::Knife), d(4, DeathCause::Poison)]
    );
}

#[test]
fn n08_empty_knife_no_knife_death() {
    let deaths = resolve_night(None, None, false, Some(4), &default_rules());
    assert_eq!(deaths, vec![d(4, DeathCause::Poison)]);
}

#[test]
fn n09_nobody_acts() {
    assert!(resolve_night(None, None, false, None, &default_rules()).is_empty());
}

#[test]
fn n10_same_guard_save_plus_same_target_poison() {
    let deaths = resolve_night(Some(3), Some(3), true, Some(3), &default_rules());
    assert_eq!(deaths, vec![d(3, DeathCause::Knife)]);
}

#[test]
fn n11_same_guard_save_plus_other_poison() {
    let deaths = resolve_night(Some(3), Some(3), true, Some(4), &default_rules());
    assert_eq!(
        deaths,
        vec![d(3, DeathCause::Knife), d(4, DeathCause::Poison)]
    );
}

#[test]
fn n12_guard_other_target_while_potion_saves() {
    assert!(resolve_night(Some(3), Some(5), true, None, &default_rules()).is_empty());
}

#[test]
fn n13_poison_unavailable_equals_no_poison() {
    let deaths = resolve_night(Some(3), None, false, None, &default_rules());
    assert_eq!(deaths, vec![d(3, DeathCause::Knife)]);
}

#[test]
fn hunter_shoot_matrix() {
    assert!(can_hunter_shoot(DeathCause::Knife), "B10：记「刀」可开枪");
    assert!(!can_hunter_shoot(DeathCause::Poison), "R4：被毒不可开枪");
    assert!(can_hunter_shoot(DeathCause::Exile), "R5：被放逐可开枪");
    assert!(can_hunter_shoot(DeathCause::Shot));
}

#[test]
fn guard_no_repeat() {
    let rules = default_rules();
    assert!(
        !guard_allows(7, Some(7), &rules),
        "G4：不可连续两夜守同一人"
    );
    assert!(guard_allows(7, Some(8), &rules));
    assert!(guard_allows(7, None, &rules));
}

// ── §2 计票 ─────────────────────────────────────────────────────────────────

fn votes(pairs: &[(Seat, Option<Seat>)]) -> Vec<Vote> {
    pairs
        .iter()
        .map(|(s, t)| Vote {
            seat: *s,
            target: *t,
        })
        .collect()
}

#[test]
fn v01_plain_majority() {
    let t = weighted_tally(
        &votes(&[(1, Some(2)), (2, Some(3)), (3, Some(2))]),
        None,
        DEFAULT_SHERIFF_WEIGHT,
    );
    assert_eq!(
        t,
        [(2, 2 * VOTE_UNIT), (3, VOTE_UNIT)].into_iter().collect()
    );
    assert_eq!(decide(&t), Outcome::Exiled(2));
}

#[test]
fn v02_sheriff_weight_does_not_flip() {
    let t = weighted_tally(
        &votes(&[(1, Some(2)), (2, Some(3)), (3, Some(2))]),
        Some(2),
        DEFAULT_SHERIFF_WEIGHT,
    );
    assert_eq!(
        t,
        [(2, 2 * VOTE_UNIT), (3, DEFAULT_SHERIFF_WEIGHT)]
            .into_iter()
            .collect()
    );
    assert_eq!(decide(&t), Outcome::Exiled(2));
}

#[test]
fn v03_sheriff_weight_flips() {
    let t = weighted_tally(
        &votes(&[(1, Some(2)), (2, Some(3)), (3, Some(3))]),
        Some(2),
        DEFAULT_SHERIFF_WEIGHT,
    );
    assert_eq!(decide(&t), Outcome::Exiled(3));
}

#[test]
fn v04_abstain_not_counted_ties_into_pk() {
    let t = weighted_tally(
        &votes(&[(1, Some(2)), (2, Some(3)), (3, None)]),
        None,
        DEFAULT_SHERIFF_WEIGHT,
    );
    assert_eq!(decide(&t), Outcome::Pk(vec![2, 3]));
}

#[test]
fn v05_all_abstain_no_exile() {
    let t = weighted_tally(
        &votes(&[(1, None), (2, None), (3, None)]),
        None,
        DEFAULT_SHERIFF_WEIGHT,
    );
    assert!(t.is_empty());
    assert_eq!(decide(&t), Outcome::NoExile);
}

#[test]
fn v06_sheriff_vote_breaks_tie() {
    let t = weighted_tally(
        &votes(&[(1, Some(2)), (2, Some(2)), (3, Some(3)), (4, Some(3))]),
        Some(1),
        DEFAULT_SHERIFF_WEIGHT,
    );
    assert_eq!(
        t,
        [(2, 2 * VOTE_UNIT + 500), (3, 2 * VOTE_UNIT)]
            .into_iter()
            .collect()
    );
    assert_eq!(decide(&t), Outcome::Exiled(2));
}

#[test]
fn v07_plain_tie_into_pk() {
    let t = weighted_tally(
        &votes(&[(1, Some(2)), (2, Some(3)), (3, Some(2)), (4, Some(3))]),
        None,
        DEFAULT_SHERIFF_WEIGHT,
    );
    assert_eq!(decide(&t), Outcome::Pk(vec![2, 3]));
}

#[test]
fn v08_pk_tie_again_after_pk_rounds_hit_no_exile() {
    // R12：PK 轮再平票且加时轮次用尽 ⇒ 本日无人出局
    let t = weighted_tally(
        &votes(&[(1, Some(2)), (2, Some(3))]),
        None,
        DEFAULT_SHERIFF_WEIGHT,
    );
    assert_eq!(decide(&t), Outcome::Pk(vec![2, 3]));
    assert_eq!(resolve_pk(decide(&t), 0), Outcome::NoExile);
    assert_eq!(resolve_pk(decide(&t), 1), Outcome::Pk(vec![2, 3]));
}

#[test]
fn v09_pk_decides() {
    let t = weighted_tally(
        &votes(&[(1, Some(2)), (2, Some(3)), (3, Some(2))]),
        None,
        DEFAULT_SHERIFF_WEIGHT,
    );
    assert_eq!(decide(&t), Outcome::Exiled(2));
}

#[test]
fn v10_dead_voter_vote_rejected() {
    let (accepted, rejected) = classify(
        &votes(&[(1, Some(2))]),
        &[2, 3], // 1 已出局
        &[2, 3],
    );
    assert!(accepted.is_empty());
    assert_eq!(rejected.len(), 1);
}

#[test]
fn self_vote_and_dead_target_rejected() {
    let (accepted, rejected) = classify(
        &votes(&[(1, Some(1)), (2, Some(9)), (3, Some(4)), (4, None)]),
        &[1, 2, 3, 4],
        &[1, 2, 3, 4],
    );
    assert_eq!(
        accepted,
        votes(&[(3, Some(4)), (4, None)]),
        "投自己与投死者被拒，弃票合法"
    );
    assert_eq!(rejected.len(), 2);
}

// ── §3 狼队刀口 ──────────────────────────────────────────────────────────────

#[test]
fn w01_single_target() {
    let decision = tally_wolf_votes(
        &votes(&[(1, Some(5)), (2, Some(5))]),
        WolfTieBreak::Earliest,
        0xDEAD_BEEF,
        1,
    )
    .expect("有票必有刀口");
    assert_eq!(decision.target, 5);
    assert!(!decision.tie_broken);
}

#[test]
fn w02_tie_earliest_vs_random() {
    let v = votes(&[(1, Some(5)), (2, Some(6))]);

    let earliest = tally_wolf_votes(&v, WolfTieBreak::Earliest, 0x0BAD_F00D, 1).unwrap();
    assert_eq!(earliest.target, 5);
    assert!(earliest.tie_broken);

    // 同 seed 同日可复现
    let a = tally_wolf_votes(&v, WolfTieBreak::Random, 0x0BAD_F00D, 1).unwrap();
    let b = tally_wolf_votes(&v, WolfTieBreak::Random, 0x0BAD_F00D, 1).unwrap();
    assert_eq!(a, b);
    assert!([5, 6].contains(&a.target));
}

#[test]
fn w03_majority() {
    let decision = tally_wolf_votes(
        &votes(&[(1, Some(5)), (2, Some(5)), (3, Some(6))]),
        WolfTieBreak::Earliest,
        1,
        2,
    )
    .unwrap();
    assert_eq!(decision.target, 5);
}

#[test]
fn w04_no_votes_means_empty_knife() {
    assert_eq!(tally_wolf_votes(&[], WolfTieBreak::Random, 7, 1), None);
}

#[test]
fn w05_vote_on_dead_target_rejected_before_tally() {
    let raw = votes(&[(1, Some(5)), (2, Some(5)), (3, Some(5))]);
    let (accepted, rejected) = classify(&raw, &[1, 2, 3], &[6, 7]);
    assert_eq!(accepted.len(), 0);
    assert_eq!(rejected.len(), 3);
    // 若 5 已死，有效票里只剩指向 6/7 的票；此处构造 2→6 的替补票
    let decision = tally_wolf_votes(&votes(&[(1, Some(6))]), WolfTieBreak::Earliest, 1, 2).unwrap();
    assert_eq!(decision.target, 6);
}

// ── §4 板子校验 ─────────────────────────────────────────────────────────────

fn roles(list: &[Role]) -> Vec<Role> {
    list.to_vec()
}

#[test]
fn b01_to_b04_builtin_boards_valid() {
    for board in builtin() {
        validate(&board.roles, board.win)
            .unwrap_or_else(|e| panic!("内置板子 {} 校验失败: {e}", board.id));
    }
    assert_eq!(by_id("twelve_guard").unwrap().roles.len(), 12);
}

#[test]
fn b05_to_b12_invalid_boards() {
    use Role::{Guard, Hunter, Idiot, Seer, Villager, Witch, Wolf};

    let cases: Vec<(Vec<Role>, WinCondition, BoardError)> = vec![
        (
            roles(&[Wolf, Villager, Seer, Witch]),
            WinCondition::Side,
            BoardError::Size(4),
        ),
        (roles(&[Wolf; 13]), WinCondition::Side, BoardError::Size(13)),
        (roles(&[Wolf; 5]), WinCondition::Side, BoardError::Wolves(5)),
        (
            roles(&[Wolf, Wolf, Villager, Villager, Seer, Seer, Hunter]),
            WinCondition::Side,
            BoardError::DuplicateGod(Seer),
        ),
        (
            roles(&[Wolf; 5])
                .into_iter()
                .chain(roles(&[Villager; 3]))
                .collect(),
            WinCondition::Side,
            BoardError::NoGods,
        ),
        (
            roles(&[Wolf; 3])
                .into_iter()
                .chain(roles(&[Seer, Witch, Hunter]))
                .collect(),
            WinCondition::Side,
            BoardError::NoVillagers,
        ),
    ];
    for (list, win, expected) in cases {
        assert_eq!(validate(&list, win), Err(expected));
    }

    // B11：屠城不限神民比例
    validate(
        &roles(&[Wolf; 3])
            .into_iter()
            .chain(roles(&[Villager; 3]))
            .chain(roles(&[Seer, Witch, Hunter]))
            .collect::<Vec<_>>(),
        WinCondition::City,
    )
    .expect("B11 屠城局合法");

    // B12：下界 5 人合法
    validate(
        &roles(&[Wolf, Villager, Villager, Seer, Witch]),
        WinCondition::Side,
    )
    .expect("B12 下界合法");

    // 白痴计神职侧（R6 / B3）
    assert!(Idiot.is_god());
    assert!(Guard.is_god());
    let twelve = by_id("twelve").unwrap();
    assert_eq!(
        twelve.roles.iter().filter(|r| r.is_god()).count(),
        4,
        "12 人经典局 4 神（预女猎白）"
    );
}

// ── §5 胜负 ─────────────────────────────────────────────────────────────────

#[test]
fn f01_f02_side_win_by_wiping_one_side() {
    use Role::{Hunter, Seer, Villager, Witch, Wolf};
    // 神全灭：只剩民与狼
    assert_eq!(
        check_win(&[Wolf, Villager, Villager], WinCondition::Side),
        Some(Faction::Wolf)
    );
    // 民全灭：只剩神与狼
    assert_eq!(
        check_win(&[Wolf, Seer, Witch, Hunter], WinCondition::Side),
        Some(Faction::Wolf)
    );
}

#[test]
fn f03_wolves_extinct_wins_for_good_even_if_villagers_gone() {
    use Role::Seer;
    // R20：狼全灭优先
    assert_eq!(check_win(&[Seer], WinCondition::Side), Some(Faction::Good));
    assert_eq!(
        check_win(&[], WinCondition::City),
        Some(Faction::Good),
        "无人存活时也判好人胜（狼已全灭）"
    );
}

#[test]
fn f04_city_win() {
    use Role::{Seer, Wolf};
    assert_eq!(
        check_win(&[Wolf, Wolf], WinCondition::City),
        Some(Faction::Wolf)
    );
    assert_eq!(
        check_win(&[Wolf, Seer], WinCondition::City),
        None,
        "屠城局还有好人活着 ⇒ 继续"
    );
}

#[test]
fn f05_one_wolf_one_villager_one_god_continues() {
    use Role::{Seer, Villager, Wolf};
    assert_eq!(check_win(&[Wolf, Villager, Seer], WinCondition::Side), None);
}

#[test]
fn f07_hunter_shot_after_death_is_evaluated_post_shot() {
    // 猎人被放逐后开枪带走最后一只狼 ⇒ 判定发生在开枪之后
    let alive_after_shot = [Role::Villager, Role::Seer];
    assert_eq!(
        check_win(&alive_after_shot, WinCondition::Side),
        Some(Faction::Good)
    );
}

// ── 随机性：确定性自检 ───────────────────────────────────────────────────────

#[test]
fn splitmix_is_deterministic_and_diffuses() {
    let mut a = SplitMix64::new(42);
    let mut b = SplitMix64::new(42);
    let seq_a: Vec<u64> = (0..4).map(|_| a.next_u64()).collect();
    let seq_b: Vec<u64> = (0..4).map(|_| b.next_u64()).collect();
    assert_eq!(seq_a, seq_b);
    assert!(seq_a.windows(2).all(|w| w[0] != w[1]));
    assert_ne!(seq_a[0], seq_a[3]);
}
