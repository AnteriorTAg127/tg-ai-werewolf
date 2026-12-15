//! 分层 prompt 组装（`docs/PLAN.md` D8，借鉴 ai-werewolf 的 private ledger /
//! grounding facts / 历史压缩分层）。
//!
//! 铁律：**AI 的 prompt 只从它自己的视角拼**——村民的 prompt 里不会出现狼队名单，
//! 狼的 prompt 里不会出现预言家的查验结果（`docs/RULES.md` §10）。
//! 因此入参 [`AiContext`] 的私密字段由主持层按视角裁剪后传入，本模块不做额外放行。

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use werewolf_core::{Phase, Role, Seat};

/// 某位 AI 玩家此刻能看见的全部信息（已按视角裁剪）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AiContext {
    /// 自己的座位。
    pub seat: Seat,
    /// 自己的角色。
    pub role: Role,
    /// 阵营描述（`狼人阵营` / `好人阵营`）。
    pub side: String,
    /// 队友座位（狼队才有；好人恒为空）。
    pub teammates: Vec<Seat>,
    /// 私密事实（狼队夜话、预言家查验结果、女巫用药记录…）。
    pub private_notes: Vec<String>,
    /// 公开历史（群里已经出现过的发言/公告，已按时间排序）。
    pub public_log: Vec<String>,
    /// 当前阶段。
    pub phase: Phase,
    /// 第几天。
    pub day: u32,
    /// 存活座位。
    pub alive: Vec<Seat>,
    /// 本阶段可选的合法目标（投票候选 / 技能目标 / 空 = 发言阶段）。
    pub legal_targets: Vec<Seat>,
}

impl AiContext {
    /// 该阶段的任务描述。
    #[must_use]
    pub fn task(&self) -> String {
        match self.phase {
            Phase::Night => match self.role {
                Role::Wolf => "现在是你行动：决定今晚刀谁（target），并给狼队留一句夜话（speech）。".to_string(),
                Role::Seer => "现在是你的查验：决定查验谁（target），并说明理由（speech）。".to_string(),
                Role::Witch => "现在是女巫用药：用 target 指定救人/毒人对象（弃用则 target 置 null），action 写 heal/poison/skip。".to_string(),
                Role::Guard => "现在是守卫行动：决定守护谁（target），不可连续两晚守同一人。".to_string(),
                _ => "夜晚无行动，保持安静。".to_string(),
            },
            Phase::Speaking | Phase::PkSpeaking => format!(
                "轮到你发言：公开发言（speech，200 字内），可以点名怀疑。合法发言对象：{:?}。",
                self.legal_targets
            ),
            Phase::Voting | Phase::PkVoting | Phase::SheriffVoting => format!(
                "投票阶段：vote 填一个座位号或 null（弃票），可附带一句理由（speech）。候选：{:?}。",
                self.legal_targets
            ),
            Phase::LastWords => "你出局了，留最后一句遗言（speech，100 字内）。".to_string(),
            Phase::SheriffSpeech => "警长竞选发言：说明你为什么适合当警长（speech，100 字内）。".to_string(),
            Phase::SheriffRun => "上警报名阶段，无需行动。".to_string(),
            Phase::Badge => "你死了且持有警徽，需要把警徽移交给一个存活玩家。".to_string(),
            Phase::Lobby | Phase::Dawn | Phase::Finished => "无需行动，保持沉默。".to_string(),
        }
    }

    /// 把公开历史压缩成「票型优先、流程噪声丢掉」的摘要。
    #[must_use]
    pub fn compressed_history(&self, keep: usize) -> String {
        let mut lines: Vec<&str> = self
            .public_log
            .iter()
            .map(String::as_str)
            .filter(|line| !is_flow_noise(line))
            .collect();
        if lines.len() > keep {
            let skip = lines.len() - keep;
            lines.drain(..skip);
        }
        lines.join("\n")
    }
}

