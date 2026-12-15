//! 群命令解析：`/join`、`/start`、`/vote`、`/kick`……
//!
//! 解析与权限判断分开：`parse` 只做文本识别，`Table::run_command` 决定谁能做什么。
//! 所有回复都走私聊，群里只保留游戏流程消息（避免刷屏，也避免把「谁是管理员」暴露给 AI）。

/// 玩家能发的命令。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// 入座；带座位号表示指定座位。
    Join(Option<Seat>),
    /// 离座。
    Leave,
    /// 开局（仅管理员）。
    Start,
    /// 投票；不带座位号 = 弃票。
    Vote(Option<Seat>),
    /// 狼人登记刀口（不带座位号 = 空刀）。
    WolfKill(Option<Seat>),
    /// 预言家查验。
    SeerCheck(Seat),
    /// 女巫用解药。
    WitchSave,
    /// 女巫用毒药。
    WitchPoison(Seat),
    /// 守卫守护。
    Guard(Seat),
    /// 猎人开枪（不带座位号 = 放弃）。
    Shoot(Option<Seat>),
    /// 狼人自爆（白天发言/投票阶段）。
    Explode,
    /// 放弃本阶段行动（狼空刀 / 女巫不用药 / 发言跳过）。
    Pass,
    /// 结束自己的发言；投票阶段管理员 = 提前关票。
    End,
    /// 私聊查看自己的身份。
    MyRole,
    /// 踢人（仅管理员）。
    Kick(Seat),
    /// 查看当前座位/阶段。
    Status,
    /// 最近战绩（本群，最多 N 局）。
    History,
    /// 查看当前板子的阵容与胜负条件。
    Rules,
    /// 命令帮助。
    Help,
    /// 全 AI 演示局（仅管理员；`ai.demo_mode`）。
    Demo,
    /// 权限自检（仅管理员）：私聊/删消息/禁言往返/投票四类 API 各打一发。
    Doctor,
    /// 解除本局全部玩家的个体限制（仅管理员；崩溃/被踢后的兜底）。
    UnlockAll,
    /// 延长当前阶段（仅管理员；房间层执行）。
    Extend(Option<u64>),
    /// 暂停计时（仅管理员；房间层执行）。
    PauseTimer,
    /// 恢复计时（仅管理员；房间层执行）。
    ResumeTimer,
    /// 上警/退水（第 1 天报名阶段）。
    Sheriff,
    /// 移交警徽：`/badge 座位` 或 `/badge 0` 撕毁。
    Badge(Option<Seat>),
    /// 大厅里加一个 AI 玩家（仅管理员）；不带座位号 = 补第一个空位。
    AddAi(Option<Seat>),
    /// 大厅里移除一个 AI 玩家（仅管理员）。
    KickAi(Seat),
}

use werewolf_core::{MAX_SEATS, Seat};

/// 命令缺参数时的用法提示；不是这类命令就返回 `None`。
///
/// 玩家在私聊里手滑发 `/check`（不带座位）时，之前会静默忽略，看起来像 Bot 没反应。
/// 这里给出可操作的一句话，房间层直接私聊回给本人。
#[must_use]
pub fn usage_for(text: &str) -> Option<&'static str> {
    let text = text.trim();
    let rest = text.strip_prefix('/')?;
    let name = rest.split(char::is_whitespace).next().unwrap_or(rest);
    let name = name.split('@').next().unwrap_or(name).to_ascii_lowercase();
    let hint = match name.as_str() {
        "check" | "查验" | "查" => "/check 座位，例如 `/check 5`",
        "poison" | "毒" => "/poison 座位，例如 `/poison 7`",
        "guard" | "守" => "/guard 座位，例如 `/guard 3`",
        "kill" | "刀" => "/kill 座位 或直接 `/kill` 表示空刀",
        "kick" | "踢" | "踢人" => "/kick 座位，例如 `/kick 4`",
        "badge" | "警徽" => "/badge 座位 移交警徽，或 `/badge 0` 撕毁",
        _ => return None,
    };
    Some(hint)
}

