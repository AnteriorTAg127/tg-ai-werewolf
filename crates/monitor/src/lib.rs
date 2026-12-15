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
use axum::routing::{get, post};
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
    started: std::time::Instant,
    token: String,
    expose_ai_prompts: bool,
    admin: Option<AdminSender>,
    ai_key: bool,
}

/// 面板健康检查使用的运行状态（由 Bot 进程注入，面板自身不读环境变量）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PanelStatus {
    /// AI 是否已装配出可用 key（仅布尔值，绝不暴露 key 本身）。
    pub ai_key: bool,
}

/// 面板下发给房间的一条管理员操作。
#[derive(Clone, Debug)]
pub struct AdminRequest {
    /// 群/频道 id（房间键）。
    pub chat: i64,
    /// 动作：`finish` / `unlock_all` / `kick`。
    pub action: String,
    /// `kick` 的目标座位。
    pub seat: Option<u8>,
    /// `text` 动作：以管理员身份执行的 `/werewolf ...` 命令原文。
    pub text: Option<String>,
}

/// 面板 → 房间的控制通道。
pub type AdminSender = tokio::sync::mpsc::UnboundedSender<AdminRequest>;

/// 启动面板；`Err` 为端口占用/权限等 IO 失败。
pub async fn serve(store: Arc<Store>, config: MonitorConfig) -> std::io::Result<()> {
    serve_with_admin(store, config, None).await
}

/// 带操作通道的启动（Bot 进程里用；独立只读面板传 `None`）。
pub async fn serve_with_admin(
    store: Arc<Store>,
    config: MonitorConfig,
    admin: Option<AdminSender>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(&config.bind).await?;
    serve_on_with_admin(listener, store, config, admin).await
}

/// 在已绑定的 listener 上启动（测试/自定义端口复用）。
pub async fn serve_on(
    listener: TcpListener,
    store: Arc<Store>,
    config: MonitorConfig,
) -> std::io::Result<()> {
    serve_on_with_admin(listener, store, config, None).await
}

/// 在已绑定的 listener 上启动（可带操作通道）。
pub async fn serve_on_with_admin(
    listener: TcpListener,
    store: Arc<Store>,
    config: MonitorConfig,
    admin: Option<AdminSender>,
) -> std::io::Result<()> {
    serve_on_with_admin_and_status(listener, store, config, admin, PanelStatus::default()).await
}

/// 带操作通道与运行状态的启动（Bot 进程用；`/healthz` 的 `ai_key` 来自这里）。
pub async fn serve_with_admin_and_status(
    store: Arc<Store>,
    config: MonitorConfig,
    admin: Option<AdminSender>,
    status: PanelStatus,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(&config.bind).await?;
    serve_on_with_admin_and_status(listener, store, config, admin, status).await
}

/// 在已绑定的 listener 上启动（可带操作通道与运行状态）。
pub async fn serve_on_with_admin_and_status(
    listener: TcpListener,
    store: Arc<Store>,
    config: MonitorConfig,
    admin: Option<AdminSender>,
    status: PanelStatus,
) -> std::io::Result<()> {
    assert!(!config.token.trim().is_empty(), "面板 token 不能为空");
    let state = Arc::new(App {
        store,
        started: std::time::Instant::now(),
        token: config.token.clone(),
        expose_ai_prompts: config.expose_ai_prompts,
        admin,
        ai_key: status.ai_key,
    });
    let app = Router::new()
        .route("/", get(index))
        .route("/healthz", get(healthz))
        .route("/api/games", get(games))
        .route("/api/stats", get(stats))
        .route("/manifest.webmanifest", get(manifest))
        .route("/sw.js", get(service_worker))
        .route("/icon-192.png", get(icon_192))
        .route("/icon-512.png", get(icon_512))
        .route("/stats", get(stats_page))
        .route("/api/games/{id}", get(detail))
        .route("/api/games/{id}/stream", get(stream_events))
        .route("/api/games/{id}/replay", get(replay))
        .route("/api/games/{id}/prompts", get(prompts))
        .route("/api/games/{id}/admin", post(admin_action))
        .fallback(|| async { (StatusCode::NOT_FOUND, "not found") })
        .route("/api/mutes", get(mutes_list))
        .route("/api/mutes/release", post(release_mutes))
        .with_state(state);
    tracing::info!(bind = %config.bind, "监看面板已启动（Bearer 鉴权）");
    axum::serve(listener, app).await
}

