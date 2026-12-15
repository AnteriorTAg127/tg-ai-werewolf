//! 一次 AI 决策的完整流程：请求 → 解析 → （失败时）带纠错重试 1 次 → 规则回退。
//!
//! 每次决策都产出 [`Trace`]（prompt、原始响应、最终来源），供监看面板入库展示
//! （`docs/PLAN.md` D9 / A55）。

use serde::{Deserialize, Serialize};

use crate::decision::{Decision, correction_hint, parse_decision};
use crate::heuristic::fallback;
use crate::prompt::{AiContext, PromptLayers};
use crate::provider::{ChatRequest, Provider};

/// 决策是怎么来的。
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionSource {
    /// 第一次就解析成功。
    Llm,
    /// 纠错重试后成功。
    Retry,
    /// 两次都失败，规则回退。
    Fallback,
}

/// 最终决策 + 来源。
#[derive(Clone, Debug, PartialEq)]
pub struct DecisionOutcome {
    /// 决策。
    pub decision: Decision,
    /// 来源。
    pub source: DecisionSource,
}

/// 一次决策的全部可观测轨迹。
#[derive(Clone, Debug, PartialEq)]
pub struct Trace {
    /// 第一次请求。
    pub request: ChatRequest,
    /// 第一次原始响应（错误则记错误文本）。
    pub raw_response: String,
    /// 纠错时的第二次请求（没重试则为 `None`）。
    pub retry_request: Option<ChatRequest>,
    /// 第二次原始响应。
    pub retry_response: Option<String>,
}

/// 决策器：包一个 provider，加固定预算。
pub struct Engine<P: Provider> {
    provider: P,
    /// 历史保留条数。
    pub keep_history: usize,
}

impl<P: Provider> Engine<P> {
    /// 构造。
    #[must_use]
    pub fn new(provider: P) -> Self {
        Engine {
            provider,
            keep_history: 12,
        }
    }

    /// 底层 provider 名字。
    #[must_use]
    pub fn provider_name(&self) -> &str {
        self.provider.name()
    }

    /// 可变借用 provider（法官播报/复盘等非对局决策用）。
    pub fn provider_mut(&mut self) -> &mut P {
        &mut self.provider
    }

    /// 做一次决策。**永不返回错误**：最差走规则回退，保证对局不卡死。
    ///
    /// # Panics
    /// 不 panic；provider 的错误被写进 [`Trace`]。
    #[must_use]
    pub fn decide(&mut self, ctx: &AiContext) -> (DecisionOutcome, Trace) {
        let runtime = self.provider.runtime_config();
        let layers =
            PromptLayers::build_with_persona(ctx, self.keep_history, runtime.persona_per_seat);
        let mut request = ChatRequest::new(layers.system_text(), layers.user_text());
        request.temperature = runtime.temperature;
        request.max_tokens = runtime.max_tokens;
        let mut trace = Trace {
            request: request.clone(),
            raw_response: String::new(),
            retry_request: None,
            retry_response: None,
        };

        match self.try_parse(&request) {
            Ok((raw, Some(decision))) => {
                trace.raw_response = raw;
                return (
                    DecisionOutcome {
                        decision,
                        source: DecisionSource::Llm,
                    },
                    trace,
                );
            }
            Ok((raw, None)) => trace.raw_response = raw,
            Err(err) => trace.raw_response = format!("<error> {err}"),
        }

        // `retry=0` 表示解析失败直接回退；最多允许 5 次，避免配置错误拖住房间线程。
        for attempt in 1..=usize::from(runtime.retry).min(5) {
            let mut retry = ChatRequest::new(
                layers.system_text(),
                format!("{}\n\n{}", layers.user_text(), correction_hint(ctx.role)),
            );
            retry.temperature = runtime.temperature;
            retry.max_tokens = runtime.max_tokens;
            if attempt == 1 {
                trace.retry_request = Some(retry.clone());
            }
            match self.try_parse(&retry) {
                Ok((raw, Some(decision))) => {
                    if attempt == 1 {
                        trace.retry_response = Some(raw);
                    }
                    return (
                        DecisionOutcome {
                            decision,
                            source: DecisionSource::Retry,
                        },
                        trace,
                    );
                }
                Ok((raw, None)) => {
                    if attempt == 1 {
                        trace.retry_response = Some(raw);
                    }
                }
                Err(err) => {
                    if attempt == 1 {
                        trace.retry_response = Some(format!("<error> {err}"));
                    }
                }
            }
        }
        (
            DecisionOutcome {
                decision: fallback(ctx),
                source: DecisionSource::Fallback,
            },
            trace,
        )
    }

    fn try_parse(&mut self, request: &ChatRequest) -> Result<(String, Option<Decision>), String> {
        let response = self
            .provider
            .complete(request)
            .map_err(|err| err.to_string())?;
        let raw = response.text;
        let decision = parse_decision(&raw);
        Ok((raw, decision))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::MockProvider;
    use werewolf_core::{Phase, Role};

    fn ctx() -> AiContext {
        AiContext {
            seat: 3,
            role: Role::Seer,
            side: "好人阵营".to_string(),
            teammates: vec![],
            private_notes: vec![],
            public_log: vec![],
            phase: Phase::Night,
            day: 1,
            alive: vec![1, 2, 3, 4],
            legal_targets: vec![1, 2, 4],
        }
    }

    #[test]
    fn first_parse_success() {
        let mut engine = Engine::new(MockProvider::new([r#"{"target":4,"action":"check"}"#]));
        let (outcome, trace) = engine.decide(&ctx());
        assert_eq!(outcome.source, DecisionSource::Llm);
        assert_eq!(outcome.decision.target, Some(4));
        assert!(trace.retry_request.is_none());
        assert!(trace.request.user.contains("查验"));
    }

    #[test]
    fn bad_json_triggers_retry() {
        let mut engine = Engine::new(MockProvider::new([
            "我想想……查 2 号吧",
            r#"{"target":2,"action":"check","confidence":0.6}"#,
        ]));
        let (outcome, trace) = engine.decide(&ctx());
        assert_eq!(outcome.source, DecisionSource::Retry);
        assert_eq!(outcome.decision.target, Some(2));
        let retry = trace.retry_request.expect("重试请求");
        assert!(retry.user.contains("不是合法 JSON"), "带纠错提示");
    }

    #[test]
    fn provider_error_then_retry_fails_to_fallback() {
        let mut provider = MockProvider::new([]);
        provider.fail_next();
        provider.fail_next();
        let mut engine = Engine::new(provider);
        let (outcome, trace) = engine.decide(&ctx());
        assert_eq!(outcome.source, DecisionSource::Fallback);
        assert!(outcome.decision.target.is_some(), "回退也要给出合法目标");
        assert!(trace.raw_response.contains("mock timeout"));
    }

    #[test]
    fn trace_keeps_both_prompts() {
        let mut engine = Engine::new(MockProvider::new(["nope", "nope"]));
        let (_, trace) = engine.decide(&ctx());
        assert!(trace.request.system.contains("JSON"));
        assert!(trace.retry_request.expect("retry").user.contains("合法"));
    }
}