/// 解析一条群消息；不是命令（或不认识）返回 `None`。
///
/// 支持 `@botname` 后缀（群内多人机器人共存时的标准写法）与常见中文别名。
#[must_use]
pub fn parse(text: &str) -> Option<Command> {
    let text = text.trim();
    let rest = text.strip_prefix('/')?;
    let (name, args) = match rest.split_once(char::is_whitespace) {
        Some((name, args)) => (name, args.trim()),
        None => (rest, ""),
    };
    let name = name.split('@').next().unwrap_or(name).to_ascii_lowercase();
    let seat = |value: &str| {
        value
            .parse::<Seat>()
            .ok()
            .filter(|s| (1..=MAX_SEATS).contains(s))
    };
    match name.as_str() {
        "werewolf" => parse(&format!("/{args}")),
        "demo" | "演示" | "演示局" => Some(Command::Demo),
        "sheriff" | "上警" | "竞选" => Some(Command::Sheriff),
        "addai" | "加ai" => Some(Command::AddAi(if args.is_empty() {
            None
        } else {
            Some(seat(args)?)
        })),
        "kickai" | "踢ai" => Some(Command::KickAi(seat(args)?)),
        "badge" | "警徽" => {
            if args.is_empty() {
                None
            } else if args == "0" {
                Some(Command::Badge(None))
            } else {
                Some(Command::Badge(Some(seat(args)?)))
            }
        }
        "join" | "加入" | "上车" => Some(Command::Join(if args.is_empty() {
            None
        } else {
            Some(seat(args)?)
        })),
        "leave" | "退出" | "下车" => Some(Command::Leave),
        "start" | "开始" | "开局" => Some(Command::Start),
        "vote" | "投" | "投票" => {
            if args.is_empty() {
                Some(Command::Vote(None))
            } else {
                Some(Command::Vote(Some(seat(args)?)))
            }
        }
        "kill" | "wolf" | "刀" => Some(Command::WolfKill(if args.is_empty() {
            None
        } else {
            Some(seat(args)?)
        })),
        "check" | "查验" | "查" => Some(Command::SeerCheck(seat(args)?)),
        "save" | "救" | "解药" => Some(Command::WitchSave),
        "poison" | "毒" => Some(Command::WitchPoison(seat(args)?)),
        "guard" | "守" => Some(Command::Guard(seat(args)?)),
        "shoot" | "开枪" => Some(Command::Shoot(if args.is_empty() {
            None
        } else {
            Some(seat(args)?)
        })),
        "explode" | "自爆" => Some(Command::Explode),
        "pass" | "过" | "放弃" => Some(Command::Pass),
        "end" | "结束发言" | "结束" => Some(Command::End),
        "my" | "我的身份" | "身份" => Some(Command::MyRole),
        "kick" | "踢" | "踢人" => Some(Command::Kick(seat(args)?)),
        "doctor" | "自检" | "诊断" => Some(Command::Doctor),
        "unlock-all" | "unlockall" | "全员解禁" | "解锁" => Some(Command::UnlockAll),
        "extend" | "延时" => Some(Command::Extend(if args.is_empty() {
            None
        } else {
            args.trim().parse::<u64>().ok()
        })),
        "pause" => Some(Command::PauseTimer),
        "resume" => Some(Command::ResumeTimer),
        "status" | "状态" | "板子" => Some(Command::Status),
        "history" | "战绩" | "历史" => Some(Command::History),
        "rules" | "规则" | "阵容" => Some(Command::Rules),
        "help" | "帮助" => Some(Command::Help),
        _ => None,
    }
}