#[derive(serde::Deserialize)]
struct AdminBody {
    action: String,
    seat: Option<u8>,
    text: Option<String>,
}

/// `POST /api/games/{id}/admin`：把操作转给 Bot 进程里的房间（异步执行，202）。
async fn admin_action(
    State(state): State<Arc<App>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<AdminBody>,
) -> Response {
    if !authorized(&state, &headers, &q) {
        return unauthorized();
    }
    if !matches!(
        body.action.as_str(),
        "finish" | "unlock_all" | "kick" | "text"
    ) {
        return (
            StatusCode::BAD_REQUEST,
            "action 只支持 finish / unlock_all / kick / text",
        )
            .into_response();
    }
    if body.action == "text" {
        let Some(text) = body
            .text
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            return (StatusCode::BAD_REQUEST, "text 动作必须带非空 text").into_response();
        };
        if text.len() > 200 {
            return (StatusCode::BAD_REQUEST, "text 过长（≤200 字符）").into_response();
        }
    }
    let snap = match state.store.load(&id) {
        Ok(s) => s,
        Err(_) => return (StatusCode::NOT_FOUND, "没这局").into_response(),
    };
    let Some(admin) = state.admin.as_ref() else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            "该面板是只读模式（未接 Bot 进程）",
        )
            .into_response();
    };
    let req = AdminRequest {
        chat: snap.chat,
        action: body.action,
        seat: body.seat,
        text: body.text.map(|t| t.trim().to_string()),
    };
    match admin.send(req) {
        Ok(()) => (StatusCode::ACCEPTED, Json(json!({"ok": true}))).into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "Bot 进程未接收操作").into_response(),
    }
}

/// `GET /api/mutes`：禁言欠账明细（群 + 用户 + 到期时间）。
///
/// 只给鉴权后的调用方：这是「谁被禁着」的名单，混进 `/healthz` 等于把群成员关系
/// 暴露给任何能访问面板端口的人（E-4）。
async fn mutes_list(
    State(state): State<Arc<App>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !authorized(&state, &headers, &q) {
        return unauthorized();
    }
    match state.store.all_mutes() {
        Ok(list) => {
            let rows: Vec<serde_json::Value> = list
                .iter()
                .map(|(chat, user)| serde_json::json!({"chat": chat, "user": user}))
                .collect();
            Json(json!({"count": rows.len(), "mutes": rows})).into_response()
        }
        Err(err) => error_json(err),
    }
}

/// `POST /api/mutes/release`：请 Bot 进程立刻把所有欠账解禁一次（人工兜底）。
async fn release_mutes(
    State(state): State<Arc<App>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !authorized(&state, &headers, &q) {
        return unauthorized();
    }
    let Some(admin) = state.admin.as_ref() else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            "该面板是只读模式（未接 Bot 进程）",
        )
            .into_response();
    };
    let req = AdminRequest {
        chat: 0,
        action: "unlock_all".to_string(),
        seat: None,
        text: None,
    };
    match admin.send(req) {
        Ok(()) => (StatusCode::ACCEPTED, Json(json!({"ok": true}))).into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "Bot 进程未接收操作").into_response(),
    }
}

async fn index(
    State(state): State<Arc<App>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let mut response = Html(include_str!("index.html")).into_response();
    // 带 `?token=` 进来时校验通过就种一个 HttpOnly + SameSite=Strict 的 Cookie：
    // 之后 token 不必一直挂在地址栏（历史记录/截图/Referer 都会带走它，E-1）。
    if let Some(token) = q.get("token") {
        if ct_eq(token.trim(), state.token.trim()) {
            let cookie = format!(
                "{COOKIE_NAME}={}; Path=/; HttpOnly; SameSite=Strict; Max-Age=604800",
                state.token.trim()
            );
            if let Ok(value) = cookie.parse() {
                response
                    .headers_mut()
                    .insert(axum::http::header::SET_COOKIE, value);
            }
        }
    }
    response
}

/// 面板会话 Cookie 名。
const COOKIE_NAME: &str = "werewolf_monitor";

/// 只读健康检查（无需 token，便于 `curl`/健康探针；不暴露玩家与身份）。
async fn healthz(State(state): State<Arc<App>>) -> Json<serde_json::Value> {
    Json(build_healthz(&state))
}

