//! 普通成员私聊纯 `/start` 的端到端语义（main 的纯 `/start` 路由由 main 单测覆盖，
//! 这里用真实 Room 验证路由目标 `RoomCmd::PrivateText` 的行为）。

mod probe_common;

use probe_common::{fast_timings, room_with};
use werewolf_app::{RoomCmd, RoomReply};
use werewolf_core::Phase;
use werewolf_tg::CommandOutcome;

#[test]
fn ordinary_member_private_start_with_ai_fill_starts_room() {
    let (mut room, bot) = room_with("nine", -100, fast_timings(), None, true, 12, false);
    assert_eq!(
        room.handle(RoomCmd::JoinLink {
            is_admin: false,
            user: 501,
            seat: None,
        }),
        Some(RoomReply::Seated(1))
    );
    let reply = room.handle(RoomCmd::PrivateText {
        user: 501,
        text: "/start".to_string(),
    });
    assert!(
        matches!(reply, Some(RoomReply::Command(CommandOutcome::Ok(_)))),
        "普通成员私聊 /start 应进入 start 流程: {reply:?}"
    );
    assert_ne!(
        room.table().state().phase(),
        Phase::Lobby,
        "AI 补齐满员后普通成员应能开局"
    );
    assert_eq!(room.table().ai_seats().len(), 8, "1 真人 + 8 AI 补满 9 座");
    assert!(
        bot.private_to(501)
            .iter()
            .any(|t| t.contains("第 1 夜开始")),
        "开局应给该成员发入夜上下文"
    );
}

#[test]
fn unseated_private_start_does_not_close_or_restart_room() {
    let (mut room, bot) = room_with("nine", -100, fast_timings(), None, true, 12, false);
    let game_id = room.snapshot().game_id;
    let reply = room.handle(RoomCmd::PrivateText {
        user: 777,
        text: "/start".to_string(),
    });
    assert!(
        matches!(reply, Some(RoomReply::Command(CommandOutcome::Refused(_)))),
        "未入座私聊 /start 应被拒绝: {reply:?}"
    );
    assert!(bot.private_to(777).iter().any(|t| t.contains("还没有入座")));
    assert_eq!(room.table().state().phase(), Phase::Lobby);
    assert_eq!(room.snapshot().game_id, game_id, "不能误关房或换 game_id");

    // 房间仍然可用：其他人入座后私聊 /start 照常能开。
    assert!(matches!(
        room.handle(RoomCmd::JoinLink {
            is_admin: false,
            user: 502,
            seat: None,
        }),
        Some(RoomReply::Seated(_))
    ));
    let reply = room.handle(RoomCmd::PrivateText {
        user: 502,
        text: "/start".to_string(),
    });
    assert!(
        matches!(reply, Some(RoomReply::Command(CommandOutcome::Ok(_)))),
        "误关房后另一成员应仍能开局: {reply:?}"
    );
}
