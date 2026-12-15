//! 可运行入口：配置 → 房间线程 → teloxide 长轮询。
//!
//! 用法：
//!
//! ```text
//! cp docs/config.example.toml config.toml   # 填好 allowed_chats
//! export TG_BOT_TOKEN=...
//! cargo run -p werewolf-app -- config.toml
//! ```
//!
//! 架构约束（`docs/PLAN.md` M2）：
//!
//! - 每个群一个房间线程，持有同步的 `Table<TeloxidePort>`；
//! - 本 runtime 只做长轮询、`getChatMember` 判定管理员、以及把 update 投递给房间；
//! - 收到 Ctrl-C：投递 `RoomCmd::Close`，等房间线程把玩家权限还原后退出。

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use teloxide_core::Bot;
use teloxide_core::errors::{ApiError, RequestError};
use teloxide_core::payloads::{AnswerCallbackQuerySetters, GetUpdatesSetters};
use teloxide_core::prelude::Requester;
use teloxide_core::types::{
    CallbackQuery, ChatId as TgChatId, ChatMemberKind, ChatMemberUpdated, Update, UpdateKind,
    UserId as TgUserId,
};
use tracing::{error, info, warn};

use werewolf_app::{
    Config, RoomCmd, RoomHandle, Timings,
    config::BadgeOnDeath,
    room::{AiSetup, Persist, SheriffSetup},
    spawn_room,
};
use werewolf_store::Store;
use werewolf_tg::telegram::PollRegistry;
use werewolf_tg::{
    BotPort, GroupMessageKind, TeloxidePort, join_link, parse_start, parse_vote_callback,
};

/// 每个群的房间句柄。
type Rooms = Arc<Mutex<HashMap<i64, RoomHandle>>>;
/// 用户 → 最近所在的群（私聊消息按此路由，避免多个房间时错投到第一个）。
type Routes = Arc<Mutex<HashMap<i64, i64>>>;

fn remember_route(routes: &Routes, user: i64, chat: i64) {
    routes.lock().expect("routes").insert(user, chat);
}

fn route_of(routes: &Routes, user: i64) -> Option<i64> {
    routes.lock().expect("routes").get(&user).copied()
}

