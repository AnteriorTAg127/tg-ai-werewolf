//! 面板本地演示：造一局假数据并起服务。
//!
//! ```bash
//! cargo run -p werewolf-monitor --example panel_demo
//! # 浏览器打开 http://127.0.0.1:8990/?token=demo
//! ```

use std::sync::Arc;

use werewolf_monitor::{MonitorConfig, serve};
use werewolf_store::{Snapshot, Store};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let store = Arc::new(Store::open_in_memory()?);
    store.save(&Snapshot {
        game_id: "demo".into(),
        chat: -100,
        board_id: "nine".into(),
        phase: "voting".into(),
        max_days: 3,
        day: 1,
        sheriff: None,
        actions: "[]".into(),
        users: "{}".into(),
        deadline_at: None,
    })?;
    for (seq, kind, text) in [
        (1, "GameStarted", "第 1 天"),
        (2, "Muted", "全员静场"),
        (3, "Spoke", "3 号：我是预言家"),
        (4, "VotingOpened", "开票"),
    ] {
        store.append_event(
            "demo",
            seq,
            &format!(r#"{{"seq":{seq},"kind":"{kind}","data":{{"text":"{text}"}}}}"#),
        )?;
    }
    store.append_trace(
        "demo",
        3,
        &serde_json::json!({"request": {"system": "你是 3 号 AI 玩家", "user": "昨夜平安夜"}, "raw_response": "{\"speech\":\"我是预言家\"}"}).to_string(),
    )?;
    println!("面板：http://127.0.0.1:8990/?token=demo");
    serve(
        store,
        MonitorConfig {
            bind: "127.0.0.1:8990".into(),
            token: "demo".into(),
            expose_ai_prompts: true,
        },
    )
    .await?;
    Ok(())
}
