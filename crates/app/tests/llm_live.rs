//! 真实 LLM 连通性（忽略态，需要 `LLM_API_KEY`，CI 不跑）：
//! `LLM_API_KEY=... cargo test --test llm_live -- --ignored --nocapture`
use werewolf_ai::{ChatRequest, Provider};

#[test]
#[ignore = "需要真实 LLM_API_KEY 与网络"]
fn live_provider_answers() {
    let key = std::env::var("LLM_API_KEY").expect("需要 LLM_API_KEY");
    let base = std::env::var("LLM_BASE_URL").unwrap_or_else(|_| "https://a6api666.top/v1".into());
    let model = std::env::var("LLM_MODEL").unwrap_or_else(|_| "deepseek-v4.1-flash-1017".into());
    let mut provider = werewolf_ai::OpenAiProvider::new(&base, &model, &key, 45);
    let mut req = ChatRequest::new("你是连通性探针，只回答一个词。", "回复 OK");
    req.max_tokens = 256;
    req.temperature = 0.0;
    let out = provider.complete(&req).expect("LLM 请求失败");
    assert!(!out.text.trim().is_empty(), "模型返回为空：{:?}", out.text);
    println!("live provider ok: {}", out.text.trim());
}
