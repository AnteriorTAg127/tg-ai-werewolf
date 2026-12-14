//! 探针 4：计时器——`/extend`、`/pause`、`/resume` 在各阶段的行为。
//!
//! 真实风险点（读代码时最可疑的几处）：
//! 1. `Room::tick` 开头 `if self.paused.is_some() { return None; }`
//!    → 只要 `paused` 没被清掉，**整局永远不再推进**。任何「退出暂停」的漏网分支
//!    都会变成"房间卡死"。
//! 2. `/pause` 成功后如果玩家发了 `/resume 下发失败` 或者换了阶段，
//!    `sync_stamp` 会不会清掉 `paused`？
//! 3. Lobby / Finished 没有 deadline：`/pause` 在这里不该产出「已暂停」的鬼状态。

mod probe_common;

use probe_common::*;
use werewolf_core::Phase;

/// 大厅里 `/pause`、`/extend`、`/resume`：没有计时窗口，必须给出明确回执且不留暂停状态。
#[test]
fn timing_commands_in_lobby_are_harmless() {
    let (mut room, _bot) = room_with("six", -4000, slow_timings(), None, true, 6, false);
    join(&mut room, 801, Some(1));

    for cmd in ["/pause", "/resume", "/extend", "/extend 30"] {
        let reply = room.handle(admin(cmd));
        eprintln!("Lobby {cmd} -> {reply:?}");
        assert!(reply.is_some(), "Lobby 里 {cmd} 必须有回执，不能静默");
    }
    assert_eq!(phase(&room), Phase::Lobby, "Lobby 里调计时不应改阶段");
    assert!(
        room.deadline().is_none(),
        "Lobby 没有截止时刻，/pause 不该造出一个 deadline"
    );

    // 关键：Lobby 里 pause 之后必须仍能正常开局（不能把大厅锁死）。
    let msg = ok_text(room.handle(admin("/start")));
    eprintln!("Lobby 调完计时再 /start = {msg}");
    assert_ne!(phase(&room), Phase::Lobby, "Lobby 调过计时后仍必须能开局");
}

/// 【BUG 复现】夜间 `/pause` 之后**再也没有任何路径**能把整局推下去。
///
/// 最小复现（全部是公开命令，没有内部状态操作）：
/// 1. 6 人 AI 补位局 `/start` → 处于 Night；
/// 2. `/werewolf pause` → 回执「暂停计时」；
/// 3. `/werewolf resume` → 回执「恢复计时」（看起来恢复了）；
/// 4. 等 `deadline()` 到点后 `tick_if_due()`：`tick()` 被 `paused.is_some()` 直接 return，
///    阶段永远停在 Night —— 玩家视角就是「机器人死了，怎么点都不动」。
///
/// 已确认的几条事实（见本用例 eprintln 输出）：
/// - `/pause` 之前 `deadline()` 已是过去时刻（`fast_timings` 下窗口 0 秒），
///   所以冻结下来的 `remaining` = 0；
/// - `/extend 30` 能把冻结时间从 0 拉到 29 秒（说明 paused 分支确实生效）；
/// - `/resume` 之后 `deadline()` 到点可被观测为 `Some(true)`，但 `tick()` 依旧不动。
#[test]
fn pause_in_night_is_a_one_way_trap() {
    let (mut room, _bot) = room_with("six", -4001, fast_timings(), None, true, 6, false);
    let _ = room.handle(admin("/start"));
    assert_eq!(phase(&room), Phase::Night, "开局第一段应是夜晚");

    let reply = ok_text(room.handle(admin("/pause")));
    eprintln!("Night /pause = {reply}");
    assert!(
        room.deadline().is_some(),
        "暂停后必须还有一个「冻结的剩余时间」deadline"
    );

    // 暂停期间：哪怕窗口早已过期，tick 也不能推进阶段。
    sleep_ms(1_100);
    room.tick_if_due();
    assert_eq!(
        phase(&room),
        Phase::Night,
        "暂停期间绝不能推进阶段（否则暂停形同虚设、玩家会被偷走思考时间）"
    );

    // 暂停期间延长：把冻结的剩余时间拉长，仍是暂停态。
    let left_before = room.remaining_secs();
    let reply = ok_text(room.handle(admin("/extend 30")));
    let left_after = room.remaining_secs();
    eprintln!("暂停中 /extend 30 = {reply}（冻结时间 {left_before} -> {left_after} 秒）");
    assert!(
        left_after >= left_before + 25,
        "暂停中 /extend 30 应把冻结时间从 {left_before} 拉到约 {}，实际 {left_after}",
        left_before + 30
    );

    // 恢复：回执说恢复了，那就必须真的恢复。
    let reply = ok_text(room.handle(admin("/resume")));
    eprintln!("Night /resume = {reply}");

    // 按真实 deadline 等到点，再走一次线上心跳。
    let deadline = room.deadline().expect("恢复后夜间应重新有 deadline");
    let wait = deadline.saturating_duration_since(std::time::Instant::now());
    eprintln!("恢复后距到点还剩 {wait:?}");
    sleep_ms(u64::try_from(wait.as_millis()).unwrap_or(0) + 250);
    let due = room.deadline().map(|d| d <= std::time::Instant::now());
    eprintln!("到点后 deadline 是否已过期 = {due:?}");
    assert_eq!(
        due,
        Some(true),
        "到点后 deadline 必须已过期（否则心跳永远不触发）"
    );
    room.tick_if_due();
    eprintln!("第 1 次心跳后 phase = {:?}", phase(&room));
    // 夜间按夜段推进（每个夜段都要吃一次超时），所以连续心跳到「离开夜间」为止。
    for round in 0..6 {
        if phase(&room) != Phase::Night {
            break;
        }
        let wait = room
            .deadline()
            .map(|d| d.saturating_duration_since(std::time::Instant::now()))
            .unwrap_or_default();
        eprintln!("第 {} 次补心跳：还需等 {wait:?}", round + 2);
        sleep_ms(u64::try_from(wait.as_millis()).unwrap_or(0) + 250);
        room.tick_if_due();
        eprintln!("   -> phase = {:?}", phase(&room));
    }
    assert_ne!(
        phase(&room),
        Phase::Night,
        "BUG：/pause + /resume 之后连续补心跳也出不了 Night —— 暂停把房间钉死了"
    );
}

