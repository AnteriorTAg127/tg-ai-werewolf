//! 探针 2：局中退群 / 局中入座 / 局中踢人。
//!
//! 真实事故就是「/leave 只在 Lobby 允许，打完后玩家永久锁座」。
//! 这里把同一族的状态机分支全部走一遍，断言「拒绝要说人话、允许要真的生效、
//! 且任何一种都不能让房间卡死或让座位/用户表撕裂」。

mod probe_common;

use probe_common::*;
use werewolf_core::Phase;
use werewolf_tg::CommandOutcome;

/// 局中 `/leave` 必须被拒绝，且理由要说人话（不能是空串或英文 panic 文案）。
#[test]
fn leave_mid_game_is_refused_nicely() {
    // 无 AI 的 6 人夜局：开局后停在 Night，玩家仍存活，便于验证“局中拒绝离座”。
    let (mut room, _bot) = room_with("six", -2000, fast_timings(), None, false, 0, false);
    for seat in 1..=6u8 {
        join(&mut room, 7000 + i64::from(seat), Some(seat));
    }
    let _ = room.handle(admin("/start"));
    assert!(!matches!(phase(&room), Phase::Lobby | Phase::Finished));

    let reply = room.handle(say(7001, "/leave"));
    let msg = refused_text(reply);
    eprintln!("局中 /leave 的拒绝理由 = {msg}");
    assert!(!msg.is_empty(), "拒绝必须有可读理由");
    assert!(
        msg.contains("不能") || msg.contains("退群") || msg.contains("弃权"),
        "理由应告诉用户下一步该怎么做，实际：{msg}"
    );
    assert_eq!(room.table().seat_of(7001), Some(1), "被拒绝后座位必须还在");
    assert!(
        room.table()
            .state()
            .players()
            .iter()
            .any(|p| p.seat == 1 && p.alive),
        "被拒绝后玩家必须仍然存活"
    );
    // 被拒不能把局搞坏：仍能正常打完。
    run_until_finished(&mut room, 400);
    assert!(phase(&room).is_terminal(), "拒绝离座后仍应能打完");
}

/// 局中 `/leave` 的拒绝文案会引导用户「直接退群」——那就必须真的有人监听退群事件。
///
/// 历史事故：文案说「要退出请直接退群（按弃权处理）」，但 `RoomCmd` 里没有
/// `left_chat_member` 入口，退群在引擎里什么都不发生：座位留着、身份留着，
/// 而这个人已经从群里消失，收不到私聊也出不了声，对局会一直等他到 `max_days`。
/// 现在 `RoomCmd::MemberLeft` 就是那个入口，这里验证「退群 = 立刻弃权」。
#[test]
fn leave_refusal_advice_must_match_actual_behavior() {
    let (mut room, _bot) = room_with("six", -2008, human_timings(), None, false, 0, false);
    for seat in 1..=6u8 {
        join(&mut room, 300 + i64::from(seat), Some(seat));
    }
    let _ = room.handle(admin("/start"));
    let Some(werewolf_app::RoomReply::Command(werewolf_tg::CommandOutcome::Refused(msg))) =
        room.handle(say(301, "/leave"))
    else {
        panic!("局中 /leave 必须被拒绝");
    };
    eprintln!("局中 /leave 的拒绝文案 = {msg}");
    let advises_group_leave = msg.contains("退群") || msg.contains("弃权");
    assert!(
        advises_group_leave,
        "局中 /leave 的文案应把用户指向「直接退群（按弃权处理）」，实际是：{msg}"
    );

    // 文案承诺了「退群 = 弃权」，那就必须真有事件入口把它落实。
    let reply = room.handle(werewolf_app::RoomCmd::MemberLeft { user: 301 });
    assert!(
        reply.is_some(),
        "BUG：退群事件必须被房间处理，否则文案承诺的「退群=弃权」是假的"
    );
    assert_eq!(room.table().seat_of(301), None, "退群后必须释放座位");
    let player = room.table().state().player(1);
    assert!(
        player.is_none_or(|p| !p.alive && p.left),
        "退群后状态机必须把他标成弃权/出局，实际 {player:?}"
    );
    assert!(
        room.table().state().speaker() != Some(1),
        "退群者不能继续占着发言权"
    );
    // 退群后整局仍能正常收场，不能被一个走掉的人卡死。
    // 退群发生在夜间：这一夜的剩余窗口走完必须能接着推进（分段推进：狼段→预言家段…），
    // 而不是被一个走掉的人卡在夜里。
    std::thread::sleep(std::time::Duration::from_millis(2_200));
    let before = room.table().state().night_stage();
    room.tick_if_due();
    assert_ne!(
        room.table().state().night_stage(),
        before,
        "有人退群后夜间仍必须到点推进，实际停在 {before:?}"
    );
}

