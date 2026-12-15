//! TESTVECTORS §6「发言权矩阵」的可执行版本：只断言 `ChatPort` 调用序列，
//! 不依赖 Telegram。核心约束：只动入座玩家、只逐人限制、幂等不重发。

use werewolf_core::{MessageVerdict, Phase, RecordingPort, Seat, VoiceEngine};

fn engine(seats: &[Seat]) -> (VoiceEngine, RecordingPort) {
    (VoiceEngine::new(seats.to_vec()), RecordingPort::default())
}

fn seats(n: Seat) -> Vec<Seat> {
    (1..=n).collect()
}

#[test]
fn lobby_restores_speech_for_everyone() {
    let (mut e, mut port) = engine(&seats(9));
    // 先确保平台记忆处于全员禁言，才能观察大厅的放行（初始记忆为 true 时幂等不重复下发）。
    e.enter(Phase::Night, None, &mut port);
    let before = port.calls().len();
    e.enter(Phase::Lobby, None, &mut port);
    assert_eq!(
        &port.calls()[before..],
        &seats(9).into_iter().map(|s| (s, true)).collect::<Vec<_>>(),
        "大厅阶段应放开所有人的文字权限（P8）"
    );
    assert_eq!(e.current(), None);
}

#[test]
fn night_mutes_all_seated_players_exactly_once() {
    let (mut e, mut port) = engine(&seats(9));
    e.enter(Phase::Night, None, &mut port);
    assert_eq!(
        port.calls(),
        &seats(9).into_iter().map(|s| (s, false)).collect::<Vec<_>>()
    );
    // Dawn 阶段同样全员禁言，但状态没变 → 不应重复调用。
    e.enter(Phase::Dawn, None, &mut port);
    assert_eq!(port.calls().len(), 9, "幂等：状态不变不重复调用");
    // 投票阶段仍全员禁言。
    e.enter(Phase::Voting, None, &mut port);
    assert_eq!(port.calls().len(), 9);
}

#[test]
fn speaking_allows_only_the_current_speaker() {
    let (mut e, mut port) = engine(&seats(9));
    e.enter(Phase::Night, None, &mut port);
    e.enter(Phase::Speaking, Some(3), &mut port);
    let calls = port.calls();
    // 只有 3 号由 false → true。
    assert_eq!(&calls[9..], &[(3, true)]);
    assert_eq!(e.current(), Some(3));

    // 3 号发言与配额。
    for expected in [2_u8, 1, 0] {
        assert_eq!(
            e.on_message(3),
            MessageVerdict::Allowed {
                remaining: Some(expected)
            }
        );
    }
    assert_eq!(e.on_message(3), MessageVerdict::OutOfQuota);
    // 其他人一律 Muted。
    assert_eq!(e.on_message(4), MessageVerdict::Muted);

    // 换人发言：旧人收回、新人放行，旧配额清零。
    e.enter(Phase::Speaking, Some(5), &mut port);
    let calls = port.calls();
    assert_eq!(&calls[calls.len() - 2..], &[(3, false), (5, true)]);
    assert_eq!(
        e.on_message(5),
        MessageVerdict::Allowed { remaining: Some(2) }
    );
}

#[test]
fn last_words_and_pk_follow_the_same_rule() {
    for phase in [Phase::LastWords, Phase::PkSpeaking] {
        let (mut e, mut port) = engine(&seats(6));
        e.enter(phase, Some(2), &mut port);
        assert_eq!(e.current(), Some(2));
        assert_eq!(
            e.on_message(2),
            MessageVerdict::Allowed { remaining: Some(2) }
        );
        assert_eq!(e.on_message(6), MessageVerdict::Muted);
    }
}

#[test]
fn finished_releases_everyone() {
    let (mut e, mut port) = engine(&seats(5));
    e.enter(Phase::Night, None, &mut port);
    e.enter(Phase::Speaking, Some(1), &mut port);
    let before = port.calls().len();
    e.enter(Phase::Finished, None, &mut port);
    let calls = port.calls();
    // P10：局终解除限制，所有仍被禁的座位都被放行。
    assert_eq!(calls.len() - before, 4, "局终解除其余 4 人的禁言");
    assert!(calls[before..].iter().all(|(_, allowed)| *allowed));
    assert_eq!(e.current(), None);
}

#[test]
fn finished_from_lobby_releases_everyone() {
    // 报名直接解散：也要把大厅已放入的文字权限保持为放行，不重新禁言。
    let (mut e, mut port) = engine(&seats(3));
    e.enter(Phase::Night, None, &mut port);
    e.enter(Phase::Lobby, None, &mut port);
    let before = port.calls().len();
    e.enter(Phase::Finished, None, &mut port);
    assert_eq!(port.calls().len(), before, "幂等：已是放行态不重复下发");
    assert!(port.calls()[before..].iter().all(|(_, allowed)| *allowed));
}

#[test]
fn restore_all_forces_true_even_when_remembered_allowed() {
    let (mut e, mut port) = engine(&seats(3));
    // 记忆里全是 true（初始大厅态），restore_all 仍必须逐人强制下发。
    assert_eq!(e.restore_all(&mut port), 3);
    assert_eq!(
        port.calls(),
        &seats(3).into_iter().map(|s| (s, true)).collect::<Vec<_>>()
    );
}

#[test]
fn leaving_player_is_no_longer_managed() {
    let (mut e, mut port) = engine(&seats(4));
    e.enter(Phase::Night, None, &mut port);
    let before = port.calls().len();
    e.leave(4, &mut port);
    // 离场先解禁：4 号必须收到一条「允许发言」，否则群里会留下幽灵禁言（J-2 / I-6）。
    assert_eq!(&port.calls()[before..], &[(4, true)]);
    let before = port.calls().len();
    e.enter(Phase::Speaking, Some(1), &mut port);
    let calls = port.calls();
    // 只有 1 号被放行，已离场的 4 号不再收到任何调用。
    assert_eq!(&calls[before..], &[(1, true)]);
    assert!(
        calls
            .iter()
            .all(|(seat, _)| *seat != 4 || calls[..before].contains(&(4, true)))
    );
}

#[test]
fn only_seated_players_are_ever_touched() {
    let (mut e, mut port) = engine(&[2, 5, 9]);
    for phase in [
        Phase::Night,
        Phase::Dawn,
        Phase::Speaking,
        Phase::Voting,
        Phase::Finished,
    ] {
        e.enter(phase, Some(5), &mut port);
    }
    let touched: std::collections::BTreeSet<Seat> =
        port.calls().iter().map(|(seat, _)| *seat).collect();
    assert_eq!(
        touched,
        [2, 5, 9].into_iter().collect(),
        "未入座群友不得被修改权限"
    );
}
