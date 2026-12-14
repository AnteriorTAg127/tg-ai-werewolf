//! 探针 3：极端人数。
//!
//! 判定标准（产品行为）：
//! - 人不够时 `/start` 必须给出「还差几人」这种可操作的理由，而不是开出一局立刻崩；
//! - 满员能开；超员被挡在门外；
//! - 只剩 1 个存活者时必须自己收尾，不能挂在一个等全员行动的阶段上。

mod probe_common;

use probe_common::*;
use werewolf_app::RoomReply;
use werewolf_core::Phase;
use werewolf_tg::CommandOutcome;

/// 1 人开局（管理员、AI 补位关闭）：必须被拒绝，且理由说明缺人。
#[test]
fn one_player_start_is_refused_with_human_readable_reason() {
    let (mut room, _bot) = room_with_six_no_fill(-3000);
    join(&mut room, 601, Some(1));
    assert_eq!(room.table().users().len(), 1);

    let reply = room.handle(admin("/start"));
    let got = match reply {
        Some(RoomReply::Command(o)) => o,
        other => panic!("期望 CommandOutcome，实际 {other:?}"),
    };
    eprintln!("1 人 /start = {got:?}");
    match got {
        CommandOutcome::Refused(msg) => {
            assert!(
                msg.contains('人') || msg.contains("需要"),
                "拒绝理由应说明人数不足，实际：{msg}"
            );
        }
        CommandOutcome::Ok(msg) => panic!("BUG：1 人也开局了（回执 {msg}）"),
        CommandOutcome::Ignore => panic!("BUG：1 人 /start 被静默忽略，玩家看不到任何反馈"),
    }
    assert_eq!(phase(&room), Phase::Lobby, "被拒绝后必须还是大厅");
    assert_eq!(
        room.table().seat_of(601),
        Some(1),
        "座位不能因为开局失败而丢"
    );
}

/// 空大厅 `/start`：同样必须被拒绝，且不能把房间推进到 Night。
#[test]
fn empty_lobby_start_is_refused() {
    let (mut room, _bot) = room_with_six_no_fill(-3001);
    let got = match room.handle(admin("/start")) {
        Some(RoomReply::Command(o)) => o,
        other => panic!("期望 CommandOutcome，实际 {other:?}"),
    };
    eprintln!("空大厅 /start = {got:?}");
    assert!(
        !matches!(got, CommandOutcome::Ok(_)),
        "空大厅开局必须失败，实际 {got:?}"
    );
    assert_eq!(phase(&room), Phase::Lobby, "空大厅不能离开 Lobby");
}

/// 满员刚好能开；再来一个人必须被挡。
#[test]
fn full_table_starts_and_extra_join_is_blocked() {
    let (mut room, _bot) = room_with_six_no_fill(-3002);
    for seat in 1..=6_u8 {
        join(&mut room, 700 + i64::from(seat), Some(seat));
    }
    assert_eq!(room.table().users().len(), 6, "六人板应坐满");

    // 第 7 个人：显式座位与自动选座都要被拒。
    let got = refused_text(join(&mut room, 799, Some(6)));
    assert!(!got.is_empty(), "满员后 /join 6 要有理由");
    let got = refused_text(join(&mut room, 798, None));
    assert!(
        got.contains("满"),
        "满员自动选座应提示大厅已满，实际：{got}"
    );
    assert_eq!(room.table().users().len(), 6, "不得超过板子座位数");

    // 满员后非管理员也能开局（线上约定）。
    let msg = ok_text(room.handle(say(700, "/start")));
    eprintln!("满员后玩家 /start = {msg}");
    assert_ne!(phase(&room), Phase::Lobby, "满员后玩家应能开局");
}

/// 超过满员的座位号（> seats，但 <= MAX_SEATS）：必须被拒，不能挤进第 7 座。
#[test]
fn join_beyond_board_size_is_refused() {
    let (mut room, _bot) = room_with_six_no_fill(-3003);
    for seat in 1..=6_u8 {
        join(&mut room, 710 + i64::from(seat), Some(seat));
    }
    let got = refused_text(join(&mut room, 720, Some(7)));
    eprintln!("满员后 /join 7 = {got}");
    assert!(
        got.contains("座位号") || got.contains("满"),
        "超出板子座位数应说明原因，实际：{got}"
    );
    assert!(
        !room.table().users().contains_key(&7),
        "7 号不该出现在座位表"
    );
}

/// 只剩 1 个存活者：必须自己在有限 tick 内收尾，不能卡死。
#[test]
fn last_survivor_ends_the_game() {
    let (mut room, _bot, _store) = six_room(-3004);
    let _ = room.handle(admin("/start"));

    let mut ticks = 0;
    let mut min_alive = usize::from(u8::MAX);
    while !phase(&room).is_terminal() && ticks < 400 {
        ticks += 1;
        min_alive = min_alive.min(room.table().state().alive_seats().len());
        if room.table().poll_open() {
            sleep_ms(1_050);
        }
        room.tick_if_due();
    }
    eprintln!(
        "打到 {:?}，用了 {ticks} tick，存活最少 {min_alive} 人",
        phase(&room)
    );
    assert!(
        phase(&room).is_terminal(),
        "只剩少量存活者时局应自己结束，实际停在 {:?}（存活 {:?}）",
        phase(&room),
        room.table().state().alive_seats()
    );
    assert!(room.table().state().result().is_some(), "必须产出胜负");
}

/// 全部退群之后 `/start`：必须被拒绝，且不能 panic 或开出一局空对局。
#[test]
fn start_after_everyone_left_is_refused() {
    let (mut room, _bot) = room_with_six_no_fill(-3005);
    join(&mut room, 730, Some(1));
    join(&mut room, 731, Some(2));
    let _ = room.handle(say(730, "/leave"));
    let _ = room.handle(say(731, "/leave"));
    assert!(room.table().users().is_empty());

    let got = match room.handle(admin("/start")) {
        Some(RoomReply::Command(o)) => o,
        other => panic!("期望 CommandOutcome，实际 {other:?}"),
    };
    eprintln!("全退群后 /start = {got:?}");
    assert!(
        !matches!(got, CommandOutcome::Ok(_)),
        "没人了还开局必须失败，实际 {got:?}"
    );
    assert_eq!(phase(&room), Phase::Lobby);
}

// 六人板 + 关闭 AI 补位：方便把人数压到边界。
fn room_with_six_no_fill(chat: i64) -> (werewolf_app::room::Room<RecordingBot>, RecordingBot) {
    room_with("six", chat, fast_timings(), None, false, 6, false)
}
