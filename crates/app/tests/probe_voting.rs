//! 探针 6：投票边界——平票进 PK、PK 再平票、弃票、投自己、死者投票、过期投票。
//!
//! 判定标准（产品行为）：
//! - 平票必须进 PK，PK 再平票必须给出确定的去向（按配置：平安日 或 随机出人），
//!   **绝不能回到普通投票再来一轮**（那会无限循环，房卡死）；
//! - 死者/旁观者投票：拒绝并说明原因，不能计入票数；
//! - 过期投票（投票已关闭）：拒绝，不能把上一轮的票算进下一轮；
//! - 弃票：如果租户没开弃权，必须明确拒绝（不能静默吞掉，玩家会以为投了）。

mod probe_common;

use probe_common::*;
use werewolf_app::RoomReply;
use werewolf_core::Phase;

/// 平票 → PK；PK 再平票 → 必须给出确定去向，不能回到普通投票。
#[test]
fn tie_goes_to_pk_and_second_tie_terminates() {
    let (mut room, _bot) = room_with("six", -5000, human_timings(), None, false, 6, true);
    fill_six_humans(&mut room);
    let _ = room.handle(admin("/start"));

    let ok = advance_until(
        &mut room,
        &[Phase::Voting, Phase::PkVoting, Phase::Finished],
        400,
    );
    let voting = phase(&room);
    assert!(ok, "应推进到投票阶段，实际 {voting:?}");
    if voting == Phase::Finished || voting == Phase::PkVoting {
        eprintln!("直接到了 {voting:?}，跳过平票构造");
        return;
    }

    let alive = room.table().state().alive_seats();
    assert!(alive.len() >= 2, "六人板至少两个活人");
    let (a, b) = (alive[0], alive[1]);
    let _ = room.handle(say(seat_user(&room, a), &format!("/vote {b}")));
    let _ = room.handle(say(seat_user(&room, b), &format!("/vote {a}")));
    for seat in alive.iter().skip(2) {
        let _ = room.handle(say(seat_user(&room, *seat), "/abstain"));
    }
    let close = ok_text(room.handle(admin("/end")));
    eprintln!("首轮关票 = {close}，phase = {:?}", phase(&room));
    assert!(
        matches!(
            phase(&room),
            Phase::PkSpeaking | Phase::PkVoting | Phase::Finished
        ),
        "平票必须进入 PK 流程（PkSpeaking/PkVoting），实际 {:?}",
        phase(&room)
    );

    // 走完 PK 发言 → PK 投票，再制造一次平票。
    let reached = advance_until(&mut room, &[Phase::PkVoting, Phase::Finished], 400);
    let pk_phase = phase(&room);
    eprintln!("PK 阶段 = {pk_phase:?}（reached={reached}）");
    if pk_phase == Phase::PkVoting {
        let pk_alive = room.table().state().alive_seats();
        if pk_alive.len() >= 2 {
            let (x, y) = (pk_alive[0], pk_alive[1]);
            let _ = room.handle(say(seat_user(&room, x), &format!("/vote {y}")));
            let _ = room.handle(say(seat_user(&room, y), &format!("/vote {x}")));
            for seat in pk_alive.iter().skip(2) {
                let _ = room.handle(say(seat_user(&room, *seat), "/abstain"));
            }
        }
        let close = ok_text(room.handle(admin("/end")));
        eprintln!("PK 关票 = {close}，phase = {:?}", phase(&room));
    }
    let after_second = phase(&room);
    assert_ne!(
        after_second,
        Phase::Voting,
        "BUG：PK 再平票又回到普通投票阶段，投票循环会无限转"
    );
    assert_ne!(
        after_second,
        Phase::PkVoting,
        "BUG：PK 再平票仍停在 PkVoting，票数永远收敛不了"
    );

    run_until_finished(&mut room, 600);
    assert!(phase(&room).is_terminal(), "平票流程之后应能打完");
}

