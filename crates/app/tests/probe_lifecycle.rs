//! 探针 1：完整生命周期——连续打三局，中途不重启、不退群。
//!
//! 真实玩法里一个群会反复开局；任何「打完就锁死」的状态都会让第二局开不起来。
//! 判定标准（正确的产品行为）：
//! - 每一局都能从 Lobby/Finished 走到 Finished；
//! - 三局之间座位一个都不丢（同一批人不用重新 /join）；
//! - 不 panic。

mod probe_common;

use probe_common::*;
use werewolf_core::Phase;

/// 三连局：AI 补满 6 座，打完 → 再开 → 打完 → 再开 → 打完。
#[test]
fn three_consecutive_games_keep_seats_and_finish() {
    let (mut room, _bot, _store) = six_room(-1000);

    // 两个真人占 1/2 号，其余由 AI 补齐（线上主路径）。
    join(&mut room, 101, Some(1));
    join(&mut room, 102, Some(2));
    assert_eq!(room.table().users().len(), 2, "两个真人已入座");

    for round in 1..=3 {
        let before_users = room.table().users().clone();
        let before_seats: Vec<u8> = before_users.keys().copied().collect();

        let reply = room.handle(admin("/start"));
        let msg = ok_text(reply);
        eprintln!("[round {round}] start -> {msg}");
        assert_ne!(
            phase(&room),
            Phase::Lobby,
            "第 {round} 局：/start 之后必须离开大厅，实际 {:?}",
            phase(&room)
        );
        assert_eq!(
            room.table().ai_seats().len(),
            4,
            "第 {round} 局：4 个空位应由 AI 补齐"
        );
        assert_eq!(
            room.table().round_no(),
            round as u64,
            "第 {round} 局：round_no 应逐局递增"
        );

        let ticks = run_until_finished(&mut room, 400);
        assert!(
            phase(&room).is_terminal(),
            "第 {round} 局：应在 400 tick 内打完，实际停在 {:?}（用了 {ticks} tick）",
            phase(&room)
        );
        assert!(
            room.table().state().result().is_some(),
            "第 {round} 局：必须产出胜负结果"
        );

        // 座位不许丢：同一批真人还在原来的座位上。
        assert_eq!(
            room.table().users(),
            &before_users,
            "第 {round} 局结束后真人座位被改动（原 {before_seats:?}）"
        );
        assert!(
            room.table().seat_of(101).is_some() && room.table().seat_of(102).is_some(),
            "第 {round} 局结束后两个真人应仍占座"
        );

        // 局间没有重启：Room 仍是同一个对象，agent 侧不需要重建。
        room.tick_if_due();
        assert_eq!(phase(&room), Phase::Finished, "终局后 tick 不应改阶段");
    }

    // 三局结束都还得能继续操作：再来第四局。
    let _fourth = ok_text(room.handle(admin("/start")));
    assert_eq!(room.table().round_no(), 4);
}

/// 局中玩家的座位在整局里不该消失；终局后 /status 仍能报出座位。
#[test]
fn seats_survive_full_game_and_status_still_reports_them() {
    let (mut room, _bot, _store) = six_room(-1001);
    join(&mut room, 201, Some(3));
    let _ = room.handle(admin("/start"));
    assert_ne!(phase(&room), Phase::Lobby);

    // 全程盯座位：任何一次阶段推进都不能把真人座位清掉。
    for _ in 0..400 {
        if phase(&room).is_terminal() {
            break;
        }
        assert_eq!(
            room.table().seat_of(201),
            Some(3),
            "局中 201 的座位丢了（阶段 {:?}）",
            phase(&room)
        );
        if room.table().poll_open() {
            sleep_ms(1_050);
        }
        room.tick_if_due();
    }
    assert!(
        phase(&room).is_terminal(),
        "应打完，实际 {:?}",
        phase(&room)
    );

    let status = ok_text(room.handle(say(201, "/status")));
    assert!(
        status.contains('3'),
        "/status 应能报出 201 仍在 3 号座，实际：{status}"
    );
}