/// 投票阶段 `/pause`：暂停期间不能关票；恢复后必须立刻把票关掉并结算。
#[test]
fn pause_in_voting_freezes_the_poll_until_resume() {
    let (mut room, _bot) = room_with("six", -4002, fast_timings(), None, true, 6, false);
    let _ = room.handle(admin("/start"));

    let mut guard = 0;
    while !matches!(
        phase(&room),
        Phase::Voting | Phase::PkVoting | Phase::SheriffVoting
    ) && guard < 200
    {
        guard += 1;
        if room.table().poll_open() {
            sleep_ms(1_050);
        }
        room.tick_if_due();
    }
    let voting_phase = phase(&room);
    assert!(
        matches!(
            voting_phase,
            Phase::Voting | Phase::PkVoting | Phase::SheriffVoting
        ),
        "应推进到投票阶段，实际 {voting_phase:?}"
    );

    let _ = ok_text(room.handle(admin("/pause")));
    sleep_ms(1_100);
    room.tick_if_due();
    assert_eq!(
        phase(&room),
        voting_phase,
        "暂停期间不能关票（会算错票/吞掉玩家投票）"
    );

    let _ = ok_text(room.handle(admin("/resume")));
    if room.table().poll_open() {
        sleep_ms(1_050);
    }
    room.tick_if_due();
    assert_ne!(
        phase(&room),
        voting_phase,
        "恢复后投票必须立刻结算推进，实际仍停在 {voting_phase:?}"
    );
}

/// 终局后 `/pause`：Finished 没有窗口，必须给出回执且**绝不能让房间进入暂停态**。
#[test]
fn pause_after_finish_does_not_create_stuck_pause() {
    let (mut room, _bot) = room_with("six", -4003, fast_timings(), None, true, 6, false);
    let _ = room.handle(admin("/start"));
    run_until_finished(&mut room, 400);
    assert!(phase(&room).is_terminal());

    // 终局后的三种计时命令都必须有回执（不能静默吞掉）。
    for cmd in ["/pause", "/resume", "/extend", "/extend 10"] {
        let reply = room.handle(admin(cmd));
        eprintln!("Finished {cmd} -> {reply:?}");
        assert!(reply.is_some(), "终局后 {cmd} 必须有回执，实际静默");
    }
    assert!(
        room.deadline().is_none(),
        "终局后不该有 deadline（否则面板会显示一个永远不走的倒计时）"
    );

    // 终局后调过 pause，必须还能开下一局——这是「自己把自己卡死」的直接检验。
    let msg = ok_text(room.handle(admin("/start")));
    eprintln!("终局后调完计时再 /start = {msg}");
    assert!(
        !matches!(phase(&room), Phase::Finished | Phase::Lobby),
        "BUG：终局后 /pause 把房间钉死了，下一局开不起来（当前 {:?}）",
        phase(&room)
    );
    run_until_finished(&mut room, 400);
    assert!(phase(&room).is_terminal(), "第二局也要能打完");
}