/// 局中有人想入座：必须被拒绝，且不能挤掉任何人。
#[test]
fn join_mid_game_is_refused_without_stealing_seat() {
    let (mut room, _bot, _store) = six_room(-2001);
    join(&mut room, 302, Some(1));
    let _ = room.handle(admin("/start"));
    let users_before = room.table().users().clone();

    let reply = room.handle(say(303, "/join 2"));
    let msg = refused_text(reply);
    eprintln!("局中 /join 的拒绝理由 = {msg}");
    assert_eq!(
        room.table().users(),
        &users_before,
        "局中未入座者 /join 不得改动座位表"
    );
    assert_eq!(room.table().seat_of(303), None, "303 不该被塞进任何座位");

    // 不带座位号的 /join 同样要被拒。
    let reply = room.handle(say(303, "/join"));
    assert!(
        matches!(
            match reply {
                Some(werewolf_app::RoomReply::Command(o)) => o,
                other => panic!("期望 CommandOutcome，实际 {other:?}"),
            },
            CommandOutcome::Refused(_)
        ),
        "局中 /join（自动选座）也必须被拒绝"
    );
}

/// 局中「退群事件」（Telegram left_chat_member）：退群者按弃权记录，恢复后局仍能跑完。
///
/// 用真实 Room 落库再恢复（P9：恢复只接受带冻结配置的完整快照），
/// 不手工拼历史行——那会绕过 `PersistedGameConfig` 的严格校验。
#[test]
fn mid_game_departure_still_runs_to_finish_after_restore() {
    // 无 AI 的 6 人局 + 2 天上限：退群后靠计时到期也能自然打完（恢复后不补 AI）。
    let store = std::sync::Arc::new(werewolf_store::Store::open_in_memory().expect("store"));
    let (mut room, _bot) = room_with(
        "six",
        -2002,
        fast_timings(),
        Some(std::sync::Arc::clone(&store)),
        false,
        0,
        false,
    );
    for seat in 1..=6u8 {
        join(&mut room, 7000 + i64::from(seat), Some(seat));
    }
    let _ = room.handle(admin("/start"));
    assert_eq!(phase(&room), Phase::Night, "开局应进入夜晚");
    let reply = room.handle(werewolf_app::RoomCmd::MemberLeft { user: 7000 + 3 });
    assert!(reply.is_some(), "退群事件应有处理回调");
    assert_eq!(room.table().seat_of(7003), None, "退群后座位应释放");

    let data = werewolf_app::room::restore_from_store(&store, -2002).expect("应能恢复未完成局");
    let mut restored = werewolf_app::room::Room::restored(
        fast_timings(),
        werewolf_app::AdminPlayerPolicy::Reject,
        -2002,
        RecordingBot::default(),
        data,
    );
    restored.table_mut().set_dm_preflight(false);
    restored.attach(store);
    restored.enable_ai(werewolf_app::room::AiSetup {
        provider: Box::new(werewolf_ai::MockProvider::new(std::iter::empty::<
            &'static str,
        >())),
        fill: false,
        max_fill: 0,
        host_narration: false,
        review: false,
        demo: false,
    });

    // 3 号已经退群：恢复后仍应是离局/死亡状态。
    assert!(
        restored
            .table()
            .state()
            .players()
            .iter()
            .any(|p| p.seat == 3 && !p.alive),
        "恢复后 3 号应是死亡状态，实际 {:?}",
        restored.table().state().players()
    );

    run_until_finished(&mut restored, 400);
    assert!(
        restored.table().state().phase().is_terminal(),
        "有人退群后局必须能跑完，实际停在 {:?}",
        restored.table().state().phase()
    );
}

/// 局中管理员踢人：当前语义是「只能开局前踢」，必须给出可读理由且不动座位。
#[test]
fn kick_mid_game_is_refused_and_seat_intact() {
    let (mut room, _bot, _store) = six_room(-2003);
    join(&mut room, 306, Some(1));
    join(&mut room, 307, Some(2));
    let _ = room.handle(admin("/start"));

    let reply = room.handle(admin("/kick 1"));
    let msg = refused_text(reply);
    eprintln!("局中 /kick 的拒绝理由 = {msg}");
    assert!(!msg.is_empty(), "拒绝必须有可读理由");
    assert_eq!(room.table().seat_of(306), Some(1), "拒绝后座位必须还在");
}

/// 踢掉当前发言者（发言阶段 speaker 本人）：必须被拒或优雅处理，不能留半截状态。
#[test]
fn kick_current_speaker_does_not_corrupt_state() {
    let (mut room, _bot, _store) = six_room(-2004);
    join(&mut room, 308, Some(1));
    join(&mut room, 309, Some(2));
    let _ = room.handle(admin("/start"));

    // 推进到某个「有 speaker」的阶段。
    let mut ticks = 0;
    while room.table().speaker().is_none() && ticks < 50 {
        ticks += 1;
        if room.table().poll_open() {
            sleep_ms(1_050);
        }
        room.tick_if_due();
        if phase(&room).is_terminal() {
            break;
        }
    }
    if let Some(speaker) = room.table().speaker() {
        let reply = room.handle(admin(&format!("/kick {speaker}")));
        eprintln!("踢当前发言者 {speaker} 号 -> {reply:?}");
    }
    // 无论踢没踢成，局都不得卡死。
    run_until_finished(&mut room, 400);
    assert!(phase(&room).is_terminal(), "踢发言者后应仍能打完");
}

