//! 深链入座：`https://t.me/<bot>?start=join_<game>[_<seat>]`。
//!
//! 玩家点链接 → 私聊里收到带 payload 的 `/start` → Bot 校验座位后把该用户加入大厅。
//! 链接只用于**入座**，不携带任何身份/角色信息（身份一律私聊单独下发）。

use std::fmt;

use werewolf_core::Seat;

/// 深链 `start` payload 的 Telegram API 上限。
pub const MAX_START_PAYLOAD_LEN: usize = 64;

/// 局标识的最大长度（为 `join_` 前缀和可选座位后缀留出空间）。
pub const MAX_GAME_ID_LEN: usize = 48;

/// 深链里共享的局标识。
///
/// 生成与解析必须走同一个校验器：只允许 ASCII 字母数字和 `-`，禁止 `_`
/// （`_` 是 `game_id` 与可选座位的分隔符），长度不超过 [`MAX_GAME_ID_LEN`]。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameId(String);

impl GameId {
    /// 校验并构造局标识；非法字符、空串或超长返回 `None`。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty()
            || raw.len() > MAX_GAME_ID_LEN
            || !raw.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return None;
        }
        Some(Self(raw.to_string()))
    }

    /// 原始字符串。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for GameId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 生成入座深链。
///
/// # Panics
/// `bot_username` 或 `game_id` 含非法字符；`game_id` 只允许 `A-Za-z0-9-` 且长度不超过
/// [`MAX_GAME_ID_LEN`]（`_` 保留给座位分隔）。
#[must_use]
pub fn join_link(bot_username: &str, game_id: &str) -> String {
    assert!(
        bot_username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "bot_username 只允许字母数字下划线"
    );
    let game_id = GameId::parse(game_id).expect("game_id 只允许字母数字短横线且不超长");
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
    if payload.len() > MAX_START_PAYLOAD_LEN {
        return None;
    }
    let rest = payload.strip_prefix("join_")?;
    let (game_id, seat) = match rest.split_once('_') {
        Some((g, s)) => (g, Some(s.parse::<Seat>().ok()?)),
        None => (rest, None),
    };
    let game_id = GameId::parse(game_id)?;
    if seat.is_some_and(|seat| !(1..=werewolf_core::MAX_SEATS).contains(&seat)) {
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
            "",
            "join_",
            "join__3",
            "join_g_0",
            "start_g",
            "join_g!",
            "join_g_x",
            "join_g_13",
        ] {
            assert_eq!(parse_start(bad), None, "{bad}");
        }
    }

    #[test]
    fn game_id_charset_is_shared_by_generation_and_parsing() {
        // 生成端允许的 ID，解析回来必须一致；`_` 两端一致拒绝。
        assert_eq!(
            GameId::parse("g7x").map(|g| g.to_string()),
            Some("g7x".into())
        );
        assert_eq!(
            GameId::parse("-1001234567890"),
            Some(GameId("-1001234567890".into()))
        );
        assert_eq!(GameId::parse("g_7"), None);
        assert_eq!(GameId::parse(""), None);
        assert_eq!(
            parse_start("join_g_7"),
            Some(StartCommand {
                game_id: "g".to_string(),
                seat: Some(7)
            }),
            "_ 只作为座位分隔符；含下划线的完整 ID 生成端已被拒绝"
        );

        let long = "a".repeat(MAX_GAME_ID_LEN);
        assert!(GameId::parse(&long).is_some());
        assert_eq!(
            parse_start(&format!("join_{long}")),
            Some(StartCommand {
                game_id: long,
                seat: None,
            })
        );
        let too_long = "a".repeat(MAX_GAME_ID_LEN + 1);
        assert!(GameId::parse(&too_long).is_none());
        assert_eq!(parse_start(&format!("join_{too_long}")), None);
        assert_eq!(parse_start(&format!("join_{}", "b".repeat(60))), None);
    }

    #[test]
    #[should_panic(expected = "game_id")]
    fn join_link_rejects_underscore_id() {
        let _ = join_link("werewolf_bot", "g_7");
    }

    #[test]
    fn production_chat_id_links_roundtrip() {
        let link = join_link("werewolf_bot", "-1001234567890");
        assert_eq!(link, "https://t.me/werewolf_bot?start=join_-1001234567890");
        assert_eq!(
            parse_start("join_-1001234567890_12"),
            Some(StartCommand {
                game_id: "-1001234567890".to_string(),
                seat: Some(12),
            })
        );
    }
}
