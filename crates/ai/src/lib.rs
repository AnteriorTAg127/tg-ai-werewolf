//! AI 层（`docs/PLAN.md` M4 / D8）：
//!
//! - [`provider`]：OpenAI 兼容端点的同步抽象 + 脚本化 mock；
//! - [`prompt`]：分层 prompt（persona / board / private ledger / grounding / history / task）；
//! - [`decision`]：严格 JSON 解析（容忍代码围栏与前后噪声）；
//! - [`heuristic`]：解析连续失败时的规则回退，保证游戏不卡死；
//! - [`engine`]：一次决策 = 最多 1 次重试 + 回退，产出可入库的完整轨迹。
//!
//! **边界**：本 crate 不碰网络与 Telegram，provider 由调用方注入；因此 AI 的全部行为
//! 都能用 mock 在离线环境下测（`docs/TESTVECTORS.md` §8）。

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod decision;
pub mod engine;
pub mod heuristic;
pub mod openai;
pub mod prompt;
pub mod provider;

pub use decision::Decision;
pub use engine::{DecisionOutcome, DecisionSource, Engine, Trace};
pub use openai::OpenAiProvider;
pub use prompt::{AiContext, PromptLayers};
pub use provider::{
    ChatRequest, ChatResponse, ConfiguredProvider, LlmRuntimeConfig, MockProvider, Provider,
    ProviderGate, Usage,
};
