//! 面板本地演示：造一局假数据并起服务。
//!
//! ```bash
//! cargo run -p werewolf-monitor --example panel_demo
//! # 浏览器打开 http://127.0.0.1:8990/?token=demo
//! ```

use std::sync::Arc;

use werewolf_monitor::{AdminRequest, MonitorConfig, serve_with_admin};
use werewolf_store::{Snapshot, Store};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let store = Arc::new(Store::open_in_memory()?);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    store.save(&Snapshot {
        game_id: "demo".into(),
        chat: -100,
        board_id: "nine".into(),
        phase: "voting".into(),
        max_days: 3,
        day: 1,
        sheriff: None,
        actions: "[]".into(),
        users: r#"{"1":11,"2":12,"3":13,"4":14,"5":15,"6":16,"7":17,"8":18,"9":0}"#.into(),
        deadline_at: Some(i64::try_from(now + 90).unwrap_or(i64::MAX)),
        alive: r#"[1,2,3,5,7,8,9]"#.into(),
        roles: r#"{"1":"狼人","2":"狼人","3":"预言家","4":"女巫","5":"猎人","6":"守卫","7":"平民","8":"平民","9":"平民"}"#.into(),
        votes: r#"[[3,2],[5,2],[8,2],[1,1],[7,1]]"#.into(),
        winner: None,
        ai_seats: "[]".to_string(),
    })?;
    let events = [
        (1, "GameStarted", "第 1 天开始 · 9 人标准局", r#""Public""#),
        (2, "Night", "天黑请闭眼", r#""Public""#),
        (3, "Muted", "全员静场，禁止群内发言", r#""Public""#),
        (
            4,
            "Spoke",
            "3 号：我是预言家，1 号我验的是好人",
            r#""Public""#,
        ),
        (
            5,
            "SeatWhisper",
            "4 号：今晚可以毒 2 号吗？",
            r#"{"Seat":4}"#,
        ),
        (6, "WolfChat", "1 号：明晚刀 4 号，别分票", r#""Wolves""#),
        (
            7,
            "VotingOpened",
            "开票：2 号 3 票，1 号 2 票",
            r#""Public""#,
        ),
    ];
    for (seq, kind, text, vis) in events {
        store.append_event(
            "demo",
            seq,
            &format!(r#"{{"seq":{seq},"kind":"{kind}","text":"{text}","visibility":{vis}}}"#),
        )?;
    }
    // 一局已结束的历史对局，演示「全部」范围与复盘查看。
    store.save(&Snapshot {
        game_id: "demo-end".into(),
        chat: -100,
        board_id: "nine".into(),
        phase: "finished".into(),
        max_days: 3,
        day: 2,
        sheriff: Some(3),
        actions: "[]".into(),
        users: r#"{"1":11,"2":12,"3":13,"4":14,"5":15,"6":16,"7":17,"8":18,"9":0}"#.into(),
        deadline_at: None,
        alive: r#"[1,2,5]"#.into(),
        roles: r#"{"1":"狼人","2":"狼人","3":"预言家","4":"女巫","5":"猎人","6":"守卫","7":"平民","8":"平民","9":"平民"}"#.into(),
        votes: "[]".into(),
        winner: Some("wolf".into()),
        ai_seats: "[]".to_string(),
    })?;
    store.save(&werewolf_store::Snapshot {
        game_id: "demo-good".into(),
        chat: -100,
        board_id: "six".into(),
        phase: "finished".into(),
        max_days: 2,
        day: 2,
        sheriff: None,
        actions: "[]".into(),
        users: r#"{"1":21,"2":22,"3":23,"4":24,"5":25,"6":0}"#.into(),
        deadline_at: None,
        alive: r#"[1,2,3,4]"#.into(),
        votes: "[]".into(),
        roles: r#"{"1":"狼人","2":"预言家","3":"女巫","4":"猎人","5":"平民","6":"平民"}"#.into(),
        winner: Some("good".into()),
        ai_seats: "[]".to_string(),
    })?;
    for (seq, kind, text, vis) in [
        (1, "GameStarted", "第 1 天开始 · 9 人标准局", r#""Public""#),
        (2, "Night", "天黑请闭眼", r#""Public""#),
        (3, "Spoke", "3 号：我是预言家，2 号查杀", r#""Public""#),
        (
            4,
            "VotingOpened",
            "1 号 3 票，2 号 5 票，进入 PK",
            r#""Public""#,
        ),
        (5, "Exiled", "2 号被放逐", r#""Public""#),
        (
            6,
            "Win",
            "游戏结束：狼人阵营胜利（2 狼在场）",
            r#""Public""#,
        ),
    ] {
        store.append_event(
            "demo-end",
            seq,
            &format!(r#"{{"seq":{seq},"kind":"{kind}","text":"{text}","visibility":{vis}}}"#),
        )?;
    }
    store.append_trace(
        "demo",
        3,
        &serde_json::json!({
            "seat": 3,
            "action": "speech",
            "kind": "ai_decision",
            "request": {"system": "你是 3 号 AI 玩家（预言家）", "user": "昨夜平安夜，轮到你发言"},
            "raw_response": "{\"speech\":\"我是预言家，1 号我验的是好人\"}"
        })
        .to_string(),
    )?;
    // 演示页的倒计时滚动起来：每 60 秒把 deadline 推到 90 秒后。
    {
        let store = Arc::clone(&store);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let Ok(mut snap) = store.load("demo") else {
                    break;
                };
                snap.deadline_at = Some(i64::try_from(now + 90).unwrap_or(i64::MAX));
                let _ = store.save(&snap);
            }
        });
    }
    println!("面板：http://127.0.0.1:8990/?token=demo");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AdminRequest>();
    tokio::spawn(async move {
        while let Some(req) = rx.recv().await {
            println!(
                "[demo] 面板操作：chat={} action={} seat={:?}（演示模式不执行）",
                req.chat, req.action, req.seat
            );
        }
    });
    serve_with_admin(
        store,
        MonitorConfig {
            bind: "0.0.0.0:8990".into(),
            token: "demo".into(),
            expose_ai_prompts: true,
        },
        Some(tx),
    )
    .await?;
    Ok(())
}
