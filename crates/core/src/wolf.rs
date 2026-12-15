//! 狼人夜间选刀计票。规则来源：`docs/RULES.md` §3；用例见 `docs/TESTVECTORS.md` §3。

use std::collections::BTreeMap;

use crate::rng::pick_in;
use crate::role::Seat;
use crate::vote::Vote;

/// 平票处理方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WolfTieBreak {
    /// 按最早被提名（票数相同时取最先被狼队提名的目标）
    #[default]
    Earliest,
    /// 按 `seed + 天数` 随机挑一个候选（隐蔽性更好，但依赖种子）
    Random,
}

/// 结果：`None` = 全场空刀。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WolfDecision {
    /// 刀口
    pub target: Seat,
    /// 是否由平票随机/裁决产生（面板展示用）
    pub tie_broken: bool,
}

/// 统计狼人票。
///
/// `seed` 只用 [`WolfTieBreak::Random`] 分支；`day` 参与派生，保证不同夜晚结果独立。
pub fn tally_wolf_votes(
    votes: &[Vote],
    mode: WolfTieBreak,
    seed: u64,
    day: u32,
) -> Option<WolfDecision> {
    let mut tally: BTreeMap<Seat, u32> = BTreeMap::new();
    for vote in votes {
        if let Some(t) = vote.target {
            *tally.entry(t).or_insert(0) += 1;
        }
    }
    if tally.is_empty() {
        return None;
    }

    let max = tally.values().copied().max().unwrap_or(0);
    let top: Vec<Seat> = tally
        .iter()
        .filter(|(_, v)| **v == max)
        .map(|(s, _)| *s)
        .collect();

    if top.len() == 1 {
        return Some(WolfDecision {
            target: top[0],
            tie_broken: false,
        });
    }

    let target = match mode {
        WolfTieBreak::Earliest => {
            // 最早被提名 = 在原始票序列中首次出现的目标（不是座位升序）。
            let mut order: Vec<Seat> = Vec::new();
            for vote in votes {
                if let Some(t) = vote.target {
                    if top.contains(&t) && !order.contains(&t) {
                        order.push(t);
                    }
                }
            }
            order.first().copied().unwrap_or(top[0])
        }
        // 只由局 seed + 天数派生，不依赖票数/票序；退群或改票不应改变同一历史
        // 下的平票随机结果（C10）。
        WolfTieBreak::Random => top[pick_in(seed, day, "wolf", top.len())],
    };
    Some(WolfDecision {
        target,
        tie_broken: true,
    })
}