/// 非管理员发计时命令：必须被拒并给出理由，且不能改动计时。
#[test]
fn non_admin_cannot_touch_the_timer() {
    let (mut room, _bot) = room_with("six", -4004, fast_timings(), None, true, 6, false);
    let _ = room.handle(admin("/start"));
    assert_eq!(phase(&room), Phase::Night);

    for cmd in ["/pause", "/extend", "/extend 60", "/resume"] {
        let reply = room.handle(say(900, cmd));
        eprintln!("玩家 {cmd} -> {reply:?}");
        assert!(reply.is_some(), "玩家发 {cmd} 必须有回执");
    }
    // 玩家没能暂停：窗口仍会自己走（拒绝回执里必须是「需要管理员」而不是「已暂停」）。
    let reply = room.handle(say(900, "/pause"));
    let got = match reply {
        Some(werewolf_app::RoomReply::Command(o)) => format!("{o:?}"),
        other => panic!("期望 CommandOutcome，实际 {other:?}"),
    };
    assert!(
        got.contains("需要管理员"),
        "非管理员的计时命令应被明确拒绝，实际 {got}"
    );
    // 玩家没拿到暂停权：`deadline()` 必须还在走（暂停残留 = 整局卡死）。
    let deadline = room.deadline().expect("夜间应有 deadline");
    let wait = deadline.saturating_duration_since(std::time::Instant::now());
    eprintln!("非管理员连发计时命令后，距到点还剩 {wait:?}");
    sleep_ms(u64::try_from(wait.as_millis()).unwrap_or(0) + 250);
    let due = room.deadline().map(|d| d <= std::time::Instant::now());
    eprintln!("到点后 deadline 是否已过期 = {due:?}");
    assert_eq!(
        due,
        Some(true),
        "玩家不该能把计时暂停住（deadline 必须照常到点）"
    );
}

/// 【BUG 复现·最小版】只 `/pause` 再 `/resume`，**不加 extend、不碰别的命令**。
///
/// 这条用来排除「extend 的 saturating_duration_since 把 offset 算坏」的干扰：
/// 如果它同样卡死，说明根因在 `toggle_pause()` 的恢复分支里
/// （`time_offset = target.saturating_duration_since(base)` 之后 `started` 没跟上，
///  导致 deadline 落在过去 → 又或者 `paused` 根本没被清），
/// 而不是 extend 的问题。
#[test]
fn pause_then_resume_alone_must_not_deadlock() {
    let (mut room, _bot) = room_with("six", -4005, human_timings(), None, true, 6, false);
    let _ = room.handle(admin("/start"));
    assert_eq!(phase(&room), Phase::Night);

    let _ = ok_text(room.handle(admin("/pause")));
    sleep_ms(300);
    let _ = ok_text(room.handle(admin("/resume")));

    let deadline = room.deadline().expect("恢复后夜间应重新有 deadline");
    let wait = deadline.saturating_duration_since(std::time::Instant::now());
    eprintln!("pause→resume 后距到点还剩 {wait:?}");
    sleep_ms(u64::try_from(wait.as_millis()).unwrap_or(0) + 250);
    let due = room.deadline().map(|d| d <= std::time::Instant::now());
    eprintln!("到点后 deadline 是否已过期 = {due:?}");
    assert_eq!(
        due,
        Some(true),
        "BUG：pause→resume 之后 deadline 一直在滚（paused 残留），心跳永远不触发"
    );
    let mut stepped = room.tick();
    eprintln!("手动 tick() -> {stepped:?}，phase -> {:?}", phase(&room));
    for _ in 0..6 {
        if phase(&room) != Phase::Night {
            break;
        }
        let wait = room
            .deadline()
            .map(|d| d.saturating_duration_since(std::time::Instant::now()))
            .unwrap_or_default();
        sleep_ms(u64::try_from(wait.as_millis()).unwrap_or(0) + 250);
        room.tick_if_due();
    }
    stepped = room.tick();
    eprintln!(
        "补完心跳后 phase -> {:?}（tick = {stepped:?}）",
        phase(&room)
    );
    assert!(
        phase(&room) != Phase::Night,
        "BUG：/pause 一次 + /resume 之后，连续补心跳也出不了 Night"
    );
}

