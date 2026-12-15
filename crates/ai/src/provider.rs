//! LLM provider 抽象与 mock。

use serde::{Deserialize, Serialize};

/// 一次补全请求。
#[derive(Clone, Debug, PartialEq)]
pub struct ChatRequest {
    /// system 段（persona + 规则 + 输出格式）。
    pub system: String,
    /// user 段（局面 + 任务）。
    pub user: String,
    /// 采样温度。
    pub temperature: f32,
    /// 输出上限。
    pub max_tokens: u32,
}

/// 运行时 LLM 选项（由 `[llm]` 配置透传到 Engine/Provider）。
#[derive(Clone, Debug, PartialEq)]
pub struct LlmRuntimeConfig {
    /// 采样温度。
    pub temperature: f32,
    /// 单次最大输出 token。
    pub max_tokens: u32,
    /// 解析失败后的纠错重试次数（0 = 不重试）。
    pub retry: u8,
    /// 全局并发上限（同时进行的 LLM 请求数）。
    pub concurrency: u16,
    /// 单局 token 预算（0 = 不限）。
    pub game_token_budget: u64,
    /// 是否给每个座位生成独立人设。
    pub persona_per_seat: bool,
}

impl Default for LlmRuntimeConfig {
    fn default() -> Self {
        LlmRuntimeConfig {
            temperature: 0.7,
            max_tokens: 512,
            retry: 1,
            concurrency: 1,
            game_token_budget: 0,
            persona_per_seat: false,
        }
    }
}

impl ChatRequest {
    /// 组装请求。
    #[must_use]
    pub fn new(system: impl Into<String>, user: impl Into<String>) -> Self {
        ChatRequest {
            system: system.into(),
            user: user.into(),
            temperature: 0.7,
            max_tokens: 512,
        }
    }

    /// 完整 prompt（面板展示 / 入库用）。
    #[must_use]
    pub fn prompt_text(&self) -> String {
        format!("[system]\n{}\n\n[user]\n{}", self.system, self.user)
    }
}

/// token 用量（provider 不报就为 `None`）。
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// 输入 token。
    pub prompt_tokens: u32,
    /// 输出 token。
    pub completion_tokens: u32,
}

/// 一次补全结果。
#[derive(Clone, Debug, PartialEq)]
pub struct ChatResponse {
    /// 文本。
    pub text: String,
    /// 用量。
    pub usage: Option<Usage>,
}

impl ChatResponse {
    /// 构造。
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        ChatResponse {
            text: text.into(),
            usage: None,
        }
    }
}

/// provider 错误。
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    /// 网络/HTTP 层失败。
    #[error("provider 调用失败：{0}")]
    Transport(String),
    /// 端点返回了非预期结构。
    #[error("provider 响应异常：{0}")]
    BadResponse(String),
    /// 单局 token 预算已用尽。
    #[error("单局 token 预算已用尽")]
    BudgetExhausted,
}

/// LLM 抽象。同步接口：调用方（房间线程/独立 AI 线程）负责超时与预算。
pub trait Provider {
    /// 名字（日志/面板用，如 `deepseek-chat`）。
    fn name(&self) -> &str;

    /// 补全一次。
    ///
    /// # Errors
    /// 网络、鉴权、响应格式等失败。
    fn complete(&mut self, request: &ChatRequest) -> Result<ChatResponse, ProviderError>;

    /// 运行时 LLM 选项；未配置的实现沿用旧默认（0.7 / 512 / 重试 1 次）。
    fn runtime_config(&self) -> LlmRuntimeConfig {
        LlmRuntimeConfig::default()
    }

    /// 新的一局开始时重置单局预算（默认无操作）。
    fn reset_game_budget(&mut self) {}
}

/// 脚本化 mock：按顺序吐出预设响应，可选在指定次数内失败。
#[derive(Debug, Default)]
pub struct MockProvider {
    name: String,
    responses: std::collections::VecDeque<Result<String, String>>,
    /// 已收到的请求（测试断言 prompt 内容用）。
    pub requests: Vec<ChatRequest>,
}

impl MockProvider {
    /// 用一串响应构造。
    #[must_use]
    pub fn new(responses: impl IntoIterator<Item = &'static str>) -> Self {
        MockProvider {
            name: "mock".to_string(),
            responses: responses.into_iter().map(|s| Ok(s.to_string())).collect(),
            requests: Vec::new(),
        }
    }

    /// 追加一次失败（模拟超时/坏响应）。
    pub fn fail_next(&mut self) {
        self.responses.push_back(Err("mock timeout".to_string()));
    }
}

impl Provider for MockProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn complete(&mut self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        self.requests.push(request.clone());
        match self.responses.pop_front() {
            Some(Ok(text)) => Ok(ChatResponse {
                text,
                usage: Some(Usage {
                    prompt_tokens: 10,
                    completion_tokens: 10,
                }),
            }),
            Some(Err(msg)) => Err(ProviderError::Transport(msg)),
            None => Err(ProviderError::Transport("mock 响应耗尽".to_string())),
        }
    }
}

impl Provider for Box<dyn Provider + Send> {
    fn name(&self) -> &str {
        (**self).name()
    }

    fn complete(&mut self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        (**self).complete(request)
    }

    fn runtime_config(&self) -> LlmRuntimeConfig {
        (**self).runtime_config()
    }

