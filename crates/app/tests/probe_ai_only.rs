//! 探针 9（补充）：AI 演示局 / 全 AI 局在真实操作序列下的自我推进行为。
//!
//! 动机：线上最常见的一条路径其实是「管理员 `/werewolf demo` 或 ai_fill 打满，
//! 群里没人说话，全靠计时器推进」。这条路径上**没有任何人会发命令**，
//! 所以只要有一处 `advance()` 被引擎拒绝、而房间层没有兜底，整局就永久停住。
//!
//! 判定标准：
//! - 全 AI 局必须能只靠心跳打完（不依赖任何玩家命令）；
//! - 打完必须产出胜负，且座位/用户表不被破坏；
//! - 打完能立刻再开下一局（不复用坏状态）。

mod probe_common;

use probe_common::*;
use werewolf_core::Phase;

/// 纯 AI 满座（没有任何真人）：只靠心跳必须打完。
#[test]
fn ai_only_table_finishes_on_heartbeat_alone() {
    let (mut room, _bot) = room_with("six", -8000, human_timings(), None, true, 6, false);
    // 没有任何真人入座，`/start` 会用 AI 补满。
    let msg = ok_text(room.handle(admin("/start")));
    eprintln!("AI 满座 /start = {msg}");
    assert_ne!(phase(&room), Phase::Lobby, "AI 补满后应能开局");
    assert!(room.table().users().is_empty(), "本场景不应有真人座位");

    let mut ticks = 0;
    while !phase(&room).is_terminal() && ticks < 800 {
        ticks += 1;
        if room.table().poll_open() {
            sleep_ms(1_050);
        } else if let Some(deadline) = room.deadline() {
            let wait = deadline.saturating_duration_since(std::time::Instant::now());
            if !wait.is_zero() {
                sleep_ms(u64::try_from(wait.as_millis()).unwrap_or(0) + 60);
            }
        } else {
            eprintln!("阶段 {:?} 没有 deadline，心跳无法触发", phase(&room));
            break;
        }
        room.tick_if_due();
    }
    eprintln!("AI 局用了 {ticks} 次心跳，phase = {:?}", phase(&room));
    assert!(
        phase(&room).is_terminal(),
        "BUG：纯 AI 局在 {ticks} 次心跳后仍停在 {:?}（没有任何玩家命令能救它）",
        phase(&room)
    );
    assert!(room.table().state().result().is_some(), "必须产出胜负");

    // 再开下一局。
    let msg = ok_text(room.handle(admin("/start")));
    eprintln!("AI 局第二局 /start = {msg}");
    assert_ne!(phase(&room), Phase::Finished, "AI 局之后应能再开一局");
}

/// 真人 1 + AI 5：真人全程不说话，只靠心跳也必须打完。
#[test]
fn one_human_plus_ai_finishes_without_human_input() {
    let (mut room, _bot) = room_with("six", -8001, human_timings(), None, true, 6, false);
    join(&mut room, 801, Some(1));
    let _ = room.handle(admin("/start"));
    assert_ne!(phase(&room), Phase::Lobby);

    let mut ticks = 0;
    while !phase(&room).is_terminal() && ticks < 800 {
        ticks += 1;
        if room.table().poll_open() {
            sleep_ms(1_050);
        }
        let wait = room
            .deadline()
            .map(|d| d.saturating_duration_since(std::time::Instant::now()))
            .unwrap_or_default();
        if !wait.is_zero() {
            sleep_ms(u64::try_from(wait.as_millis()).unwrap_or(0) + 60);
        }
        room.tick_if_due();
    }
    eprintln!(
        "1 真人 + 5 AI 用了 {ticks} 次心跳，phase = {:?}",
        phase(&room)
    );
    assert!(
        phase(&room).is_terminal(),
        "BUG：真人全程不说话时，局在 {:?} 停住了（{ticks} 次心跳）",
        phase(&room)
    );
    assert_eq!(room.table().seat_of(801), Some(1), "打完座位仍应在");
}
