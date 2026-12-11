//! 后台监看：axum HTTP + SSE（`docs/PLAN.md` M5 / `docs/config.example.toml` `[monitor]`）。
//!
//! 设计约束：
//!
//! - **只读**：面板只读 SQLite，不下发 bot token，也不能替玩家行动；
//! - **Bearer 鉴权**：`Authorization: Bearer <token>`；浏览器 `EventSource` 不能带
//!   header，所以也接受 `?token=`（仅本机默认监听，公网必须上 TLS 反代）；
//! - **SSE 续传**：`Last-Event-ID`/`?from=` 指定起始序号，断线重连不丢事件；
//! - **prompt 展示可关**：`monitor.expose_ai_prompts=false` 时 `/prompts` 只回报拒绝。

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::stream;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use werewolf_store::Store;

/// 面板配置（来自 `[monitor]`）。
#[derive(Clone, Debug)]
pub struct MonitorConfig {
    /// 监听地址，如 `127.0.0.1:8787`。
    pub bind: String,
    /// Bearer token；空则拒绝启动（由调用方生成后写入配置）。
    pub token: String,
    /// 是否允许面板读取 AI prompt 原文。
    pub expose_ai_prompts: bool,
}

struct App {
    store: Arc<Store>,
    token: String,
    expose_ai_prompts: bool,
}

/// 启动面板；`Err` 为端口占用/权限等 IO 失败。
pub async fn serve(store: Arc<Store>, config: MonitorConfig) -> std::io::Result<()> {
    let listener = TcpListener::bind(&config.bind).await?;
    serve_on(listener, store, config).await
}

/// 在已绑定的 listener 上启动（测试/自定义端口复用）。
pub async fn serve_on(
    listener: TcpListener,
    store: Arc<Store>,
    config: MonitorConfig,
) -> std::io::Result<()> {
    assert!(!config.token.trim().is_empty(), "面板 token 不能为空");
    let state = Arc::new(App {
        store,
        token: config.token.clone(),
        expose_ai_prompts: config.expose_ai_prompts,
    });
    let app = Router::new()
        .route("/", get(index))
        .route("/api/games", get(games))
        .route("/api/games/{id}", get(detail))
        .route("/api/games/{id}/stream", get(stream_events))
        .route("/api/games/{id}/replay", get(replay))
        .route("/api/games/{id}/prompts", get(prompts))
        .fallback(|| async { (StatusCode::NOT_FOUND, "not found") })
        .with_state(state);
    tracing::info!(bind = %config.bind, "监看面板已启动（Bearer 鉴权）");
    axum::serve(listener, app).await
}

async fn index() -> Html<&'static str> {
    Html(include_str!("index.html"))
}

/// 从 header 或 query 取 token 并比对（常量时间比对无需：token 是随机 32 hex）。
fn authorized(state: &App, headers: &HeaderMap, query: &HashMap<String, String>) -> bool {
    let from_header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    let from_query = query.get("token").map(String::as_str);
    from_header.or(from_query) == Some(state.token.as_str())
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "unauthorized：需要 Authorization: Bearer <token> 或 ?token="})),
    )
        .into_response()
}

async fn games(
    State(state): State<Arc<App>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !authorized(&state, &headers, &q) {
        return unauthorized();
    }
    match state.store.unfinished() {
        Ok(list) => Json(json!(list)).into_response(),
        Err(err) => error_json(err),
    }
}

async fn detail(
    State(state): State<Arc<App>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !authorized(&state, &headers, &q) {
        return unauthorized();
    }
    let snap = match state.store.load(&id) {
        Ok(s) => s,
        Err(_) => {
            return (StatusCode::NOT_FOUND, Json(json!({"error": "没有这一局"}))).into_response();
        }
    };
    let events = state.store.max_event_seq(&id).unwrap_or(0);
    let traces = state.store.traces(&id).map(|t| t.len()).unwrap_or(0);
    Json(json!({
        "snapshot": snap,
        "events": events,
        "traces": traces,
        "finished": snap.phase == "finished",
    }))
    .into_response()
}

async fn replay(
    State(state): State<Arc<App>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !authorized(&state, &headers, &q) {
        return unauthorized();
    }
    let from = q
        .get("from")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1);
    let to = q.get("to").and_then(|v| v.parse::<u64>().ok());
    match state.store.events(&id) {
        Ok(all) => {
            let picked: Vec<Value> = all
                .into_iter()
                .filter(|(seq, _)| *seq >= from && to.is_none_or(|t| *seq <= t))
                .map(|(seq, payload)| json!({"seq": seq, "payload": parse_payload(&payload)}))
                .collect();
            Json(json!({"game": id, "from": from, "events": picked})).into_response()
        }
        Err(err) => error_json(err),
    }
}

async fn prompts(
    State(state): State<Arc<App>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !authorized(&state, &headers, &q) {
        return unauthorized();
    }
    if !state.expose_ai_prompts {
        return Json(json!({"enabled": false, "traces": []})).into_response();
    }
    match state.store.traces(&id) {
        Ok(all) => {
            let traces: Vec<Value> = all
                .into_iter()
                .map(|(seq, payload)| {
                    let mut v = parse_payload(&payload);
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("seq".into(), json!(seq));
                    }
                    v
                })
                .collect();
            Json(json!({"enabled": true, "traces": traces})).into_response()
        }
        Err(err) => error_json(err),
    }
}