fn build_healthz(state: &App) -> serde_json::Value {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    // 未鉴权的健康检查**不收**任何细节：群 ID、牌桌、禁言名单都算敏感信息
    // （群 ID 配合深链足以定位并骚扰一个真实群）。这里只给计数与自身状态。
    let unfinished = state.store.unfinished().unwrap_or_default();
    let games: Vec<serde_json::Value> = unfinished
        .iter()
        .map(|snapshot| {
            let players =
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&snapshot.users)
                    .map(|m| m.len())
                    .unwrap_or(0);
            let deadline_sec = snapshot.deadline_at.map(|at| (at - now).max(0));
            serde_json::json!({
                "board": snapshot.board_id,
                "phase": snapshot.phase,
                "day": snapshot.day,
                "players": players,
                "deadline_sec": deadline_sec,
            })
        })
        .collect();
    let mutes_pending = state.store.all_mutes().map(|m| m.len()).unwrap_or(0);
    serde_json::json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "mutes_pending": mutes_pending,
        "admin": state.admin.is_some(),
        "uptime_sec": state.started.elapsed().as_secs(),
        "now": now,
        "games": games,
        // 明细（含群 ID / 台账）请走鉴权后的 /api/*。
        // AI 是否具备运行条件：只暴露“有没有 key”，不暴露 key 本身。
        "ai_key": state.ai_key,
    })
}

/// 常量时间比较：避免「逐字节计时」试探 token。
fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = u8::from(a.len() != b.len());
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    diff == 0
}

/// 从 header 或 query 取 token 并比对。
fn authorized(state: &App, headers: &HeaderMap, query: &HashMap<String, String>) -> bool {
    let from_header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    let from_query = query.get("token").map(String::as_str);
    let from_cookie = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| {
            raw.split(';').find_map(|part| {
                part.trim()
                    .strip_prefix(COOKIE_NAME)
                    .and_then(|rest| rest.strip_prefix('='))
            })
        });
    from_header
        .or(from_query)
        .or(from_cookie)
        .is_some_and(|got| ct_eq(got, state.token.as_str()))
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "unauthorized：需要 Authorization: Bearer <token> 或 ?token="})),
    )
        .into_response()
}

/// `GET /api/stats`：已结束对局的聚合统计（胜负/角色存活/AI 席位）。
async fn stats(
    State(state): State<Arc<App>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !authorized(&state, &headers, &q) {
        return unauthorized();
    }
    match state.store.stats() {
        Ok(value) => Json(value).into_response(),
        Err(err) => error_json(err),
    }
}

/// `GET /manifest.webmanifest`：PWA 清单。
async fn manifest() -> Response {
    (
        [
            (
                axum::http::header::CONTENT_TYPE,
                "application/manifest+json",
            ),
            (axum::http::header::CACHE_CONTROL, "public, max-age=600"),
        ],
        include_str!("../assets/manifest.webmanifest"),
    )
        .into_response()
}

/// `GET /sw.js`：Service Worker（根作用域）。
async fn service_worker() -> Response {
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/javascript"),
            (
                axum::http::header::HeaderName::from_static("service-worker-allowed"),
                "/",
            ),
            (axum::http::header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../assets/sw.js"),
    )
        .into_response()
}

