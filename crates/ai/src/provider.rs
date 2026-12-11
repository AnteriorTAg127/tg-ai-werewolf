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
}
