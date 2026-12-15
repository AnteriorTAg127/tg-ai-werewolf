//! SQLite 持久化：局面快照与事件日志（`docs/PLAN.md` M3）。
//!
//! 设计取舍：
//!
//! - **快照 = 动作历史重放**，不序列化 `GameState` 内部结构；引擎语义变了，
//!   旧快照会重放失败而不是悄悄读出一个错误局面（确定性由 `splitmix64 + 纯函数`
//!   保证，见 `werewolf_core` 模块注释）。
//! - 一局一行（`games`），事件按 `(game_id, seq)` 追加；`phase = 'finished'` 的局
//!   不会被「恢复未完成局」捞出来。
//! - 库是同步的、线程安全的（`rusqlite::Connection` 用 `Mutex` 包一层），房间线程
//!   与面板线程共用同一个 `Store` 句柄。

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

/// 存储错误。
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// SQLite 层错误。
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// 快照 JSON 编解码失败。
    #[error("snapshot json: {0}")]
    Json(#[from] serde_json::Error),
    /// 建库目录失败。
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// 库中数据不可解释（例如 schema 版本过新、JSON 损坏）。
    #[error("data: {0}")]
    Data(String),
}

/// 当前 schema 版本（写入 SQLite `PRAGMA user_version`）。
///
/// 1：新增 `game_configs`（R1 冻结规则快照）与 `game_runtime`
///    （R2 豁免/私聊可达/预检状态）两张附属表。
/// 2：`game_runtime` 增加开局前权限快照（R7）与快照缺失用户。
/// 3：`game_runtime` 增加局次 `round_no`（P4：重启后旧投票按钮不得跨局碰撞）。
/// 4：`game_runtime` 增加 `speech_log`（A6：重启后公开 transcript 不丢）。
pub const SCHEMA_VERSION: i32 = 4;

/// 一局游戏的快照行。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// 局标识（当前实现 = 群 id 字符串）。
    pub game_id: String,
    /// 群 id。
    pub chat: i64,
    /// 板子 id（`nine` / `twelve` / …）。
    pub board_id: String,
    /// 阶段名（与 `Phase` 的 serde 名一致；`finished` 表示已结束）。
    pub phase: String,
    /// 天数上限（恢复时用）。
    pub max_days: u32,
    /// 已进行到第几天。
    pub day: u32,
    /// 当前警长座位（无则 `None`）。
    #[serde(default)]
    pub sheriff: Option<u8>,
    /// 终局结果：`good` / `wolf` / `draw`（进行中 = `None`）。
    #[serde(default)]
    pub winner: Option<String>,
    /// 动作历史 JSON（`Vec<werewolf_core::Action>`）。
    pub actions: String,
    /// 座位 → 用户 id 的映射 JSON。
    pub users: String,
    /// 当前阶段截止时刻（unix 秒；面板倒计时用；无则 `None`）。
    #[serde(default)]
    pub deadline_at: Option<i64>,
    /// 存活座位 JSON 数组（面板棋盘用）。
    #[serde(default)]
    pub alive: String,
    /// 座位 → 角色中文名 JSON 映射（管理员面板用，含夜间身份）。
    #[serde(default)]
    pub roles: String,
    /// 当前投票 JSON 数组 `[[from,to]]`（面板实时计票）。
    #[serde(default)]
    pub votes: String,
    /// AI 占用的座位 JSON 数组（恢复时必须还原，否则 AI 座位凭空消失）。
    #[serde(default)]
    pub ai_seats: String,
}

/// 一局开局时冻结的规则快照（R1）。
///
/// `config_json` 对 store 是不透明的：由主持层把完整规则快照（含 sheriff/pk/
/// badge/last_words/guard/seer/witch/wolf/idiot 等）序列化后写入；store 只保证
/// 按 `game_id` **只写一次**、原样读回，不提供默认值覆盖。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameConfigSnapshot {
    /// 快照结构版本（由写入方定义，读取方必须先校验再解释）。
    pub schema_version: u32,
    /// 完整规则快照 JSON。
    pub config_json: String,
}

/// 一局运行期元数据（R2）；与 `Snapshot` 分开存，避免旧快照字面量破坏兼容。
///
/// `dm_preflight: None` 表示旧数据/尚未确认，调用方应按“未知”保守重查，
/// 不能当成 `true` 或 `false`。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameRuntime {
    /// 管理员豁免的座位。
    #[serde(default)]
    pub exempt_seats: Vec<u8>,
    /// 已确认私聊可达（成功收到 DM）的用户 id。
    #[serde(default)]
    pub dm_ok_users: Vec<i64>,
    /// 开局前 DM 预检是否完成；`None` = 未知（旧库或尚未跑）。
    #[serde(default)]
    pub dm_preflight: Option<bool>,
    /// 开局前权限快照（用户 id 字符串 → `VoiceSnapshot` JSON）。
    ///
    /// 对 store 不透明；由主持层负责校验与解释，缺失/空值按“无快照”处理。
    #[serde(default)]
    pub voice_snapshots: BTreeMap<String, serde_json::Value>,
    /// 开局时读取权限失败、没有拿到快照的用户 id。
    #[serde(default)]
    pub snapshot_missing_users: Vec<i64>,
    /// 当前局次（`Table::round_no`）；旧库/未写过为 0。
    #[serde(default)]
    pub round_no: u64,
    /// 本局公开发言簿（按时间顺序，含人类与 AI）；旧库/未写过为空。
    #[serde(default)]
    pub speech_log: Vec<String>,
}

