//! 配置加载与校验。
//!
//! 与 `docs/config.example.toml`（A1–A60）一一对应：该文件的注释是唯一权威说明。
//! 设计约束：
//!
//! - **秘密只从环境变量读**：配置里只放环境变量名（`bot_token_env` / `api_key_env`），
//!   任何日志、面板、`Debug` 都不会出现 token 明文；
//! - `deny_unknown_fields`：拼错键（例如 `duratoin_sec`）在启动时就报错，而不是静默用默认值；
//! - [`Config::default`] 必须与示例文件逐字段一致（有单测守着，防止文档漂移）。

use std::path::Path;

use serde::Deserialize;
use thiserror::Error;
use werewolf_core::{Board, BoardError, Role, WinCondition, validate};
use werewolf_tg::AdminPlayerPolicy;

/// 配置错误。
#[derive(Debug, Error)]
pub enum ConfigError {
    /// 读文件失败。
    #[error("读取配置 {path} 失败：{source}")]
    Io {
        /// 文件路径。
        path: String,
        /// 原始错误。
        source: std::io::Error,
    },
    /// TOML 语法或未知键。
    #[error("配置文件不合法：{0}")]
    Parse(#[from] toml::de::Error),
    /// 取值越界或自相矛盾。
    #[error("配置校验失败：{0}")]
    Invalid(String),
    /// 板子配比非法。
    #[error("板子配比非法：{0}")]
    Board(#[from] BoardError),
    /// 必需的环境变量缺失。
    #[error("环境变量 {0} 未设置（配置里只放变量名，不放明文秘密）")]
    MissingSecret(String),
}

/// 完整配置。
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// `[telegram]`
    pub telegram: Telegram,
    /// `[net]`
    pub net: Net,
    /// `[game]`
    pub game: Game,
    /// `[perm]`
    pub perm: Perm,
    /// `[speech]`
    pub speech: Speech,
    /// `[night]`
    pub night: Night,
    /// `[vote]`
    pub vote: Vote,
    /// `[last_words]`
    pub last_words: LastWords,
    /// `[witch]`
    pub witch: Witch,
    /// `[guard]`
    pub guard: Guard,
    /// `[hunter]`
    pub hunter: Hunter,
    /// `[wolf]`
    pub wolf: Wolf,
    /// `[sheriff]`
    pub sheriff: Sheriff,
    /// `[idiot]`
    pub idiot: Idiot,
    /// `[ai]`
    pub ai: Ai,
    /// `[llm]`
    pub llm: Llm,
    /// `[monitor]`
    pub monitor: Monitor,
    /// `[storage]`
    pub storage: Storage,
    /// `[bot]`
    pub bot: Bot,
}

/// `[telegram]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Telegram {
    /// A1 `[BOOT]` Bot token 所在环境变量名。
    pub bot_token_env: String,
    /// A2 允许开局的群白名单；空 = 全拒。
    pub allowed_chats: Vec<i64>,
    /// A60 启动自检：要求 privacy mode 已关闭。
    pub require_privacy_mode_off: bool,
    /// Bot API 根地址（自建反代 / 官方 Bot API Server）；空 = `https://api.telegram.org`。
    /// 程序会自动拼成 `{api_base}/bot<token>/<method>`，因此这里**不要**带 `/bot`。
    pub api_base: String,
}

/// `[net]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Net {
    /// A3 `[BOOT]` HTTP 代理。
    pub proxy_url: String,
}

/// `[game]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Game {
    /// A4 默认板子 id。
    pub board: String,
    /// A5 自定义配比（`board = "custom"` 时生效）。
    pub custom_roles: Vec<String>,
    /// A6 天数上限。
    pub max_days: u32,
    /// A7 胜负条件。
    pub win_condition: WinKind,
}

/// A7 胜负条件。
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum WinKind {
    /// 屠边。
    #[default]
    Side,
    /// 屠城。
    City,
}

impl From<WinKind> for WinCondition {
    fn from(value: WinKind) -> Self {
        match value {
            WinKind::Side => WinCondition::Side,
            WinKind::City => WinCondition::City,
        }
    }
}

/// `[perm]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Perm {
    /// A8 玩家是群管理员时的策略。
    pub admin_player_policy: AdminPlayerPolicy,
    /// A9 局终还原方式。
    pub restore_mode: RestoreMode,
    /// A10 解禁时授予的权限范围。
    pub unmute_scope: UnmuteScope,
}

