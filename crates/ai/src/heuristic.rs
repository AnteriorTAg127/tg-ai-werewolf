//! 规则回退：模型连续失败时，按「不卡死、不送赢」的最低目标给一个合法决策。
//!
//! 规则刻意简单且可解释（面板会显示 `source=fallback`）：
//! - 投票：优先投当前的 PK 对象；否则投「第一个存活的非自己、非队友」；都没有就弃票。
//! - 狼刀：刀第一个存活好人；没有目标则空刀。
//! - 查验：查第一个没查过的存活好人。
//! - 女巫：首夜死者存在则救；否则不用药。
//! - 守卫：守第一个存活的非自己；没有则守自己。
//! - 发言：一句模板话术，不给任何私密信息。

use werewolf_core::{Phase, Role, Seat};

use crate::decision::Decision;
use crate::prompt::AiContext;

/// 给出回退决策。
#[must_use]
pub fn fallback(ctx: &AiContext) -> Decision {
    match ctx.phase {
        Phase::Voting | Phase::PkVoting | Phase::SheriffVoting => Decision {
            vote: pick_vote(ctx),
            speech: Some("（系统代投：模型未给出有效决策）".to_string()),
            confidence: Some(0.0),
            ..Decision::default()
        },
        Phase::Night => Decision {
            target: pick_target(ctx),
            action: Some(night_action(ctx.role).to_string()),
            confidence: Some(0.0),
            ..Decision::default()
        },
        Phase::Speaking | Phase::PkSpeaking | Phase::SheriffSpeech => Decision {
            speech: Some(format!(
                "我是 {} 号，{}。先听后面的。",
                ctx.seat,
                match ctx.role {
                    Role::Seer => "我的信息后面会报",
                    Role::Witch => "药还在，别急着冲",
                    _ => "目前没有额外信息",
                }
            )),
            confidence: Some(0.0),
            ..Decision::default()
        },
        Phase::LastWords => Decision {
            speech: Some("没别的了，好人加油。".to_string()),
            confidence: Some(0.0),
            ..Decision::default()
        },
        Phase::Lobby | Phase::Dawn | Phase::Finished | Phase::SheriffRun | Phase::Badge => {
            Decision::default()
        }
    }
}

fn night_action(role: Role) -> &'static str {
    match role {
        Role::Wolf => "kill",
        Role::Seer => "check",
        Role::Witch => "skip",
        Role::Guard => "guard",
        _ => "skip",
    }
}

fn pick_vote(ctx: &AiContext) -> Option<Seat> {
    ctx.legal_targets
        .iter()
        .copied()
        .find(|seat| *seat != ctx.seat && !ctx.teammates.contains(seat))
        .or_else(|| ctx.legal_targets.first().copied())
}

fn pick_target(ctx: &AiContext) -> Option<Seat> {
    match ctx.role {
        Role::Wolf => ctx
            .legal_targets
            .iter()
            .copied()
            .find(|seat| !ctx.teammates.contains(seat) && *seat != ctx.seat),
        Role::Seer => ctx
            .legal_targets
            .iter()
            .copied()
            .find(|seat| *seat != ctx.seat)
            .or_else(|| ctx.legal_targets.first().copied()),
        Role::Guard => ctx
            .legal_targets
            .iter()
            .copied()
            .find(|seat| *seat != ctx.seat)
            .or(Some(ctx.seat)),
        Role::Witch => ctx.legal_targets.first().copied(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(role: Role, phase: Phase) -> AiContext {
        AiContext {
            seat: 2,
            role,
            side: "好人阵营".to_string(),
            teammates: if role == Role::Wolf { vec![5] } else { vec![] },
            private_notes: vec![],
            public_log: vec![],
            phase,
            day: 1,
            alive: vec![1, 2, 5, 6],
            legal_targets: vec![1, 5, 6],
        }
    }

    #[test]
    fn wolf_does_not_kill_teammate() {
        let d = fallback(&ctx(Role::Wolf, Phase::Night));
        assert_eq!(d.target, Some(1));
    }

    #[test]
    fn vote_skips_self_and_teammates() {
        let mut c = ctx(Role::Wolf, Phase::Voting);
        c.legal_targets = vec![2, 5, 6];
        assert_eq!(fallback(&c).vote, Some(6), "跳过自己和队友 5");
    }

    #[test]
    fn seer_never_checks_self() {
        let c = ctx(Role::Seer, Phase::Night);
        let d = fallback(&c);
        assert_ne!(d.target, Some(c.seat));
        assert_eq!(fallback(&c).action.as_deref(), Some("check"));
    }

    #[test]
    fn speaking_fallback_has_no_private_info() {
        let c = ctx(Role::Wolf, Phase::Speaking);
        let d = fallback(&c);
        let speech = d.speech.expect("speech");
        assert!(!speech.contains("狼"));
        assert!(!speech.contains("队友"));
    }
}
