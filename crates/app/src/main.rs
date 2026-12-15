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
use std::path::Path;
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
use werewolf_tg::{BotPort, TeloxidePort, join_link, parse_start};

/// 每个群的房间句柄。
type Rooms = Arc<Mutex<HashMap<i64, RoomHandle>>>;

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
    // 监看面板：只读 SQLite；默认只监听 127.0.0.1。
    if config.monitor.enabled {
        // 环境变量优先：容器/CI 里不想把 token 写进 config.toml。
        let env_token = std::env::var("WEREWOLF_MONITOR_TOKEN").unwrap_or_default();
        let token = if !env_token.trim().is_empty() {
            env_token
        } else if config.monitor.token.trim().is_empty() {
            let t = werewolf_monitor::generate_token();
            // token 是面板唯一凭证（面板还能下发管理员命令），绝不能进日志（D-1）。
            info!(
                "面板 token 已生成但未写入日志：请查看 config.toml 的 monitor.token \
                 （或设置 WEREWOLF_MONITOR_TOKEN 后重启，以免每次重启换 token）"
            );
            t
        } else {
            config.monitor.token.clone()
        };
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
                match werewolf_monitor::serve_with_admin(
                    Arc::clone(&store_m),
                    cfg.clone(),
                    admin.clone(),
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
        // 只打印打码入口；完整 token 在 config.toml / 环境变量里，不进日志。
        info!(%url, "监看面板就绪（token 已打码；完整入口见 config.toml 的 monitor.token）");
    }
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
    for chat in &config.telegram.allowed_chats {
        if !seen_chats.insert(*chat) {
            warn!(chat, "telegram.allowed_chats 里有重复项，已跳过");
            continue;
        }
        let port = TeloxidePort::new(bot.clone(), rt.clone(), Arc::clone(&polls))
            .with_ledger(Arc::clone(&ledger));
        let restore = werewolf_app::room::restore_from_store(&store, *chat).map(|mut data| {
            // 天数上限/规则以当前配置为准：快照可能来自演示局（max_days=1），不该污染正式局。
            data.max_days = config.game.max_days;
            data.night_rules = werewolf_core::NightRules {
                same_guard_and_save: match config.guard.same_guard_and_save {
                    werewolf_app::config::SameGuardSave::Die => {
                        werewolf_core::SameGuardAndSave::Die
                    }
                    werewolf_app::config::SameGuardSave::Alive => {
                        werewolf_core::SameGuardAndSave::Alive
                    }
                },
                guard_no_repeat: !config.guard.consecutive_same_target,
            };
            data.pk_tie = match config.vote.pk_tie_result {
                werewolf_app::config::PkResult::NoExile => werewolf_core::PkTie::NoExile,
                werewolf_app::config::PkResult::Random => werewolf_core::PkTie::Random,
            };
            // 胜负条件同样是配置项：快照沿用旧板子会导致「六个好人」之类反向送赢（D-2）。
            data.board.win = config.game.win_condition.into();
            data.max_messages = config.speech.max_messages_per_turn;
            data.vote_mode = match config.vote.mode {
                werewolf_app::config::VoteMode::Auto => werewolf_tg::VoteMode::Auto,
                werewolf_app::config::VoteMode::Poll => werewolf_tg::VoteMode::Poll,
                werewolf_app::config::VoteMode::Buttons => werewolf_tg::VoteMode::Buttons,
            };
            data.side_rules = werewolf_core::SideRules {
                self_save_first_night: config.witch.self_save_first_night,
                self_save_any: config.witch.self_save_any,
                both_potions_same_night: config.witch.both_potions_same_night,
                hunter_poison_shoot: config.hunter.can_shoot_when_poisoned,
                self_explode_enabled: config.wolf.self_explode_enabled,
            };
            data
        });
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
        let (handle, join) = spawn_room(
            board.clone(),
            *chat,
            config.perm.admin_player_policy,
            timings,
            port,
            Some(persist),
            werewolf_app::room::RoomSetup {
                enforce_delete: config.speech.enforce_delete,
                allow_abstain: config.vote.allow_abstain,
                pk_enabled: config.vote.pk_enabled,
                night_rules: werewolf_core::NightRules {
                    same_guard_and_save: match config.guard.same_guard_and_save {
                        werewolf_app::config::SameGuardSave::Die => {
                            werewolf_core::SameGuardAndSave::Die
                        }
                        werewolf_app::config::SameGuardSave::Alive => {
                            werewolf_core::SameGuardAndSave::Alive
                        }
                    },
                    guard_no_repeat: !config.guard.consecutive_same_target,
                },
                pk_tie: match config.vote.pk_tie_result {
                    werewolf_app::config::PkResult::NoExile => werewolf_core::PkTie::NoExile,
                    werewolf_app::config::PkResult::Random => werewolf_core::PkTie::Random,
                },
                max_messages: config.speech.max_messages_per_turn,
                vote_mode: match config.vote.mode {
                    werewolf_app::config::VoteMode::Auto => werewolf_tg::VoteMode::Auto,
                    werewolf_app::config::VoteMode::Poll => werewolf_tg::VoteMode::Poll,
                    werewolf_app::config::VoteMode::Buttons => werewolf_tg::VoteMode::Buttons,
                },
                side_rules: werewolf_core::SideRules {
                    self_save_first_night: config.witch.self_save_first_night,
                    self_save_any: config.witch.self_save_any,
                    both_potions_same_night: config.witch.both_potions_same_night,
                    hunter_poison_shoot: config.hunter.can_shoot_when_poisoned,
                    self_explode_enabled: config.wolf.self_explode_enabled,
                },
                ai,
                sheriff: Some(sheriff),
                max_days: config.game.max_days,
            },
        );
        info!(chat, link = %join_link(&username, &chat.to_string()), "房间已就绪，入座链接");
        rooms.lock().expect("rooms").insert(*chat, handle);
        threads.push(join);
    }

    let ctx = Ctx {
        bot: bot.clone(),
        rooms: Arc::clone(&rooms),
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

/// 处理内联按钮投票：`callback_data = wv:<chat>:<seat>`。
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
                        if run {
                            "已上警（再点退水可撤回）"
                        } else {
                            "已退水"
                        }
                    } else {
                        "本群没有进行中的对局。"
                    })
                    .await;
                return;
            }
        }
    }
    let parsed = data
        .strip_prefix(werewolf_tg::table::CALLBACK_PREFIX)
        .and_then(|rest| rest.split_once(':'))
        .and_then(|(chat, seat)| {
            let chat = chat.parse::<i64>().ok()?;
            let seat = seat.parse::<werewolf_core::Seat>().ok()?;
            (seat != 0).then_some((chat, seat))
        });
    let Some((chat, seat)) = parsed else {
        let _ = answer.text("无效的投票按钮。").await;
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
        .is_some_and(|room| room.send(RoomCmd::CallbackVote { user, target: seat }));
    let text = if sent {
        format!("已收到对 {seat} 号的票（可再次点击改票）")
    } else {
        "本群没有进行中的对局。".to_string()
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
        port.restrict_text(*chat, *user, true);
        // **只有解禁成功才销账**：失败保留记录，下次启动再试（旧实现无条件 clear，
        // 一旦失败这个人就永久留在禁言里且再也无人知晓）。
        let still_muted = port
            .member_voice(*chat, *user)
            .is_some_and(|state| !state.can_speak);
        if still_muted {
            kept += 1;
            warn!(chat, user, "兜底解禁失败，台账保留，下次启动重试");
        } else {
            ledger.clear(*chat, *user);
            freed += 1;
        }
    }
    info!(
        total = pending.len(),
        freed, kept, "启动兜底：已按台账解除遗留禁言"
    );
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
    let Some(text) = msg.text() else {
        return Ok(());
    };
    if msg.chat.is_private() {
        return handle_private(ctx, user_id, chat, text).await;
    }
    if !ctx.allowed.contains(&chat.0) {
        return Ok(());
    }
    let is_admin = match ctx.bot.get_chat_member(chat, TgUserId(user.id.0)).await {
        Ok(member) => member.kind.is_administrator() || member.kind.is_owner(),
        Err(err) => {
            warn!(%err, "getChatMember 失败，按非管理员处理");
            false
        }
    };
    if let Some(room) = ctx.rooms.lock().expect("rooms").get(&chat.0) {
        let _ = room.send(RoomCmd::Text {
            user: user_id,
            is_admin,
            text: text.to_string(),
        });
    }
    Ok(())
}