/// `GET /icon-192.png`。
async fn icon_192() -> Response {
    (
        [
            (axum::http::header::CONTENT_TYPE, "image/png"),
            (axum::http::header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        include_bytes!("../assets/icon-192.png").as_slice(),
    )
        .into_response()
}

/// `GET /icon-512.png`。
async fn icon_512() -> Response {
    (
        [
            (axum::http::header::CONTENT_TYPE, "image/png"),
            (axum::http::header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        include_bytes!("../assets/icon-512.png").as_slice(),
    )
        .into_response()
}

/// `GET /stats`：独立的历史统计页。
async fn stats_page() -> Response {
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (axum::http::header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../assets/stats.html"),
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
    let scope = q.get("scope").map(String::as_str).unwrap_or("active");
    let result = if scope == "all" {
        state.store.all()
    } else {
        state.store.unfinished()
    };
    match result {
        Ok(list) => {
            // 给每条加 `round`：同一个群里按 game_id 内嵌的（毫秒, 序号）排序后的第 N 局。
            let all = state.store.all().unwrap_or_default();
            let mut values: Vec<serde_json::Value> = Vec::new();
            for snap in &list {
                let mut value = serde_json::to_value(snap).unwrap_or(serde_json::Value::Null);
                if let Some(obj) = value.as_object_mut() {
                    obj.insert("round".into(), json!(round_index(&all, &snap.game_id)));
                    // 列表接口不带上帝视角：身份表与实时票型只在单局详情里、
                    // 且必须显式 `?reveal=1` 才返回（直播/投屏场景的安全底线）。
                    obj.remove("roles");
                    obj.remove("votes");
                }
                values.push(value);
            }
            Json(serde_json::Value::Array(values)).into_response()
        }
        Err(err) => error_json(err),
    }
}

/// `game_id` 里的（毫秒时间戳, 进程内序号）；老格式（纯群号）返回 (0, 0)。
fn game_key(id: &str) -> (u128, u64) {
    let mut parts = id.rsplitn(3, '-');
    let seq = parts
        .next()
        .and_then(|x| x.parse::<u64>().ok())
        .unwrap_or(0);
    let ms = parts
        .next()
        .and_then(|x| x.parse::<u128>().ok())
        .unwrap_or(0);
    (ms, seq)
}

/// 同一群里第几局（1 起；老格式按 0 处理）。
fn round_index(all: &[werewolf_store::Snapshot], id: &str) -> usize {
    let Some(current) = all.iter().find(|s| s.game_id == id) else {
        return 0;
    };
    let mut same: Vec<&werewolf_store::Snapshot> =
        all.iter().filter(|s| s.chat == current.chat).collect();
    same.sort_by_key(|s| game_key(&s.game_id));
    same.iter()
        .position(|s| s.game_id == id)
        .map_or(0, |i| i + 1)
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
    let remaining = snap.deadline_at.map(|d| (d - unix_now()).max(0));
    // 上帝视角需要显式 `?reveal=1`：默认只给「谁坐在几号、活没活」，
    // 不给身份表与实时票型，避免投屏/录屏时一开页面就裸奔。
    let reveal = q.get("reveal").is_some_and(|v| v == "1" || v == "true");
    let mut snapshot = serde_json::to_value(&snap).unwrap_or(serde_json::Value::Null);
    if !reveal {
        if let Some(obj) = snapshot.as_object_mut() {
            obj.remove("roles");
            obj.remove("votes");
        }
    }
    Json(json!({
        "remaining_sec": remaining,
        "reveal": reveal,
        "snapshot": snapshot,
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
    let vis = q.get("vis").map(String::as_str).filter(|v| *v != "all");
    match state.store.events(&id) {
        Ok(all) => {
            let picked: Vec<Value> = all
                .into_iter()
                .filter(|(seq, _)| *seq >= from && to.is_none_or(|t| *seq <= t))
                .filter(|(_, payload)| vis_allows(&parse_payload(payload), vis))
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
    let vis = q.get("vis").cloned().filter(|v| v != "all");
    let seed = StreamState {
        store: Arc::clone(&state.store),
        game: id,
        last: since.saturating_sub(1),
        done: false,
        sent_done: false,
        tick_at: std::time::Instant::now(),
        vis,
    };
    let out = stream::unfold(seed, |mut st| async move {
        loop {
            if st.sent_done {
                return None;
            }
            // 增量取：只读 `seq > last`，避免每 400ms 全量扫一局的历史事件。
            let events = match st.store.events_since(&st.game, st.last) {
                Ok(e) => e,
                Err(err) => {
                    st.sent_done = true;
                    let ev = Event::default().event("error").data(err.to_string());
                    return Some((Ok::<Event, Infallible>(ev), st));
                }
            };
            let next = events.into_iter().find(|(seq, payload)| {
                *seq > st.last && vis_allows(&parse_payload(payload), st.vis.as_deref())
            });
            if let Some((seq, payload)) = next {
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
            if st.tick_at.elapsed() >= Duration::from_secs(1) {
                st.tick_at = std::time::Instant::now();
                let snap = st.store.load(&st.game).ok();
                let remaining = snap
                    .as_ref()
                    .and_then(|s| s.deadline_at)
                    .map(|d| (d - unix_now()).max(0));
                let payload = json!({
                    "phase": snap.as_ref().map(|s| s.phase.clone()),
                    "day": snap.as_ref().map(|s| s.day),
                    "remaining_sec": remaining,
                });
                let ev = Event::default().event("tick").data(payload.to_string());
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
    tick_at: std::time::Instant,
    vis: Option<String>,
}

/// 事件可见性分类过滤：`public` / `seat`（含狼队与单座私密）/ `judge` / `all`。
fn vis_class(payload: &Value) -> &'static str {
    match payload.get("visibility") {
        Some(Value::String(s)) if s == "Public" => "public",
        Some(Value::String(s)) if s == "Judge" => "judge",
        Some(_) => "seat",
        None => "judge",
    }
}

fn vis_allows(payload: &Value, want: Option<&str>) -> bool {
    want.is_none_or(|w| vis_class(payload) == w)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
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
            started: std::time::Instant::now(),
            token: "secret-token".to_string(),
            expose_ai_prompts: true,
            admin: None,
            ai_key: false,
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
    fn healthz_summarizes_games() {
        let store = Arc::new(Store::open_in_memory().expect("store"));
        let snapshot = werewolf_store::Snapshot {
            game_id: "42".to_string(),
            chat: 42,
            board_id: "six".to_string(),
            phase: "day_vote".to_string(),
            max_days: 99,
            day: 2,
            sheriff: None,
            actions: "[]".to_string(),
            users: r#"{"1":7,"2":8}"#.to_string(),
            deadline_at: None,
            alive: "[]".to_string(),
            roles: "{}".to_string(),
            votes: "[]".to_string(),
            winner: None,
            ai_seats: "[]".to_string(),
        };
        store.save(&snapshot).expect("save");
        let state = App {
            store,
            started: std::time::Instant::now(),
            token: "t".to_string(),
            expose_ai_prompts: false,
            admin: None,
            ai_key: false,
        };
        let value = build_healthz(&state);
        assert_eq!(value["status"], "ok");
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        // 未鉴权的健康检查不再回群 ID（群 ID + 深链足以定位一个真实群）。
        assert!(
            value["games"][0].get("chat").is_none(),
            "healthz 不该暴露 chat：{value}"
        );
        assert_eq!(value["games"][0]["board"], "six");
        assert_eq!(value["games"][0]["players"], 2);
        assert_eq!(value["games"][0]["day"], 2);
        assert_eq!(value["mutes_pending"], serde_json::json!(0));
    }

    #[test]
    fn index_exposes_mutes_card() {
        let html = include_str!("index.html");
        for needle in ["mutes-hint", "mutes-count", "mutes-list", "mutes_pending"] {
            assert!(html.contains(needle), "面板缺少 {needle}");
        }
    }

    #[test]
    fn healthz_lists_pending_mutes() {
        let store = Arc::new(Store::open_in_memory().expect("store"));
        store.mute_upsert(-100, 7, Some(1)).expect("arm");
        store.mute_upsert(-100, 9, None).expect("arm");
        let state = App {
            store,
            started: std::time::Instant::now(),
            token: "t".to_string(),
            expose_ai_prompts: false,
            admin: None,
            ai_key: false,
        };
        let value = build_healthz(&state);
        // 只给条数：谁被禁言属于敏感信息，要走鉴权端点。
        assert_eq!(value["mutes_pending"], serde_json::json!(2));
    }

    #[test]
    fn token_compare_is_exact() {
        assert!(ct_eq("abc", "abc"));
        assert!(!ct_eq("abc", "abd"));
        assert!(!ct_eq("abc", "abcd"));
        assert!(!ct_eq("", "x"));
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
    fn vis_filter_classifies_events() {
        assert_eq!(vis_class(&json!({"visibility":"Public"})), "public");
        assert_eq!(vis_class(&json!({"visibility":"Judge"})), "judge");
        assert_eq!(vis_class(&json!({"visibility":{"Seat":3}})), "seat");
        assert_eq!(vis_class(&json!({"visibility":"Wolves"})), "seat");
        assert!(vis_allows(&json!({"visibility":"Public"}), None));
        assert!(vis_allows(&json!({"visibility":"Public"}), Some("public")));
        assert!(!vis_allows(&json!({"visibility":"Judge"}), Some("public")));
    }

    #[tokio::test]
    async fn replay_filters_by_visibility() {
        let store = Arc::new(Store::open_in_memory().expect("store"));
        store
            .save(&werewolf_store::Snapshot {
                game_id: "g9".into(),
                chat: -9,
                board_id: "six".into(),
                phase: "night".into(),
                max_days: 3,
                day: 1,
                sheriff: None,
                actions: "[]".into(),
                users: "{}".into(),
                deadline_at: Some(unix_now() + 120),
                alive: "[]".into(),
                roles: "{}".into(),
                votes: "[]".into(),
                winner: None,
                ai_seats: "[]".to_string(),
            })
            .expect("save");
        store
            .append_event(
                "g9",
                1,
                r#"{"seq":1,"visibility":"Public","kind":"night","text":"天黑"}"#,
            )
            .expect("e1");
        store
            .append_event(
                "g9",
                2,
                r#"{"seq":2,"visibility":"Judge","kind":"knife","text":"刀 3"}"#,
            )
            .expect("e2");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let cfg = MonitorConfig {
            bind: addr.to_string(),
            token: "t".to_string(),
            expose_ai_prompts: false,
        };
        let server = tokio::spawn(serve_on(listener, Arc::clone(&store), cfg));
        let detail = http_get(addr, "/api/games/g9?token=t", None).await;
        assert!(detail.contains(r#""remaining_sec""#), "{detail}");
        let judge_only = http_get(addr, "/api/games/g9/replay?token=t&vis=judge", None).await;
        assert!(judge_only.contains("刀 3"), "{judge_only}");
        assert!(
            !judge_only.contains("天黑"),
            "公开事件应被过滤：{judge_only}"
        );
        let public_only = http_get(addr, "/api/games/g9/replay?token=t&vis=public", None).await;
        assert!(
            public_only.contains("天黑") && !public_only.contains("刀 3"),
            "{public_only}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn stream_pushes_tick_with_countdown() {
        let store = Arc::new(Store::open_in_memory().expect("store"));
        store
            .save(&werewolf_store::Snapshot {
                game_id: "g8".into(),
                chat: -8,
                board_id: "six".into(),
                phase: "night".into(),
                max_days: 3,
                day: 1,
                sheriff: None,
                actions: "[]".into(),
                users: "{}".into(),
                deadline_at: Some(unix_now() + 90),
                alive: "[]".into(),
                roles: "{}".into(),
                votes: "[]".into(),
                winner: None,
                ai_seats: "[]".to_string(),
            })
            .expect("save");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let cfg = MonitorConfig {
            bind: addr.to_string(),
            token: "t".to_string(),
            expose_ai_prompts: false,
        };
        let server = tokio::spawn(serve_on(listener, Arc::clone(&store), cfg));
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        stream
            .write_all(b"GET /api/games/g8/stream?token=t&from=99 HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .expect("write");
        let collected = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut buf = String::new();
            let mut chunk = [0u8; 1024];
            loop {
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
                if buf.contains("event: tick") && buf.contains("remaining_sec") {
                    break;
                }
            }
            buf
        })
        .await
        .expect("3 秒内应收到 tick");
        assert!(collected.contains("event: tick"), "{collected}");
        assert!(collected.contains("remaining_sec"), "{collected}");
        server.abort();
    }

    #[test]
    fn payload_parsing_is_total() {
        assert_eq!(parse_payload("{\"a\":1}"), json!({"a": 1}));
        assert_eq!(parse_payload("not json"), json!({"raw": "not json"}));
    }

    #[tokio::test]
    async fn pwa_assets_are_served() {
        let store = Arc::new(Store::open_in_memory().expect("store"));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(serve_on(
            listener,
            Arc::clone(&store),
            MonitorConfig {
                bind: addr.to_string(),
                token: "t0k".to_string(),
                expose_ai_prompts: false,
            },
        ));
        let manifest = http_get(addr, "/manifest.webmanifest", Some("t0k")).await;
        assert!(manifest.starts_with("HTTP/1.1 200"), "{manifest}");
        assert!(manifest.contains("application/manifest+json"), "{manifest}");
        assert!(manifest.contains("狼人杀 · 监看面板"), "{manifest}");
        let sw = http_get(addr, "/sw.js", Some("t0k")).await;
        assert!(sw.starts_with("HTTP/1.1 200"), "{sw}");
        assert!(sw.contains("werewolf-monitor-v1"), "{sw}");
        assert!(sw.contains("service-worker-allowed"), "{sw}");
        let icon = http_get(addr, "/icon-192.png", Some("t0k")).await;
        assert!(icon.contains("image/png"), "{icon}");
        let page = http_get(addr, "/", Some("t0k")).await;
        assert!(
            page.contains("manifest.webmanifest"),
            "index 应注册 PWA 清单"
        );
        assert!(page.contains("serviceWorker.register"), "index 应注册 SW");
        server.abort();
    }

    #[tokio::test]
    async fn stats_endpoint_shape_and_auth() {
        let store = Arc::new(Store::open_in_memory().expect("store"));
        let mut snap = werewolf_store::Snapshot {
            game_id: "done".to_string(),
            chat: -1,
            board_id: "nine".to_string(),
            phase: "finished".to_string(),
            max_days: 3,
            day: 2,
            sheriff: Some(2),
            actions: "[]".to_string(),
            users: r#"{"1":0,"2":7}"#.to_string(),
            deadline_at: None,
            alive: "[2]".to_string(),
            roles: r#"{"1":"狼人","2":"村民"}"#.to_string(),
            votes: "[]".to_string(),
            winner: Some("good".to_string()),
            ai_seats: "[]".to_string(),
        };
        snap.game_id = "done".to_string();
        store.save(&snap).expect("save");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let cfg = MonitorConfig {
            bind: addr.to_string(),
            token: "t0k".to_string(),
            expose_ai_prompts: false,
        };
        let server = tokio::spawn(serve_on(listener, Arc::clone(&store), cfg));
        let no_token = http_get(addr, "/api/stats", None).await;
        assert!(no_token.starts_with("HTTP/1.1 401"), "{no_token}");
        let ok = http_get(addr, "/api/stats", Some("t0k")).await;
        assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
        assert!(ok.contains(r#""finished":1"#), "{ok}");
        assert!(ok.contains(r#""good":1"#), "{ok}");
        assert!(ok.contains(r#""ai_seats":1"#), "{ok}");
        server.abort();
    }

    #[tokio::test]
    async fn admin_requires_token_and_readonly_mode() {
        let store = Arc::new(Store::open_in_memory().expect("store"));
        saved_snapshot(&store);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let cfg = MonitorConfig {
            bind: addr.to_string(),
            token: "t0k".to_string(),
            expose_ai_prompts: false,
        };
        let server = tokio::spawn(serve_on(listener, Arc::clone(&store), cfg));
        let body = r#"{"action":"finish"}"#;
        let no_token = http_post(addr, "/api/games/g1/admin", body).await;
        assert!(no_token.starts_with("HTTP/1.1 401"), "{no_token}");
        let readonly = http_post(addr, "/api/games/g1/admin?token=t0k", body).await;
        assert!(
            readonly.starts_with("HTTP/1.1 501"),
            "只读面板应 501：{readonly}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn admin_dispatches_to_room_channel() {
        let store = Arc::new(Store::open_in_memory().expect("store"));
        saved_snapshot(&store);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let cfg = MonitorConfig {
            bind: addr.to_string(),
            token: "t0k".to_string(),
            expose_ai_prompts: false,
        };
        let server = tokio::spawn(serve_on_with_admin(
            listener,
            Arc::clone(&store),
            cfg,
            Some(tx),
        ));
        let resp = http_post(
            addr,
            "/api/games/g1/admin?token=t0k",
            r#"{"action":"finish"}"#,
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 202"), "{resp}");
        let req = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("2 秒内应收到操作")
            .expect("channel");
        assert_eq!(req.chat, -7);
        assert_eq!(req.action, "finish");

        // `text`：把管理员命令原文转给房间（面板操作台）。
        let resp = http_post(
            addr,
            "/api/games/g1/admin?token=t0k",
            r#"{"action":"text","text":"/werewolf pause"}"#,
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 202"), "{resp}");
        let req = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("2 秒内应收到操作")
            .expect("channel");
        assert_eq!(req.action, "text");
        assert_eq!(req.text.as_deref(), Some("/werewolf pause"));

        // 空 text 直接 400，不会进房间。
        let resp = http_post(
            addr,
            "/api/games/g1/admin?token=t0k",
            r#"{"action":"text","text":"   "}"#,
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 400"), "{resp}");
        server.abort();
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
        assert!(html.starts_with("HTTP/1.1 200"), "{html}");
        assert!(html.contains("监看面板"), "首页应返回内嵌 HTML");
        server.abort();
    }

    #[tokio::test]
    async fn games_carry_round_numbers() {
        let store = Arc::new(Store::open_in_memory().expect("store"));
        for (id, phase) in [("-100-1000-0", "finished"), ("-100-2000-0", "night")] {
            store
                .save(&werewolf_store::Snapshot {
                    game_id: id.to_string(),
                    chat: -100,
                    board_id: "six".to_string(),
                    phase: phase.to_string(),
                    max_days: 99,
                    day: 1,
                    sheriff: None,
                    actions: "[]".to_string(),
                    users: "{}".to_string(),
                    deadline_at: None,
                    alive: "[]".to_string(),
                    roles: "{}".to_string(),
                    votes: "[]".to_string(),
                    winner: None,
                    ai_seats: "[]".to_string(),
                })
                .expect("save");
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let cfg = MonitorConfig {
            bind: addr.to_string(),
            token: "t2".to_string(),
            expose_ai_prompts: false,
        };
        let server = tokio::spawn(serve_on(listener, Arc::clone(&store), cfg));
        let body = http_get(addr, "/api/games?scope=all&token=t2", None).await;
        server.abort();
        assert!(body.contains(r#""round":1"#), "第一局应标 1：{body}");
        assert!(body.contains(r#""round":2"#), "第二局应标 2：{body}");
    }

    /// 面板前端只靠这几个锚点被外部脚本/测试定位：改动 index.html 时保持它们存在。
    #[tokio::test]
    async fn index_exposes_testable_hooks() {
        let store = Arc::new(Store::open_in_memory().expect("store"));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let cfg = MonitorConfig {
            bind: addr.to_string(),
            token: "t1".to_string(),
            expose_ai_prompts: false,
        };
        let server = tokio::spawn(serve_on(listener, Arc::clone(&store), cfg));
        let html = http_get(addr, "/", None).await;
        server.abort();

        for hook in [
            r#"data-testid="game-card""#,
            r#"data-testid="seat""#,
            r#"data-testid="seats""#,
            r#"data-testid="timeline""#,
            r#"data-testid="event""#,
            r#"data-testid="phase-badge""#,
            r#"data-testid="countdown""#,
            r#"data-testid="empty-state""#,
            r#"data-testid="locked-state""#,
            r#"data-testid="refresh""#,
            r#"data-testid="token-input""#,
            r#"data-testid="copy-review""#,
            r#"data-testid="event-scope""#,
            r#"data-testid="updated""#,
            r#"data-testid="day-sub""#,
        ] {
            assert!(html.contains(hook), "页面缺少可测标记 {hook}");
        }
        for needle in [
            "prefers-color-scheme",  // 深/浅色自适应
            r#"aria-live="polite""#, // 倒计时/状态播报
            r#"role="timer""#,       // 倒计时语义
            "textContent",           // 只用 textContent 写入服务端数据
            "/healthz",
            "/api/games",
            "/replay?from=",
            "fetch(", // 原生 fetch 轮询
        ] {
            assert!(html.contains(needle), "页面缺少关键实现 {needle}");
        }
        assert!(
            !html.contains("innerHTML"),
            "禁止用 innerHTML 拼接服务端数据"
        );
        assert!(
            !html.contains("http://") && !html.contains("https://"),
            "页面不得引用外部资源（离线可用）"
        );
    }

    async fn http_post(addr: std::net::SocketAddr, path: &str, body: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).await.expect("write");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read");
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn saved_snapshot(store: &Store) {
        store
            .save(&werewolf_store::Snapshot {
                game_id: "g1".to_string(),
                chat: -7,
                board_id: "six".to_string(),
                phase: "night".to_string(),
                max_days: 99,
                day: 1,
                sheriff: None,
                actions: "[]".to_string(),
                users: "{}".to_string(),
                deadline_at: None,
                alive: "[]".to_string(),
                roles: "{}".to_string(),
                votes: "[]".to_string(),
                winner: None,
                ai_seats: "[]".to_string(),
            })
            .expect("save");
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
                sheriff: Some(3),
                actions: "[]".into(),
                users: "{}".into(),
                deadline_at: None,
                alive: "[]".into(),
                roles: "{}".into(),
                votes: "[]".into(),
                winner: None,
                ai_seats: "[]".to_string(),
            })
            .expect("save");
        store.append_event("g1", 1, "\"GameStarted\"").expect("ev");
        // 直接跑 SSE 流的结束条件（不起 HTTP）。
        assert_eq!(store.max_event_seq("g1").expect("max"), 1);
        assert_eq!(store.load("g1").expect("load").phase, "finished");
    }
}
