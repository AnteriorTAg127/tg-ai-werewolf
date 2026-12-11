//! 角色与阵营。规则来源：`docs/RULES.md` §2。

use serde::{Deserialize, Serialize};

/// 座位号：从 1 开始。`0` 保留给「无目标 / 弃票」语义，不分配给玩家。
pub type Seat = u8;

/// 角色。板子配比见 [`crate::board`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// 狼人（夜间与队友共同选刀，可自爆）
    Wolf,
    /// 平民
    Villager,
    /// 预言家（每夜查验 1 人）
    Seer,
    /// 女巫（解药 / 毒药各一瓶）
    Witch,
    /// 猎人（被刀或被放逐可开枪；被毒不可）
    Hunter,
    /// 守卫（每夜守护 1 人，只防刀不防毒）
    Guard,
    /// 白痴（被放逐翻牌不死，永久失去投票权）
    Idiot,
}

/// 阵营。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Faction {
    /// 狼人阵营
    Wolf,
    /// 好人阵营
    Good,
}

impl Role {
    /// 全部角色，顺序稳定（用于遍历与测试）。
    pub const ALL: [Role; 7] = [
        Role::Wolf,
        Role::Villager,
        Role::Seer,
        Role::Witch,
        Role::Hunter,
        Role::Guard,
        Role::Idiot,
    ];

    /// 所属阵营。
    pub const fn faction(self) -> Faction {
        match self {
            Role::Wolf => Faction::Wolf,
            _ => Faction::Good,
        }
    }

    /// 是否神职。屠边局中白痴计入神职侧（`docs/RULES.md` §1、R6）。
    pub const fn is_god(self) -> bool {
        matches!(
            self,
            Role::Seer | Role::Witch | Role::Hunter | Role::Guard | Role::Idiot
        )
    }

    /// 是否平民。
    pub const fn is_villager(self) -> bool {
        matches!(self, Role::Villager)
    }

    /// 稳定字符串 ID（配置、日志、持久化用；不要改）。
    pub const fn id(self) -> &'static str {
        match self {
            Role::Wolf => "wolf",
            Role::Villager => "villager",
            Role::Seer => "seer",
            Role::Witch => "witch",
            Role::Hunter => "hunter",
            Role::Guard => "guard",
            Role::Idiot => "idiot",
        }
    }

    /// 中文名（群内播报与按钮用）。
    pub const fn zh(self) -> &'static str {
        match self {
            Role::Wolf => "狼人",
            Role::Villager => "平民",
            Role::Seer => "预言家",
            Role::Witch => "女巫",
            Role::Hunter => "猎人",
            Role::Guard => "守卫",
            Role::Idiot => "白痴",
        }
    }

    /// 由稳定字符串 ID 反解。
    pub fn from_id(id: &str) -> Option<Role> {
        Role::ALL.into_iter().find(|r| r.id() == id)
    }
}

impl Faction {
    /// 胜负播报用中文名。
    pub const fn zh(self) -> &'static str {
        match self {
            Faction::Wolf => "狼人阵营",
            Faction::Good => "好人阵营",
        }
    }
}