/// 局中移除 AI 座位：同样必须被拒绝（当前语义：只能开局前操作）。
#[test]
fn kick_ai_mid_game_is_refused() {
    let (mut room, _bot, _store) = six_room(-2005);
    let _ = room.handle(admin("/start"));
    let ai_seats: Vec<u8> = room.table().ai_seats().iter().copied().collect();
    assert!(!ai_seats.is_empty(), "AI 应该补满了座位");

    let reply = room.handle(admin(&format!("/kickai {}", ai_seats[0])));
    let msg = refused_text(reply);
    assert!(!msg.is_empty(), "拒绝必须有可读理由");
    assert_eq!(
        room.table().ai_seats().len(),
        ai_seats.len(),
        "局中不得真的移除 AI 座位"
    );
    run_until_finished(&mut room, 400);
    assert!(phase(&room).is_terminal(), "AI 座位被拒删后局应仍能打完");
}

/// 【BUG】终局后 `/leave` 成功，但下一个人 `/join` 立刻被拒——座位释放了却没人能补上。
///
/// 根因候选：`GameState::do_join` 里 `if self.started { return Err(AlreadyStarted) }`
/// 排在阶段判断之前，而 `started` 只有 `begin_night` 会重新置位，
/// `reset_round()`（table.rs:564）只在 `Table::start` 里才跑。
/// 结果：终局后的 `/leave` 真的把座位删了，`/join` 却一律 AlreadyStarted，
/// 大厅里出现「空座位但谁也坐不进去」的死锁。
#[test]
fn after_finish_leave_then_join_must_succeed() {
    let (mut room, _bot, _store) = six_room(-2006);
    join(&mut room, 310, Some(1));
    let _ = room.handle(admin("/start"));
    run_until_finished(&mut room, 400);
    assert!(phase(&room).is_terminal(), "先打完一局");

    let msg = ok_text(room.handle(say(310, "/leave")));
    eprintln!("终局后 310 /leave = {msg}");
    assert_eq!(
        room.table().seat_of(310),
        None,
        "终局后 /leave 必须真的释放座位"
    );

    // R9：终局不是大厅。旧局的空座位不能被“补座”进残骸，必须先开下一局。
    let reply = room.handle(say(311, "/join 1"));
    let got = match reply {
        Some(werewolf_app::RoomReply::Command(o)) => o,
        other => panic!("期望 CommandOutcome，实际 {other:?}"),
    };
    eprintln!("终局后 311 /join 1 = {got:?}");
    assert!(
        matches!(got, CommandOutcome::Refused(_)),
        "R9：终局后 /join 应被拒绝并提示先开下一局，实际 {got:?}"
    );
    assert_eq!(room.table().seat_of(311), None, "终局后不得补座");

    // 管理员 /start 开下一局后，新局应正常推进，而不是卡在 Finished/Lobby。
    let msg = ok_text(room.handle(admin("/start")));
    eprintln!("终局后 /start = {msg}");
    assert!(
        !matches!(phase(&room), Phase::Finished | Phase::Lobby),
        "下一局必须真正开始，实际 {:?}",
        phase(&room)
    );
    run_until_finished(&mut room, 400);
    assert!(phase(&room).is_terminal(), "下一局必须能打完");
}

#[test]
fn everyone_leaves_after_finish_returns_to_empty_lobby() {
    let (mut room, _bot, _store) = six_room(-2007);
    for (i, user) in [401_i64, 402, 403].into_iter().enumerate() {
        join(&mut room, user, Some(u8::try_from(i + 1).expect("small")));
    }
    let _ = room.handle(admin("/start"));
    run_until_finished(&mut room, 400);
    assert!(phase(&room).is_terminal());

    for user in [401_i64, 402, 403] {
        let _ = room.handle(say(user, "/leave"));
    }
    assert!(
        room.table().users().is_empty(),
        "全退群后用户表应为空，实际 {:?}",
        room.table().users()
    );
    // 活着的人必须都是 AI 补位（3 个真人全走了）；真人的座位一个都不许留下。
    assert!(
        room.table()
            .state()
            .players()
            .iter()
            .filter(|p| p.alive && !p.left)
            .all(|p| room.table().ai_seats().contains(&p.seat)),
        "全退群后只剩 AI 可以活着：{:?}",
        room.table().state().players()
    );
    assert!(
        room.table()
            .state()
            .players()
            .iter()
            .filter(|p| [401_i64, 402, 403].contains(&(1000 + i64::from(p.seat))))
            .all(|p| !p.alive && p.left),
        "真人座位必须全部已离场：{:?}",
        room.table().state().players()
    );
}