fn is_flow_noise(line: &str) -> bool {
    const NOISE: [&str; 8] = [
        "天黑请闭眼",
        "天亮了",
        "请发言",
        "发言结束",
        "开始投票",
        "投票结束",
        "等待行动",
        "倒计时",
    ];
    NOISE.iter().any(|n| line.contains(n))
}

/// 分层 prompt。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptLayers {
    /// 身份与人设、语气、铁律（不泄露、不越权、只输出 JSON）。
    pub system_persona: String,
    /// 板子与当前天数/阶段。
    pub board_line: String,
    /// 自己知道的私密事实。
    pub private_ledger: String,
    /// 公开可核事实（存活、公告）。
    pub grounding_facts: String,
    /// 压缩后的历史（票型优先）。
    pub history_compressed: String,
    /// 本次任务与输出格式。
    pub task: String,
}

impl PromptLayers {
    /// 由上下文组装全部分层。
    #[must_use]
    pub fn build(ctx: &AiContext, keep_history: usize) -> Self {
        Self::build_with_persona(ctx, keep_history, false)
    }

    /// 由上下文组装全部分层；`persona_per_seat=true` 时给每个座位附加稳定的独立人设。
    #[must_use]
    pub fn build_with_persona(
        ctx: &AiContext,
        keep_history: usize,
        persona_per_seat: bool,
    ) -> Self {
        let persona = if persona_per_seat {
            let personas = [
                "措辞克制、先结论后理由",
                "说话直率、习惯点名质疑",
                "谨慎慢热、反复权衡风险",
                "语气轻松、偶尔用反问",
                "逻辑严密、爱列一二三点",
                "语速快、观点锋利",
                "温和协商、重视团队",
                "冷静寡言、只在关键处开口",
                "喜欢用比喻说明判断",
                "严格按证据说话、不轻易站队",
                "擅长归纳票型、关注前后矛盾",
                "表达简洁、几乎不解释",
                "善于安抚场面、避免冲突",
                "带一点压迫感、追问到底",
                "习惯先自证再指认",
                "观察细致、爱记细节",
                "用词正式、像在陈述证词",
                "语气果断、愿承担带队",
                "为人设保留模糊空间",
                "喜欢先抛假设再验证",
            ];
            let index = usize::from(ctx.seat).saturating_sub(1) % personas.len();
            Some(personas[index])
        } else {
            None
        };
        let persona_note = persona
            .map(|p| format!("\n你本座位的人设：{p}；人设只影响表达风格，不得违背规则或泄露信息。"))
            .unwrap_or_default();
        PromptLayers {
            system_persona: format!(
                "你在 Telegram 群里玩文字狼人杀。你是 {} 号位，身份「{}」，属于{}。\
                 你只能基于自己知道的信息推理，不许假装知道别人的私密信息，不许跳出角色。\
                 只输出一个 JSON 对象：{{\"speech\":字符串或null,\"vote\":座位号或null,\
                 \"target\":座位号或null,\"action\":字符串或null,\"confidence\":0~1}}。\
                 不要解释、不要 Markdown 代码围栏。{}",
                ctx.seat,
                ctx.role.zh(),
                ctx.side,
                persona_note
            ),
            board_line: format!(
                "板子：{} 人局；现在是第 {} 天 · {}。",
                ctx.alive.len().max(ctx.seat as usize),
                ctx.day,
                ctx.phase.zh()
            ),
            private_ledger: if ctx.private_notes.is_empty() {
                "（你没有任何额外私密信息）".to_string()
            } else {
                ctx.private_notes.join("\n")
            },
            grounding_facts: {
                let mut s = String::new();
                let _ = writeln!(s, "存活座位：{:?}", ctx.alive);
                if !ctx.teammates.is_empty() {
                    let _ = writeln!(s, "你的狼队友：{:?}", ctx.teammates);
                }
                s
            },
            history_compressed: ctx.compressed_history(keep_history),
            task: format!(
                "{}\n合法座位一律限定在 {:?} 内。",
                ctx.task(),
                ctx.legal_targets
            ),
        }
    }

