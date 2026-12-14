//! 历史事故：猎人**被放逐**时 `exile()` 同时打开「遗言窗口」与「待开枪」，
//! `do_hunter_shoot` 的 `Phase::LastWords` 分支原先直接 `last_words.clear()`，
//! 等于把被放逐猎人的遗言吞掉（AI 猎人更是必丢）。
//!
//! 期望：开枪（或放弃）之后，发言权仍回到猎人自己，遗言窗口不能被清空；
//! 猎人说完再正常进入下一夜。

use werewolf_core::{Action, GameState, Phase, Role, Seat, board::by_id};

const BOARD: &str = "twelve_guard";

fn state() -> GameState {
    let mut state = GameState::new(by_id(BOARD).expect(BOARD), 99);
    for seat in 1..=12 {
        state.apply(Action::Join { seat }).expect("入座");
    }
    state.apply(Action::Start { seed: 11 }).expect("开局");
    state
}

fn seat_of(state: &GameState, role: Role) -> Seat {
    state
        .players()
        .iter()
        .find(|p| p.alive && p.role == role)
        .expect("角色存在")
        .seat
}

/// 把局面推到「白天投票」，并让所有人投给指定座位，返回是否放逐成功。
fn exile(state: &mut GameState, target: Seat) {
    let mut guard = 0;
    while state.phase() != Phase::Voting {
        if state.pending_hunter().is_some() {
            panic!("放逐前不该有待开枪猎人");
        }
        state.apply(Action::Advance).expect("推进到投票");
        guard += 1;
        assert!(guard < 40, "推不到投票阶段，当前 {:?}", state.phase());
    }
    let voters: Vec<Seat> = state
        .players()
        .iter()
        .filter(|p| p.alive && !p.left && p.can_vote && p.seat != target)
        .map(|p| p.seat)
        .collect();
    for seat in &voters {
        let _ = state.apply(Action::Vote {
            seat: *seat,
            target: Some(target),
        });
    }
    let mut guard = 0;
    while state.phase() == Phase::Voting {
        state.apply(Action::Advance).expect("结算投票");
        guard += 1;
        assert!(guard < 10, "投票结算卡住");
    }
}

#[test]
fn exiled_hunter_keeps_last_words_after_shooting() {
    let mut s = state();
    let hunter = seat_of(&s, Role::Hunter);
    exile(&mut s, hunter);
    assert_eq!(s.phase(), Phase::LastWords, "被放逐者进入遗言");
    assert_eq!(s.speaker(), Some(hunter), "发言权应归被放逐的猎人");
    assert_eq!(s.pending_hunter(), Some(hunter), "同时待开枪");

    // 猎人开枪带走一个存活者。
    let victim = s
        .alive_seats()
        .into_iter()
        .find(|seat| *seat != hunter)
        .expect("有活人");
    s.apply(Action::HunterShoot {
        seat: hunter,
        target: Some(victim),
    })
    .expect("开枪");

    assert_eq!(s.pending_hunter(), None, "开枪后清待开枪");
    assert_eq!(
        s.phase(),
        Phase::Speaking,
        "开枪后进入白天发言，不能直接入夜"
    );
    assert_eq!(s.speaker(), Some(hunter), "发言权必须还给猎人自己（遗言）");
    assert!(
        s.events().iter().any(|e| e.text.contains("遗言")),
        "遗言提示事件应存在"
    );

    // 猎人说完遗言 → 走正常放逐后流程（当天投票已用过，直接入夜）。
    let mut guard = 0;
    while s.phase() == Phase::LastWords || s.phase() == Phase::Speaking {
        s.apply(Action::Advance).expect("推进遗言");
        guard += 1;
        assert!(guard < 8, "遗言推进卡住");
    }
    assert!(
        matches!(s.phase(), Phase::Voting | Phase::Night | Phase::Finished),
        "遗言后应回到流程内，实际 {:?}",
        s.phase()
    );
}

#[test]
fn exiled_hunter_can_pass_and_speak() {
    let mut s = state();
    let hunter = seat_of(&s, Role::Hunter);
    exile(&mut s, hunter);
    s.apply(Action::HunterShoot {
        seat: hunter,
        target: None,
    })
    .expect("放弃开枪");
    assert_eq!(s.phase(), Phase::Speaking, "放弃开枪同样要留遗言");
    assert_eq!(s.speaker(), Some(hunter));
}