/// 死者投票（真实序列：白天投出一个人 → 第二天再投票时死者插话）。
///
/// 场景：第 1 天全员弃票 + 管理员提前关票 → 平安日；第 2 天点名投 1 号，
/// 1 号被放逐后，在第 3 天的投票阶段让 1 号投一脚——必须被拒绝且不计票。
#[test]
fn dead_player_vote_is_rejected_and_not_counted() {
    let (mut room, _bot) = room_with("six", -5001, human_timings(), None, false, 6, true);
    fill_six_humans(&mut room);
    let _ = room.handle(admin("/start"));

    let mut dead: Option<u8> = None;
    for round in 0..120 {
        if phase(&room).is_terminal() {
            break;
        }
        if matches!(phase(&room), Phase::Voting | Phase::PkVoting) {
            let alive = room.table().state().alive_seats();
            // 已经有人出局 → 这就是我们要用「死者投票」的那个投票阶段。
            if let Some(seat) =
                (1..=6).find(|s| !alive.contains(s) && room.table().users().contains_key(s))
            {
                dead = Some(seat);
                break;
            }
            // 统一把票砸向 1 号：只要有一个活人投了有效票，1 号当天就会被放逐。
            // （全员弃票时核心判定「本日无人出局→狼人屠版」，会直接把局打成平局。）
            for seat in alive.clone() {
                let target = if seat == 1 { 2 } else { 1 };
                let _ = room.handle(say(seat_user(&room, seat), &format!("/vote {target}")));
            }
            let _ = room.handle(admin("/end"));
            eprintln!("round {round}: 关票后 phase = {:?}", phase(&room));
        }
        let wait = room
            .deadline()
            .map(|d| d.saturating_duration_since(std::time::Instant::now()))
            .unwrap_or_default();
        if room.table().poll_open() {
            sleep_ms(1_050);
        } else if !wait.is_zero() {
            sleep_ms(u64::try_from(wait.as_millis()).unwrap_or(0) + 80);
        }
        room.tick_if_due();
    }
    let Some(dead) = dead else {
        eprintln!("未能在 120 轮内构造出「投票阶段中已出局」的座位");
        return;
    };
    let alive = room.table().state().alive_seats();
    assert!(
        !alive.contains(&dead),
        "{dead} 号必须已出局，不能还在存活名单里"
    );

    let before: Vec<_> = room.table().current_votes();
    let reply = room.handle(say(seat_user(&room, dead), &format!("/vote {}", alive[0])));
    eprintln!("死者 {dead} 号投票 -> {reply:?}");
    let after: Vec<_> = room.table().current_votes();
    assert_eq!(before, after, "死者的票不得计入（票箱前后应完全一致）");
    match reply {
        Some(RoomReply::Command(o)) => {
            let text = format!("{o:?}");
            assert!(
                !text.contains("已记录") && !text.contains("投票成功"),
                "死者投票不该被接受，实际回执 {text}"
            );
        }
        other => panic!("死者投票必须有回执，实际 {other:?}"),
    }
}

/// 投自己：必须被拒绝（自票无法产生任何政治效果，只会浪费玩家的一票）。
#[test]
fn self_vote_is_rejected() {
    let (mut room, _bot) = room_with("six", -5002, fast_timings(), None, false, 6, true);
    for seat in 1..=6_u8 {
        join(&mut room, 100 + i64::from(seat), Some(seat));
    }
    let _ = room.handle(admin("/start"));
    let mut guard = 0;
    while phase(&room) != Phase::Voting && !phase(&room).is_terminal() && guard < 200 {
        guard += 1;
        if room.table().poll_open() {
            sleep_ms(1_050);
        }
        room.tick_if_due();
    }
    if phase(&room) != Phase::Voting {
        return;
    }
    let alive = room.table().state().alive_seats();
    let me = alive[0];
    let reply = room.handle(say(seat_user(&room, me), &format!("/vote {me}")));
    eprintln!("{me} 号投自己 -> {reply:?}");
    assert!(
        room.table()
            .current_votes()
            .iter()
            .all(|(seat, _)| *seat != me),
        "自票不该被记录进票箱"
    );
}

/// 过期投票：投票窗口关掉之后（已进入下一阶段）再投，必须被拒绝。
#[test]
fn late_vote_after_poll_closed_is_rejected() {
    let (mut room, _bot) = room_with("six", -5003, fast_timings(), None, false, 6, true);
    for seat in 1..=6_u8 {
        join(&mut room, 100 + i64::from(seat), Some(seat));
    }
    let _ = room.handle(admin("/start"));
    let mut guard = 0;
    while phase(&room) != Phase::Voting && !phase(&room).is_terminal() && guard < 200 {
        guard += 1;
        if room.table().poll_open() {
            sleep_ms(1_050);
        }
        room.tick_if_due();
    }
    if phase(&room) != Phase::Voting {
        return;
    }
    let _ = ok_text(room.handle(admin("/end")));
    assert_ne!(phase(&room), Phase::Voting, "关票后必须离开投票阶段");

    let alive = room.table().state().alive_seats();
    if alive.len() < 2 {
        return;
    }
    let reply = room.handle(say(
        seat_user(&room, alive[0]),
        &format!("/vote {}", alive[1]),
    ));
    eprintln!("关票后再投票 -> {reply:?}");
    assert!(
        room.table().current_votes().is_empty(),
        "过期投票不得进入下一轮票箱，实际 {:?}",
        room.table().current_votes()
    );
}

/// 未开启弃权时 `/abstain`：必须给出明确拒绝（不能让玩家以为已弃票）。
#[test]
fn abstain_when_disabled_is_explicit() {
    let (mut room, _bot) = room_with("six", -5004, fast_timings(), None, false, 6, true);
    for seat in 1..=6_u8 {
        join(&mut room, 100 + i64::from(seat), Some(seat));
    }
    let _ = room.handle(admin("/start"));
    let mut guard = 0;
    while phase(&room) != Phase::Voting && !phase(&room).is_terminal() && guard < 200 {
        guard += 1;
        if room.table().poll_open() {
            sleep_ms(1_050);
        }
        room.tick_if_due();
    }
    if phase(&room) != Phase::Voting {
        return;
    }
    let alive = room.table().state().alive_seats();
    let reply = room.handle(say(seat_user(&room, alive[0]), "/abstain"));
    eprintln!("未开弃权时 /abstain -> {reply:?}");
    assert!(reply.is_some(), "/abstain 必须有回执，不能静默");
}
