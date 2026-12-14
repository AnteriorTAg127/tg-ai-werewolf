//! 探针 7：崩溃恢复——快照 → `restore_from_store` → 继续跑。
//!
//! 真实场景：机器人进程重启（部署、OOM、主机重启）时，群里那一局必须能接着打，
//! 而不是「重启即死局」。判定标准：
//! - 快照能恢复出**同一个局面**（阶段/天数/座位/角色）；
//! - 恢复后的房间能自己把这一局打完；
//! - 已结束的局不会被当成「未完成局」恢复出来（否则重启后群里会冒出幽灵对局）。

mod probe_common;

use probe_common::*;
use werewolf_app::AdminPlayerPolicy;
use werewolf_app::room::Room;
use werewolf_app::room::restore_from_store;
use werewolf_core::Phase;

/// 局中快照 → 恢复 → 继续打到底。
#[test]
fn restore_mid_game_and_finish() {
    let store = std::sync::Arc::new(werewolf_store::Store::open_in_memory().expect("store"));
    let (mut room, _bot) = room_with(
        "six",
        -6000,
        human_timings(),
        Some(std::sync::Arc::clone(&store)),
        true,
        6,
        false,
    );
    let _ = room.handle(admin("/start"));
    // 推进到「不是大厅」的某个中局阶段。
    let moved = advance_until(
        &mut room,
        &[Phase::Voting, Phase::Speaking, Phase::Night],
        60,
    );
    let phase_before = phase(&room);
    let day_before = room.table().state().day();
    let alive_before = room.table().state().alive_seats();
    let users_before = room.table().users().clone();
    eprintln!(
        "恢复前：{phase_before:?} 第 {day_before} 天，活人 {alive_before:?}（moved={moved}）"
    );
    let _ = room.handle(say(9_999, "/status")); // 触发一次落盘（生产路径：handle → persist）

    let data = restore_from_store(&store, -6000).expect("局中快照必须能恢复");
    let bot2 = RecordingBot::default();
    let mut restored = Room::restored(
        human_timings(),
        AdminPlayerPolicy::Reject,
        -6000,
        bot2,
        data,
    );
    restored.table_mut().set_dm_preflight(false);
    restored.enable_ai(werewolf_app::room::AiSetup {
        provider: Box::new(werewolf_ai::MockProvider::new(std::iter::empty::<
            &'static str,
        >())),
        fill: true,
        max_fill: 6,
        host_narration: false,
        review: false,
        demo: false,
    });

    assert_eq!(phase(&restored), phase_before, "恢复后阶段必须一致");
    assert_eq!(
        restored.table().state().day(),
        day_before,
        "恢复后天数必须一致"
    );
    assert_eq!(
        restored.table().state().alive_seats(),
        alive_before,
        "恢复后存活座位必须一致"
    );
    assert_eq!(
        restored.table().users(),
        &users_before,
        "恢复后座位/用户必须一致"
    );

    // 恢复出来【立刻】必须有一个可用的倒计时；
    // 否则 `run_loop` 会 `recv_timeout(86_400s)` 一觉睡到有人说话，
    // 群里看起来就是「机器人重启后不动了」。
    assert!(
        restored.deadline().is_some(),
        "BUG：恢复后的中局房间没有 deadline（{:?} 阶段），\
         线上 run_loop 会睡满 IDLE_WAIT=86_400 秒，直到有人发消息才醒 —— \
         玩家视角 = 机器人重启后卡死",
        phase(&restored)
    );

    // 恢复出来必须能自己打完（卡住就是「重启即死局」）。
    //
    // 注意：这里不能用 `probe_common::run_until_finished` —— 它在
    // 「deadline 还没到点」时会 `break`（那是慢计时场景的护栏），而恢复出来的房间
    // 刚起步，必然还没到点。这里按 deadline 精确等，模拟线上心跳。
    let mut ticks = 0;
    while !phase(&restored).is_terminal() && ticks < 600 {
        ticks += 1;
        if restored.table().poll_open() {
            sleep_ms(1_050);
        } else if let Some(deadline) = restored.deadline() {
            let wait = deadline.saturating_duration_since(std::time::Instant::now());
            if !wait.is_zero() {
                sleep_ms(u64::try_from(wait.as_millis()).unwrap_or(0) + 60);
            }
        } else {
            eprintln!(
                "恢复后的 {:?} 阶段没有 deadline，心跳无从触发",
                phase(&restored)
            );
            break;
        }
        restored.tick_if_due();
    }
    eprintln!("恢复后用了 {ticks} 次心跳，phase = {:?}", phase(&restored));
    assert!(
        phase(&restored).is_terminal(),
        "BUG：恢复后的房间打不完，停在 {:?}（用了 {ticks} 次心跳）",
        phase(&restored)
    );
}