/// 文本是否「像」一条已知命令（用于区分「参数写错的命令」与「普通聊天」）。
#[must_use]
pub fn looks_like_command(text: &str) -> bool {
    let Some(rest) = text.trim().strip_prefix('/') else {
        return false;
    };
    let name = rest.split_whitespace().next().unwrap_or("");
    let name = name.split('@').next().unwrap_or(name).to_ascii_lowercase();
    matches!(
        name.as_str(),
        "join"
            | "加入"
            | "上车"
            | "leave"
            | "退出"
            | "下车"
            | "start"
            | "开始"
            | "开局"
            | "vote"
            | "投"
            | "投票"
            | "kick"
            | "踢"
            | "踢人"
            | "werewolf"
            | "demo"
            | "演示"
            | "演示局"
            | "doctor"
            | "自检"
            | "诊断"
            | "extend"
            | "延时"
            | "pause"
            | "resume"
            | "unlock-all"
            | "unlockall"
            | "全员解禁"
            | "解锁"
            | "status"
            | "状态"
            | "板子"
            | "help"
            | "帮助"
            | "addai"
            | "加ai"
            | "kickai"
            | "踢ai"
            | "badge"
            | "警徽"
            | "sheriff"
            | "上警"
            | "竞选"
            | "kill"
            | "wolf"
            | "刀"
            | "check"
            | "查验"
            | "查"
            | "save"
            | "救"
            | "解药"
            | "poison"
            | "毒"
            | "guard"
            | "守"
            | "shoot"
            | "开枪"
            | "explode"
            | "自爆"
            | "pass"
            | "过"
            | "放弃"
            | "end"
            | "结束发言"
            | "结束"
            | "my"
            | "我的身份"
            | "身份"
            | "history"
            | "战绩"
            | "历史"
            | "rules"
            | "规则"
            | "阵容"
    )
}