/// 对照实验：**不做任何暂停**，单纯让心跳跑（夜间 2 秒窗口）。
/// 如果这条也卡在 Night，说明「到点推不动」与暂停无关，是夜间推进本身的问题。
#[test]
fn ticks_without_any_command_can_leave_night() {
    let (mut room, _bot) = room_with("six", -4006, human_timings(), None, true, 6, false);
    let _ = room.handle(admin("/start"));
    assert_eq!(phase(&room), Phase::Night);
    let mut steps = 0;
    while phase(&room) == Phase::Night && steps < 20 {
        steps += 1;
        if let Some(deadline) = room.deadline() {
            let wait = deadline.saturating_duration_since(std::time::Instant::now());
            sleep_ms(u64::try_from(wait.as_millis()).unwrap_or(0) + 150);
        }
        let r = room.tick();
        eprintln!("第 {steps} 次 tick -> {r:?}，phase = {:?}", phase(&room));
    }
    assert_ne!(
        phase(&room),
        Phase::Night,
        "BUG：连着 {steps} 次「等到点再心跳」都出不了 Night（与暂停无关）"
    );
}

/// 记录一次「夜间超时推进」在各夜段之间到底发生了什么（纯观测，不断言）。
///
/// 目的：区分「房间的暂停/恢复有 bug」和「夜间按夜段推进时，只有狼段会真正吃超时」。
#[test]
fn trace_night_stage_timeout_progression() {
    let (mut room, _bot) = room_with("six", -4007, human_timings(), None, true, 6, false);
    let _ = room.handle(admin("/start"));
    let mut seen = Vec::new();
    for step in 0..40 {
        let stage = (phase(&room), room.table().state().night_stage());
        if seen.last() != Some(&stage) {
            eprintln!(
                "step {step}: phase={:?} stage={:?} deadline={:?} paused={:?}",
                stage.0,
                stage.1,
                room.deadline().is_some(),
                room.deadline().is_some() && room.remaining_secs() > 0
            );
            seen.push(stage);
        }
        if phase(&room) != Phase::Night {
            break;
        }
        let wait = room
            .deadline()
            .map(|d| d.saturating_duration_since(std::time::Instant::now()))
            .unwrap_or_default();
        sleep_ms(u64::try_from(wait.as_millis()).unwrap_or(0) + 120);
        room.tick();
    }
    eprintln!("最终 phase = {:?}", phase(&room));
    assert!(
        !seen.is_empty(),
        "至少要观察到一次夜间状态（seen 为空说明测试自身有问题）"
    );
}

/// 暂停中 `/extend N` → `/resume` → 剩余时间必须 ≈ 冻结剩余 + N。
///
/// 这条盯的是 `Room::toggle_pause` 恢复分支的窗口补偿：
/// `base = started + window`，`target = now + remaining`，`time_offset = target - base`，
/// 于是 `deadline = now + remaining`。只要 `remaining` 的语义变过一次（比如
/// `extend_time` 改成了往 `time_offset` 上累加而不是往 `paused` 上累加），
/// 「延长」就会在恢复那一刻被抵消掉 —— 玩家点「继续」等于白延长/直接超时。
#[test]
fn extend_while_paused_must_survive_resume() {
    // 窗口 2 秒（线上是 60~120 秒，机制相同但 2 秒的残差也肉眼可见）。
    let (mut room, _bot) = room_with("six", -4100, human_timings(), None, true, 6, false);
    let _ = room.handle(admin("/start"));
    assert_eq!(phase(&room), Phase::Night);

    let _ = ok_text(room.handle(admin("/pause")));
    let frozen = room.remaining_secs();
    let reply = ok_text(room.handle(admin("/extend 30")));
    let after_extend = room.remaining_secs();
    eprintln!("暂停中 /extend 30 = {reply}（冻结 {frozen}s -> {after_extend}s）");
    assert!(
        after_extend >= frozen + 25,
        "暂停中 /extend 30 应把冻结时间从 {frozen}s 拉到约 {}s，实际 {after_extend}s",
        frozen + 30
    );

    let _ = ok_text(room.handle(admin("/resume")));
    let remaining = room.remaining_secs();
    eprintln!("恢复后剩余 {remaining}s（期望 ≈ {after_extend}s）");
    assert!(
        remaining + 2 >= after_extend,
        "BUG：暂停中延长 30 秒后恢复，只剩 {remaining}s（应 ≈{after_extend}s），\
         延长被窗口宽度吃掉了 —— 玩家点「继续」等于立刻超时"
    );
}