/// 大厅快照 → 恢复：座位表要回来，且能直接开局。
#[test]
fn restore_lobby_keeps_seats_and_can_start() {
    let store = std::sync::Arc::new(werewolf_store::Store::open_in_memory().expect("store"));
    let (mut room, _bot) = room_with(
        "six",
        -6001,
        human_timings(),
        Some(std::sync::Arc::clone(&store)),
        true,
        6,
        false,
    );
    join(&mut room, 501, Some(1));
    join(&mut room, 502, Some(2));
    let _ = room.handle(say(9_999, "/status")); // 触发一次落盘（生产路径：handle → persist）
    assert_eq!(phase(&room), Phase::Lobby);

    let data = restore_from_store(&store, -6001).expect("大厅有人的快照必须能恢复");
    let mut restored = Room::restored(
        human_timings(),
        AdminPlayerPolicy::Reject,
        -6001,
        RecordingBot::default(),
        data,
    );
    restored.table_mut().set_dm_preflight(false);
    restored.enable_ai(werewolf_app::room::AiSetup {
        provider: Box::new(werewolf_ai::MockProvider::new(std::iter::empty::<
            &'static str,
        >())),
        fill: true,
        max_fill: 6,
        host_narration: false,
        review: false,
        demo: false,
    });
    assert_eq!(
        restored.table().seat_of(501),
        Some(1),
        "恢复后 1 号座位要还在"
    );
    assert_eq!(
        restored.table().seat_of(502),
        Some(2),
        "恢复后 2 号座位要还在"
    );
    let msg = ok_text(restored.handle(admin("/start")));
    eprintln!("恢复的大厅 /start = {msg}");
    assert_ne!(phase(&restored), Phase::Lobby, "恢复的大厅必须能开局");
}

/// 空大厅快照（没有任何座位）：`restore_from_store` 必须返回 `None`，
/// 否则重启后群里会多出一个「0 人幽灵房间」。
#[test]
fn empty_lobby_snapshot_is_not_restored() {
    let store = std::sync::Arc::new(werewolf_store::Store::open_in_memory().expect("store"));
    let (mut room, _bot) = room_with(
        "six",
        -6002,
        human_timings(),
        Some(std::sync::Arc::clone(&store)),
        true,
        6,
        false,
    );
    let _ = room.handle(say(9_999, "/status")); // 触发一次落盘（生产路径：handle → persist）
    assert!(
        restore_from_store(&store, -6002).is_none(),
        "空大厅不该被恢复成幽灵房间"
    );
}

/// 已结束的局：不该被恢复成「未完成局」。
#[test]
fn finished_game_is_not_restored() {
    let store = std::sync::Arc::new(werewolf_store::Store::open_in_memory().expect("store"));
    let (mut room, _bot) = room_with(
        "six",
        -6003,
        fast_timings(),
        Some(std::sync::Arc::clone(&store)),
        true,
        6,
        false,
    );
    let _ = room.handle(admin("/start"));
    run_until_finished(&mut room, 600);
    assert!(phase(&room).is_terminal());
    let _ = room.handle(say(9_999, "/status")); // 触发一次落盘（生产路径：handle → persist）
    assert!(
        restore_from_store(&store, -6003).is_none(),
        "结束的局不该被恢复"
    );
}
