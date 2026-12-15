//! 夜间结算与死亡裁定。规则来源：`docs/RULES.md` §3–§6。

use serde::{Deserialize, Serialize};

use crate::role::Seat;

/// 死因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeathCause {
    /// 被狼人刀
    Knife,
    /// 被女巫毒
    Poison,
    /// 被放逐
    Exile,
    /// 被猎人开枪
    Shot,
    /// 狼人自爆
    Explode,
}

/// 一条死亡记录。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Death {
    /// 座位
    pub seat: Seat,
    /// 死因
    pub cause: DeathCause,
}

/// 「守卫守到的人恰好被女巫救」时的处置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SameGuardAndSave {
    /// 依然死亡（默认，奶穿）
    #[default]
    Die,
    /// 免疫死亡
    Alive,
}

/// 夜间结算参数（对应 `docs/config.example.toml` 的 `[rules]`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NightRules {
    /// 同守同救处置
    pub same_guard_and_save: SameGuardAndSave,
    /// 守卫不可连续两夜守同一人
    pub guard_no_repeat: bool,
}

impl Default for NightRules {
    fn default() -> Self {
        NightRules {
            same_guard_and_save: SameGuardAndSave::Die,
            guard_no_repeat: true,
        }
    }
}

/// 夜间结算：给定刀口、守护、是否用解药、毒口，返回本夜死亡名单。
///
/// 语义：刀 + 守卫 = 免疫；刀 + 解药 = 免疫；同守同救按 [`SameGuardAndSave`]；
/// 毒药无视守护与解药；同一人被刀且被毒只记一条（`TESTVECTORS.md` N7）。
pub fn resolve_night(
    knife: Option<Seat>,
    guard: Option<Seat>,
    saved: bool,
    poison: Option<Seat>,
    rules: &NightRules,
) -> Vec<Death> {
    let mut deaths = Vec::with_capacity(2);

    if let Some(target) = knife {
        let guarded = guard == Some(target);
        let dies = if guarded && saved {
            rules.same_guard_and_save == SameGuardAndSave::Die
        } else {
            !guarded && !saved
        };
        if dies {
            deaths.push(Death {
                seat: target,
                cause: DeathCause::Knife,
            });
        }
    }

    if let Some(target) = poison {
        if !deaths.iter().any(|d| d.seat == target) {
            deaths.push(Death {
                seat: target,
                cause: DeathCause::Poison,
            });
        }
    }

    deaths
}

/// 守卫是否允许今夜守 `target`（不可连续两夜同守，`TESTVECTORS.md` G4）。
pub fn guard_allows(target: Seat, last_guarded: Option<Seat>, rules: &NightRules) -> bool {
    if rules.guard_no_repeat {
        last_guarded != Some(target)
    } else {
        true
    }
}

/// 该死因下猎人能否开枪。
///
/// 夜间被刀/被毒判定见 `docs/RULES.md` §5（被毒不可开枪）；
/// 经作者批准的 B10 裁定：**记「刀」的死亡可以开枪**（刀毒双死也按刀算，可开枪）。
pub const fn can_hunter_shoot(cause: DeathCause) -> bool {
    matches!(
        cause,
        DeathCause::Knife | DeathCause::Exile | DeathCause::Shot
    )
}

/// 猎人能否开枪（连同规则开关）：`hunter_poison_shoot` 让「被毒死」也能开枪。
///
/// `end_night` 挂 `pending_hunter` 时用的是同一个判据，两处必须一致——
/// 否则会出现「挂起了开枪、真开枪却被 If 拒绝」的死锁（J-1 全房间停在 Dawn）。
#[must_use]
pub const fn hunter_may_shoot(cause: DeathCause, poison_shoot: bool) -> bool {
    can_hunter_shoot(cause) || (poison_shoot && matches!(cause, DeathCause::Poison))
}

/// 本夜死亡名单里，某座位的「主死因」（刀优先于毒，用于猎人能否开枪）。
pub fn primary_cause(deaths: &[Death], seat: Seat) -> Option<DeathCause> {
    deaths
        .iter()
        .find(|d| d.seat == seat && d.cause == DeathCause::Knife)
        .or_else(|| deaths.iter().find(|d| d.seat == seat))
        .map(|d| d.cause)
}