/// 持久化句柄。
pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    /// 打开（或创建）数据库文件并建表。
    ///
    /// # Errors
    /// 打不开文件或建表失败。
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        // 开箱即用：`data/werewolf.db` 这类相对路径在全新 checkout 下没有目录，
        // 先补建父目录（失败再交给 SQLite 报错）。
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        // 快照含身份与 AI 轨迹（god view），文件默认只给属主读写。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Self::init(&conn)?;
        Ok(Store {
            conn: Mutex::new(conn),
        })
    }

    /// 内存库（测试与压测用）。
    ///
    /// # Errors
    /// 建表失败。
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init(&conn)?;
        Ok(Store {
            conn: Mutex::new(conn),
        })
    }

    fn init(conn: &Connection) -> Result<(), StoreError> {
        conn.execute_batch(
            // busy_timeout 必须显式设：多房间线程 + 面板 SSE + 启动恢复共用一把锁，
            // 不设的话写写撞车直接返回 SQLITE_BUSY（默认 0ms 立即失败），
            // 而调用方普遍只 warn 一次，表现为「事件流静默落后于快照」。
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=5000;
             CREATE TABLE IF NOT EXISTS games (
                 game_id   TEXT PRIMARY KEY,
                 chat      INTEGER NOT NULL,
                 board_id  TEXT NOT NULL,
                 phase     TEXT NOT NULL,
                 max_days  INTEGER NOT NULL,
                 day       INTEGER NOT NULL,
                 actions   TEXT NOT NULL,
                 users     TEXT NOT NULL,
                 alive     TEXT NOT NULL DEFAULT '[]',
                 roles     TEXT NOT NULL DEFAULT '{}',
                 votes     TEXT NOT NULL DEFAULT '[]',
                 sheriff   INTEGER,
                 winner    TEXT,
                 started_at INTEGER,
                 updated_at INTEGER NOT NULL DEFAULT (unixepoch())
             );
             CREATE TABLE IF NOT EXISTS events (
                 seq     INTEGER NOT NULL,
                 game_id TEXT NOT NULL,
                 payload TEXT NOT NULL,
                 PRIMARY KEY (game_id, seq)
             );
             CREATE TABLE IF NOT EXISTS ai_traces (
                 seq     INTEGER NOT NULL,
                 game_id TEXT NOT NULL,
                 payload TEXT NOT NULL,
                 PRIMARY KEY (game_id, seq)
             );
             CREATE TABLE IF NOT EXISTS reviews (
                 game_id TEXT PRIMARY KEY,
                 payload TEXT NOT NULL
             );
             -- 禁言台账（「存了哪个人」）：任何一次「下发禁言」先记账、成功才销账。
             -- 进程崩溃/断电后重启时按这张表逐人解禁，避免有人被永久禁言。
             CREATE TABLE IF NOT EXISTS mutes (
                 chat      INTEGER NOT NULL,
                 user      INTEGER NOT NULL,
                 message   INTEGER,
                 created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                 PRIMARY KEY (chat, user)
             );
             -- 开局冻结的规则快照：只写一次，后续恢复按它回放，绝不用当前配置覆盖。
             CREATE TABLE IF NOT EXISTS game_configs (
                 game_id        TEXT PRIMARY KEY,
                 schema_version INTEGER NOT NULL,
                 config_json    TEXT NOT NULL,
                 created_at     INTEGER NOT NULL DEFAULT (unixepoch())
             );
            -- 房间运行期元数据：豁免座位、私聊可达用户、DM 预检三态（NULL=未知）、
            -- 权限快照（R7）与快照缺失用户。
            CREATE TABLE IF NOT EXISTS game_runtime (
                 game_id      TEXT PRIMARY KEY,
                 exempt       TEXT NOT NULL DEFAULT '[]',
                 dm_ok        TEXT NOT NULL DEFAULT '[]',
                 dm_preflight INTEGER,
                 voice_snapshots TEXT NOT NULL DEFAULT '{}',
                 snapshot_missing TEXT NOT NULL DEFAULT '[]',
                 round_no     INTEGER NOT NULL DEFAULT 0,
                 speech_log   TEXT NOT NULL DEFAULT '[]',
                 updated_at   INTEGER NOT NULL DEFAULT (unixepoch())
            );",
        )?;
        // 补列：老库没有 sheriff 时加上。
        let has_sheriff: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('games') WHERE name = 'sheriff'")?
            .exists([])?;
        if !has_sheriff {
            conn.execute_batch("ALTER TABLE games ADD COLUMN sheriff INTEGER;")?;
        }
        // 补列：老库没有 started_at 时加上（用 updated_at 回填，近似开局时间）。
        let has_started: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('games') WHERE name = 'started_at'")?
            .exists([])?;
        if !has_started {
            conn.execute_batch(
                // 老库没有可靠的开局时间：留 NULL（统计侧把 NULL 当「未知」跳过），
                // 不要用 updated_at 冒充——那会让所有历史局的对局时长恒为 0（F-0）。
                "ALTER TABLE games ADD COLUMN started_at INTEGER;",
            )?;
        }
        // 补列：老库没有 deadline_at 时加上（SQLite 不支持 ADD COLUMN IF NOT EXISTS）。
        let has_deadline: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('games') WHERE name = 'deadline_at'")?
            .exists([])?;
        if !has_deadline {
            conn.execute_batch("ALTER TABLE games ADD COLUMN deadline_at INTEGER;")?;
        }
        for (name, ddl) in [
            (
                "alive",
                "ALTER TABLE games ADD COLUMN alive TEXT NOT NULL DEFAULT '[]';",
            ),
            (
                "roles",
                "ALTER TABLE games ADD COLUMN roles TEXT NOT NULL DEFAULT '{}';",
            ),
            (
                "votes",
                "ALTER TABLE games ADD COLUMN votes TEXT NOT NULL DEFAULT '[]';",
            ),
            ("winner", "ALTER TABLE games ADD COLUMN winner TEXT;"),
            (
                "ai_seats",
                "ALTER TABLE games ADD COLUMN ai_seats TEXT NOT NULL DEFAULT '[]';",
            ),
        ] {
            let exists: bool = conn
                .prepare("SELECT 1 FROM pragma_table_info('games') WHERE name = ?1")?
                .exists([name])?;
            if !exists {
                conn.execute_batch(ddl)?;
            }
        }
        // R7：老库的 game_runtime 没有权限快照列，补列（默认空）。
        for (name, ddl) in [
            (
                "voice_snapshots",
                "ALTER TABLE game_runtime ADD COLUMN voice_snapshots TEXT NOT NULL DEFAULT '{}';",
            ),
            (
                "snapshot_missing",
                "ALTER TABLE game_runtime ADD COLUMN snapshot_missing TEXT NOT NULL DEFAULT '[]';",
            ),
            (
                "round_no",
                "ALTER TABLE game_runtime ADD COLUMN round_no INTEGER NOT NULL DEFAULT 0;",
            ),
            // A6：老库没有公开发言簿，补列为空。
            (
                "speech_log",
                "ALTER TABLE game_runtime ADD COLUMN speech_log TEXT NOT NULL DEFAULT '[]';",
            ),
        ] {
            let exists: bool = conn
                .prepare("SELECT 1 FROM pragma_table_info('game_runtime') WHERE name = ?1")?
                .exists([name])?;
            if !exists {
                conn.execute_batch(ddl)?;
            }
        }
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > i64::from(SCHEMA_VERSION) {
            return Err(StoreError::Data(format!(
                "数据库 schema 版本 {version} 高于程序支持的 {SCHEMA_VERSION}，请升级程序后再打开"
            )));
        }
        // 旧库（user_version=0）已通过上面的幂等补列/建表迁移到当前结构；
        // 版本号只增不减。后续版本在这里按版本号分支做不可逆迁移。
        if version < i64::from(SCHEMA_VERSION) {
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        Ok(())
    }

    /// 记一条「已下发禁言」（幂等：同群同人只留一行，`message` 取最新）。
    ///
    /// # Errors
    /// SQL 执行失败。
    pub fn mute_upsert(
        &self,
        chat: i64,
        user: i64,
        message: Option<i64>,
    ) -> Result<(), StoreError> {
        self.conn.lock().expect("store lock").execute(
            "INSERT INTO mutes (chat, user, message, created_at) VALUES (?1, ?2, ?3, unixepoch())
             ON CONFLICT(chat, user) DO UPDATE SET message = excluded.message, created_at = unixepoch()",
            params![chat, user, message],
        )?;
        Ok(())
    }

    /// 销账：该用户已确认解禁（或确认从未被禁）。
    ///
    /// # Errors
    /// SQL 执行失败。
    pub fn mute_clear(&self, chat: i64, user: i64) -> Result<(), StoreError> {
        self.conn.lock().expect("store lock").execute(
            "DELETE FROM mutes WHERE chat = ?1 AND user = ?2",
            params![chat, user],
        )?;
        Ok(())
    }

    /// 某个群里所有「被我们禁言过、且还没销账」的用户 id。
    ///
    /// # Errors
    /// SQL 执行失败。
    pub fn mutes_for_chat(&self, chat: i64) -> Result<Vec<i64>, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let mut stmt = conn.prepare("SELECT user FROM mutes WHERE chat = ?1 ORDER BY user")?;
        let rows = stmt.query_map(params![chat], |row| row.get::<_, i64>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 全部待解禁名单（启动全局兜底用）：`(chat, user)` 按群、用户升序。
    ///
    /// # Errors
    /// SQL 执行失败。
    pub fn all_mutes(&self) -> Result<Vec<(i64, i64)>, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let mut stmt = conn.prepare("SELECT chat, user FROM mutes ORDER BY chat, user")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 写入/覆盖一局的快照。
    ///
    /// # Errors
    /// SQL 执行失败。
    pub fn save(&self, snapshot: &Snapshot) -> Result<(), StoreError> {
        self.conn.lock().expect("store lock").execute(
            "INSERT INTO games (game_id, chat, board_id, phase, max_days, day, actions, users, deadline_at, sheriff, alive, roles, votes, winner, ai_seats, started_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, unixepoch(), unixepoch())
             ON CONFLICT(game_id) DO UPDATE SET
                 chat = excluded.chat,
                 board_id = excluded.board_id,
                 phase = excluded.phase,
                 max_days = excluded.max_days,
                 day = excluded.day,
                 actions = excluded.actions,
                 users = excluded.users,
                 deadline_at = excluded.deadline_at,
                 sheriff = excluded.sheriff,
                 alive = excluded.alive,
                 roles = excluded.roles,
                 votes = excluded.votes,
                 winner = excluded.winner,
                 ai_seats = excluded.ai_seats,
                 updated_at = unixepoch()",
            params![
                snapshot.game_id,
                snapshot.chat,
                snapshot.board_id,
                snapshot.phase,
                snapshot.max_days,
                snapshot.day,
                snapshot.actions,
                snapshot.users,
                snapshot.deadline_at,
                snapshot.sheriff,
                snapshot.alive,
                snapshot.roles,
                snapshot.votes,
                snapshot.winner,
                snapshot.ai_seats,
            ],
        )?;
        Ok(())
    }

    /// 读出一局快照。
    ///
    /// # Errors
    /// SQL 失败或行不存在（`QueryReturnedNoRows`）。
    pub fn load(&self, game_id: &str) -> Result<Snapshot, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let mut stmt = conn.prepare(
            "SELECT game_id, chat, board_id, phase, max_days, day, actions, users, deadline_at, sheriff, alive, roles, votes, winner, ai_seats
             FROM games WHERE game_id = ?1",
        )?;
        let snapshot = stmt.query_row([game_id], |row| {
            Ok(Snapshot {
                game_id: row.get(0)?,
                chat: row.get(1)?,
                board_id: row.get(2)?,
                phase: row.get(3)?,
                max_days: row.get(4)?,
                day: row.get(5)?,
                actions: row.get(6)?,
                users: row.get(7)?,
                deadline_at: row.get(8)?,
                sheriff: row.get(9)?,
                alive: row.get(10)?,
                roles: row.get(11)?,
                votes: row.get(12)?,
                winner: row.get(13)?,
                ai_seats: row.get(14).unwrap_or_else(|_| "[]".to_string()),
            })
        })?;
        Ok(snapshot)
    }

    /// 冻结一局的规则快照；`game_id` 已存在时**不覆盖**，返回 `false`。
    ///
    /// # Errors
    /// SQL 失败或 `config_json` 不是合法 JSON。
    pub fn save_game_config(
        &self,
        game_id: &str,
        schema_version: u32,
        config_json: &str,
    ) -> Result<bool, StoreError> {
        serde_json::from_str::<serde_json::Value>(config_json)?;
        let conn = self.conn.lock().expect("store lock");
        let changed = conn.execute(
            "INSERT INTO game_configs (game_id, schema_version, config_json)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(game_id) DO NOTHING",
            params![game_id, schema_version, config_json],
        )?;
        Ok(changed == 1)
    }

    /// 读取一局冻结的规则快照；旧库/未写过的局返回 `None`（不能冒充空规则）。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn game_config(&self, game_id: &str) -> Result<Option<GameConfigSnapshot>, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let row = conn
            .query_row(
                "SELECT schema_version, config_json FROM game_configs WHERE game_id = ?1",
                [game_id],
                |row| {
                    Ok(GameConfigSnapshot {
                        schema_version: row.get(0)?,
                        config_json: row.get(1)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// 保存房间运行期元数据（覆盖写；调用方每次变更后落一次）。
    ///
    /// # Errors
    /// SQL 或 JSON 编码失败。
    pub fn save_game_runtime(
        &self,
        game_id: &str,
        runtime: &GameRuntime,
    ) -> Result<(), StoreError> {
        let exempt = serde_json::to_string(&runtime.exempt_seats)?;
        let dm_ok = serde_json::to_string(&runtime.dm_ok_users)?;
        let snapshots = serde_json::to_string(&runtime.voice_snapshots)?;
        let missing = serde_json::to_string(&runtime.snapshot_missing_users)?;
        let round_no = i64::try_from(runtime.round_no).unwrap_or(i64::MAX);
        let speech_log = serde_json::to_string(&runtime.speech_log)?;
        let preflight = runtime.dm_preflight.map(i64::from);
        self.conn.lock().expect("store lock").execute(
            "INSERT INTO game_runtime
                 (game_id, exempt, dm_ok, dm_preflight, voice_snapshots, snapshot_missing, round_no, speech_log, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, unixepoch())
             ON CONFLICT(game_id) DO UPDATE SET
                 exempt = excluded.exempt,
                 dm_ok = excluded.dm_ok,
                 dm_preflight = excluded.dm_preflight,
                 voice_snapshots = excluded.voice_snapshots,
                 snapshot_missing = excluded.snapshot_missing,
                 round_no = excluded.round_no,
                 speech_log = excluded.speech_log,
                 updated_at = unixepoch()",
            params![game_id, exempt, dm_ok, preflight, snapshots, missing, round_no, speech_log],
        )?;
        Ok(())
    }

    /// 读取房间运行期元数据；旧库/未写过的局返回 `None`（三态均为未知）。
    ///
    /// # Errors
    /// SQL 失败，或库中 JSON 已损坏。
    pub fn game_runtime(&self, game_id: &str) -> Result<Option<GameRuntime>, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        type RuntimeRow = (String, String, Option<i64>, String, String, i64, String);
        let row: Option<RuntimeRow> = conn
            .query_row(
                "SELECT exempt, dm_ok, dm_preflight, voice_snapshots, snapshot_missing, round_no, speech_log
                 FROM game_runtime WHERE game_id = ?1",
                [game_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((exempt, dm_ok, preflight, snapshots, missing, round_no, speech_log)) = row else {
            return Ok(None);
        };
        let exempt_seats: Vec<u8> = serde_json::from_str(&exempt)
            .map_err(|err| StoreError::Data(format!("game_runtime.exempt 损坏：{err}")))?;
        let dm_ok_users: Vec<i64> = serde_json::from_str(&dm_ok)
            .map_err(|err| StoreError::Data(format!("game_runtime.dm_ok 损坏：{err}")))?;
        let voice_snapshots: BTreeMap<String, serde_json::Value> = serde_json::from_str(&snapshots)
            .map_err(|err| StoreError::Data(format!("game_runtime.voice_snapshots 损坏：{err}")))?;
        let snapshot_missing_users: Vec<i64> = serde_json::from_str(&missing).map_err(|err| {
            StoreError::Data(format!("game_runtime.snapshot_missing 损坏：{err}"))
        })?;
        let speech_log: Vec<String> = serde_json::from_str(&speech_log)
            .map_err(|err| StoreError::Data(format!("game_runtime.speech_log 损坏：{err}")))?;
        Ok(Some(GameRuntime {
            exempt_seats,
            dm_ok_users,
            dm_preflight: preflight.map(|value| value != 0),
            voice_snapshots,
            snapshot_missing_users,
            round_no: u64::try_from(round_no).unwrap_or(0),
            speech_log,
        }))
    }

    /// 某个群的全部对局（最近活动倒序），用于面板/统计页历史。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn for_chat(&self, chat: i64) -> Result<Vec<Snapshot>, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let mut stmt = conn.prepare(
            "SELECT game_id, chat, board_id, phase, max_days, day, actions, users, deadline_at, sheriff, alive, roles, votes, winner, ai_seats
             FROM games WHERE chat = ?1 ORDER BY updated_at DESC, rowid DESC",
        )?;
        let rows = stmt.query_map([chat], snapshot_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// 某个群最近的一局（重启恢复用）。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn latest_for_chat(&self, chat: i64) -> Result<Option<Snapshot>, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let mut stmt = conn.prepare(
            "SELECT game_id, chat, board_id, phase, max_days, day, actions, users, deadline_at, sheriff, alive, roles, votes, winner, ai_seats
             FROM games WHERE chat = ?1 ORDER BY updated_at DESC, rowid DESC LIMIT 1",
        )?;
        let mut rows = stmt.query([chat])?;
        match rows.next()? {
            Some(row) => Ok(Some(snapshot_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// 所有对局（按最近活动倒序），含已结束，用于面板历史列表。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn all(&self) -> Result<Vec<Snapshot>, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let mut stmt = conn.prepare(
            "SELECT game_id, chat, board_id, phase, max_days, day, actions, users, deadline_at, sheriff, alive, roles, votes, winner, ai_seats
             FROM games ORDER BY rowid DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Snapshot {
                game_id: row.get(0)?,
                chat: row.get(1)?,
                board_id: row.get(2)?,
                phase: row.get(3)?,
                max_days: row.get(4)?,
                day: row.get(5)?,
                actions: row.get(6)?,
                users: row.get(7)?,
                deadline_at: row.get(8)?,
                sheriff: row.get(9)?,
                alive: row.get(10)?,
                roles: row.get(11)?,
                votes: row.get(12)?,
                winner: row.get(13)?,
                ai_seats: row.get(14).unwrap_or_else(|_| "[]".to_string()),
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// 面板统计：已结束对局的胜负 / 角色存活 / AI 席位 / 平均天数。
    ///
    /// # Errors
    /// SQL 失败或历史 JSON 无法解析时返回错误（不 panic）。
    pub fn stats(&self) -> Result<serde_json::Value, StoreError> {
        use std::collections::{BTreeMap, BTreeSet};
        let all = self.all()?;
        let mut finished = 0u32;
        let (mut good, mut wolf, mut draw, mut unknown) = (0u32, 0u32, 0u32, 0u32);
        let mut boards: BTreeMap<String, (u32, u32, u32)> = BTreeMap::new();
        let mut role_total: BTreeMap<String, u32> = BTreeMap::new();
        let mut role_alive: BTreeMap<String, u32> = BTreeMap::new();
        let (mut ai_seats, mut seats, mut sheriff_games, mut day_sum) = (0u32, 0u32, 0u32, 0u32);
        for snap in all.iter().filter(|s| s.phase == "finished") {
            finished += 1;
            day_sum += snap.day;
            if snap.sheriff.is_some() {
                sheriff_games += 1;
            }
            let board = boards.entry(snap.board_id.clone()).or_insert((0, 0, 0));
            board.0 += 1;
            match snap.winner.as_deref() {
                Some("good") => {
                    good += 1;
                    board.1 += 1;
                }
                Some("wolf") => {
                    wolf += 1;
                    board.2 += 1;
                }
                Some("draw") => draw += 1,
                _ => unknown += 1,
            }
            let users: BTreeMap<String, i64> =
                serde_json::from_str(&snap.users).unwrap_or_default();
            seats += u32::try_from(users.len()).unwrap_or(0);
            ai_seats += u32::try_from(users.values().filter(|uid| **uid == 0).count()).unwrap_or(0);
            let alive: BTreeSet<u8> = serde_json::from_str(&snap.alive).unwrap_or_default();
            let roles: BTreeMap<String, String> =
                serde_json::from_str(&snap.roles).unwrap_or_default();
            for (seat, role) in &roles {
                *role_total.entry(role.clone()).or_insert(0) += 1;
                if seat
                    .parse::<u8>()
                    .map(|s| alive.contains(&s))
                    .unwrap_or(false)
                {
                    *role_alive.entry(role.clone()).or_insert(0) += 1;
                }
            }
        }
        let roles: Vec<serde_json::Value> = role_total
            .iter()
            .map(|(role, total)| {
                let survived = role_alive.get(role).copied().unwrap_or(0);
                serde_json::json!({"role": role, "games": total, "survived": survived})
            })
            .collect();
        let boards: Vec<serde_json::Value> = boards
            .iter()
            .map(|(id, (games, w, l))| {
                serde_json::json!({"board": id, "games": games, "good": w, "wolf": l})
            })
            .collect();
        let avg_days = if finished == 0 {
            0.0
        } else {
            f64::from(day_sum) / f64::from(finished)
        };
        // 平均时长：只用有 started_at 的已结束局（老库回填值也计入，但偏短/偏长可容忍）。
        let avg_seconds: f64 = {
            let conn = self.conn.lock().expect("store lock");
            conn.query_row(
                "SELECT COALESCE(AVG(updated_at - started_at), 0) FROM games
                 WHERE phase = 'finished' AND started_at IS NOT NULL AND updated_at >= started_at",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0.0)
        };
        Ok(serde_json::json!({
            "finished": finished,
            "wins": {"good": good, "wolf": wolf, "draw": draw, "unknown": unknown},
            "boards": boards,
            "roles": roles,
            "ai_seats": ai_seats,
            "total_seats": seats,
            "sheriff_games": sheriff_games,
            "avg_days": avg_days,
            "avg_seconds": avg_seconds,
        }))
    }

    /// 未结束的局（`phase != 'finished'`），按更新时间倒序。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn unfinished(&self) -> Result<Vec<Snapshot>, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let mut stmt = conn.prepare(
            "SELECT game_id, chat, board_id, phase, max_days, day, actions, users, deadline_at, sheriff, alive, roles, votes, winner, ai_seats
             FROM games WHERE phase != 'finished' ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Snapshot {
                game_id: row.get(0)?,
                chat: row.get(1)?,
                board_id: row.get(2)?,
                phase: row.get(3)?,
                max_days: row.get(4)?,
                day: row.get(5)?,
                actions: row.get(6)?,
                users: row.get(7)?,
                deadline_at: row.get(8)?,
                sheriff: row.get(9)?,
                alive: row.get(10)?,
                roles: row.get(11)?,
                votes: row.get(12)?,
                winner: row.get(13)?,
                ai_seats: row.get(14).unwrap_or_else(|_| "[]".to_string()),
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// 追加一条事件（`seq` 重复则忽略）。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn append_event(&self, game_id: &str, seq: u64, payload: &str) -> Result<(), StoreError> {
        let seq = i64::try_from(seq).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(1, 0))?;
        // `OR IGNORE` 会把「seq 撞车」也一起吞掉：两条不同事件撞上同一个 seq 时，
        // 面板事件流就静默少一条。这里显式区分「已存在」与「真失败」（F-2）。
        let n = self.conn.lock().expect("store lock").execute(
            "INSERT OR IGNORE INTO events (game_id, seq, payload) VALUES (?1, ?2, ?3)",
            params![game_id, seq, payload],
        )?;
        if n == 0 {
            tracing::debug!(game_id, seq, "事件 seq 已存在，跳过（重复写入）");
        }
        Ok(())
    }

    /// 读出一局的事件日志（按 `seq` 升序）。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn events(&self, game_id: &str) -> Result<Vec<(u64, String)>, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let mut stmt =
            conn.prepare("SELECT seq, payload FROM events WHERE game_id = ?1 ORDER BY seq ASC")?;
        let rows = stmt.query_map([game_id], |row| {
            let seq: i64 = row.get(0)?;
            Ok((u64::try_from(seq).unwrap_or(0), row.get(1)?))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// 读出某局 `seq > after` 的事件（SSE 增量用）。
    ///
    /// 面板的 SSE 每 400ms 轮询一次，用 `events()` 全量扫一局上千条事件会白白拷内存；
    /// 这里直接让 SQLite 用主键范围过滤。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn events_since(
        &self,
        game_id: &str,
        after: u64,
    ) -> Result<Vec<(u64, String)>, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let mut stmt = conn.prepare(
            "SELECT seq, payload FROM events WHERE game_id = ?1 AND seq > ?2 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![game_id, i64::try_from(after).unwrap_or(0)],
            |row| {
                let seq: i64 = row.get(0)?;
                Ok((u64::try_from(seq).unwrap_or(0), row.get(1)?))
            },
        )?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// 追加一条 AI 决策轨迹（`docs/PLAN.md` M4；供监看面板查看 prompt 与原始响应）。
    pub fn append_trace(&self, game_id: &str, seq: u64, payload: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store lock");
        conn.execute(
            "INSERT OR IGNORE INTO ai_traces (seq, game_id, payload) VALUES (?1, ?2, ?3)",
            rusqlite::params![i64::try_from(seq).unwrap_or(i64::MAX), game_id, payload],
        )?;
        Ok(())
    }

    /// 某局已落库的最大 AI 轨迹序号（没有则 0）。
    ///
    /// 恢复后新的 `AiRunner` 必须用它播种序号，否则从 1 开始会和旧记录主键相撞，
    /// 被 `INSERT OR IGNORE` 静默丢弃。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn max_trace_seq(&self, game_id: &str) -> Result<u64, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let seq: Option<i64> = conn.query_row(
            "SELECT MAX(seq) FROM ai_traces WHERE game_id = ?1",
            [game_id],
            |row| row.get(0),
        )?;
        Ok(seq.and_then(|v| u64::try_from(v).ok()).unwrap_or(0))
    }

    /// 某局全部 AI 决策轨迹，按 seq 升序。
    pub fn traces(&self, game_id: &str) -> Result<Vec<(u64, String)>, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let mut stmt =
            conn.prepare("SELECT seq, payload FROM ai_traces WHERE game_id = ?1 ORDER BY seq ASC")?;
        let rows = stmt.query_map([game_id], |row| {
            let seq: i64 = row.get(0)?;
            Ok((u64::try_from(seq).unwrap_or(0), row.get(1)?))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// 保存/覆盖某局复盘（`ai.review` 生成，面板与私聊复用）。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn append_review(&self, game_id: &str, payload: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store lock");
        conn.execute(
            "INSERT OR IGNORE INTO reviews (game_id, payload) VALUES (?1, ?2)",
            rusqlite::params![game_id, payload],
        )?;
        Ok(())
    }

    /// 读取某局复盘；没有则 `None`。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn review(&self, game_id: &str) -> Result<Option<String>, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let row: Option<String> = conn
            .query_row(
                "SELECT payload FROM reviews WHERE game_id = ?1",
                [game_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(row)
    }

    /// 某局已落库的最大事件 seq（没有则 0）。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn max_event_seq(&self, game_id: &str) -> Result<u64, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let seq: Option<i64> = conn.query_row(
            "SELECT MAX(seq) FROM events WHERE game_id = ?1",
            [game_id],
            |row| row.get(0),
        )?;
        Ok(seq.and_then(|v| u64::try_from(v).ok()).unwrap_or(0))
    }

    /// 清理超过 `retain_days` 天的**已结束**局及其事件，返回删掉的局数。
    ///
    /// 未结束的局永不清（崩溃恢复还要用）。`retain_days == 0` 表示不清理。
    ///
    /// # Errors
    /// SQL 执行失败。
    pub fn purge_finished(&self, retain_days: u32) -> Result<usize, StoreError> {
        if retain_days == 0 {
            return Ok(0);
        }
        let cutoff = i64::from(retain_days) * 86_400;
        let conn = self.conn.lock().expect("store lock");
        conn.execute(
            "DELETE FROM reviews WHERE game_id IN (
                 SELECT game_id FROM games
                 WHERE phase = 'finished' AND updated_at < unixepoch() - ?1
             )",
            [cutoff],
        )?;
        conn.execute(
            "DELETE FROM ai_traces WHERE game_id IN (
                 SELECT game_id FROM games
                 WHERE phase = 'finished' AND updated_at < unixepoch() - ?1
             )",
            [cutoff],
        )?;
        conn.execute(
            "DELETE FROM events WHERE game_id IN (
                 SELECT game_id FROM games
                 WHERE phase = 'finished' AND updated_at < unixepoch() - ?1
             )",
            [cutoff],
        )?;
        for table in ["game_configs", "game_runtime"] {
            conn.execute(
                &format!(
                    "DELETE FROM {table} WHERE game_id IN (
                         SELECT game_id FROM games
                         WHERE phase = 'finished' AND updated_at < unixepoch() - ?1
                     )"
                ),
                [cutoff],
            )?;
        }
        let removed = conn.execute(
            "DELETE FROM games WHERE phase = 'finished' AND updated_at < unixepoch() - ?1",
            [cutoff],
        )?;
        Ok(removed)
    }

    /// 删除一局（含事件）。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn delete(&self, game_id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store lock");
        conn.execute("DELETE FROM events WHERE game_id = ?1", [game_id])?;
        conn.execute("DELETE FROM ai_traces WHERE game_id = ?1", [game_id])?;
        conn.execute("DELETE FROM reviews WHERE game_id = ?1", [game_id])?;
        conn.execute("DELETE FROM game_configs WHERE game_id = ?1", [game_id])?;
        conn.execute("DELETE FROM game_runtime WHERE game_id = ?1", [game_id])?;
        conn.execute("DELETE FROM games WHERE game_id = ?1", [game_id])?;
        Ok(())
    }
}

/// 行 → 快照（列顺序见各 SELECT）。
fn snapshot_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Snapshot> {
    Ok(Snapshot {
        game_id: row.get(0)?,
        chat: row.get(1)?,
        board_id: row.get(2)?,
        phase: row.get(3)?,
        max_days: row.get(4)?,
        day: row.get(5)?,
        actions: row.get(6)?,
        users: row.get(7)?,
        deadline_at: row.get(8)?,
        sheriff: row.get(9)?,
        alive: row.get(10)?,
        roles: row.get(11)?,
        votes: row.get(12)?,
        winner: row.get(13)?,
        ai_seats: row.get(14).unwrap_or_else(|_| "[]".to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_creates_parent_directory() {
        let dir = std::env::temp_dir().join(format!(
            "werewolf-store-mkdir-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join("nested").join("werewolf.db");
        let store = Store::open(&db).expect("自动建目录并打开");
        store.save(&snap("lobby", 0)).expect("保存");
        assert!(db.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&db).expect("元数据").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "快照库应为 600");
        }
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn snap(phase: &str, day: u32) -> Snapshot {
        Snapshot {
            sheriff: None,
            game_id: "g1".to_string(),
            chat: -100,
            board_id: "nine".to_string(),
            phase: phase.to_string(),
            max_days: 4,
            day,
            actions: "[]".to_string(),
            users: "{}".to_string(),
            deadline_at: None,
            alive: "[]".to_string(),
            roles: "{}".to_string(),
            votes: "[]".to_string(),
            winner: None,
            ai_seats: "[]".to_string(),
        }
    }

    #[test]
    fn save_load_roundtrip() {
        let store = Store::open_in_memory().expect("open");
        store.save(&snap("night", 2)).expect("save");
        let got = store.load("g1").expect("load");
        assert_eq!(got, snap("night", 2));
        store.save(&snap("voting", 3)).expect("overwrite");
        assert_eq!(store.load("g1").expect("load").phase, "voting");
    }

    #[test]
    fn legacy_games_table_is_migrated_on_open() {
        let dir = std::env::temp_dir().join(format!("ww-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("legacy.db");
        {
            let conn = rusqlite::Connection::open(&path).expect("raw");
            conn.execute_batch(
                "CREATE TABLE games (
                     game_id   TEXT PRIMARY KEY,
                     chat      INTEGER NOT NULL,
                     board_id  TEXT NOT NULL,
                     phase     TEXT NOT NULL,
                     max_days  INTEGER NOT NULL,
                     day       INTEGER NOT NULL,
                     actions   TEXT NOT NULL,
                     users     TEXT NOT NULL,
                     updated_at INTEGER NOT NULL DEFAULT 0
                 );",
            )
            .expect("legacy ddl");
        }
        let store = Store::open(&path).expect("open legacy");
        let cols: Vec<String> = store
            .conn
            .lock()
            .unwrap()
            .prepare("SELECT name FROM pragma_table_info('games')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for need in [
            "sheriff",
            "started_at",
            "deadline_at",
            "alive",
            "roles",
            "votes",
            "winner",
        ] {
            assert!(cols.iter().any(|c| c == need), "缺列 {need}: {cols:?}");
        }
        let mut snap = snap("voting", 2);
        snap.sheriff = Some(4);
        store.save(&snap).expect("save on migrated schema");
        assert_eq!(store.load("g1").expect("load").sheriff, Some(4));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sheriff_roundtrip() {
        let store = Store::open_in_memory().expect("store");
        let mut snap = snap("voting", 2);
        snap.sheriff = Some(5);
        store.save(&snap).expect("save");
        assert_eq!(store.load("g1").expect("load").sheriff, Some(5));
    }

    #[test]
    fn unfinished_hides_finished_games() {
        let store = Store::open_in_memory().expect("open");
        store.save(&snap("night", 1)).expect("save");
        let mut done = snap("finished", 4);
        done.game_id = "g2".to_string();
        store.save(&done).expect("save");
        let list = store.unfinished().expect("list");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].game_id, "g1");
    }

    #[test]
    fn all_includes_finished_games() {
        let store = Store::open_in_memory().expect("open");
        store.save(&snap("night", 1)).expect("save");
        let mut done = snap("finished", 4);
        done.game_id = "g2".to_string();
        store.save(&done).expect("save");
        let list = store.all().expect("all");
        assert_eq!(list.len(), 2, "历史列表要包含已结束的局");
        assert!(list
            .iter()
            .any(|s| s.game_id == "g2" && s.phase == "finished"));
    }

    #[test]
    fn stats_counts_finished_games() {
        let store = Store::open_in_memory().expect("open");
        let mut win = snap("finished", 2);
        win.winner = Some("wolf".to_string());
        win.users = r#"{"1":0,"2":0,"3":0}"#.to_string();
        win.roles = r#"{"1":"狼人","2":"村民","3":"预言家"}"#.to_string();
        win.alive = "[1]".to_string();
        store.save(&win).expect("save");
        let mut lose = snap("finished", 3);
        lose.game_id = "g2".to_string();
        lose.winner = Some("good".to_string());
        lose.users = r#"{"1":1}"#.to_string();
        lose.roles = r#"{"1":"女巫"}"#.to_string();
        lose.alive = "[]".to_string();
        store.save(&lose).expect("save");
        let mut running = snap("night", 1);
        running.game_id = "run".to_string();
        store.save(&running).expect("running");
        let st = store.stats().expect("stats");
        assert_eq!(st["finished"], 2);
        assert_eq!(st["wins"]["wolf"], 1);
        assert_eq!(st["wins"]["good"], 1);
        assert_eq!(st["ai_seats"], 3, "uid=0 视作 AI 座位");
        assert_eq!(st["total_seats"], 4);
        assert!(st["roles"].as_array().expect("roles").len() >= 3);
        let avg = st["avg_days"].as_f64().expect("avg");
        assert!((avg - 2.5).abs() < 1e-9, "平均天数 = (2+3)/2");
        // 平均时长：同秒落库时为 0，但字段必须存在且非负。
        let secs = st["avg_seconds"].as_f64().expect("avg_seconds");
        assert!(secs >= 0.0, "平均时长不应为负：{secs}");
    }

    #[test]
    fn traces_roundtrip_and_purge() {
        let store = Store::open_in_memory().expect("store");
        store
            .append_trace("g1", 1, "{\"raw\":\"a\"}")
            .expect("trace");
        store
            .append_trace("g1", 2, "{\"raw\":\"b\"}")
            .expect("trace");
        let traces = store.traces("g1").expect("traces");
        assert_eq!(traces.len(), 2);
        assert_eq!(traces[1].0, 2);
        assert!(store.traces("g2").expect("none").is_empty());
    }

    #[test]
    fn purge_only_finished_old_games() {
        let store = Store::open_in_memory().expect("open");
        let mut running = snap("night", 1);
        running.game_id = "run".to_string();
        let mut finished = snap("finished", 9);
        finished.game_id = "done".to_string();
        store.save(&running).expect("save");
        store.save(&finished).expect("save");
        // 把 finished 那行的 updated_at 改成 40 天前。
        store
            .conn
            .lock()
            .expect("lock")
            .execute(
                "UPDATE games SET updated_at = unixepoch() - ?1 WHERE phase = 'finished'",
                [40 * 86_400],
            )
            .expect("age");
        assert_eq!(
            store.purge_finished(30).expect("purge"),
            1,
            "只清老 finished"
        );
        assert!(store.load("run").is_ok(), "未结束的局保留");
        assert!(store.load("done").is_err(), "老 finished 被清");
        assert_eq!(store.purge_finished(0).expect("off"), 0, "0 = 不清理");
    }

    #[test]
    fn multi_round_history_stays_separate() {
        let store = Store::open_in_memory().expect("open");
        let mut first = snap("night", 1);
        first.game_id = "-100-1".to_string();
        let mut second = snap("finished", 2);
        second.game_id = "-100-2".to_string();
        second.winner = Some("good".to_string());
        store.save(&first).expect("save1");
        store
            .append_event("-100-1", 1, "{\"kind\":\"first\"}")
            .expect("e1");
        store.save(&second).expect("save2");
        store
            .append_event("-100-2", 1, "{\"kind\":\"second\"}")
            .expect("e2");
        let rows = store.for_chat(-100).expect("for_chat");
        assert_eq!(rows.len(), 2, "同一群的每局各一行，不互相覆盖");
        let latest = store.latest_for_chat(-100).expect("latest").expect("有行");
        assert_eq!(latest.game_id, "-100-2", "重启恢复取最新一局");
        assert_eq!(store.events("-100-1").expect("events1").len(), 1);
        assert_eq!(
            store.events("-100-2").expect("events2").len(),
            1,
            "事件按局隔离"
        );
    }

    #[test]
    fn events_ordered_and_idempotent() {
        let store = Store::open_in_memory().expect("open");
        store.append_event("g1", 2, "b").expect("append");
        store.append_event("g1", 1, "a").expect("append");
        store.append_event("g1", 1, "a").expect("dup");
        let events = store.events("g1").expect("events");
        assert_eq!(events, vec![(1, "a".to_string()), (2, "b".to_string())]);
        store.delete("g1").expect("delete");
        assert!(store.events("g1").expect("events").is_empty());
    }

    #[test]
    fn mute_ledger_roundtrip_and_idempotent() {
        let store = Store::open_in_memory().expect("memory");
        store.mute_upsert(-100, 7, Some(11)).expect("插入");
        store.mute_upsert(-100, 7, Some(12)).expect("覆盖");
        store.mute_upsert(-100, 9, None).expect("插入");
        store.mute_upsert(-200, 3, None).expect("别的群");
        assert_eq!(store.mutes_for_chat(-100).expect("查"), vec![7, 9]);
        assert_eq!(
            store.all_mutes().expect("全量"),
            vec![(-200, 3), (-100, 7), (-100, 9)]
        );
        store.mute_clear(-100, 7).expect("销账");
        assert_eq!(store.mutes_for_chat(-100).expect("查"), vec![9]);
        store.mute_clear(-100, 7).expect("重复销账不报错");
    }

    #[test]
    fn game_config_is_frozen_and_survives_reload() {
        let dir = std::env::temp_dir().join(format!("ww-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("db.sqlite");
        let frozen = r#"{"sheriff":{"enabled":true},"pk":{"enabled":false}}"#;
        {
            let store = Store::open(&path).expect("open");
            assert!(
                store
                    .save_game_config("g1", 1, frozen)
                    .expect("first write"),
                "首次写入返回 true"
            );
            assert!(
                !store
                    .save_game_config("g1", 1, r#"{"sheriff":{"enabled":false}}"#)
                    .expect("second write"),
                "已有快照不得被覆盖"
            );
            assert_eq!(
                store.game_config("g1").expect("read").unwrap().config_json,
                frozen
            );
            assert!(store.game_config("old").expect("missing").is_none());
            assert!(store.save_game_config("bad", 1, "not json").is_err());
        }
        let store = Store::open(&path).expect("reopen");
        let got = store.game_config("g1").expect("read").expect("存在");
        assert_eq!(got.schema_version, 1);
        assert_eq!(got.config_json, frozen, "重启后原样读回");
        // 新库带 schema 版本，且旧库打开后会补写版本。
        let version: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, i64::from(SCHEMA_VERSION));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn game_runtime_roundtrip_keeps_preflight_unknown() {
        let store = Store::open_in_memory().expect("store");
        assert!(store.game_runtime("g1").expect("none").is_none());
        let runtime = GameRuntime {
            exempt_seats: vec![0, 2],
            dm_ok_users: vec![17, 42],
            dm_preflight: Some(false),
            ..GameRuntime::default()
        };
        store.save_game_runtime("g1", &runtime).expect("save");
        assert_eq!(store.game_runtime("g1").expect("read"), Some(runtime));
        let unknown = GameRuntime {
            exempt_seats: vec![3],
            dm_ok_users: vec![],
            dm_preflight: None,
            ..GameRuntime::default()
        };
        store
            .save_game_runtime("g1", &unknown)
            .expect("save unknown");
        let got = store.game_runtime("g1").expect("read").unwrap();
        assert_eq!(got.dm_preflight, None, "NULL 读回必须是 None 而不是 false");
        assert_eq!(got.exempt_seats, vec![3]);
    }

    #[test]
    fn game_runtime_roundtrip_keeps_voice_snapshots() {
        let store = Store::open_in_memory().expect("store");
        let mut voice_snapshots = BTreeMap::new();
        voice_snapshots.insert(
            "17".to_string(),
            serde_json::json!({
                "restricted": {
                    "can_send_messages": true,
                    "can_send_photos": false
                }
            }),
        );
        voice_snapshots.insert("42".to_string(), serde_json::json!("group_default"));
        let runtime = GameRuntime {
            voice_snapshots,
            snapshot_missing_users: vec![42],
            round_no: 7,
            speech_log: vec!["2 号：我先发言".to_string(), "5 号：我听到了".to_string()],
            ..GameRuntime::default()
        };
        store
            .save_game_runtime("g1", &runtime)
            .expect("save snapshots");
        assert_eq!(store.game_runtime("g1").expect("read"), Some(runtime));
    }

    #[test]
    fn old_v1_runtime_table_gains_snapshot_columns() {
        let dir = std::env::temp_dir().join(format!("ww-runtime-v1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("db.sqlite");
        {
            let conn = rusqlite::Connection::open(&path).expect("raw db");
            conn.execute_batch(
                "CREATE TABLE game_runtime (
                     game_id TEXT PRIMARY KEY,
                     exempt TEXT NOT NULL DEFAULT '[]',
                     dm_ok TEXT NOT NULL DEFAULT '[]',
                     dm_preflight INTEGER,
                     updated_at INTEGER NOT NULL DEFAULT (unixepoch())
                 );
                 INSERT INTO game_runtime (game_id) VALUES ('old');
                 PRAGMA user_version = 1;",
            )
            .expect("old schema");
        }
        let store = Store::open(&path).expect("open migrates");
        let old = store.game_runtime("old").expect("read old").expect("row");
        assert!(old.voice_snapshots.is_empty(), "旧库补列默认为空快照");
        assert!(old.snapshot_missing_users.is_empty());
        assert_eq!(old.round_no, 0, "旧库没有局次信息按 0，由主持层回退到 1");
        assert!(
            old.speech_log.is_empty(),
            "旧库没有发言簿，重启后按空 transcript"
        );
        let runtime = GameRuntime {
            voice_snapshots: [("7".to_string(), serde_json::json!("group_default"))]
                .into_iter()
                .collect(),
            snapshot_missing_users: vec![7],
            ..GameRuntime::default()
        };
        store
            .save_game_runtime("old", &runtime)
            .expect("save migrated");
        assert_eq!(store.game_runtime("old").expect("read"), Some(runtime));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_trace_seq_ignores_skipped_duplicates() {
        let store = Store::open_in_memory().expect("store");
        assert_eq!(store.max_trace_seq("g1").expect("empty"), 0);
        store.append_trace("g1", 1, "a").expect("trace1");
        store.append_trace("g1", 5, "e").expect("trace5");
        store.append_trace("g1", 5, "dup").expect("ignore dup");
        store.append_trace("g2", 9, "other").expect("other game");
        assert_eq!(store.max_trace_seq("g1").expect("max"), 5);
        assert_eq!(store.max_trace_seq("g2").expect("max2"), 9);
        assert_eq!(store.max_trace_seq("none").expect("none"), 0);
        store.delete("g1").expect("delete");
        assert_eq!(store.max_trace_seq("g1").expect("after delete"), 0);
    }

    #[test]
    fn purge_removes_attached_config_and_runtime() {
        let store = Store::open_in_memory().expect("store");
        let mut done = snap("finished", 4);
        done.game_id = "done".to_string();
        store.save(&done).expect("save");
        store.save_game_config("done", 1, "{}").expect("cfg");
        store
            .save_game_runtime("done", &GameRuntime::default())
            .expect("runtime");
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE games SET updated_at = unixepoch() - 40*86400 WHERE game_id='done'",
                [],
            )
            .expect("age");
        assert_eq!(store.purge_finished(30).expect("purge"), 1);
        assert!(store.game_config("done").expect("cfg").is_none());
        assert!(store.game_runtime("done").expect("runtime").is_none());
    }
}
