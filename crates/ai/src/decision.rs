//! 决策的 JSON 解析：严格字段语义，容忍代码围栏与前后噪声。

use serde::Deserialize;
use werewolf_core::{Role, role::Seat};

/// 模型输出的一个决策。
///
/// 形如：`{"speech":"我是预言家…","vote":3,"target":5,"action":"check","confidence":0.7}`
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Decision {
    /// 公开发言（发言阶段用）。
    #[serde(default)]
    pub speech: Option<String>,
    /// 投票目标（投票阶段用；`null` = 弃票）。
    #[serde(default)]
    pub vote: Option<Seat>,
    /// 技能目标（夜间用）。
    #[serde(default)]
    pub target: Option<Seat>,
    /// 技能类型（夜间用，可选；缺省按角色/阶段推断）。
    #[serde(default)]
    pub action: Option<String>,
    /// 自信度 0..=1。
    #[serde(default)]
    pub confidence: Option<f32>,
}

impl Decision {
    /// 校验目标是否在合法座位集合内；越界返回 `None`。
    #[must_use]
    pub fn validate(&self, legal: &[Seat]) -> bool {
        let ok = |seat: Option<Seat>| seat.is_none_or(|s| legal.contains(&s));
        ok(self.vote) && ok(self.target)
    }
}

/// 从原始文本里抽出第一个 JSON 对象并解析。
///
/// 容忍 ```json 围栏、前后解释文字；`speech` 里出现花括号也能正确配对。
#[must_use]
pub fn parse_decision(raw: &str) -> Option<Decision> {
    let trimmed = raw.trim();
    let start = trimmed.find('{')?;
    let end = matching_brace(trimmed, start)?;
    let slice = &trimmed[start..=end];
    serde_json::from_str::<Decision>(slice).ok()
}

fn matching_brace(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// 把模型输出映射成「要不要重试」的提示词（非法时回灌）。
#[must_use]
pub fn correction_hint(role: Role) -> String {
    format!(
        "你上次的输出不是合法 JSON。只输出一个 JSON 对象，不要解释、不要代码围栏。\
         你是 {:?}，字段：speech(字符串)、vote(座位号或 null)、target(座位号或 null)、\
         action(字符串)、confidence(0~1)。",
        role.zh()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_json() {
        let d = parse_decision(r#"{"speech":"过","vote":3,"confidence":0.6}"#).expect("ok");
        assert_eq!(d.vote, Some(3));
        assert_eq!(d.confidence, Some(0.6));
    }

    #[test]
    fn parses_fenced_and_noisy() {
        let raw = "好，我的决定是：\n```json\n{\"target\": 5, \"action\": \"check\", \"speech\": \"查 5\"}\n```\n以上。";
        let d = parse_decision(raw).expect("ok");
        assert_eq!(d.target, Some(5));
        assert_eq!(d.action.as_deref(), Some("check"));
    }

    #[test]
    fn speech_with_braces_does_not_break() {
        let raw = r#"{"speech":"我说 { 你 } 是狼","vote":1}"#;
        assert_eq!(parse_decision(raw).expect("ok").vote, Some(1));
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_decision("我不想投票").is_none());
        assert!(parse_decision("{\"vote\": 99}").is_some()); // 语法合法，语义由 validate 管
    }

    #[test]
    fn validate_checks_legal_seats() {
        let d = parse_decision(r#"{"vote":9,"target":3}"#).expect("ok");
        assert!(!d.validate(&[1, 2, 3]));
        assert!(
            parse_decision(r#"{"vote":3,"target":null}"#)
                .expect("ok")
                .validate(&[1, 2, 3])
        );
    }
}
