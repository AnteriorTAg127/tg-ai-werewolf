//! 胜负判定。规则来源：`docs/RULES.md` §8；用例见 `docs/TESTVECTORS.md` §5。

use crate::board::WinCondition;
use crate::role::{Faction, Role};

/// 存活角色的构成快照。只关心「阵营/神/民」三类计数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AliveComposition {
    /// 存活狼人
    pub wolves: usize,
    /// 存活神职
    pub gods: usize,
    /// 存活平民
    pub villagers: usize,
}

impl AliveComposition {
    /// 从存活角色列表统计。
    pub fn from_roles(roles: &[Role]) -> Self {
        let mut c = AliveComposition::default();
        for role in roles {
            match role.faction() {
                Faction::Wolf => c.wolves += 1,
                Faction::Good if role.is_god() => c.gods += 1,
                Faction::Good => c.villagers += 1,
            }
        }
        c
    }

    /// 存活总人数。
    pub fn total(&self) -> usize {
        self.wolves + self.gods + self.villagers
    }
}

/// 判定胜负：`None` = 继续。
///
/// - 狼人全灭 ⇒ 好人胜（优先判定，`F3` 同时满足两侧条件时好人胜）
/// - 屠边：神职全灭 **或** 平民全灭 ⇒ 狼胜
/// - 屠城：非狼玩家全灭 ⇒ 狼胜
pub fn check_win(alive: &[Role], win: WinCondition) -> Option<Faction> {
    let c = AliveComposition::from_roles(alive);
    if c.wolves == 0 {
        return Some(Faction::Good);
    }
    match win {
        WinCondition::Side => {
            if c.gods == 0 || c.villagers == 0 {
                Some(Faction::Wolf)
            } else {
                None
            }
        }
        WinCondition::City => {
            if c.total() == c.wolves {
                Some(Faction::Wolf)
            } else {
                None
            }
        }
    }
}