/// A9 局终还原方式。
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RestoreMode {
    /// 回填群默认权限。
    #[default]
    ChatDefault,
    /// 回填开局快照。
    Snapshot,
}

/// A10 解禁权限范围。
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum UnmuteScope {
    /// 仅文字。
    #[default]
    TextOnly,
    /// 文字 + 媒体。
    TextMedia,
}

/// `[speech]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Speech {
    /// A11 单人发言时长（秒）。
    pub duration_sec: u32,
    /// A12 单人单轮最多消息条数。
    pub max_messages_per_turn: u8,
    /// A13 超限是否删除。
    pub enforce_delete: bool,
}

/// `[night]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Night {
    /// A14 夜间行动超时（秒）。
    pub action_timeout_sec: u32,
}

/// `[vote]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Vote {
    /// A15 投票时长（秒）。
    pub duration_sec: u32,
    /// A16 投票介质。
    pub mode: VoteMode,
    /// A17 是否允许弃票。
    pub allow_abstain: bool,
    /// A18 平票是否 PK。
    pub pk_enabled: bool,
    /// A19 PK 再平票处理。
    pub pk_tie_result: PkResult,
    /// A20 倒计时提醒秒数。
    pub announce_countdown_at: u32,
}

/// A16 投票介质。
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum VoteMode {
    /// 存活 ≤10 用 Poll，否则按钮。
    #[default]
    Auto,
    /// 一律 Poll。
    Poll,
    /// 一律按钮。
    Buttons,
}

/// A19 PK 再平票处理。
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PkResult {
    /// 无人出局。
    #[default]
    NoExile,
    /// 随机出局。
    Random,
}

/// `[last_words]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct LastWords {
    /// A21 是否启用。
    pub enabled: bool,
    /// A22 时长（秒）。
    pub duration_sec: u32,
    /// A23 首夜死者是否有遗言。
    pub first_night_death: bool,
}

/// `[witch]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Witch {
    /// A24 首夜可自救。
    pub self_save_first_night: bool,
    /// A25 任意夜可自救。
    pub self_save_any: bool,
    /// A26 同夜可双药。
    pub both_potions_same_night: bool,
}

/// `[guard]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Guard {
    /// A27 允许连守同一人。
    pub consecutive_same_target: bool,
    /// A28 同守同救结果。
    pub same_guard_and_save: SameGuardSave,
}

/// A28 同守同救结果。
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SameGuardSave {
    /// 死。
    #[default]
    Die,
    /// 活。
    Alive,
}

/// `[hunter]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Hunter {
    /// A29 被毒死可开枪。
    pub can_shoot_when_poisoned: bool,
}

/// `[wolf]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Wolf {
    /// A30 允许自爆。
    pub self_explode_enabled: bool,
    /// A31 狼队平票裁定。
    pub tie_break: TieBreak,
}

/// A31 狼队平票裁定。
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum TieBreak {
    /// 最早提名。
    #[default]
    Earliest,
    /// 随机。
    Random,
}

/// `[sheriff]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Sheriff {
    /// A32 是否启用警长。
    pub enabled: bool,
    /// A33 警长票权。
    pub vote_weight: f32,
    /// A34 警徽处理。
    pub badge_on_death: BadgeOnDeath,
    /// A1 警长在场时的发言顺序（`run_order`/`left`/`right`）。
    pub order: werewolf_core::SheriffOrder,
    /// A2 警徽是否自动移交给下一位存活玩家。
    pub badge_auto: bool,
}

/// A34 警徽处理。
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum BadgeOnDeath {
    /// 移交给指定玩家。
    #[default]
    Transfer,
    /// 撕毁。
    Destroy,
}

/// `[idiot]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Idiot {
    /// A35 白痴翻牌。
    pub reveal_enabled: bool,
}

/// `[ai]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Ai {
    /// A36 总开关。
    pub enabled: bool,
    /// A37 空位由 AI 补。
    pub fill_empty_seats: bool,
    /// A38 单局最多补位。
    pub max_fill: u8,
    /// A39 AI 主持播报。
    pub host_narration: bool,
    /// A40 局后复盘。
    pub review: bool,
    /// A41 `/werewolf demo`。
    pub demo_mode: bool,
}

