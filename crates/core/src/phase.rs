//! 流程阶段。语义对齐 `docs/RULES.md` §1、§9（`werewolf` 子命令表）。

use serde::{Deserialize, Serialize};

/// 一局游戏所处阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// 报名中（未被玩家占用者可按 `/werewolf join` 入座）
    Lobby,
    /// 夜晚：狼人刀 → 预言家验 → 女巫 →（守卫）
    Night,
    /// 天亮：公布死讯、处理遗言
    Dawn,
    /// 遗言
    LastWords,
    /// 上警报名（第 1 天，存活者可 `/sheriff` 上警/退水）
    SheriffRun,
    /// 竞选发言（按座位序，仅候选人依次发言）
    SheriffSpeech,
    /// 警长选举投票（候选人不可投票）
    SheriffVoting,
    /// 移交警徽（警长死亡时）
    Badge,
    /// 白天依次发言
    Speaking,
    /// 放逐投票
    Voting,
    /// 平票加时发言
    PkSpeaking,
    /// 平票加时投票（只可投平票者或弃票）
    PkVoting,
    /// 已结束（只允许 `/werewolf replay` 与 `/werewolf end` 清理）
    Finished,
}

impl Phase {
    /// 是否已终局。
    pub const fn is_terminal(self) -> bool {
        matches!(self, Phase::Finished)
    }

    /// 是否夜间。
    pub const fn is_night(self) -> bool {
        matches!(self, Phase::Night)
    }

    /// 是否允许公开文字讨论（AI 与真人共用）。
    pub const fn allows_chat(self) -> bool {
        matches!(
            self,
            Phase::Dawn | Phase::LastWords | Phase::Speaking | Phase::PkSpeaking | Phase::Badge
        )
    }

    /// 中文名（播报用）。
    pub const fn zh(self) -> &'static str {
        match self {
            Phase::Lobby => "报名中",
            Phase::Night => "黑夜",
            Phase::Dawn => "天亮",
            Phase::LastWords => "遗言",
            Phase::SheriffRun => "上警报名",
            Phase::SheriffSpeech => "竞选发言",
            Phase::SheriffVoting => "警长投票",
            Phase::Badge => "移交警徽",
            Phase::Speaking => "发言",
            Phase::Voting => "投票",
            Phase::PkSpeaking => "加时发言",
            Phase::PkVoting => "加时投票",
            Phase::Finished => "已结束",
        }
    }
}