    /// system 段文本。
    #[must_use]
    pub fn system_text(&self) -> String {
        format!(
            "{}\n\n【板子】{}\n【公开事实】{}\n",
            self.system_persona, self.board_line, self.grounding_facts
        )
    }

    /// user 段文本。
    #[must_use]
    pub fn user_text(&self) -> String {
        format!(
            "【你的私密信息】\n{}\n\n【近期公开历史】\n{}\n\n【任务】\n{}",
            self.private_ledger,
            if self.history_compressed.is_empty() {
                "（暂无）"
            } else {
                &self.history_compressed
            },
            self.task
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(role: Role) -> AiContext {
        AiContext {
            seat: 4,
            role,
            side: if role == Role::Wolf {
                "狼人阵营".to_string()
            } else {
                "好人阵营".to_string()
            },
            teammates: if role == Role::Wolf {
                vec![1, 7]
            } else {
                Vec::new()
            },
            private_notes: if role == Role::Wolf {
                vec!["狼队夜话：昨晚刀了 5 号".to_string()]
            } else {
                Vec::new()
            },
            public_log: vec![
                "天黑请闭眼".to_string(),
                "3 号：我怀疑 7 号".to_string(),
                "1 号：7 号跳守卫".to_string(),
            ],
            phase: Phase::Speaking,
            day: 2,
            alive: vec![1, 3, 4, 7],
            legal_targets: vec![1, 3, 7],
        }
    }

    #[test]
    fn villager_prompt_has_no_wolf_intel() {
        let layers = PromptLayers::build(&ctx(Role::Villager), 10);
        let text = format!("{}\n{}", layers.system_text(), layers.user_text());
        assert!(!text.contains("狼队友"));
        assert!(!text.contains("狼队夜话"));
        assert!(text.contains("平民") || text.contains("Villager"));
    }

    #[test]
    fn wolf_prompt_has_team_and_notes() {
        let layers = PromptLayers::build(&ctx(Role::Wolf), 10);
        let text = format!("{}\n{}", layers.system_text(), layers.user_text());
        assert!(text.contains("狼队友"));
        assert!(text.contains("狼队夜话"));
    }

    #[test]
    fn history_drops_flow_noise_and_keeps_votes() {
        let layers = PromptLayers::build(&ctx(Role::Wolf), 10);
        assert!(!layers.history_compressed.contains("天黑"));
        assert!(layers.history_compressed.contains("怀疑 7 号"));
        assert!(layers.history_compressed.contains("跳守卫"));
    }

    #[test]
    fn history_window_keeps_latest() {
        let mut c = ctx(Role::Seer);
        c.public_log = (1..=20).map(|i| format!("{i} 号发言")).collect();
        let layers = PromptLayers::build(&c, 3);
        assert_eq!(layers.history_compressed.lines().count(), 3);
        assert!(layers.history_compressed.contains("20 号发言"));
    }

    #[test]
    fn task_mentions_legal_seats_and_json() {
        let layers = PromptLayers::build(&ctx(Role::Seer), 10);
        let text = format!("{}\n{}", layers.system_text(), layers.user_text());
        assert!(text.contains("[1, 3, 7]"));
        assert!(text.contains("JSON"));
    }

    #[test]
    fn persona_per_seat_is_stable_and_distinct() {
        let mut one = ctx(Role::Villager);
        one.seat = 1;
        let mut two = ctx(Role::Villager);
        two.seat = 2;
        let a = PromptLayers::build_with_persona(&one, 10, true);
        let b = PromptLayers::build_with_persona(&two, 10, true);
        assert!(a.system_persona.contains("你本座位的人设"));
        assert_ne!(
            a.system_persona.lines().last(),
            b.system_persona.lines().last(),
            "不同座位应有不同人设"
        );
        let a_again = PromptLayers::build_with_persona(&one, 10, true);
        assert_eq!(a.system_persona, a_again.system_persona, "同座位稳定");
        let off = PromptLayers::build_with_persona(&one, 10, false);
        assert!(!off.system_persona.contains("你本座位的人设"));
    }
}