/// `[llm]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Llm {
    /// A42 `[BOOT]` 端点。
    pub base_url: String,
    /// A43 模型。
    pub model: String,
    /// A44 `[BOOT]` API key 环境变量名。
    pub api_key_env: String,
    /// A45 温度。
    pub temperature: f32,
    /// A46 单次最大输出 token。
    pub max_tokens: u32,
    /// A47 并发上限。
    pub concurrency: u8,
    /// A48 单次超时（秒）。
    pub timeout_sec: u32,
    /// A49 解析失败重试。
    pub retry: u8,
    /// A50 单局 token 预算。
    pub game_token_budget: u64,
    /// A51 每座位独立人设。
    pub persona_per_seat: bool,
}

fn yes() -> bool {
    true
}

/// `[monitor]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Monitor {
    /// A52 是否启用。
    pub enabled: bool,
    /// A53 `[BOOT]` 监听地址。
    pub bind: String,
    /// A54 `[BOOT]` 面板 token（空表示首次启动生成）。
    pub token: String,
    /// A54 补充：自动生成 token 的持久化文件（空 = 数据库同目录 `monitor.token`）。
    ///
    /// 相对路径以配置文件所在目录为基准。写入采用原子替换并设 0600；
    /// 环境变量 `WEREWOLF_MONITOR_TOKEN` 与 `monitor.token` 非空时优先级更高。
    #[serde(default)]
    pub token_file: String,
    /// A55 面板可见完整 prompt。
    pub expose_ai_prompts: bool,
    /// A60 面板操作台（结束本局/全员解禁/踢座位）；关掉即纯只读。
    #[serde(default = "yes")]
    pub allow_admin: bool,
}

/// `[storage]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Storage {
    /// A56 `[BOOT]` SQLite 路径。
    pub path: String,
    /// A57 保留天数。
    pub retain_days: u32,
}

/// `[bot]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct BotCfg {
    /// A58 文案语言。
    pub language: String,
    /// A59 状态板合并编辑间隔（毫秒）。
    pub state_board_edit_interval_ms: u64,
}

// 允许以 `bot` 为字段名的同时保留同名 re-export。
pub use BotCfg as Bot;

impl Default for Config {
    fn default() -> Self {
        Config {
            telegram: Telegram {
                bot_token_env: "TG_BOT_TOKEN".into(),
                allowed_chats: Vec::new(),
                require_privacy_mode_off: true,
                api_base: String::new(),
            },
            net: Net {
                proxy_url: String::new(),
            },
            game: Game {
                board: "nine".into(),
                custom_roles: Vec::new(),
                max_days: 99,
                win_condition: WinKind::Side,
            },
            perm: Perm {
                admin_player_policy: AdminPlayerPolicy::Reject,
                restore_mode: RestoreMode::ChatDefault,
                unmute_scope: UnmuteScope::TextOnly,
            },
            speech: Speech {
                duration_sec: 120,
                max_messages_per_turn: 3,
                enforce_delete: true,
            },
            night: Night {
                action_timeout_sec: 60,
            },
            vote: Vote {
                duration_sec: 120,
                mode: VoteMode::Auto,
                allow_abstain: true,
                pk_enabled: true,
                pk_tie_result: PkResult::NoExile,
                announce_countdown_at: 30,
            },
            last_words: LastWords {
                enabled: true,
                duration_sec: 120,
                first_night_death: true,
            },
            witch: Witch {
                self_save_first_night: true,
                self_save_any: false,
                both_potions_same_night: false,
            },
            guard: Guard {
                consecutive_same_target: false,
                same_guard_and_save: SameGuardSave::Die,
            },
            hunter: Hunter {
                can_shoot_when_poisoned: false,
            },
            wolf: Wolf {
                self_explode_enabled: true,
                tie_break: TieBreak::Earliest,
            },
            sheriff: Sheriff {
                enabled: false,
                vote_weight: 1.5,
                badge_on_death: BadgeOnDeath::Transfer,
                order: werewolf_core::SheriffOrder::RunOrder,
                badge_auto: false,
            },
            idiot: Idiot {
                reveal_enabled: true,
            },
            ai: Ai {
                enabled: true,
                fill_empty_seats: true,
                max_fill: 12,
                host_narration: false,
                review: true,
                demo_mode: false,
            },
            llm: Llm {
                base_url: "https://api.deepseek.com/v1".into(),
                model: "deepseek-chat".into(),
                api_key_env: "LLM_API_KEY".into(),
                temperature: 0.8,
                max_tokens: 400,
                concurrency: 4,
                timeout_sec: 45,
                retry: 1,
                game_token_budget: 300_000,
                persona_per_seat: true,
            },
            monitor: Monitor {
                enabled: true,
                bind: "127.0.0.1:8787".into(),
                token: String::new(),
                token_file: String::new(),
                expose_ai_prompts: true,
                allow_admin: true,
            },
            storage: Storage {
                path: "data/werewolf.db".into(),
                retain_days: 30,
            },
            bot: BotCfg {
                language: "zh-CN".into(),
                state_board_edit_interval_ms: 3000,
            },
        }
    }
}

