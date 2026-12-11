//! 板子配比与校验。配比借鉴上游 `ai-werewolf` 的 `BUILTIN_BOARDS`（`backend/app/engine/board.py:8`），
//! 校验语义对齐 `validate_board`（`board.py:96`），实现为重写。见 `docs/UPSTREAM.md` B-1/B-2。

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::role::{Role, Seat};

/// 胜负条件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WinCondition {
    /// 屠边：神职全灭 **或** 平民全灭 ⇒ 狼胜
    Side,
    /// 屠城：所有非狼玩家死亡 ⇒ 狼胜
    City,
}

/// 一套板子。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Board {
    /// 稳定 ID（`six` / `nine` / `twelve` / `twelve_guard`）
    pub id: &'static str,
    /// 中文名
    pub name: &'static str,
    /// 角色列表（长度 = 人数）
    pub roles: Vec<Role>,
    /// 胜负条件
    pub win: WinCondition,
}

impl Board {
    /// 座位数（= 角色数）。
    ///
    /// # Panics
    /// 角色数超过 `MAX_SEATS`（板子校验不允许）。
    #[must_use]
    pub fn seats(&self) -> Seat {
        Seat::try_from(self.roles.len()).expect("板子已校验，人数不会超过 MAX_SEATS")
    }
}

/// 板子校验错误。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum BoardError {
    /// 人数不在 5..=12
    #[error("人数 {0} 非法：需在 5..=12 之间")]
    Size(usize),
    /// 狼人数量非法
    #[error("狼人 {0} 只非法：需 ≥1 且少于总人数")]
    Wolves(usize),
    /// 同一神职出现多次
    #[error("神职 {0:?} 重复出现")]
    DuplicateGod(Role),
    /// 屠边局神职侧为空
    #[error("屠边局神职侧为空（至少要有一名神职）")]
    NoGods,
    /// 屠边局平民侧为空
    #[error("屠边局平民侧为空（至少要有一名平民）")]
    NoVillagers,
}

impl WinCondition {
    /// 中文名。
    pub const fn zh(self) -> &'static str {
        match self {
            WinCondition::Side => "屠边",
            WinCondition::City => "屠城",
        }
    }
}

/// 内置板子（顺序即 `board list` 输出顺序）。
pub fn builtin() -> Vec<Board> {
    use Role::{Guard, Hunter, Idiot, Seer, Villager, Witch, Wolf};
    vec![
        Board {
            id: "six",
            name: "6 人快速局",
            roles: vec![Wolf, Wolf, Villager, Villager, Seer, Witch],
            win: WinCondition::City,
        },
        Board {
            id: "nine",
            name: "9 人经典局",
            roles: vec![
                Wolf, Wolf, Wolf, Villager, Villager, Villager, Seer, Witch, Hunter,
            ],
            win: WinCondition::Side,
        },
        Board {
            id: "twelve",
            name: "12 人经典局",
            roles: vec![
                Wolf, Wolf, Wolf, Wolf, Villager, Villager, Villager, Villager, Seer, Witch,
                Hunter, Idiot,
            ],
            win: WinCondition::Side,
        },
        Board {
            id: "twelve_guard",
            name: "12 人守卫局",
            roles: vec![
                Wolf, Wolf, Wolf, Wolf, Villager, Villager, Villager, Villager, Seer, Witch,
                Hunter, Guard,
            ],
            win: WinCondition::Side,
        },
    ]
}

/// 校验配比。规则见 `docs/RULES.md` §1；对照用例见 `docs/TESTVECTORS.md` §4。
pub fn validate(roles: &[Role], win: WinCondition) -> Result<(), BoardError> {
    let n = roles.len();
    if !(5..=12).contains(&n) {
        return Err(BoardError::Size(n));
    }

    let wolves = roles.iter().filter(|r| **r == Role::Wolf).count();
    if wolves == 0 || wolves >= n {
        return Err(BoardError::Wolves(wolves));
    }

    for role in Role::ALL.into_iter().filter(|r| r.is_god()) {
        if roles.iter().filter(|r| **r == role).count() > 1 {
            return Err(BoardError::DuplicateGod(role));
        }
    }

    if win == WinCondition::Side {
        if !roles.iter().any(|r| r.is_god()) {
            return Err(BoardError::NoGods);
        }
        if !roles.iter().any(|r| r.is_villager()) {
            return Err(BoardError::NoVillagers);
        }
    }

    Ok(())
}

/// 由 ID 取内置板子。
pub fn by_id(id: &str) -> Option<Board> {
    builtin().into_iter().find(|b| b.id == id)
}
