//! 放逐投票：计票与结果判定。规则来源：`docs/RULES.md` §7；用例见 `docs/TESTVECTORS.md` §2。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::role::Seat;

/// 一票。`target == None` 表示弃票。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vote {
    /// 投票人座位
    pub seat: Seat,
    /// 被投座位；`None` = 弃票
    pub target: Option<Seat>,
}

impl Vote {
    /// 构造有效票。
    pub const fn new(seat: Seat, target: Seat) -> Self {
        Vote {
            seat,
            target: Some(target),
        }
    }

    /// 构造弃票。
    pub const fn abstain(seat: Seat) -> Self {
        Vote { seat, target: None }
    }
}

/// 一票的基础权重，单位千分比（1000 = 1.0 票），用整数避免浮点误差。
pub const VOTE_UNIT: u32 = 1000;

/// 警长票的默认权重（1500 = 1.5 票，`docs/RULES.md` §7）。
pub const DEFAULT_SHERIFF_WEIGHT: u32 = 1500;

/// 计票：返回 `座位 -> 千分比票数`，只含被投过的座位。
///
/// 弃票不计入分母语义（分母是总票数，见 `RULES.md` §7 平票定义）。
pub fn weighted_tally(
    votes: &[Vote],
    sheriff: Option<Seat>,
    sheriff_weight: u32,
) -> BTreeMap<Seat, u32> {
    let mut tally = BTreeMap::new();
    for vote in votes {
        let Some(target) = vote.target else { continue };
        let weight = if Some(vote.seat) == sheriff {
            sheriff_weight
        } else {
            VOTE_UNIT
        };
        *tally.entry(target).or_insert(0) += weight;
    }
    tally
}

/// 计票结果分类。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    /// 最高票唯一：放逐该座位
    Exiled(Seat),
    /// 最高票并列：进入 PK（按座位升序；`plk_rounds` 用完后判无人出局）
    Pk(Vec<Seat>),
    /// 全弃票
    NoExile,
}

/// 由计票结果判定放逐/PK/无出局。
///
/// 并列时按座位升序返回全部并列者（`TESTVECTORS.md` V4）。
pub fn decide(tally: &BTreeMap<Seat, u32>) -> Outcome {
    let max = tally.values().copied().max().unwrap_or(0);
    if max == 0 {
        return Outcome::NoExile;
    }
    let top: Vec<Seat> = tally
        .iter()
        .filter(|(_, v)| **v == max)
        .map(|(seat, _)| *seat)
        .collect();
    if top.len() == 1 {
        Outcome::Exiled(top[0])
    } else {
        Outcome::Pk(top)
    }
}

/// PK 轮次用尽后仍平票的兜底：`pk_rounds_left == 0` 且仍 [`Outcome::Pk`] ⇒ 本日无人出局（`RULES.md` §7 / R12）。
///
/// 对照用例 `TESTVECTORS.md` V8。
pub fn resolve_pk(outcome: Outcome, pk_rounds_left: u8) -> Outcome {
    match outcome {
        Outcome::Pk(_) if pk_rounds_left == 0 => Outcome::NoExile,
        other => other,
    }
}

/// 过滤非法票（投自己、投死者、投不在 PK 名单者），返回（有效票, 被拒票）。
pub fn classify(votes: &[Vote], voters: &[Seat], targets: &[Seat]) -> (Vec<Vote>, Vec<Vote>) {
    let mut accepted = Vec::new();
    let mut rejected = Vec::new();
    for vote in votes {
        let legal = voters.contains(&vote.seat)
            && match vote.target {
                None => true, // 弃票永远合法
                Some(t) => t != vote.seat && targets.contains(&t),
            };
        if legal {
            accepted.push(*vote);
        } else {
            rejected.push(*vote);
        }
    }
    (accepted, rejected)
}
