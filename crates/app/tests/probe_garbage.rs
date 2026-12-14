//! 探针 8：命令乱输入——不能 panic，且要有「人话」回复。
//!
//! 真实群里什么都有人发：空消息、纯数字、超长文本、`/leave 1`、拼错的 `/vee`、
//! 把群里的话当成命令，等等。这里只守两条底线：
//! 1) **不 panic**（一个 panic 就带走整个房间线程 = 群里的局直接消失）；
//! 2) 任何「看起来像命令」的输入都必须有明确回执，不能静默吞掉
//!    （静默吞掉在群里等于「机器人坏了」）。

mod probe_common;

use probe_common::*;
use werewolf_core::Phase;
use werewolf_tg::{Command, CommandOutcome, commands};

/// 命令解析层：乱输入不得 panic，且要么 `Ignore` 要么是合法命令。
#[test]
fn parser_never_panics_on_garbage() {
    let cases = [
        "",
        " ",
        "\n",
        "/",
        "//",
        "///",
        "/leave 1",
        "/leave 99",
        "/join -1",
        "/join 999",
        "/join 1 2 3",
        "/vote",
        "/vote 0",
        "/vote 999",
        "/vote --1",
        "/extend 0",
        "/extend 99999999999999999999",
        "/extend -5",
        "/pause pause",
        "/kick",
        "/kick 0",
        "/kill",
        "/abstain",
        "/xxx",
        "/☃",
        "12345",
        "1号是狼",
        &"a".repeat(10_000),
        &format!("/join {}", "9".repeat(1000)),
        &format!("/{}", "x".repeat(4096)),
        "/start\r\n/leave",
        "\u{0}\u{1}\u{2}",
        "/vote 1\u{200b}",
    ];
    for case in cases {
        let parsed = commands::parse(case);
        eprintln!(
            "{:?} -> {:?}",
            truncate(case),
            parsed.map(|c| format!("{c:?}"))
        );
    }
    // 显式断言几条「可以确定」的语义。
    assert_eq!(commands::parse(""), None, "空字符串不是命令");
    assert_eq!(commands::parse("12345"), None, "纯数字不是命令");
    assert_eq!(commands::parse("/leave 1"), Some(Command::Leave));
    assert_eq!(
        commands::parse("/join 999"),
        None,
        "/join 999 的座位越界，必须解析失败"
    );
}

fn truncate(s: &str) -> String {
    if s.chars().count() > 40 {
        format!(
            "{}…({} chars)",
            s.chars().take(40).collect::<String>(),
            s.chars().count()
        )
    } else {
        s.to_string()
    }
}

/// 大厅里乱输入：不能 panic，也不能改变座位/阶段。
#[test]
fn garbage_in_lobby_is_harmless() {
    let (mut room, _bot) = room_with("six", -7000, human_timings(), None, true, 6, false);
    join(&mut room, 601, Some(1));
    let users = room.table().users().clone();

    let cases = [
        "",
        " ",
        "/",
        "///",
        "/join -1",
        "/join 999",
        "12345",
        "/xxx",
        &"a".repeat(10_000),
        "\u{0}\u{1}",
    ];
    for case in cases {
        let reply = room.handle(say(601, case));
        eprintln!("大厅 {:?} -> {reply:?}", truncate(case));
        assert_eq!(
            phase(&room),
            Phase::Lobby,
            "{:?} 不该改变阶段",
            truncate(case)
        );
    }
    assert_eq!(room.table().users(), &users, "乱输入不得改动座位表");

    // 乱输入之后房间还得能用。
    let msg = ok_text(room.handle(admin("/start")));
    eprintln!("乱输入之后 /start = {msg}");
    assert_ne!(phase(&room), Phase::Lobby, "乱输入之后必须还能开局");
}

/// 局中乱输入：不能 panic，且不能推进/破坏阶段。
#[test]
fn garbage_mid_game_is_harmless() {
    let (mut room, _bot) = room_with("six", -7001, human_timings(), None, true, 6, false);
    let _ = room.handle(admin("/start"));
    let phase_before = phase(&room);
    let alive_before = room.table().state().alive_seats();

    for case in [
        "",
        "/",
        "/vote 999",
        "/vote -1",
        "/join 3",
        "/leave",
        "/xxx yyy",
        &"9".repeat(4096),
    ] {
        let reply = room.handle(say(601, case));
        eprintln!("局中 {:?} -> {reply:?}", truncate(case));
        assert_eq!(
            phase(&room),
            phase_before,
            "{:?} 不该在局中改动阶段",
            truncate(case)
        );
    }
    assert_eq!(
        room.table().state().alive_seats(),
        alive_before,
        "乱输入不得改动存活者"
    );
}