/// 帮助文本（私聊发送）。
#[must_use]
pub fn help_text() -> &'static str {
    "可用命令：\n/join [座位] 入座（别名 /加入 /上车）\n/leave 离座\n\
     /start 开局（管理员随时可开；满员后任意玩家可开）\n\
     /vote [座位] 投票，不带座位号=弃票（别名 /投票 /投）\n\
     /end 结束自己的发言（投票阶段管理员=提前关票）\n\
     夜间：/kill 座位（狼） /check 座位（预言家） /save 或 /poison 座位（女巫）\n\
     /guard 座位（守卫） /shoot [座位]（猎人） /explode 自爆（狼，白天）\n     /pass 放弃本阶段\n\
     /my 私聊查看自己的身份\n/kick 座位 踢人（仅管理员）\n/status 查看座位与阶段\n\
     /sheriff 上警/退水（第 1 天报名阶段；开启警长竞选时）\n\
     /badge 座位 或 /badge 0 移交警徽/撕毁（警长死亡时）\n\
     /addai [座位] 加 AI 玩家 /kickai 座位 移出 AI（仅管理员，开局前）\n\
     /extend [秒] 延长当前阶段（默认 60 秒，仅管理员）\n     /pause 暂停计时 /resume 恢复计时（仅管理员）\n     /unlock-all 解除全员禁言（仅管理员）\n/doctor 权限自检（仅管理员）\n/history 私聊查看本群最近战绩\n/rules 查看本局板子阵容与胜负条件\n\
     /demo 全 AI 演示局（仅管理员，ai.demo_mode=true）\n/help 本条帮助"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_lists_every_parsed_command() {
        // 帮助里必须能看到每个可解析命令的规范写法，防止命令注册漂移。
        for token in [
            "/join",
            "/leave",
            "/start",
            "/vote",
            "/end",
            "/kill",
            "/check",
            "/save",
            "/poison",
            "/guard",
            "/shoot",
            "/explode",
            "/pass",
            "/my",
            "/kick",
            "/status",
            "/sheriff",
            "/badge",
            "/addai",
            "/kickai",
            "/extend",
            "/pause",
            "/resume",
            "/unlock-all",
            "/doctor",
            "/history",
            "/rules",
            "/demo",
            "/help",
        ] {
            assert!(
                help_text().contains(token),
                "help 缺少命令 {token}：{}",
                help_text()
            );
        }
        for sample in [
            "/join 3",
            "/my",
            "/status",
            "/sheriff",
            "/badge 2",
            "/addai",
            "/kickai 1",
            "/extend",
            "/pause",
            "/resume",
            "/unlock-all",
            "/doctor",
            "/demo",
            "/help",
        ] {
            assert!(parse(sample).is_some(), "无法解析 {sample}");
        }
    }

    #[test]
    fn parses_commands_with_and_without_args() {
        assert_eq!(parse("/join"), Some(Command::Join(None)));
        assert_eq!(parse("/join 3"), Some(Command::Join(Some(3))));
        assert_eq!(
            parse("/join@werewolf_bot 12"),
            Some(Command::Join(Some(12)))
        );
        assert_eq!(parse("  /加入 5  "), Some(Command::Join(Some(5))));
        // 单字母别名已移除，避免误触：/j 与 /v 不再生效。
        assert_eq!(parse("/j"), None);
        assert_eq!(parse("/v 3"), None);
        assert_eq!(parse("/vote"), Some(Command::Vote(None)));
        assert_eq!(parse("/vote 7"), Some(Command::Vote(Some(7))));
        assert_eq!(parse("/kick 4"), Some(Command::Kick(4)));
        assert_eq!(parse("/start"), Some(Command::Start));
        assert_eq!(parse("/status"), Some(Command::Status));
        assert_eq!(parse("/help"), Some(Command::Help));
        assert_eq!(parse("/doctor"), Some(Command::Doctor));
        assert_eq!(parse("/history"), Some(Command::History));
        assert_eq!(parse("/rules"), Some(Command::Rules));
        assert_eq!(parse("/自检"), Some(Command::Doctor));
        assert_eq!(parse("/unlock-all"), Some(Command::UnlockAll));
        // 带 @bot 后缀的两种写法都要能解析（群内多 Bot 共存的标准形式）。
        assert_eq!(parse("/doctor@ai_werewolf_bot"), Some(Command::Doctor));
        assert_eq!(
            parse("/werewolf@ai_werewolf_bot doctor"),
            Some(Command::Doctor)
        );
        assert_eq!(
            parse("/werewolf@ai_werewolf_bot join 3"),
            Some(Command::Join(Some(3)))
        );
        assert_eq!(parse("/werewolf 帮助"), Some(Command::Help));
        assert_eq!(parse("/werewolf demo"), Some(Command::Demo));
        assert_eq!(parse("/demo"), Some(Command::Demo));
        assert_eq!(parse("/演示局"), Some(Command::Demo));
        assert!(looks_like_command("/werewolf demo"));
        assert_eq!(parse("/demo 3"), Some(Command::Demo));
    }

    #[test]
    fn rejects_non_commands_and_bad_seats() {
        for bad in [
            "普通聊天",
            "",
            "/",
            "/join 0",
            "/join abc",
            "/kick",
            "/join 13",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
        // 提示文案里不存在的 /withdraw 不能偷偷成为命令。
        assert_eq!(parse("/withdraw"), None);
        assert_eq!(parse("/werewolf withdraw"), None);
        assert!(
            !help_text().contains("withdraw"),
            "帮助不能宣传不存在的命令"
        );
    }
}

/// 管理员是否允许作为玩家入座（`docs/config.example.toml` 的 `admin_player_policy`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdminPlayerPolicy {
    /// 允许（管理员也是普通玩家）。
    Allow,
    /// 拒绝（默认：管理员只做主持/监看）。
    #[default]
    Reject,
}

/// 一条命令的处理结果（回复已由主持层私聊发出，返回值供测试与审计使用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandOutcome {
    /// 不是命令，忽略。
    Ignore,
    /// 成功，携带发给该用户的回复。
    Ok(String),
    /// 拒绝，携带原因。
    Refused(String),
}