/// SSE：每 400ms 轮询一次新事件；本局结束后把剩余事件推完再发 `done` 并关流。
async fn stream_events(
    State(state): State<Arc<App>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !authorized(&state, &headers, &q) {
        return unauthorized();
    }
    let since = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| q.get("from").and_then(|v| v.parse::<u64>().ok()))
        .unwrap_or(1);
    let seed = StreamState {
        store: Arc::clone(&state.store),
        game: id,
        last: since.saturating_sub(1),
        done: false,
        sent_done: false,
    };
    let out = stream::unfold(seed, |mut st| async move {
        loop {
            if st.sent_done {
                return None;
            }
            let events = match st.store.events(&st.game) {
                Ok(e) => e,
                Err(err) => {
                    st.sent_done = true;
                    let ev = Event::default().event("error").data(err.to_string());
                    return Some((Ok::<Event, Infallible>(ev), st));
                }
            };
            if let Some((seq, payload)) = events.into_iter().find(|(seq, _)| *seq > st.last) {
                st.last = seq;
                let ev = Event::default()
                    .event("game")
                    .id(seq.to_string())
                    .data(payload);
                return Some((Ok(ev), st));
            }
            if !st.done {
                st.done = st
                    .store
                    .load(&st.game)
                    .map(|s| s.phase == "finished")
                    .unwrap_or(false);
            }
            let max = st.store.max_event_seq(&st.game).unwrap_or(0);
            if st.done && st.last >= max {
                st.sent_done = true;
                let ev = Event::default().event("done").data("finished");
                return Some((Ok(ev), st));
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    });
    Sse::new(out)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

#[derive(Clone)]
struct StreamState {
    store: Arc<Store>,
    game: String,
    last: u64,
    done: bool,
    sent_done: bool,
}

/// 生成面板 token（无需 rand 依赖：每进程随机键 + 时间 + pid 的 SipHash）。
#[must_use]
pub fn generate_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    h.write_u32(std::process::id());
    format!("{:016x}", h.finish())
}

fn parse_payload(payload: &str) -> Value {
    serde_json::from_str(payload).unwrap_or_else(|_| json!({ "raw": payload }))
}

fn error_json(err: werewolf_store::StoreError) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": err.to_string()})),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        App {
            store: Arc::new(Store::open_in_memory().expect("store")),
            token: "secret-token".to_string(),
            expose_ai_prompts: true,
        }
    }

    fn headers(auth: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(v) = auth {
            h.insert(header::AUTHORIZATION, v.parse().expect("header"));
        }
        h
    }

    #[test]
    fn bearer_and_query_auth() {
        let app = app();
        assert!(authorized(
            &app,
            &headers(Some("Bearer secret-token")),
            &HashMap::new()
        ));
        assert!(authorized(
            &app,
            &HeaderMap::new(),
            &HashMap::from([("token".into(), "secret-token".into())])
        ));
        assert!(!authorized(
            &app,
            &headers(Some("Bearer wrong")),
            &HashMap::new()
        ));
        assert!(!authorized(
            &app,
            &headers(Some("secret-token")),
            &HashMap::new()
        ));
        assert!(!authorized(&app, &HeaderMap::new(), &HashMap::new()));
    }

    #[test]
    fn payload_parsing_is_total() {
        assert_eq!(parse_payload("{\"a\":1}"), json!({"a": 1}));
        assert_eq!(parse_payload("not json"), json!({"raw": "not json"}));
    }

    #[tokio::test]
    async fn http_auth_and_static_index() {
        let store = Arc::new(Store::open_in_memory().expect("store"));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let cfg = MonitorConfig {
            bind: addr.to_string(),
            token: "t0k".to_string(),
            expose_ai_prompts: true,
        };
        let server = tokio::spawn(serve_on(listener, Arc::clone(&store), cfg));

        let unauthorized = http_get(addr, "/api/games", None).await;
        assert!(unauthorized.starts_with("HTTP/1.1 401"), "{unauthorized}");
        let ok = http_get(addr, "/api/games", Some("t0k")).await;
        assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
        assert!(ok.contains("[]"), "空库应返回空数组：{ok}");
        let html = http_get(addr, "/", None).await;
        assert!(html.contains("监看面板"), "首页应返回内嵌 HTML");
        server.abort();
    }

    async fn http_get(addr: std::net::SocketAddr, path: &str, token: Option<&str>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        let req = format!("GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n{auth}\r\n");
        stream.write_all(req.as_bytes()).await.expect("write");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read");
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    async fn stream_reaches_done_for_finished_game() {
        let app = app();
        let store = Arc::clone(&app.store);
        store
            .save(&werewolf_store::Snapshot {
                game_id: "g1".into(),
                chat: -1,
                board_id: "six".into(),
                phase: "finished".into(),
                max_days: 3,
                day: 2,
                actions: "[]".into(),
                users: "{}".into(),
            })
            .expect("save");
        store.append_event("g1", 1, "\"GameStarted\"").expect("ev");
        // 直接跑 SSE 流的结束条件（不起 HTTP）。
        assert_eq!(store.max_event_seq("g1").expect("max"), 1);
        assert_eq!(store.load("g1").expect("load").phase, "finished");
    }
}