    fn reset_game_budget(&mut self) {
        (**self).reset_game_budget();
    }
}

/// 跨房间共享的 LLM 并发闸门（std 条件变量实现，阻塞调用线程）。
#[derive(Debug)]
pub struct ProviderGate {
    capacity: usize,
    used: std::sync::Mutex<usize>,
    ready: std::sync::Condvar,
}

impl ProviderGate {
    /// 构造并发上限为 `concurrency` 的闸门（至少 1）。
    #[must_use]
    pub fn new(concurrency: usize) -> Self {
        ProviderGate {
            capacity: concurrency.max(1),
            used: std::sync::Mutex::new(0),
            ready: std::sync::Condvar::new(),
        }
    }

    fn acquire(&self) -> GateGuard<'_> {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        while *used >= self.capacity {
            used = self.ready.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used += 1;
        GateGuard { gate: self }
    }

    /// 当前并发上限。
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

struct GateGuard<'a> {
    gate: &'a ProviderGate,
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        let mut used = self.gate.used.lock().unwrap_or_else(|e| e.into_inner());
        *used = used.saturating_sub(1);
        self.gate.ready.notify_one();
    }
}

/// 给任意 provider 套上运行时配置：温度/输出上限覆盖、全局并发限制、单局预算。
///
/// 解析失败重试与 per-seat 人设由 [`crate::Engine`] 读取本包装器暴露的
/// [`Provider::runtime_config`] 完成，因此无需改动主持层的构造点。
pub struct ConfiguredProvider {
    inner: Box<dyn Provider + Send>,
    config: LlmRuntimeConfig,
    gate: std::sync::Arc<ProviderGate>,
    tokens_used: u64,
}

impl ConfiguredProvider {
    /// 包装 provider；同一进程的多个房间应共享同一个 `gate`。
    #[must_use]
    pub fn new(
        inner: Box<dyn Provider + Send>,
        config: LlmRuntimeConfig,
        gate: std::sync::Arc<ProviderGate>,
    ) -> Self {
        ConfiguredProvider {
            inner,
            config,
            gate,
            tokens_used: 0,
        }
    }

    /// 当前已计 token（未计费的响应不计）。
    #[must_use]
    pub fn tokens_used(&self) -> u64 {
        self.tokens_used
    }
}

impl Provider for ConfiguredProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn complete(&mut self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        if self.config.game_token_budget > 0 && self.tokens_used >= self.config.game_token_budget {
            return Err(ProviderError::BudgetExhausted);
        }
        let _guard = self.gate.acquire();
        let mut request = request.clone();
        request.temperature = self.config.temperature;
        request.max_tokens = self.config.max_tokens;
        let response = self.inner.complete(&request)?;
        if let Some(usage) = response.usage {
            self.tokens_used = self.tokens_used.saturating_add(
                u64::from(usage.prompt_tokens) + u64::from(usage.completion_tokens),
            );
        }
        Ok(response)
    }

    fn runtime_config(&self) -> LlmRuntimeConfig {
        self.config.clone()
    }

    fn reset_game_budget(&mut self) {
        self.tokens_used = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingProvider {
        seen: std::sync::Arc<std::sync::Mutex<Vec<ChatRequest>>>,
    }

    impl Provider for RecordingProvider {
        fn name(&self) -> &'static str {
            "recording"
        }

        fn complete(&mut self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
            self.seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(request.clone());
            Ok(ChatResponse::new("ok"))
        }
    }

    #[test]
    fn configured_provider_overrides_temperature_and_max_tokens() {
        let gate = std::sync::Arc::new(ProviderGate::new(2));
        let config = LlmRuntimeConfig {
            temperature: 0.3,
            max_tokens: 123,
            concurrency: 2,
            ..LlmRuntimeConfig::default()
        };
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut provider = ConfiguredProvider::new(
            Box::new(RecordingProvider {
                seen: std::sync::Arc::clone(&seen),
            }),
            config.clone(),
            gate,
        );
        assert_eq!(provider.runtime_config(), config);
        provider
            .complete(&ChatRequest::new("s", "u"))
            .expect("complete");
        let seen = seen.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(seen[0].temperature, 0.3);
        assert_eq!(seen[0].max_tokens, 123);
    }

    #[test]
    fn configured_provider_enforces_game_budget_and_resets() {
        let gate = std::sync::Arc::new(ProviderGate::new(1));
        let config = LlmRuntimeConfig {
            game_token_budget: 15,
            ..LlmRuntimeConfig::default()
        };
        let mut provider = ConfiguredProvider::new(
            Box::new(MockProvider::new(["first", "second"])),
            config,
            gate,
        );
        provider
            .complete(&ChatRequest::new("s", "u"))
            .expect("first within budget");
        assert_eq!(provider.tokens_used(), 20);
        assert!(matches!(
            provider.complete(&ChatRequest::new("s", "u")),
            Err(ProviderError::BudgetExhausted)
        ));
        provider.reset_game_budget();
        assert_eq!(provider.tokens_used(), 0);
        provider
            .complete(&ChatRequest::new("s", "u"))
            .expect("next game has fresh budget");
    }

    #[test]
    fn provider_gate_capacity_is_at_least_one() {
        assert_eq!(ProviderGate::new(0).capacity(), 1);
        assert_eq!(ProviderGate::new(8).capacity(), 8);
    }
}