/// 校验一个形如 `scheme://host:port/path` 的 URL（启动前体检用）。
fn check_url(value: &str, schemes: &[&str]) -> Result<(), String> {
    if value.trim() != value || value.chars().any(char::is_whitespace) {
        return Err(format!("({value}) 含空白字符"));
    }
    let Some((scheme, _rest)) = value.split_once("://") else {
        return Err(format!("({value}) 缺少 scheme://"));
    };
    if !schemes.contains(&scheme) {
        return Err(format!("({value}) 的 scheme 只允许 {}", schemes.join("/")));
    }
    let host = value.trim_start_matches(&format!("{scheme}://"));
    if host.is_empty() || host.starts_with('/') || host.starts_with(':') {
        return Ok(()); // 交给 Telegram/reqwest 自己报错，这里只抓明显笔误
    }
    Ok(())
}

impl Config {
    /// 从 TOML 文本解析（不读环境变量）。
    ///
    /// # Errors
    /// TOML 语法错误、未知键、类型不符。
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(text)?)
    }

    /// 从文件读取并校验。
    ///
    /// # Errors
    /// 文件读失败、解析失败、校验失败。
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.display().to_string(),
            source,
        })?;
        let config = Self::from_toml(&text)?;
        config.validate()?;
        Ok(config)
    }

    /// 语义校验（范围、Poll 的 600 秒上限、板子可构造等）。
    ///
    /// # Errors
    /// 任一字段越界，或板子配比非法。
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut problems = Vec::new();
        if self.speech.duration_sec < 5 || self.speech.duration_sec > 3600 {
            problems.push("speech.duration_sec 需在 5..=3600".to_string());
        }
        if !(1..=20).contains(&self.speech.max_messages_per_turn) {
            problems.push("speech.max_messages_per_turn 需在 1..=20".to_string());
        }
        if self.vote.duration_sec < 5 || self.vote.duration_sec > 600 {
            problems.push("vote.duration_sec 需在 5..=600（Poll 的 open_period 上限）".to_string());
        }
        if self.night.action_timeout_sec < 5 || self.night.action_timeout_sec > 3600 {
            problems.push("night.action_timeout_sec 需在 5..=3600".to_string());
        }
        if self.game.max_days == 0 || self.game.max_days > 999 {
            problems.push("game.max_days 需在 1..=999".to_string());
        }
        if !(self.sheriff.vote_weight > 0.0 && self.sheriff.vote_weight <= 2.0) {
            problems.push("sheriff.vote_weight 需在 (0, 2]".to_string());
        }
        if self.ai.max_fill > 12 {
            problems.push("ai.max_fill 需 ≤ 12".to_string());
        }
        if self.llm.concurrency == 0 || self.llm.concurrency > 32 {
            problems.push("llm.concurrency 需在 1..=32".to_string());
        }
        if !(self.llm.temperature >= 0.0 && self.llm.temperature <= 2.0) {
            problems.push("llm.temperature 需在 [0, 2]".to_string());
        }
        if self.bot.language != "zh-CN" {
            // R8：文案目前只有中文一套；直接拒绝而非静默忽略，避免以为切了语言。
            problems.push("bot.language 目前仅支持 zh-CN".to_string());
        }
        if !self.telegram.api_base.is_empty() {
            if let Err(why) = check_url(&self.telegram.api_base, &["http", "https"]) {
                problems.push(format!("telegram.api_base {why}"));
            }
            if self
                .telegram
                .api_base
                .trim_end_matches('/')
                .ends_with("/bot")
            {
                problems.push(
                    "telegram.api_base 不要带 `/bot`（程序会自动拼 `{api_base}/bot<token>/<method>`）"
                        .to_string(),
                );
            }
        }
        if !self.net.proxy_url.is_empty() {
            if let Err(why) =
                check_url(&self.net.proxy_url, &["http", "https", "socks5", "socks5h"])
            {
                problems.push(format!("net.proxy_url {why}"));
            }
        }
        // 时长/间隔类参数必须有上下界：无上界的「留遗言时间」能把整局钉死，
        // 无下限的 LLM 超时会让每次决策必失败（区域 D 审计）。
        if self.last_words.duration_sec < 5 || self.last_words.duration_sec > 600 {
            problems.push("last_words.duration_sec 需在 5..=600".to_string());
        }
        if self.bot.state_board_edit_interval_ms > 60_000 {
            problems.push(
                "bot.state_board_edit_interval_ms 需 ≤ 60000（否则状态板长期不刷新）".to_string(),
            );
        }
        if self.llm.timeout_sec < 3 || self.llm.timeout_sec > 300 {
            problems.push("llm.timeout_sec 需在 3..=300".to_string());
        }
        {
            let mut seen = std::collections::BTreeSet::new();
            for chat in &self.telegram.allowed_chats {
                if !seen.insert(*chat) {
                    problems.push(format!(
                        "telegram.allowed_chats 里 {chat} 重复：会开出两个房间线程抢同一个群"
                    ));
                }
            }
        }
        if self.telegram.require_privacy_mode_off && self.telegram.allowed_chats.is_empty() {
            problems.push(
                "telegram.allowed_chats 为空：没有人能开局（安全默认，明示后放行）".to_string(),
            );
        }
        if problems.is_empty() {
            self.board()?;
            return Ok(());
        }
        Err(ConfigError::Invalid(problems.join("；")))
    }

    /// 构造当前配置的板子。
    ///
    /// # Errors
    /// 板子 id 不存在，或 `custom_roles` 非法。
    pub fn board(&self) -> Result<Board, ConfigError> {
        let win: WinCondition = self.game.win_condition.into();
        if self.game.board == "custom" {
            let roles = self
                .game
                .custom_roles
                .iter()
                .map(|name| {
                    Role::from_id(name).ok_or_else(|| {
                        ConfigError::Invalid(format!("custom_roles: 未知角色 {name}"))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let mut board = Board {
                id: "custom",
                name: "自定义",
                roles,
                win,
            };
            board.roles.shrink_to_fit();
            validate(&board.roles, win)?;
            return Ok(board);
        }
        let mut board = werewolf_core::board::by_id(&self.game.board)
            .ok_or_else(|| ConfigError::Invalid(format!("未知板子 {}", self.game.board)))?;
        board.win = win;
        Ok(board)
    }

    /// 读取一个「环境变量名」对应的秘密值。
    ///
    /// # Errors
    /// 变量未设置或为空。
    pub fn resolve_secret(env_name: &str) -> Result<String, ConfigError> {
        match std::env::var(env_name) {
            Ok(value) if !value.trim().is_empty() => Ok(value),
            _ => Err(ConfigError::MissingSecret(env_name.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../../../docs/config.example.toml");

    #[test]
    fn sheriff_order_and_badge_auto_parse() {
        let cfg =
            Config::from_toml("[sheriff]\nenabled = true\norder = \"left\"\nbadge_auto = true\n")
                .expect("配置可解析");
        assert_eq!(cfg.sheriff.order, werewolf_core::SheriffOrder::Left);
        assert!(cfg.sheriff.badge_auto);
        let cfg = Config::from_toml("[sheriff]\norder = \"right\"\n").expect("配置可解析");
        assert_eq!(cfg.sheriff.order, werewolf_core::SheriffOrder::Right);
        assert!(!cfg.sheriff.badge_auto, "默认不自动移交");
    }

    #[test]
    fn monitor_allow_admin_defaults_on_when_absent() {
        // 旧配置文件没有 allow_admin 这一行，也要默认开启操作台。
        let cfg = Config::from_toml("").expect("空配置可解析");
        assert!(cfg.monitor.allow_admin);
        assert!(
            !Config::from_toml("[monitor]\nallow_admin = false")
                .expect("解析")
                .monitor
                .allow_admin
        );
    }

    #[test]
    fn bot_language_must_be_the_supported_chinese() {
        let mut cfg = Config::default();
        cfg.telegram.allowed_chats = vec![1];
        assert_eq!(cfg.bot.language, "zh-CN");
        assert!(cfg.validate().is_ok());
        cfg.bot.language = "en-US".to_string();
        assert!(
            cfg.validate().is_err(),
            "未实现的语言必须拒绝，不能静默忽略"
        );
    }

    #[test]
    fn example_matches_defaults() {
        let parsed = Config::from_toml(EXAMPLE).expect("示例配置必须可解析");
        assert_eq!(parsed, Config::default(), "示例与实际默认值漂移了");
        assert!(parsed.validate().is_err(), "空白名单默认应被拒");
    }

    #[test]
    fn example_values_and_board() {
        let mut parsed = Config::from_toml(EXAMPLE).expect("解析");
        assert_eq!(parsed.telegram.bot_token_env, "TG_BOT_TOKEN");
        assert_eq!(parsed.vote.duration_sec, 120);
        assert_eq!(parsed.perm.admin_player_policy, AdminPlayerPolicy::Reject);
        assert_eq!(parsed.perm.unmute_scope, UnmuteScope::TextOnly);
        parsed.telegram.allowed_chats = vec![-1001234567890];
        parsed.validate().expect("补白名单后合法");
        let board = parsed.board().expect("nine");
        assert_eq!(board.seats(), 9);

        let mut custom = parsed.clone();
        custom.game.board = "custom".into();
        custom.game.custom_roles = vec![
            "wolf".into(),
            "wolf".into(),
            "seer".into(),
            "witch".into(),
            "villager".into(),
            "villager".into(),
        ];
        assert_eq!(custom.board().expect("custom 6 人").seats(), 6);
    }

    #[test]
    fn unknown_key_and_bad_values_are_rejected() {
        let err = Config::from_toml("[speech]\nduratoin_sec = 60\n").expect_err("拼错键必须报错");
        assert!(err.to_string().contains("duratoin_sec"), "{err}");

        let mut config = Config::default();
        config.telegram.allowed_chats = vec![1];
        config.vote.duration_sec = 601;
        let err = config.validate().expect_err("超过 Poll 上限");
        assert!(err.to_string().contains("vote.duration_sec"), "{err}");

        config.vote.duration_sec = 120;
        config.game.board = "unknown".into();
        assert!(config.validate().is_err());
    }

    #[test]
    fn urls_are_checked_before_boot() {
        let mut config = Config::default();
        config.telegram.allowed_chats = vec![1];
        config.telegram.api_base = "http://127.0.0.1:8081".to_string();
        config.validate().expect("合法 api_base");
        config.net.proxy_url = "socks5://127.0.0.1:1080".to_string();
        config.validate().expect("socks5 代理合法");

        config.telegram.api_base = "127.0.0.1:8081".to_string();
        let err = config.validate().expect_err("缺 scheme");
        assert!(err.to_string().contains("api_base"), "{err}");

        config.telegram.api_base = "ftp://x".to_string();
        assert!(config.validate().is_err(), "scheme 只允许 http/https");

        config.telegram.api_base = "https://tg.example.skin/bot".to_string();
        let err = config.validate().expect_err("/bot 不能手写");
        assert!(err.to_string().contains("不要带 `/bot`"), "{err}");

        config.telegram.api_base.clear();
        config.net.proxy_url = "http://127.0.0.1:17890 x".to_string();
        assert!(config.validate().is_err(), "含空白");
    }

    #[test]
    fn api_base_defaults_empty_and_parses() {
        let base = Config::from_toml(EXAMPLE).unwrap();
        assert!(base.telegram.api_base.is_empty());
        let custom = EXAMPLE.replace(
            "api_base = \"\"",
            "api_base = \"https://tg.example.skin/bot\"",
        );
        let cfg = Config::from_toml(&custom).unwrap();
        assert_eq!(cfg.telegram.api_base, "https://tg.example.skin/bot");
    }
}
