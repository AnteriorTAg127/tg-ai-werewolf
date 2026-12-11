//! Poll 放逐投票：把 Telegram 非匿名 Poll 的 `PollAnswer` 映射成 R14 的票。
//!
//! 为什么用 Poll 而不是逐条消息：非匿名 Poll 在群里天然可见「谁投了谁」，
//! 一次点击完成投票，不需要玩家发 `/vote`，也不会污染聊天记录；撤票是 Telegram 原生行为。
//! 纯逻辑集中在这里，`Table` 只负责把 `PollAnswer` 喂进来（见 `table::Table::record_poll_answer`）。

use std::collections::BTreeMap;

use werewolf_core::{Seat, Vote};

use crate::port::UserId;

/// 一次投票的选项表：**选项下标 ↔ 座位**的唯一映射。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PollPlan {
    question: String,
    seats: Vec<Seat>,
}

impl PollPlan {
    /// 白天放逐投票：候选为全部存活座位（按升序），弃票 = 不投。
    #[must_use]
    pub fn exile(alive: &[Seat], day: u32) -> Self {
        let mut seats = alive.to_vec();
        seats.sort_unstable();
        PollPlan {
            question: format!("第 {day} 天 · 放逐投票（票高者出局，可不投）"),
            seats,
        }
    }

    /// 平票 PK：只允许投给 PK 候选座位（R12）。
    #[must_use]
    pub fn pk(pk: &[Seat]) -> Self {
        let mut seats = pk.to_vec();
        seats.sort_unstable();
        PollPlan {
            question: "平票 PK · 只能投给 PK 候选（可不投）".to_string(),
            seats,
        }
    }

    /// Poll 的标题。
    #[must_use]
    pub fn question(&self) -> &str {
        &self.question
    }

    /// 候选座位（顺序即选项下标）。
    #[must_use]
    pub fn seats(&self) -> &[Seat] {
        &self.seats
    }

    /// 选项文案：`"3 号"` 这类，直接交给 Bot API。
    #[must_use]
    pub fn labels(&self) -> Vec<String> {
        self.seats.iter().map(|seat| format!("{seat} 号")).collect()
    }

    /// 选项下标 → 座位。
    #[must_use]
    pub fn seat_at(&self, index: usize) -> Option<Seat> {
        self.seats.get(index).copied()
    }

    /// 候选数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.seats.len()
    }

    /// 无候选（理论上不会出现，防御性存在）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.seats.is_empty()
    }
}

/// 一次 Poll 的累计投票状态：`用户 → 当前选择`（Telegram 允许多次改票/撤票，后者覆盖前者）。
#[derive(Clone, Debug, Default)]
pub struct PollVotes {
    votes: BTreeMap<UserId, Seat>,
}

impl PollVotes {
    /// 空票箱。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一次 `PollAnswer`。
    ///
    /// - `choices` 为空：Telegram 的「撤票」语义，移除该用户的票，返回 `Some(None)`；
    /// - 多选或越界：视为非法回答，不改动状态并返回 `None`；
    /// - 单选：记票（覆盖旧票），返回 `Some(Some(座位))`。
    pub fn record(
        &mut self,
        user: UserId,
        choices: &[usize],
        plan: &PollPlan,
    ) -> Option<Option<Seat>> {
        match choices {
            [] => {
                self.votes.remove(&user);
                Some(None)
            }
            [index] => {
                let seat = plan.seat_at(*index)?;
                self.votes.insert(user, seat);
                Some(Some(seat))
            }
            _ => None,
        }
    }

    /// 已投票人数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.votes.len()
    }

    /// 是否无人投票。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.votes.is_empty()
    }

    /// 把票箱翻译成引擎票；`users` 是座位→用户的当前映射（只统计在座的）。
    ///
    /// 没投的人不出现在结果里（等价弃票，`Vote::abstain` 不参与计票）。
    #[must_use]
    pub fn to_votes(&self, users: &BTreeMap<Seat, UserId>) -> Vec<Vote> {
        users
            .iter()
            .filter_map(|(seat, user)| self.votes.get(user).map(|target| Vote::new(*seat, *target)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn users(spec: &[(Seat, UserId)]) -> BTreeMap<Seat, UserId> {
        spec.iter().copied().collect()
    }

    #[test]
    fn plan_maps_labels_and_seats() {
        let plan = PollPlan::exile(&[5, 2, 9], 3);
        assert_eq!(plan.seats(), &[2, 5, 9], "候选按座位升序");
        assert_eq!(plan.labels(), vec!["2 号", "5 号", "9 号"]);
        assert_eq!(plan.seat_at(1), Some(5));
        assert_eq!(plan.seat_at(3), None);
        assert_eq!(plan.question(), "第 3 天 · 放逐投票（票高者出局，可不投）");

        let pk = PollPlan::pk(&[7, 3]);
        assert_eq!(pk.labels(), vec!["3 号", "7 号"]);
    }

    #[test]
    fn record_overwrites_and_retracts() {
        let plan = PollPlan::exile(&[1, 2, 3], 1);
        let mut votes = PollVotes::new();
        assert_eq!(votes.record(900, &[1], &plan), Some(Some(2)));
        assert_eq!(votes.record(900, &[2], &plan), Some(Some(3)), "改票覆盖");
        assert_eq!(votes.len(), 1);
        assert_eq!(votes.record(900, &[], &plan), Some(None), "撤票");
        assert!(votes.is_empty());
        assert_eq!(votes.record(900, &[9], &plan), None, "越界非法");
        assert_eq!(
            votes.record(900, &[0, 1], &plan),
            None,
            "单选 Poll 不允许多选"
        );
        assert_eq!(votes.record(900, &[0, 1], &plan), None);
    }

    #[test]
    fn to_votes_only_counts_seated_voters() {
        let plan = PollPlan::exile(&[1, 2, 3], 1);
        let mut votes = PollVotes::new();
        votes.record(101, &[0], &plan); // 1 号
        votes.record(103, &[2], &plan); // 3 号
        votes.record(404, &[1], &plan); // 未入座的人
        let mut map = users(&[(1, 101), (2, 102), (3, 103)]);
        let result = votes.to_votes(&map);
        assert_eq!(result, vec![Vote::new(1, 1), Vote::new(3, 3)]);

        map.remove(&3);
        assert_eq!(votes.to_votes(&map), vec![Vote::new(1, 1)], "退群者不计票");
    }
}
