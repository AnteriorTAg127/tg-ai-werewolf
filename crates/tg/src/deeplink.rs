//! 深链入座：`https://t.me/<bot>?start=join_<game>[_<seat>]`。
//!
//! 玩家点链接 → 私聊里收到带 payload 的 `/start` → Bot 校验座位后把该用户加入大厅。
//! 链接只用于**入座**，不携带任何身份/角色信息（身份一律私聊单独下发）。

use werewolf_core::Seat;

/// 生成入座深链。
///
/// # Panics
/// `bot_username` 或 `game_id` 含非法字符（只允许 `A-Za-z0-9_`，`game_id` 另允许 `-`）。
#[must_use]
pub fn join_link(bot_username: &str, game_id: &str) -> String {
    assert!(
        bot_username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "bot_username 只允许字母数字下划线"
    );
    assert!(
        !game_id.is_empty()
            && game_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
        "game_id 只允许字母数字下划线短横线"
    );
    format!("https://t.me/{bot_username}?start=join_{game_id}")
}

/// `/start` 的解析结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartCommand {
    /// 局标识。
    pub game_id: String,
    /// 指定座位（可选；未指定则由 Bot 自动分配）。
    pub seat: Option<Seat>,
}

/// 解析 `/start` 的 payload；不是入座请求则返回 `None`。
#[must_use]
pub fn parse_start(payload: &str) -> Option<StartCommand> {
    let rest = payload.strip_prefix("join_")?;
    let (game_id, seat) = match rest.split_once('_') {
        Some((g, s)) => (g, Some(s.parse::<Seat>().ok()?)),
        None => (rest, None),
    };
    if game_id.is_empty()
        || !game_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return None;
    }
    if seat == Some(0) {
        return None;
    }
    Some(StartCommand {
        game_id: game_id.to_string(),
        seat,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_roundtrip() {
        let link = join_link("werewolf_bot", "g7x");
        assert_eq!(link, "https://t.me/werewolf_bot?start=join_g7x");
        assert_eq!(
            parse_start("join_g7x"),
            Some(StartCommand {
                game_id: "g7x".to_string(),
                seat: None
            })
        );
        assert_eq!(
            parse_start("join_g7x_3"),
            Some(StartCommand {
                game_id: "g7x".to_string(),
                seat: Some(3)
            })
        );
    }

    #[test]
    fn rejects_garbage() {
        for bad in [
            "", "join_", "join__3", "join_g_0", "start_g", "join_g!", "join_g_x",
        ] {
            assert_eq!(parse_start(bad), None, "{bad}");
        }
    }
}