/// `RoomCmd::Admin` 的乱输入（管理员发 `/xxx`、空串、超长）：不得 panic。
#[test]
fn garbage_admin_commands_are_harmless() {
    let (mut room, _bot) = room_with("six", -7002, human_timings(), None, true, 6, false);
    join(&mut room, 602, Some(1));
    for case in [
        "",
        " ",
        "/",
        "/xxx",
        "/kick",
        "/kick 0",
        "/kick 99",
        "12345",
        &"z".repeat(8192),
    ] {
        let reply = room.handle(admin(case));
        eprintln!("管理员 {:?} -> {reply:?}", truncate(case));
    }
    assert_eq!(phase(&room), Phase::Lobby, "乱输入的管理员命令不该开局");
    assert_eq!(room.table().seat_of(602), Some(1), "不该踢掉无关的人");
}

/// 非管理员执行管理员命令：必须明确拒绝，且状态不变。
#[test]
fn non_admin_admin_commands_are_refused() {
    let (mut room, _bot) = room_with("six", -7003, human_timings(), None, true, 6, false);
    join(&mut room, 603, Some(1));
    join(&mut room, 604, Some(2));

    // `/start` 不在其中：大厅里的普通玩家（= 群成员）本来就能开局，
    // 这是产品约定（省得管理员不在就开不了局），见 `AdminPlayerPolicy`。
    for cmd in ["/kick 1", "/end", "/pause", "/extend 60", "/kickai 1"] {
        let reply = room.handle(say(603, cmd));
        let text = match reply {
            Some(werewolf_app::RoomReply::Command(o)) => format!("{o:?}"),
            other => panic!("{cmd} 必须有回执，实际 {other:?}"),
        };
        eprintln!("非管理员 {cmd} -> {text}");
        assert!(
            text.contains("Refused") || text.contains("需要管理员"),
            "{cmd} 应被拒绝，实际 {text}"
        );
    }
    assert_eq!(phase(&room), Phase::Lobby, "非管理员不能开管理员命令的局");
    assert_eq!(room.table().seat_of(603), Some(1), "非管理员不能踢人");
    assert_eq!(room.table().seat_of(604), Some(2), "不能被踢");
}

/// 命令回执不能是空串：群里收到一条空消息等于机器人抽风。
#[test]
fn every_command_reply_is_non_empty() {
    let (mut room, _bot) = room_with("six", -7004, human_timings(), None, true, 6, false);
    join(&mut room, 605, Some(1));
    let cmds = [
        "/help",
        "/status",
        "/my",
        "/rules",
        "/history",
        "/vote",
        "/abstain",
        "/pass",
        "/end",
        "/save",
        "/poison 1",
        "/check 1",
        "/guard 1",
        "/kill 1",
        "/shoot",
        "/explode",
        "/kick 1",
        "/leave",
        "/join 2",
    ];
    for cmd in cmds {
        let Some(werewolf_app::RoomReply::Command(outcome)) = room.handle(say(605, cmd)) else {
            continue;
        };
        let text = match outcome {
            CommandOutcome::Ok(t) => t,
            CommandOutcome::Refused(t) => t,
            CommandOutcome::Ignore => continue,
        };
        assert!(
            !text.trim().is_empty(),
            "{cmd} 的回执是空串 —— 群里会收到一条空消息"
        );
    }
}

/// 【bug 记录】`/extend` 的非法参数被静默降级成默认 60 秒。
///
/// 现状（`Command::Extend(Option<u64>)` 的解析）：`/extend 99999999999999999999`（溢出）
/// 与 `/extend -5`、`/extend abc` 都解析成 `Extend(None)`，房间层再按默认值处理。
/// 管理员以为自己发了一条错的命令（期望「参数不对」），实际却**延长了默认时长**。
#[test]
fn extend_with_invalid_argument_must_not_silently_apply_default() {
    let (mut room, _bot) = room_with("six", -7005, huge_timings(), None, true, 6, false);
    let _ = room.handle(admin("/start"));
    assert_eq!(phase(&room), Phase::Night);

    // 逐条检查：非法参数必须「不改变计时 + 回执说参数不对」。
    let mut failures = Vec::new();
    // 空参数是合法用法（= 默认 60 秒），只有真写错的参数才必须被拒。
    for arg in ["99999999999999999999", "-5", "abc"] {
        let before = room.remaining_secs();
        let reply = room.handle(admin(&format!("/extend {arg}")));
        let after = room.remaining_secs();
        eprintln!("/extend {arg:?} -> {reply:?}（{before}s -> {after}s）");
        if after > before + 1 {
            failures.push(format!(
                "/extend {arg:?} 把 {before}s 变成 {after}s（回执 {reply:?}）"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "BUG：/extend 的非法参数被静默降级成「延长默认 60 秒」，管理员以为命令发错了、实际生效了：\n{}",
        failures.join("\n")
    );
}