/// 配置 → 核心规则（R8 唯一映射点，防止某个字段只留在配置里没接线）。
fn configured_game_rules(config: &Config) -> werewolf_core::GameRules {
    werewolf_core::GameRules {
        night_rules: werewolf_core::NightRules {
            same_guard_and_save: match config.guard.same_guard_and_save {
                werewolf_app::config::SameGuardSave::Die => werewolf_core::SameGuardAndSave::Die,
                werewolf_app::config::SameGuardSave::Alive => {
                    werewolf_core::SameGuardAndSave::Alive
                }
            },
            guard_no_repeat: !config.guard.consecutive_same_target,
        },
        side_rules: werewolf_core::SideRules {
            self_save_first_night: config.witch.self_save_first_night,
            self_save_any: config.witch.self_save_any,
            both_potions_same_night: config.witch.both_potions_same_night,
            hunter_poison_shoot: config.hunter.can_shoot_when_poisoned,
            self_explode_enabled: config.wolf.self_explode_enabled,
        },
        pk_enabled: config.vote.pk_enabled,
        pk_tie: match config.vote.pk_tie_result {
            werewolf_app::config::PkResult::NoExile => werewolf_core::PkTie::NoExile,
            werewolf_app::config::PkResult::Random => werewolf_core::PkTie::Random,
        },
        last_words_enabled: config.last_words.enabled,
        first_night_words: config.last_words.first_night_death,
        sheriff_enabled: config.sheriff.enabled,
        sheriff_badge_mode: match config.sheriff.badge_on_death {
            BadgeOnDeath::Transfer => werewolf_core::BadgeMode::Transfer,
            BadgeOnDeath::Destroy => werewolf_core::BadgeMode::Destroy,
        },
        sheriff_badge_auto: config.sheriff.badge_auto,
        sheriff_weight: (f64::from(config.sheriff.vote_weight)
            * f64::from(werewolf_core::vote::VOTE_UNIT))
        .round() as u32,
        sheriff_order: config.sheriff.order,
        wolf_tie_break: match config.wolf.tie_break {
            werewolf_app::config::TieBreak::Earliest => werewolf_core::WolfTieBreak::Earliest,
            werewolf_app::config::TieBreak::Random => werewolf_core::WolfTieBreak::Random,
        },
        seer_no_repeat: true,
        idiot_reveal_enabled: config.idiot.reveal_enabled,
        allow_abstain: config.vote.allow_abstain,
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("WEREWOLF_LOG")
                .unwrap_or_else(|_| "info,werewolf=debug".into()),
        )
        .init();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<()> {
    // 参数：`[--config|-c] PATH` 与 `--check`（加载配置 + 建库后立刻退出，供 CI/容器健康检查用）。
    let mut path = "config.toml".to_string();
    let mut check = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--check" => check = true,
            "--config" | "-c" => {
                if let Some(next) = args.next() {
                    path = next;
                }
            }
            "--version" | "-V" => {
                println!("tg-ai-werewolf {}（MIT）", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--help" | "-h" => {
                println!(
                    "tg-ai-werewolf {}（MIT）\n\
\n\
用法: werewolf-app [选项] [配置文件]\n\
\n\
选项:\n  \
-c, --config PATH   配置文件（默认 config.toml）\n  \
--check             加载配置 + 建库 + 恢复体检后退出（退出码 0/1）\n  \
-V, --version       打印版本\n  \
-h, --help          本帮助",
                    env!("CARGO_PKG_VERSION")
                );
                std::process::exit(0);
            }
            other if other.starts_with('-') => {
                bail!("未知选项 {other}；用 --help 查看用法");
            }
            other => path = other.to_string(),
        }
    }
    let config = Config::load(Path::new(&path)).with_context(|| format!("加载 {path} 失败"))?;
    if check {
        let board = config.board().context("板子配置不合法")?;
        let timings = Timings::from_config(&config);
        let db_path = if config.storage.path.is_empty() {
            "werewolf.db".to_string()
        } else {
            config.storage.path.clone()
        };
        let store = open_store_with_hint(Path::new(&db_path))?;
        let _ = store.purge_finished(config.storage.retain_days);
        tracing::info!(
            board = %board.id,
            seats = board.seats(),
            night_sec = timings.night_sec,
            voting_sec = timings.voting_sec,
            speech_sec = timings.speech_sec,
            db = %db_path,
            "config check ok"
        );
        println!(
            "config check ok：板子 {}（{} 人），SQLite {}",
            board.id,
            board.seats(),
            db_path
        );
        // 恢复体检：把「重启后会发生什么」一句话打给运维。
        for chat in &config.telegram.allowed_chats {
            match store.load(&chat.to_string()) {
                Ok(snapshot) => {
                    let actions: Vec<serde_json::Value> =
                        serde_json::from_str(&snapshot.actions).unwrap_or_default();
                    let status = if snapshot.phase == "finished" {
                        "已结束 → 不恢复".to_string()
                    } else if snapshot.phase == "lobby"
                        && actions.is_empty()
                        && serde_json::from_str::<serde_json::Value>(&snapshot.users)
                            .map(|v| v.as_object().is_some_and(serde_json::Map::is_empty))
                            .unwrap_or(false)
                    {
                        "空报名残留 → 启动时忽略".to_string()
                    } else {
                        format!(
                            "将恢复：{} 第 {} 天（{} 个动作）",
                            snapshot.phase,
                            snapshot.day,
                            actions.len()
                        )
                    };
                    println!("恢复体检 chat={chat}：{status}");
                }
                Err(_) => println!("恢复体检 chat={chat}：无快照（新局）"),
            }
        }
        return Ok(());
    }
    if config.telegram.require_privacy_mode_off {
        warn!(
            "已开启启动自检：请确认 BotFather 的 privacy mode 已关闭，\
             否则 Bot 收不到群里的普通发言（只收命令）。"
        );
    }
    let token = Config::resolve_secret(&config.telegram.bot_token_env)?;
    // 自定义 UA：部分 Bot API 反代会拒绝 reqwest 默认 UA（403 Invalid user agent）。
    let client = teloxide_core::net::default_reqwest_settings()
        .user_agent(concat!("tg-ai-werewolf/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("构造 HTTP 客户端失败")?;
    let bot = Bot::with_client(token, client);
    let bot = if config.telegram.api_base.is_empty() {
        bot
    } else {
        let url: url::Url = config
            .telegram
            .api_base
            .parse()
            .with_context(|| format!("telegram.api_base 非法：{}", config.telegram.api_base))?;
        info!(api_base = %config.telegram.api_base, "使用自定义 Bot API 基址");
        bot.set_api_url(url)
    };
    let me = bot
        .get_me()
        .await
        .context("getMe 失败（token 无效或网络不通）")?;
    let username = me.username.clone().unwrap_or_default();
    info!(username = %username, "Bot 已上线");
    // 命令菜单：手机端输入 "/" 就能看到全部命令（Telegram 原生 UX）。
    let commands = vec![
        teloxide_core::types::BotCommand::new("werewolf", "主命令：/werewolf <子命令>"),
        teloxide_core::types::BotCommand::new("join", "入座（可带座位号）"),
        teloxide_core::types::BotCommand::new("leave", "离座"),
        teloxide_core::types::BotCommand::new("start", "开局"),
        teloxide_core::types::BotCommand::new("status", "查看阶段与座位"),
        teloxide_core::types::BotCommand::new("history", "私聊查看本群最近战绩"),
        teloxide_core::types::BotCommand::new("rules", "本局板子阵容与胜负条件"),
        teloxide_core::types::BotCommand::new("my", "私聊查看自己的身份"),
        teloxide_core::types::BotCommand::new("vote", "投票（不带座位=弃票）"),
        teloxide_core::types::BotCommand::new("end", "结束发言"),
        teloxide_core::types::BotCommand::new("kill", "狼人刀人"),
        teloxide_core::types::BotCommand::new("check", "预言家查验"),
        teloxide_core::types::BotCommand::new("save", "女巫解药"),
        teloxide_core::types::BotCommand::new("poison", "女巫毒药"),
        teloxide_core::types::BotCommand::new("guard", "守卫守护"),
        teloxide_core::types::BotCommand::new("shoot", "猎人开枪/放弃"),
        teloxide_core::types::BotCommand::new("explode", "狼人自爆"),
        teloxide_core::types::BotCommand::new("pass", "放弃本阶段"),
        teloxide_core::types::BotCommand::new("kick", "踢人（管理员）"),
        teloxide_core::types::BotCommand::new("unlockall", "解除全员禁言（管理员）"),
        teloxide_core::types::BotCommand::new("doctor", "权限自检（管理员）"),
        teloxide_core::types::BotCommand::new("extend", "延长当前阶段（管理员）"),
        teloxide_core::types::BotCommand::new("pause", "暂停计时（管理员）"),
        teloxide_core::types::BotCommand::new("resume", "恢复计时（管理员）"),
        teloxide_core::types::BotCommand::new("sheriff", "上警/退水"),
        teloxide_core::types::BotCommand::new("addai", "加 AI 玩家（管理员）"),
        teloxide_core::types::BotCommand::new("kickai", "移出 AI 玩家（管理员）"),
        teloxide_core::types::BotCommand::new("demo", "全 AI 演示局（管理员）"),
        teloxide_core::types::BotCommand::new("badge", "移交警徽/撕毁"),
        teloxide_core::types::BotCommand::new("help", "命令帮助"),
    ];
    if let Err(err) = bot.set_my_commands(commands).await {
        warn!(%err, "注册命令菜单失败（不影响对局）");
    }
    if config.telegram.require_privacy_mode_off && !me.can_read_all_group_messages {
        anyhow::bail!(
            "privacy mode 未关闭：Bot 只能收到命令，收不到普通发言。             去 @BotFather → Bot Settings → Group Privacy → Turn off，然后重启。             （确需命令模式可把 telegram.require_privacy_mode_off 设为 false）"
        );
    }
    // 逐个白名单群确认：Bot 在群里、且是管理员（否则禁言/删消息全部失败）。
    for chat in &config.telegram.allowed_chats {
        let id = teloxide_core::types::ChatId(*chat);
        match bot.get_chat(id).await {
            Ok(_) => {}
            Err(err) => warn!(chat, error = %err, "白名单群不可访问（Bot 未入群或被踢）"),
        }
        match bot.get_chat_member(id, me.id).await {
            Ok(member) => {
                let is_admin = matches!(
                    member.kind,
                    teloxide_core::types::ChatMemberKind::Administrator(_)
                        | teloxide_core::types::ChatMemberKind::Owner(_)
                );
                if is_admin {
                    info!(chat, "Bot 在本群是管理员");
                } else {
                    warn!(chat, "Bot 不是本群管理员：禁言/删消息/置顶都会失败");
                }
            }
            Err(err) => warn!(chat, error = %err, "getChatMember 失败"),
        }
    }

    let rt = tokio::runtime::Handle::current();
    let board = config.board()?;
    let timings = Timings::from_config(&config);
    let polls: PollRegistry = Arc::new(Mutex::new(HashMap::new()));
    let rooms: Rooms = Arc::new(Mutex::new(HashMap::new()));
    let db_path = if config.storage.path.is_empty() {
        "werewolf.db".to_string()
    } else {
        config.storage.path.clone()
    };
    let store = Arc::new(open_store_with_hint(std::path::Path::new(&db_path))?);
    match store.purge_finished(config.storage.retain_days) {
        Ok(0) => {}
        Ok(n) => info!(removed = n, "已清理过期对局快照"),
        Err(err) => warn!(%err, "清理过期快照失败"),
    }
    info!(path = %db_path, "快照库就绪");
    // AI 补位：需要 LLM key（`llm.api_key_env` 指定的环境变量）；没有 key 就只跑真人对局。
    let ai_key = std::env::var(&config.llm.api_key_env).unwrap_or_default();
    let ai_ready = config.ai.enabled && !ai_key.trim().is_empty();
    if config.ai.enabled && !ai_ready {
        warn!(
            env = %config.llm.api_key_env,
            "AI 已开启但没有读到 API key：AI 补位/对局暂时停用（只影响 AI 玩家）"
        );
    }
    info!(ai = ai_ready, fill = config.ai.fill_empty_seats, "AI 装配");
    // 监看面板：只读 SQLite；默认只监听 127.0.0.1。
    // 环境变量 > config.monitor.token > token 文件（读不到则生成并原子落盘）。
    // token 是面板唯一凭证（面板还能下发管理员命令），绝不能进日志（D-1）。
    let monitor_token = if config.monitor.enabled {
        match resolve_monitor_token(&config, Path::new(&path), Path::new(&db_path)) {
            Ok(token) => Some(token),
            Err(err) => {
                // 落盘失败时宁可不启动面板，也不要用每次重启都会变的临时凭证。
                error!(%err, "面板 token 解析/落盘失败，已跳过面板启动");
                None
            }
        }
    } else {
        None
    };
    if let Some(token) = monitor_token {
        let bind = if config.monitor.bind.is_empty() {
            "127.0.0.1:8787".to_string()
        } else {
            config.monitor.bind.clone()
        };
        // 日志会长期留存/被贴进 issue：URL 里只放打码后的 token（D-1）。
        // 完整入口在启动横幅里只打一次，且提示「不要贴出去」。
        let masked = if token.len() > 8 {
            format!("{}…{}", &token[..4], &token[token.len() - 4..])
        } else {
            "…".to_string()
        };
        let url = format!("http://{bind}/?token={masked}");
        let cfg = werewolf_monitor::MonitorConfig {
            bind: bind.clone(),
            token,
            expose_ai_prompts: config.monitor.expose_ai_prompts,
        };
        // 面板操作通道：面板只发意图，真正执行仍在房间线程里（复用管理员命令链路）。
        let (admin_tx, mut admin_rx) =
            tokio::sync::mpsc::unbounded_channel::<werewolf_monitor::AdminRequest>();
        if config.monitor.allow_admin {
            let rooms_ctl = Arc::clone(&rooms);
            let bot_m = bot.clone();
            let rt_m = rt.clone();
            let store_m = Arc::clone(&store);
            let allowed_m = config.telegram.allowed_chats.clone();
            // 台账也提前建好：面板「一键解锁」要重放它。
            let ledger_m: Arc<dyn werewolf_tg::MuteLedger> =
                Arc::new(werewolf_app::SqliteLedger::new(Arc::clone(&store)));
            tokio::spawn(async move {
                while let Some(req) = admin_rx.recv().await {
                    let text = match req.action.as_str() {
                        "finish" => "/werewolf end".to_string(),
                        "unlock_all" => "/werewolf unlock-all".to_string(),
                        "kick" => match req.seat {
                            Some(seat) if (1..=20).contains(&seat) => {
                                format!("/werewolf kick {seat}")
                            }
                            _ => continue,
                        },
                        "text" => match req.text.as_deref() {
                            Some(t) if t.starts_with('/') => t.to_string(),
                            _ => continue,
                        },
                        _ => continue,
                    };
                    // `chat = 0` 是面板「一键解锁全部」：把所有房间都放权 + 清台账。
                    if req.chat == 0 && req.action == "unlock_all" {
                        let chats: Vec<i64> =
                            rooms_ctl.lock().expect("rooms").keys().copied().collect();
                        for chat in chats {
                            if let Some(room) = rooms_ctl.lock().expect("rooms").get(&chat) {
                                room.admin("/werewolf unlock-all".to_string());
                            }
                        }
                        // 台账重放会调 Telegram（阻塞式），丢到独立线程里跑。
                        let (bot_x, rt_x, store_x, ledger_x) = (
                            bot_m.clone(),
                            rt_m.clone(),
                            Arc::clone(&store_m),
                            Arc::clone(&ledger_m),
                        );
                        let allowed_x = allowed_m.clone();
                        std::thread::Builder::new()
                            .name("mute-sweep-panel".into())
                            .spawn(move || {
                                sweep_stale_mutes(bot_x, rt_x, store_x, &ledger_x, &allowed_x);
                            })
                            .map_err(|err| warn!(%err, "面板一键解锁线程未能启动"))
                            .ok();
                        info!("面板一键解锁：已放权所有房间并重放台账");
                        continue;
                    }
                    let ok = match rooms_ctl.lock().expect("rooms").get(&req.chat) {
                        Some(room) => room.admin(text),
                        None => false,
                    };
                    info!(chat = req.chat, action = %req.action, ok, "面板操作已下发");
                }
            });
        }
        let store_m = Arc::clone(&store);
        let admin = config
            .monitor
            .allow_admin
            .then_some(admin_tx)
            .filter(|tx| !tx.is_closed());
        tokio::spawn(async move {
            // 旧进程刚退出时端口可能还没释放：重试几次再放弃（重启自愈）。
            let mut last_err = None;
            for attempt in 1..=5u32 {
                match werewolf_monitor::serve_with_admin_and_status(
                    Arc::clone(&store_m),
                    cfg.clone(),
                    admin.clone(),
                    werewolf_monitor::PanelStatus { ai_key: ai_ready },
                )
                .await
                {
                    Ok(()) => return,
                    Err(err) => {
                        last_err = Some(err);
                        tracing::warn!(bind = %bind, attempt, "监看面板绑定失败，1s 后重试");
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                }
            }
            if let Some(err) = last_err {
                warn!(%err, bind = %bind, "监看面板启动失败（端口始终被占用）");
            }
        });
        // 只打印打码入口；完整 token 在配置、环境变量或 token 文件里，不进日志。
        info!(%url, "监看面板就绪（token 已打码；完整 token 见 monitor.token / token_file / 环境变量）");
    }
    // 禁言台账：挂在端口上（每次禁言先记账），并按上次进程残留做一次全局兜底解禁。
    let ledger: Arc<dyn werewolf_tg::MuteLedger> =
        Arc::new(werewolf_app::SqliteLedger::new(Arc::clone(&store)));
    // 注意：这里仍在 tokio 运行时内，`TeloxidePort` 会 `block_on`，
    // 必须把兜底解禁丢到阻塞线程上跑（否则 "Cannot start a runtime from within a runtime"）。
    {
        let bot = bot.clone();
        let rt = rt.clone();
        let store = Arc::clone(&store);
        let ledger = Arc::clone(&ledger);
        let allowed = config.telegram.allowed_chats.clone();
        // 不 await：解禁是「欠债清理」，不该把启动（含轮询）卡在它后面。
        // 单独起线程跑——这里在 tokio 运行时内，而 `TeloxidePort` 内部 `block_on`。
        std::thread::Builder::new()
            .name("mute-sweep".into())
            .spawn(move || sweep_stale_mutes(bot, rt, store, &ledger, &allowed))
            .map_err(|err| warn!(%err, "启动兜底解禁线程未能启动"))
            .ok();
    }
    let mut threads = Vec::new();
    // 群 id 去重：重复项会开出两个房间线程抢同一个群（两份禁言、两份 Poll、两份台账），
    // 表现为「投票偶尔不生效」「有人被禁两次」。
    let mut seen_chats = std::collections::BTreeSet::new();
    let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
    // 所有房间共享一个并发闸门；配置里的 `llm.concurrency` 是全局上限。
    let provider_gate = Arc::new(werewolf_ai::ProviderGate::new(usize::from(
        config.llm.concurrency,
    )));
    for chat in &config.telegram.allowed_chats {
        if !seen_chats.insert(*chat) {
            warn!(chat, "telegram.allowed_chats 里有重复项，已跳过");
            continue;
        }
        let port = TeloxidePort::new(bot.clone(), rt.clone(), Arc::clone(&polls))
            .with_ledger(Arc::clone(&ledger));
        // 恢复以该局开局时的配置快照为准（存储层按 game_id 冻结），不再用当前
        // config.toml 覆盖：改配置后重启不应把进行中的局改成另一套规则。
        let restore = werewolf_app::room::restore_from_store(&store, *chat);
        if let Some(data) = &restore {
            // 重启后私聊路由要能找回已有玩家。
            for user in data.users.values() {
                remember_route(&routes, *user, *chat);
            }
        }
        if restore.is_some() {
            info!(chat, "发现未完成的局，从快照恢复");
        }
        let persist = Persist {
            store: Arc::clone(&store),
            restore,
        };
        let ai = ai_ready.then(|| {
            // LLM 走直连：`net.proxy_url` 只服务 Telegram。实测 a6api666.top 经本地代理
            // 请求会返回 401 `invalid_api_key`（直连 200），不能把两者混用。
            let provider = werewolf_ai::OpenAiProvider::new(
                &config.llm.base_url,
                &config.llm.model,
                ai_key.trim(),
                u64::from(config.llm.timeout_sec),
            );
            let runtime = werewolf_ai::LlmRuntimeConfig {
                temperature: config.llm.temperature,
                max_tokens: config.llm.max_tokens,
                retry: config.llm.retry,
                concurrency: u16::from(config.llm.concurrency),
                game_token_budget: config.llm.game_token_budget,
                persona_per_seat: config.llm.persona_per_seat,
            };
            let provider = werewolf_ai::ConfiguredProvider::new(
                Box::new(provider),
                runtime,
                Arc::clone(&provider_gate),
            );
            AiSetup {
                provider: Box::new(provider),
                fill: config.ai.fill_empty_seats,
                max_fill: config.ai.max_fill,
                host_narration: config.ai.host_narration,
                review: config.ai.review,
                demo: config.ai.demo_mode,
            }
        });
        let sheriff = SheriffSetup {
            enabled: config.sheriff.enabled,
            badge: match config.sheriff.badge_on_death {
                BadgeOnDeath::Transfer => werewolf_core::BadgeMode::Transfer,
                BadgeOnDeath::Destroy => werewolf_core::BadgeMode::Destroy,
            },
            order: config.sheriff.order,
            badge_auto: config.sheriff.badge_auto,
            weight: (f64::from(config.sheriff.vote_weight)
                * f64::from(werewolf_core::vote::VOTE_UNIT))
            .round() as u32,
        };
        let rules = configured_game_rules(&config);
        let (handle, join) = spawn_room(
            board.clone(),
            *chat,
            config.perm.admin_player_policy,
            timings,
            port,
            Some(persist),
            werewolf_app::room::RoomSetup {
                enforce_delete: config.speech.enforce_delete,
                allow_abstain: rules.allow_abstain,
                pk_enabled: rules.pk_enabled,
                night_rules: rules.night_rules,
                pk_tie: rules.pk_tie,
                max_messages: config.speech.max_messages_per_turn,
                vote_mode: match config.vote.mode {
                    werewolf_app::config::VoteMode::Auto => werewolf_tg::VoteMode::Auto,
                    werewolf_app::config::VoteMode::Poll => werewolf_tg::VoteMode::Poll,
                    werewolf_app::config::VoteMode::Buttons => werewolf_tg::VoteMode::Buttons,
                },
                side_rules: rules.side_rules,
                ai,
                sheriff: Some(sheriff),
                max_days: config.game.max_days,
                last_words_enabled: rules.last_words_enabled,
                first_night_words: rules.first_night_words,
                wolf_tie_break: rules.wolf_tie_break,
                seer_no_repeat: rules.seer_no_repeat,
                idiot_reveal_enabled: rules.idiot_reveal_enabled,
                unmute_scope: match config.perm.unmute_scope {
                    werewolf_app::config::UnmuteScope::TextOnly => {
                        werewolf_tg::UnmuteScope::TextOnly
                    }
                    werewolf_app::config::UnmuteScope::TextMedia => {
                        werewolf_tg::UnmuteScope::TextMedia
                    }
                },
                restore_mode: match config.perm.restore_mode {
                    werewolf_app::config::RestoreMode::ChatDefault => {
                        werewolf_tg::RestoreMode::ChatDefault
                    }
                    werewolf_app::config::RestoreMode::Snapshot => {
                        werewolf_tg::RestoreMode::Snapshot
                    }
                },
                language: config.bot.language.clone(),
            },
        );
        info!(chat, link = %join_link(&username, &chat.to_string()), "房间已就绪，入座链接");
        rooms.lock().expect("rooms").insert(*chat, handle);
        threads.push(join);
    }

    let ctx = Ctx {
        bot: bot.clone(),
        rooms: Arc::clone(&rooms),
        routes,
        allowed: config.telegram.allowed_chats.clone(),
        polls,
        game_id_of: username.clone(),
    };
    poll_loop(bot, ctx).await?;

    info!("正在关闭所有房间并还原玩家权限…");
    for handle in rooms.lock().expect("rooms").values() {
        handle.close();
    }
    for join in threads {
        let _ = join.join();
    }
    info!("已退出");
    Ok(())
}

/// 打开快照库；失败时给出“移走库/从备份恢复”的一步操作提示。
/// 解析面板 token：环境变量 > 配置明文 > token 文件（自动生成并原子落盘 0600）。
///
/// 返回错误表示「不能用安全且稳定的 token」，调用方应跳过面板启动。
fn resolve_monitor_token(config: &Config, config_path: &Path, db_path: &Path) -> Result<String> {
    let env_token = std::env::var("WEREWOLF_MONITOR_TOKEN").ok();
    resolve_monitor_token_with_env(config, config_path, db_path, env_token.as_deref())
}

fn resolve_monitor_token_with_env(
    config: &Config,
    config_path: &Path,
    db_path: &Path,
    env_token: Option<&str>,
) -> Result<String> {
    if let Some(env_token) = env_token {
        if !env_token.trim().is_empty() {
            return Ok(env_token.to_string());
        }
    }
    if !config.monitor.token.trim().is_empty() {
        return Ok(config.monitor.token.clone());
    }
    let path = monitor_token_path(config, config_path, db_path);
    let existing = match std::fs::read_to_string(&path) {
        Ok(existing) if !existing.trim().is_empty() => Some(existing),
        Ok(_) => None,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(err)
                .with_context(|| format!("读取面板 token 文件 {} 失败", path.display()));
        }
    };
    if let Some(existing) = existing {
        return Ok(existing.trim().to_string());
    }
    let token = werewolf_monitor::generate_token();
    write_secret_atomic(&path, &token)
        .with_context(|| format!("写入面板 token 文件 {} 失败", path.display()))?;
    info!(path = %path.display(), "面板 token 为空，已生成并写入文件（0600）");
    Ok(token)
}

/// token 文件定位：`monitor.token_file`（相对配置文件目录）或数据库同目录 `monitor.token`。
fn monitor_token_path(config: &Config, config_path: &Path, db_path: &Path) -> PathBuf {
    if !config.monitor.token_file.trim().is_empty() {
        let configured = Path::new(&config.monitor.token_file);
        if configured.is_absolute() {
            return configured.to_path_buf();
        }
        let base = config_path.parent().unwrap_or_else(|| Path::new("."));
        return base.join(configured);
    }
    let parent = db_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join("monitor.token")
}

/// 原子写 secret 文件：同目录临时文件 + fsync + rename，Unix 权限固定 0600。
fn write_secret_atomic(path: &Path, secret: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("创建目录 {} 失败", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("monitor.token");
    let tmp = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| -> Result<()> {
        let mut file = options
            .open(&tmp)
            .with_context(|| format!("创建临时文件 {} 失败", tmp.display()))?;
        file.write_all(secret.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, path)
            .with_context(|| format!("替换 token 文件 {} 失败", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn open_store_with_hint(path: &Path) -> Result<Store> {
    Store::open(path).with_context(|| {
        format!(
            "打开 SQLite 失败。若库损坏：停进程后把 {} 移走（或从 backups/ 恢复最近备份）再重试；\
             常见原因是磁盘满或未停进程就拷贝。",
            path.display()
        )
    })
}

struct Ctx {
    bot: Bot,
    rooms: Rooms,
    routes: Routes,
    allowed: Vec<i64>,
    polls: PollRegistry,
    game_id_of: String,
}

/// 处理成员状态变化：有人离开本群时，按「退群=弃权」通知房间。
///
/// 不做这件事的后果是：局中有人退群后，座位还挂着他、`users` 表还有他，
/// 夜里等他行动、白天等他发言、投票等他弃票 —— 最坏要跑到 `max_days` 才收场。
async fn handle_member_update(ctx: &Ctx, change: ChatMemberUpdated) {
    if !matches!(
        change.new_chat_member.kind,
        ChatMemberKind::Left | ChatMemberKind::Banned(_)
    ) {
        return;
    }
    let chat = change.chat.id.0;
    if !ctx.allowed.contains(&chat) {
        return;
    }
    let Ok(user) = i64::try_from(change.new_chat_member.user.id.0) else {
        return;
    };
    let room = ctx.rooms.lock().expect("rooms").get(&chat).cloned();
    if let Some(room) = room {
        let _ = room.send(RoomCmd::MemberLeft { user });
    }
}

/// 处理内联按钮投票：`callback_data = wv:<chat>:<seat>:<session>:<round>`。
/// 按钮回调只能确认「已投递」，资格/时效由房间与 Table 校验；真实结果走私聊回执。
/// 不能在这里提前宣称「已收到票」「已上警」「已退水」——发送成功不等于校验通过。
const CALLBACK_SUBMITTED: &str = "已提交，正在校验，结果会私聊通知你。";
const CALLBACK_NO_ROOM: &str = "本群没有进行中的对局。";

async fn handle_callback(ctx: &Ctx, query: CallbackQuery) {
    let answer = ctx.bot.answer_callback_query(query.id.clone());
    let data = query.data.as_deref().unwrap_or_default();
    if let Some(rest) = data.strip_prefix("ws:") {
        if let Some((chat, act)) = rest.rsplit_once(':') {
            let chat_ok = chat.parse::<i64>().ok().filter(|c| ctx.allowed.contains(c));
            let run = match act {
                "run" => Some(true),
                "out" => Some(false),
                _ => None,
            };
            if let (Some(chat), Some(run)) = (chat_ok, run) {
                let user = i64::try_from(query.from.id.0).unwrap_or_default();
                let sent = ctx
                    .rooms
                    .lock()
                    .expect("rooms")
                    .get(&chat)
                    .is_some_and(|room| room.send(RoomCmd::SheriffButton { user, run }));
                let _ = answer
                    .text(if sent {
                        CALLBACK_SUBMITTED
                    } else {
                        CALLBACK_NO_ROOM
                    })
                    .await;
                return;
            }
        }
    }
    let Some((chat, seat, session, round)) = parse_vote_callback(data) else {
        let _ = answer
            .text("按钮已过期或无效，请使用最新一轮投票按钮。")
            .await;
        return;
    };
    if !ctx.allowed.contains(&chat) {
        let _ = answer.text("这个群未在允许列表里。").await;
        return;
    }
    let user = i64::try_from(query.from.id.0).unwrap_or_default();
    let sent = ctx
        .rooms
        .lock()
        .expect("rooms")
        .get(&chat)
        .is_some_and(|room| {
            room.send(RoomCmd::CallbackVote {
                user,
                target: seat,
                session: Some(session),
                round,
            })
        });
    let text = if sent {
        CALLBACK_SUBMITTED.to_string()
    } else {
        CALLBACK_NO_ROOM.to_string()
    };
    let _ = answer.text(text).await;
}

/// 启动兜底：把上一轮进程遗留在台账里的「可能仍被禁言」的人逐个解禁。
///
/// 场景：进程被 `kill -9`/断电，上一轮刚下发禁言、还没来得及解。台账是 SQLite
/// 落盘的，重启后仍能看到这些人；这里对每个 `(chat, user)`：
///
/// 1. 读真实状态（`getChatMember`）：已是「能发言」→ 直接销账，不做多余调用；
/// 2. 确实被限制 → 解禁一次，成功才销账（失败保留，下次启动再试）。
///
/// 不在允许列表里的群也会被清——那是我们自己写的账，欠的债必须还。
fn sweep_stale_mutes(
    bot: Bot,
    rt: tokio::runtime::Handle,
    store: Arc<Store>,
    ledger: &Arc<dyn werewolf_tg::MuteLedger>,
    allowed_chats: &[i64],
) {
    // 读失败不等于账本为空：那是「可能有遗留禁言却不知道」，必须显式报错（J-5）。
    let pending = match store.all_mutes() {
        Ok(list) => list,
        Err(err) => {
            error!(%err, "读取禁言台账失败：无法兜底解禁，请检查数据库后重启");
            return;
        }
    };
    if pending.is_empty() {
        info!("禁言台账为空：上次进程没有遗留禁言");
        return;
    }
    let mut port = TeloxidePort::new(bot, rt, Arc::new(Mutex::new(HashMap::new())))
        .with_ledger(Arc::clone(ledger));
    let mut freed = 0usize;
    let mut kept = 0usize;
    for (chat, user) in &pending {
        if !allowed_chats.contains(chat) {
            // 该群已从配置移除：不碰它（Bot 多半也不在里面了），留着记录供人工核对。
            kept += 1;
            warn!(chat, user, "台账里的群不在允许列表，跳过（记录保留）");
            continue;
        }
        // 真实状态优先：读得到且已能发言 → 销账走人，不发多余请求（D-4）。
        if let Some(state) = port.member_voice(*chat, *user) {
            if state.can_speak {
                ledger.clear(*chat, *user);
                continue;
            }
        }
        // 读不到真实状态（网络/权限/被踢）时仍然解一次：那是我们欠的债。
        let restrict_ok = port.restrict_text(*chat, *user, true);
        // **只有复查确认能发言才销账**（三态）：restrict_text 成功但复查读不到、
        // restrict_text 失败、复查仍禁言，都算未知/未成功，台账必须保留。
        // 旧实现用 `is_some_and(|s| !s.can_speak)` 把“读不到”当成“已解禁”，
        // 导致用户仍被禁言却永久销账。
        let after = port.member_voice(*chat, *user).map(|state| state.can_speak);
        if unmute_confirmed(after) {
            ledger.clear(*chat, *user);
            freed += 1;
        } else {
            kept += 1;
            warn!(
                chat,
                user,
                restrict_ok,
                after_can_speak = ?after,
                "兜底解禁未确认成功，台账保留，下次启动重试"
            );
        }
    }
    info!(
        total = pending.len(),
        freed, kept, "启动兜底：已按台账解除遗留禁言"
    );
}

/// 三态解禁判定：只有复查明确返回「可发言」才允许销账。
fn unmute_confirmed(after_can_speak: Option<bool>) -> bool {
    after_can_speak == Some(true)
}

/// 失败后的下一次退避秒数（从 2 秒起翻倍，封顶 60 秒）。
fn next_backoff(current: u64) -> u64 {
    current.saturating_mul(2).min(60)
}

async fn poll_loop(bot: Bot, ctx: Ctx) -> Result<()> {
    let mut offset: i32 = 0;
    let mut backoff: u64 = 2;
    loop {
        let updates: Vec<Update> = tokio::select! {
            _ = shutdown_signal() => {
                return Ok(());
            }
            updates = bot.get_updates().offset(offset).timeout(10).limit(100) => {
                match updates {
                    Ok(list) => {
                        backoff = 2;
                        list
                    }
                    Err(err) => {
                        // 网络抖动/代理断线不该让 Bot 退出；指数退避后继续拉。
                        if matches!(
                            err,
                            RequestError::Api(ApiError::TerminatedByOtherGetUpdates)
                                | RequestError::Api(ApiError::CantGetUpdates)
                        ) {
                            error!(
                                %err,
                                "拉取更新被拒绝：多半是旧实例还在轮询或群组还挂着 webhook —— \
                                 先停掉旧进程，或 curl https://api.telegram.org/bot<TOKEN>/deleteWebhook；\
                                 {backoff}s 后重试"
                            );
                        } else {
                            warn!(%err, backoff, "getUpdates 失败，退避重试");
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
                        backoff = next_backoff(backoff);
                        continue;
                    }
                }
            }
        };
        for update in updates {
            offset = i32::try_from(update.id.0).unwrap_or(i32::MAX - 1) + 1;
            if let Err(err) = handle_update(&ctx, update).await {
                warn!(%err, "处理 update 失败");
            }
        }
    }
}

/// 等待终止信号：`SIGINT`（Ctrl-C）或 `SIGTERM`（systemd/docker stop）。
///
/// 两者都走同一条优雅退出路径：关房间 → 逐人解禁 → 落快照。
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("注册 SIGTERM 失败");
        let mut int = signal(SignalKind::interrupt()).expect("注册 SIGINT 失败");
        tokio::select! {
            _ = term.recv() => info!("收到 SIGTERM（systemd/docker stop）"),
            _ = int.recv() => info!("收到 SIGINT（Ctrl-C）"),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        info!("收到 Ctrl-C");
    }
}

async fn handle_update(ctx: &Ctx, update: Update) -> Result<()> {
    match update.kind {
        UpdateKind::Message(msg) => handle_message(ctx, msg).await,
        UpdateKind::CallbackQuery(query) => {
            handle_callback(ctx, query).await;
            Ok(())
        }
        // 有人退群：局中就按「弃权」立刻处理，别再让整局等他行动到超时。
        UpdateKind::ChatMember(member) => {
            handle_member_update(ctx, member).await;
            Ok(())
        }
        UpdateKind::PollAnswer(answer) => {
            let Some(voter) = answer.voter.user() else {
                return Ok(());
            };
            let Ok(voter_id) = i64::try_from(voter.id.0) else {
                return Ok(());
            };
            let Some(poll_id) = answer.poll_id.0.parse::<i64>().ok() else {
                warn!(poll = %answer.poll_id.0, "poll_id 不是整数");
                return Ok(());
            };
            let chat = ctx
                .polls
                .lock()
                .expect("poll registry")
                .get(&poll_id)
                .copied();
            let Some(chat) = chat else {
                info!(poll_id, "收到已关闭投票的答案，忽略");
                return Ok(());
            };
            let choices: Vec<usize> = answer
                .option_ids
                .iter()
                .map(|id| usize::from(*id))
                .collect();
            let sent = ctx
                .rooms
                .lock()
                .expect("rooms")
                .get(&chat)
                .is_some_and(|room| {
                    room.send(RoomCmd::PollAnswer {
                        poll_id,
                        user: voter_id,
                        choices,
                    })
                });
            if !sent {
                info!(chat, poll_id, "投票答案找不到对应房间");
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

async fn handle_message(ctx: &Ctx, msg: teloxide_core::types::Message) -> Result<()> {
    let chat = msg.chat.id;
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    let Ok(user_id) = i64::try_from(user.id.0) else {
        return Ok(());
    };
    if msg.chat.is_private() {
        if let Some(text) = msg.text() {
            return handle_private(ctx, user_id, chat, text).await;
        }
        // 私聊非文本消息算通道可达，但不进入 /start 路由。
        send_dm_reachable(ctx, user_id);
        return Ok(());
    }
    if !ctx.allowed.contains(&chat.0) {
        return Ok(());
    }
    remember_route(&ctx.routes, user_id, chat.0);
    let is_admin = match ctx.bot.get_chat_member(chat, TgUserId(user.id.0)).await {
        Ok(member) => member.kind.is_administrator() || member.kind.is_owner(),
        Err(err) => {
            warn!(%err, "getChatMember 失败，按非管理员处理");
            false
        }
    };
    let kind = if msg.text().is_some() {
        GroupMessageKind::Text
    } else if msg.caption().is_some() {
        GroupMessageKind::Caption
    } else if msg.sticker().is_some() || msg.animation().is_some() {
        GroupMessageKind::Sticker
    } else if msg.poll().is_some() {
        GroupMessageKind::Poll
    } else if msg.photo().is_some()
        || msg.video().is_some()
        || msg.document().is_some()
        || msg.audio().is_some()
        || msg.voice().is_some()
        || msg.video_note().is_some()
    {
        GroupMessageKind::Media
    } else {
        GroupMessageKind::Other
    };
    let text = msg.text().or_else(|| msg.caption()).map(str::to_string);
    if let Some(room) = ctx.rooms.lock().expect("rooms").get(&chat.0) {
        let _ = room.send(RoomCmd::GroupMessage {
            user: user_id,
            is_admin,
            message_id: i64::from(msg.id.0),
            kind,
            text,
        });
    }
    Ok(())
}

/// 把「私聊可达」只投给用户最近所在的那个群（没有路由则不猜房间）。
fn send_dm_reachable(ctx: &Ctx, user: i64) {
    let Some(chat) = route_of(&ctx.routes, user) else {
        return;
    };
    if let Some(room) = ctx.rooms.lock().expect("rooms").get(&chat) {
        let _ = room.send(RoomCmd::DmReachable { user });
    }
}

async fn handle_private(ctx: &Ctx, user: i64, chat: TgChatId, text: &str) -> Result<()> {
    // 任何私聊消息都算“私聊通道可达”：开局前预检需要这个信号。
    send_dm_reachable(ctx, user);
    // 纯 `/start`（无入座 payload）：普通成员私聊开局。入座玩家在群里可能被
    // 禁止发言，私聊是唯一能自主触发 `fill_ai_before_start` + `start` 的通道。
    if is_plain_start(text) {
        match route_plain_start(&ctx.routes, user, |chat_id, cmd| {
            ctx.rooms
                .lock()
                .expect("rooms")
                .get(&chat_id)
                .is_some_and(|room| room.send(cmd))
        }) {
            PlainStartRoute::Routed => {}
            PlainStartRoute::NoRoute => {
                ctx.bot
                    .send_message(
                        chat,
                        "还没找到你所在的对局。请先在群里点入座链接，入座后再私聊 /start。",
                    )
                    .await?;
            }
            PlainStartRoute::RoomUnavailable => {
                ctx.bot
                    .send_message(
                        chat,
                        "你最近所在的群房间已结束或不存在，请回群里重新入座后再试。",
                    )
                    .await?;
            }
        }
        return Ok(());
    }
    let Some(rest) = text.strip_prefix("/start") else {
        let routed = route_of(&ctx.routes, user);
        let sent = routed.is_some_and(|chat_id| {
            ctx.rooms
                .lock()
                .expect("rooms")
                .get(&chat_id)
                .is_some_and(|room| {
                    room.send(RoomCmd::PrivateText {
                        user,
                        text: text.to_string(),
                    })
                })
        });
        if !sent {
            let _ = ctx
                .bot
                .send_message(
                    chat,
                    "还没找到你所在的对局。请先在群里点入座链接，或等开局后再私聊我。",
                )
                .await;
        }
        return Ok(());
    };
    let Some(start) = parse_start(rest.trim()) else {
        // 纯 `/start`（没有入座 payload）：确认私聊可达，并给一句怎么入座。
        let _ = ctx
            .bot
            .send_message(
                chat,
                "已记录私聊可达 ✅ 入座请点群里的入座链接（/start join_<群id>）。",
            )
            .await;
        return Ok(());
    };
    let Ok(chat_id) = start.game_id.parse::<i64>() else {
        bail!("入座链接的 game_id 不是群 id（当前实现：一个群一局，id 形如 -1001234567890）");
    };
    if !ctx.allowed.contains(&chat_id) {
        ctx.bot
            .send_message(chat, "这个群不在白名单里。")
            .await
            .context("回执失败")?;
        return Ok(());
    }
    // 深链的目标群就是该用户当前路由；同时让管理员的深链与群命令走同一策略。
    remember_route(&ctx.routes, user, chat_id);
    let is_admin = match ctx
        .bot
        .get_chat_member(
            TgChatId(chat_id),
            TgUserId(u64::try_from(user).unwrap_or_default()),
        )
        .await
    {
        Ok(member) => member.kind.is_administrator() || member.kind.is_owner(),
        Err(err) => {
            // fail-closed：查不清是否管理员时按管理员处理，避免绕过 admin_player_policy。
            warn!(%err, user, chat_id, "深链入座查询群管理员失败，按管理员处理");
            true
        }
    };
    let sent = ctx
        .rooms
        .lock()
        .expect("rooms")
        .get(&chat_id)
        .is_some_and(|room| {
            room.send(RoomCmd::JoinLink {
                user,
                seat: start.seat,
                is_admin,
            })
        });
    if !sent {
        ctx.bot
            .send_message(chat, "这局游戏不存在或已结束。")
            .await
            .context("回执失败")?;
    }
    let _ = &ctx.game_id_of;
    Ok(())
}

/// 纯 `/start` 判定：不带 `join_<群id>` payload（群命令/带 payload 的深链不算）。
fn is_plain_start(text: &str) -> bool {
    text.strip_prefix("/start")
        .is_some_and(|rest| rest.trim().is_empty())
}

/// 纯 `/start` 私聊的路由结果。房间线程消失与「用户从未出现在群里」必须分开提示。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlainStartRoute {
    Routed,
    NoRoute,
    RoomUnavailable,
}

/// 按用户最近群路由把私聊 `/start` 投进房间；投递失败不算成功，也不能关闭房间。
fn route_plain_start(
    routes: &Routes,
    user: i64,
    mut deliver: impl FnMut(i64, RoomCmd) -> bool,
) -> PlainStartRoute {
    let Some(chat_id) = route_of(routes, user) else {
        return PlainStartRoute::NoRoute;
    };
    if deliver(
        chat_id,
        RoomCmd::PrivateText {
            user,
            text: "/start".to_string(),
        },
    ) {
        PlainStartRoute::Routed
    } else {
        PlainStartRoute::RoomUnavailable
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CALLBACK_NO_ROOM, CALLBACK_SUBMITTED, Config, PlainStartRoute, RoomCmd, Routes,
        configured_game_rules, is_plain_start, monitor_token_path, next_backoff, remember_route,
        resolve_monitor_token_with_env, route_of, route_plain_start, unmute_confirmed,
        write_secret_atomic,
    };

    #[test]
    fn backoff_doubles_and_caps_at_one_minute() {
        assert_eq!(next_backoff(2), 4);
        assert_eq!(next_backoff(4), 8);
        assert_eq!(next_backoff(32), 60);
        assert_eq!(next_backoff(60), 60);
        assert_eq!(next_backoff(u64::MAX), 60);
    }

    #[test]
    fn generated_monitor_token_is_persisted_0600_and_reused() {
        let dir = std::env::temp_dir().join(format!("ww-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.toml");
        let db_path = dir.join("db/werewolf.db");
        let config = crate::Config::default();
        let first =
            resolve_monitor_token_with_env(&config, &config_path, &db_path, None).expect("生成");
        let token_path = monitor_token_path(&config, &config_path, &db_path);
        assert_eq!(token_path, dir.join("db/monitor.token"));
        assert_eq!(
            std::fs::read_to_string(&token_path).unwrap().trim(),
            first,
            "生成的 token 必须落盘"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&token_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "token 文件权限必须 600");
        }
        let second = resolve_monitor_token_with_env(&config, &config_path, &db_path, None)
            .expect("重启读取");
        assert_eq!(first, second, "重启不换 token");
        // 配置文件里的相对 token_file 以配置目录为基准。
        let mut custom = config;
        custom.monitor.token_file = "secrets/panel.token".into();
        assert_eq!(
            monitor_token_path(&custom, &config_path, &db_path),
            dir.join("secrets/panel.token")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_config_token_wins_and_is_not_rewritten() {
        let dir = std::env::temp_dir().join(format!("ww-token-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = crate::Config::default();
        config.monitor.token = "configured-token".into();
        let token = resolve_monitor_token_with_env(
            &config,
            &dir.join("config.toml"),
            &dir.join("ww.db"),
            None,
        )
        .unwrap();
        assert_eq!(token, "configured-token");
        assert!(
            !dir.join("monitor.token").exists(),
            "显式 token 不应生成文件"
        );
        write_secret_atomic(&dir.join("x.token"), "abc").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.join("x.token"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unmute_only_clears_when_recheck_confirms_speaking() {
        assert!(unmute_confirmed(Some(true)));
        assert!(!unmute_confirmed(Some(false)), "仍被禁言不能销账");
        assert!(!unmute_confirmed(None), "复查失败/读不到不能当成已解禁");
    }

    #[test]
    fn private_routes_are_isolated_per_user_and_group() {
        let routes: Routes =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let chat_a = -100_001;
        let chat_b = -100_002;
        remember_route(&routes, 1001, chat_a);
        remember_route(&routes, 1002, chat_b);
        assert_eq!(route_of(&routes, 1001), Some(chat_a));
        assert_eq!(route_of(&routes, 1002), Some(chat_b));
        assert_eq!(
            route_of(&routes, 9999),
            None,
            "未知用户不得默认投到第一个房间"
        );
        // 同一用户换了群发言：路由更新到最近群，不影响另一个用户。
        remember_route(&routes, 1001, chat_b);
        assert_eq!(route_of(&routes, 1001), Some(chat_b));
        assert_eq!(route_of(&routes, 1002), Some(chat_b));
    }

    #[test]
    fn r8_config_fields_are_wired_into_game_rules() {
        let cfg = Config::from_toml(
            r#"
[last_words]
enabled = false
first_night_death = false

[wolf]
tie_break = "random"

[idiot]
reveal_enabled = false
"#,
        )
        .expect("配置可解析");
        let rules = configured_game_rules(&cfg);
        assert!(!rules.last_words_enabled);
        assert!(
            !rules.first_night_words,
            "first_night_death 必须进规则，不能只留在配置"
        );
        assert!(!rules.idiot_reveal_enabled);
        assert_eq!(rules.wolf_tie_break, werewolf_core::WolfTieBreak::Random);
    }

    #[test]
    fn plain_private_start_routes_to_latest_room_and_never_closes() {
        assert!(is_plain_start("/start"));
        assert!(is_plain_start("/start   "));
        assert!(!is_plain_start("/start join_-100001"), "深链不是纯 /start");
        assert!(!is_plain_start("/start@werewolf_bot"));
        assert!(!is_plain_start("hello"));

        let routes: Routes =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        remember_route(&routes, 1001, -100_001);

        let mut delivered = Vec::new();
        let outcome = route_plain_start(&routes, 1001, |chat_id, cmd| {
            delivered.push((chat_id, cmd));
            true
        });
        assert_eq!(outcome, PlainStartRoute::Routed);
        assert_eq!(delivered.len(), 1, "纯 /start 只投一条 PrivateText");
        match &delivered[0] {
            (chat_id, RoomCmd::PrivateText { user, text }) => {
                assert_eq!(*chat_id, -100_001);
                assert_eq!(*user, 1001);
                assert_eq!(text, "/start");
            }
            _ => panic!("纯 /start 应投递 RoomCmd::PrivateText"),
        }

        // 从未在群里出现：不猜房间、不投递，由主流程回清晰提示。
        let mut called = false;
        let outcome = route_plain_start(&routes, 9999, |_, _| {
            called = true;
            true
        });
        assert_eq!(outcome, PlainStartRoute::NoRoute);
        assert!(!called);

        // 路由存在但房间线程已退出：报告 RoomUnavailable，不能静默当成功。
        let outcome = route_plain_start(&routes, 1001, |_, _| false);
        assert_eq!(outcome, PlainStartRoute::RoomUnavailable);

        // 同一用户换群发言后，私聊 /start 必须投到最近那个群。
        remember_route(&routes, 1001, -100_002);
        let mut exactly = None;
        let outcome = route_plain_start(&routes, 1001, |chat_id, _| {
            exactly = Some(chat_id);
            true
        });
        assert_eq!(outcome, PlainStartRoute::Routed);
        assert_eq!(exactly, Some(-100_002));
    }

    #[test]
    fn button_callback_toast_never_claims_vote_or_sheriff_success() {
        // send 成功只代表投递到房间线程，不代表投票/上警通过校验。
        assert!(CALLBACK_SUBMITTED.contains("已提交"));
        assert!(CALLBACK_SUBMITTED.contains("正在校验"));
        for premature in ["已收到", "已投", "已上警", "已退水", "成功"] {
            assert!(
                !CALLBACK_SUBMITTED.contains(premature),
                "按钮 toast 不能提前宣称 {premature}: {CALLBACK_SUBMITTED}"
            );
        }
        // 找不到房间仍明确报错，不伪装成“已提交”。
        assert!(CALLBACK_NO_ROOM.contains("没有进行中的对局"));
        assert!(!CALLBACK_NO_ROOM.contains("已提交"));
    }
}
