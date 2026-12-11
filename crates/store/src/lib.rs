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

use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, Connection};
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
}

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
    /// 动作历史 JSON（`Vec<werewolf_core::Action>`）。
    pub actions: String,
    /// 座位 → 用户 id 的映射 JSON。
    pub users: String,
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
        let conn = Connection::open(path)?;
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
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS games (
                 game_id   TEXT PRIMARY KEY,
                 chat      INTEGER NOT NULL,
                 board_id  TEXT NOT NULL,
                 phase     TEXT NOT NULL,
                 max_days  INTEGER NOT NULL,
                 day       INTEGER NOT NULL,
                 actions   TEXT NOT NULL,
                 users     TEXT NOT NULL,
                 updated_at INTEGER NOT NULL DEFAULT (unixepoch())
             );
             CREATE TABLE IF NOT EXISTS events (
                 seq     INTEGER NOT NULL,
                 game_id TEXT NOT NULL,
                 payload TEXT NOT NULL,
                 PRIMARY KEY (game_id, seq)
             );",
        )?;
        Ok(())
    }

    /// 写入/覆盖一局的快照。
    ///
    /// # Errors
    /// SQL 执行失败。
    pub fn save(&self, snapshot: &Snapshot) -> Result<(), StoreError> {
        self.conn.lock().expect("store lock").execute(
            "INSERT INTO games (game_id, chat, board_id, phase, max_days, day, actions, users, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, unixepoch())
             ON CONFLICT(game_id) DO UPDATE SET
                 chat = excluded.chat,
                 board_id = excluded.board_id,
                 phase = excluded.phase,
                 max_days = excluded.max_days,
                 day = excluded.day,
                 actions = excluded.actions,
                 users = excluded.users,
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
            "SELECT game_id, chat, board_id, phase, max_days, day, actions, users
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
            })
        })?;
        Ok(snapshot)
    }

    /// 未结束的局（`phase != 'finished'`），按更新时间倒序。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn unfinished(&self) -> Result<Vec<Snapshot>, StoreError> {
        let conn = self.conn.lock().expect("store lock");
        let mut stmt = conn.prepare(
            "SELECT game_id, chat, board_id, phase, max_days, day, actions, users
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
        self.conn.lock().expect("store lock").execute(
            "INSERT OR IGNORE INTO events (game_id, seq, payload) VALUES (?1, ?2, ?3)",
            params![game_id, seq, payload],
        )?;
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

    /// 删除一局（含事件）。
    ///
    /// # Errors
    /// SQL 失败。
    pub fn delete(&self, game_id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store lock");
        conn.execute("DELETE FROM events WHERE game_id = ?1", [game_id])?;
        conn.execute("DELETE FROM games WHERE game_id = ?1", [game_id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(phase: &str, day: u32) -> Snapshot {
        Snapshot {
            game_id: "g1".to_string(),
            chat: -100,
            board_id: "nine".to_string(),
            phase: phase.to_string(),
            max_days: 4,
            day,
            actions: "[]".to_string(),
            users: "{}".to_string(),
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
}