async fn handle_private(ctx: &Ctx, user: i64, chat: TgChatId, text: &str) -> Result<()> {
    // 任何私聊消息都算“私聊通道可达”：开局前预检需要这个信号。
    {
        let rooms = ctx.rooms.lock().expect("rooms");
        for room in rooms.values() {
            if room.send(RoomCmd::DmReachable { user }) {
                break;
            }
        }
    }
    let Some(rest) = text.strip_prefix("/start") else {
        let sent = ctx.rooms.lock().expect("rooms").values().any(|room| {
            room.send(RoomCmd::PrivateText {
                user,
                text: text.to_string(),
            })
        });
        if !sent {
            tracing::debug!(user, "私聊文本没有找到对应房间");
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
    let sent = ctx
        .rooms
        .lock()
        .expect("rooms")
        .get(&chat_id)
        .is_some_and(|room| {
            room.send(RoomCmd::JoinLink {
                user,
                seat: start.seat,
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

#[cfg(test)]
mod tests {
    use super::next_backoff;

    #[test]
    fn backoff_doubles_and_caps_at_one_minute() {
        assert_eq!(next_backoff(2), 4);
        assert_eq!(next_backoff(4), 8);
        assert_eq!(next_backoff(32), 60);
        assert_eq!(next_backoff(60), 60);
        assert_eq!(next_backoff(u64::MAX), 60);
    }
}
