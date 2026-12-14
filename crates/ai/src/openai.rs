//! OpenAI 兼容端点（DeepSeek / OpenAI / 本地 vLLM 都用它）。
//!
//! 同步实现（`ureq`），因为主持层是同步线程池模型；调用方负责给足超时预算。
//! 代理：`OpenAiProvider::with_proxy`，不读环境变量（部署机可能没有代理，
//! 有代理时用配置显式注入，`docs/PLAN.md` D11）。

use serde::Deserialize;
use serde_json::json;

use crate::provider::{ChatRequest, ChatResponse, Provider, ProviderError, Usage};

/// OpenAI 兼容的 `/chat/completions` 客户端。
pub struct OpenAiProvider {
    /// 例如 `https://api.deepseek.com/v1`。
    base_url: String,
    /// 模型名（面板展示用）。
    model: String,
    /// 密钥（不落库、不打日志）。
    api_key: String,
    agent: ureq::Agent,
    /// 构造时配置的超时（`with_proxy` 重建 agent 时沿用，不再硬编码 120s）。
    timeout: std::time::Duration,
}

impl std::fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Deserialize)]
struct CompletionBody {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<RawUsage>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: Message,
}

#[derive(Debug, Deserialize)]
struct Message {
    /// 推理模型（如 deepseek-v4.1-flash）在 token 预算不足时 `content` 为 `null`，
    /// 答案只出现在 `reasoning_content` 里——这里容忍 null，由调用方决定是否重试。
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawUsage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
}

impl OpenAiProvider {
    /// 构造；`timeout_secs` 建议 60（模型慢时由主持层超时兜底）。
    ///
    /// # Panics
    /// `base_url` 不是合法 URL 时 panic（配置层已校验，属编程错误）。
    #[must_use]
    pub fn new(base_url: &str, model: &str, api_key: &str, timeout_secs: u64) -> Self {
        let base = base_url.trim_end_matches('/').to_string();
        assert!(
            base.starts_with("http://") || base.starts_with("https://"),
            "base_url 必须是 http(s) 地址"
        );
        let agent = ureq::AgentBuilder::new()
            .timeout(std::time::Duration::from_secs(timeout_secs))
            .build();
        OpenAiProvider {
            base_url: base,
            model: model.to_string(),
            api_key: api_key.to_string(),
            agent,
            timeout: std::time::Duration::from_secs(timeout_secs),
        }
    }

    /// 设置 HTTP 代理（如 `http://127.0.0.1:17890`）。
    ///
    /// 代理地址写错只记一条 `warn` 并退回直连：配置错不该让房间线程 panic
    /// （旧实现 `Proxy::new(..).expect(..)` 会把整个房间打死）。
    /// 超时沿用构造时配置的值，不再硬编码。
    #[must_use]
    pub fn with_proxy(mut self, proxy: Option<&str>) -> Self {
        if let Some(url) = proxy.filter(|p| !p.is_empty()) {
            match ureq::Proxy::new(url) {
                Ok(proxy) => {
                    self.agent = ureq::AgentBuilder::new()
                        .timeout(self.timeout)
                        .proxy(proxy)
                        .build();
                }
                Err(err) => {
                    eprintln!("LLM 代理地址非法（{url}）：{err}，改用直连");
                }
            }
        }
        self
    }

    /// 端点 URL。
    #[must_use]
    pub fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }
}

impl Provider for OpenAiProvider {
    fn name(&self) -> &str {
        &self.model
    }

    fn complete(&mut self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        let body = json!({
            "model": self.model,
            "temperature": request.temperature,
            "max_tokens": request.max_tokens,
            "messages": [
                {"role": "system", "content": request.system},
                {"role": "user", "content": request.user},
            ],
        });
        let response = self
            .agent
            .post(&self.endpoint())
            .set("Authorization", &format!("Bearer {}", self.api_key))
            .set("Content-Type", "application/json")
            .send_json(&body)
            .map_err(|err| ProviderError::Transport(err.to_string()))?;
        let body: CompletionBody = response
            .into_json()
            .map_err(|err| ProviderError::BadResponse(err.to_string()))?;
        let msg = body
            .choices
            .first()
            .map(|c| &c.message)
            .ok_or_else(|| ProviderError::BadResponse("choices 为空".to_string()))?;
        // 推理型模型在 `max_tokens` 吃紧时会把答案塞进 `reasoning_content`，
        // 旧实现直接判空响应、白丢一次调用。这里先回退到推理内容，
        // 让上层（`decision::parse_decision`）有机会从里面抽出 JSON 或口语答案。
        let text = match msg.content.clone() {
            Some(text) if !text.trim().is_empty() => text,
            _ => match msg.reasoning_content.clone() {
                Some(reason) if !reason.trim().is_empty() => {
                    eprintln!("模型未给 content，回退使用 reasoning_content");
                    reason
                }
                _ => return Err(ProviderError::BadResponse("模型返回空 content".to_string())),
            },
        };
        let usage = body.usage.map(|u| Usage {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
        });
        Ok(ChatResponse { text, usage })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_content_is_tolerated_by_parser() {
        let raw = r#"{"choices":[{"message":{"content":null,"reasoning_content":"思考中"}}]}"#;
        let body: CompletionBody = serde_json::from_str(raw).expect("解析");
        assert!(body.choices[0].message.content.is_none());
        assert_eq!(
            body.choices[0].message.reasoning_content.as_deref(),
            Some("思考中")
        );
    }

    #[test]
    fn endpoint_join() {
        let p = OpenAiProvider::new("https://api.deepseek.com/v1/", "deepseek-chat", "k", 60);
        assert_eq!(p.endpoint(), "https://api.deepseek.com/v1/chat/completions");
        assert_eq!(p.name(), "deepseek-chat");
    }

    #[test]
    fn debug_redacts_key() {
        let p = OpenAiProvider::new("http://127.0.0.1:8080/v1", "m", "secret", 60);
        let dbg = format!("{p:?}");
        assert!(!dbg.contains("secret"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn parses_completion_body() {
        let raw = r#"{"choices":[{"message":{"content":"{\"speech\":\"hi\"}"}}],"usage":{"prompt_tokens":3,"completion_tokens":4}}"#;
        let body: CompletionBody = serde_json::from_str(raw).expect("json");
        assert_eq!(
            body.choices[0].message.content.as_deref(),
            Some("{\"speech\":\"hi\"}")
        );
        assert_eq!(body.usage.expect("usage").completion_tokens, 4);
    }
}
