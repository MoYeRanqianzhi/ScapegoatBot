//! SQLite 存储：连接、迁移、键值元数据、幂等表。
//!
//! 设计依据：设计 §2.2（IPC 幂等）、§6.4（节点与存储）、§8。
//!
//! 本模块提供底座：连接与 PRAGMA、迁移框架、`meta`（含密钥 canary）、
//! `control_inputs`（控制通道输入）与 `idempotency`（请求去重）。
//! VFS、消息索引、发送账本等表在各自阶段追加迁移，**只增不改**。

pub mod crypto;
pub(crate) mod envelope;
pub mod messages;

use jiff::{Timestamp, fmt::temporal::DateTimePrinter, tz::Offset};
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use tracing::debug;

use crypto::MasterKey;

/// 密钥 canary 的用途名；改动会导致已有数据库无法打开，必须与迁移版本一同升级。
const CANARY_PURPOSE: &str = "canary";
/// canary 的明文常量。
const CANARY_PLAINTEXT: &[u8] = b"scapegoat-bot/canary/v1";
/// canary 在 `meta` 表中的键名。
const CANARY_KEY: &str = "encryption.canary";

pub type EventAuditRow = (String, Option<String>, Option<u64>, Vec<u8>, String);

/// 迁移列表：`(版本号, 说明, SQL)`。只追加，不修改已发布条目。
const MIGRATIONS: &[(u32, &str, &str)] = &[
    (
        1,
        "phase0: meta, control_inputs, idempotency",
        r#"
    CREATE TABLE meta (
        key   TEXT PRIMARY KEY,
        value BLOB NOT NULL
    );

    -- 控制通道输入：CLI `chat` 持久化后作为 owner_context 注入（设计 §2.3）。
    CREATE TABLE control_inputs (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        text_enc   BLOB NOT NULL,
        actor      TEXT NOT NULL,
        created_at TEXT NOT NULL
    );

    -- IPC 幂等表：Chat / SetModel / SetEffort 带 idempotency_key，短期内重放返回原结果。
    CREATE TABLE idempotency (
        key        TEXT PRIMARY KEY,
        response   TEXT NOT NULL,
        created_at TEXT NOT NULL
    );
    "#,
    ),
    (
        2,
        "phase1: VFS nodes, chunks, read state",
        r#"
    -- 虚拟文件系统。`name` 是明文路径段（目录索引需要），内容单独加密。
    CREATE TABLE vfs_nodes (
        id           INTEGER PRIMARY KEY AUTOINCREMENT,
        parent_id    INTEGER REFERENCES vfs_nodes(id) ON DELETE CASCADE,
        name         TEXT NOT NULL,
        kind         TEXT NOT NULL,
        content_enc  BLOB,
        size         INTEGER NOT NULL DEFAULT 0,
        mime         TEXT,
        mode         INTEGER NOT NULL DEFAULT 420,
        version      INTEGER NOT NULL DEFAULT 1,
        origin_chat  TEXT,
        created_at   TEXT NOT NULL,
        updated_at   TEXT NOT NULL,
        hash         TEXT,
        trashed_at   TEXT,
        trash_origin TEXT
    );

    -- 同一目录下不重名；回收站内的节点不参与唯一约束（可以同名重建）。
    CREATE UNIQUE INDEX vfs_nodes_unique_name
        ON vfs_nodes(parent_id, name)
        WHERE trashed_at IS NULL;
    CREATE INDEX vfs_nodes_parent ON vfs_nodes(parent_id);
    CREATE INDEX vfs_nodes_trashed ON vfs_nodes(trashed_at);

    -- 二进制分块索引；密文在 blobs/<node_id>/<idx>，不存 SQLite。
    CREATE TABLE vfs_chunks (
        node_id INTEGER NOT NULL REFERENCES vfs_nodes(id) ON DELETE CASCADE,
        idx     INTEGER NOT NULL,
        offset  INTEGER NOT NULL,
        length  INTEGER NOT NULL,
        hash    TEXT NOT NULL,
        PRIMARY KEY (node_id, idx)
    );

    -- Read-before-Edit：全局单 agent，无会话维度。
    CREATE TABLE vfs_reads (
        node_id      INTEGER PRIMARY KEY REFERENCES vfs_nodes(id) ON DELETE CASCADE,
        version      INTEGER NOT NULL,
        content_hash TEXT,
        is_partial   INTEGER NOT NULL,
        read_at      TEXT NOT NULL
    );

    INSERT INTO vfs_nodes (id, parent_id, name, kind, size, version, created_at, updated_at)
    VALUES (1, NULL, '', 'dir', 0, 1, datetime('now'), datetime('now'));
    "#,
    ),
    (
        3,
        "phase2: security events",
        r#"
    -- 每次输入闸/输出闸判定都记一条；shadow 期用于校准阈值。
    CREATE TABLE security_events (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        checkpoint TEXT NOT NULL,
        allowed    INTEGER NOT NULL,
        score      REAL NOT NULL,
        backend    TEXT NOT NULL,
        reason     TEXT NOT NULL,
        created_at TEXT NOT NULL
    );
    CREATE INDEX security_events_created ON security_events(created_at);
    "#,
    ),
    (
        4,
        "phase3: message index, inbox state, cursors, outbound ledger",
        r#"
    -- JSONL 是事实来源，本表是可重建索引（设计 §8.2）。
    CREATE TABLE message_files (
        path       TEXT PRIMARY KEY,
        scope      TEXT NOT NULL,
        peer       INTEGER NOT NULL,
        month      TEXT NOT NULL,
        day        TEXT NOT NULL,
        count      INTEGER NOT NULL DEFAULT 0,
        bytes      INTEGER NOT NULL DEFAULT 0,
        updated_at TEXT NOT NULL
    );
    CREATE INDEX message_files_month ON message_files(scope, peer, month);

    CREATE TABLE messages (
        chat        TEXT NOT NULL,
        message_id  INTEGER NOT NULL,
        sender      TEXT NOT NULL,
        ts          TEXT NOT NULL,
        day         TEXT NOT NULL,
        file_path   TEXT NOT NULL,
        line_no     INTEGER NOT NULL,
        reply_to    INTEGER,
        is_self     INTEGER NOT NULL,
        -- 已废弃：断线补消息在 0.2 删除，列保留只因迁移不能改；新行恒为默认值 0。
        backfilled  INTEGER NOT NULL DEFAULT 0,
        recalled    INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (chat, message_id)
    );
    CREATE INDEX messages_chat_ts ON messages(chat, ts);
    CREATE INDEX messages_day ON messages(day);

    -- 收件箱状态：unread / read / dismissed。
    CREATE TABLE inbox_state (
        chat       TEXT NOT NULL,
        message_id INTEGER NOT NULL,
        state      TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        PRIMARY KEY (chat, message_id)
    );
    CREATE INDEX inbox_state_state ON inbox_state(state);

    -- 断线补消息的双轨游标。
    CREATE TABLE chat_cursors (
        chat            TEXT PRIMARY KEY,
        last_message_id INTEGER NOT NULL,
        last_ts         TEXT NOT NULL,
        updated_at      TEXT NOT NULL
    );

    -- 发送账本：先登记再发送，未确认的发送重启后先查账本与历史。
    CREATE TABLE outbound_intents (
        id         TEXT PRIMARY KEY,
        chat       TEXT NOT NULL,
        intent     TEXT NOT NULL,
        status     TEXT NOT NULL,
        message_id INTEGER,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    );
    CREATE INDEX outbound_intents_chat ON outbound_intents(chat, status);
    "#,
    ),
    (
        5,
        "phase3: transcript segments, turn buffer, checkpoints",
        // 其中的 `compaction_checkpoints` 已由迁移 14 删除。已发布的迁移不改，保留原样。
        r#"
    -- transcript 分段索引；事实来源是 sessions/*.jsonl，本表可重建。
    CREATE TABLE transcript_files (
        file          TEXT PRIMARY KEY,
        file_id       TEXT NOT NULL,
        prev_file     TEXT,
        base_seq      INTEGER NOT NULL DEFAULT 0,
        started_at    TEXT NOT NULL,
        ended_at      TEXT,
        message_count INTEGER NOT NULL DEFAULT 0,
        bytes         INTEGER NOT NULL DEFAULT 0,
        pruned_at     TEXT
    );
    CREATE INDEX transcript_files_started ON transcript_files(started_at);

    -- 回合缓冲：assistant/tool 块在回合结束时才提交到分段。
    CREATE TABLE turn_buffer (
        turn_id TEXT NOT NULL,
        seq     INTEGER NOT NULL,
        line    TEXT NOT NULL,
        state   TEXT NOT NULL,
        PRIMARY KEY (turn_id, seq)
    );

    -- 压缩检查点；压缩成功后写入。
    CREATE TABLE compaction_checkpoints (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        from_file  TEXT NOT NULL,
        summary_enc BLOB NOT NULL,
        created_at TEXT NOT NULL
    );
    "#,
    ),
    (
        6,
        "memory entries",
        // 已由迁移 13 删除：只有当时的 `Memory` 工具写它。已发布的迁移不改，保留原样。
        r#"
    CREATE TABLE memory_entries (
        slug        TEXT PRIMARY KEY,
        path        TEXT NOT NULL,
        kind        TEXT NOT NULL,
        source      TEXT NOT NULL,
        observed_at TEXT NOT NULL,
        updated_at  TEXT NOT NULL
    );
    CREATE INDEX memory_entries_kind ON memory_entries(kind);
    "#,
    ),
    (
        7,
        "skill usage",
        // 技能使用记录；curator 只归档长期未用技能，不删除。
        r#"
    CREATE TABLE skill_usage (
        name      TEXT PRIMARY KEY,
        last_used TEXT NOT NULL,
        uses      INTEGER NOT NULL
    );
    "#,
    ),
    (
        8,
        "transcript scopes",
        // transcript_files.scope 仅为旧数据保留；新写入恒为 shared。
        r#"
    ALTER TABLE transcript_files ADD COLUMN scope TEXT NOT NULL DEFAULT 'shared';
    CREATE INDEX transcript_files_scope ON transcript_files(scope, started_at);
    "#,
    ),
    (
        9,
        "turn buffer scopes",
        // 崩溃恢复必须知道未提交回合属于哪条 transcript 链；旧行归入 shared。
        r#"
    ALTER TABLE turn_buffer ADD COLUMN scope TEXT NOT NULL DEFAULT 'shared';
    CREATE INDEX turn_buffer_scope ON turn_buffer(scope, state);
    "#,
    ),
    (
        10,
        "gate approvals",
        // 只持久化参数哈希，不保存消息原文；重启后已批准的请求仍可消费一次。
        r#"
    CREATE TABLE gate_approvals (
        id              TEXT PRIMARY KEY,
        action          TEXT NOT NULL,
        summary         TEXT NOT NULL,
        params_hash     TEXT NOT NULL,
        nonce           TEXT NOT NULL,
        status          TEXT NOT NULL,
        created_at      INTEGER NOT NULL,
        approved_until  INTEGER
    );
    CREATE INDEX gate_approvals_nonce ON gate_approvals(nonce, status);
    "#,
    ),
    (
        11,
        "media origins",
        // 记录媒体第一次出现的 chat，用于阻止跨聊天搬运图片/文件。
        r#"
    CREATE TABLE media_origins (
        origin   TEXT PRIMARY KEY,
        chat     TEXT NOT NULL,
        seen_at  INTEGER NOT NULL
    );
    "#,
    ),
    (
        12,
        "event audit",
        r#"
    CREATE TABLE event_audit (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        kind        TEXT NOT NULL,
        chat        TEXT,
        actor       INTEGER,
        payload_enc BLOB NOT NULL,
        created_at  TEXT NOT NULL
    );
    CREATE INDEX event_audit_created ON event_audit(created_at);
    "#,
    ),
    (
        13,
        "drop memory entries",
        // `memory_entries` 是 `Memory` 工具维护的派生索引（slug、类型、来源）。工具删除后
        // 记忆由文件工具直接写，这张表不再有写入者，留着只会是一份过期的副本。
        // 它从来不是事实来源（`/MEMORY.md` 与 `/memory/*.md` 才是），删掉不丢数据。
        r#"
    DROP INDEX IF EXISTS memory_entries_kind;
    DROP TABLE IF EXISTS memory_entries;
    "#,
    ),
    (
        14,
        "drop compaction checkpoints",
        // `compaction_checkpoints` 是压缩摘要的副本（最近 20 条），只有写入、从来没有读它的
        // 代码：摘要的权威位置是新分段的首行（`[checkpoint summary | …]`），恢复与续聊都从那里
        // 读。表里的摘要还不受会话保留期约束：分段文件过期删掉了，它的摘要仍留在这里。
        // 删掉不丢数据。
        r#"
    DROP TABLE IF EXISTS compaction_checkpoints;
    "#,
    ),
];

/// 一条 gate 审批记录；参数只保存哈希。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateApprovalRow {
    pub id: String,
    pub action: String,
    pub summary: String,
    pub params_hash: String,
    pub nonce: String,
    pub status: String,
    pub created_at: i64,
    pub approved_until: Option<i64>,
}

/// 数据库句柄。
///
/// 用 `Mutex<Connection>` 而不是连接池：单实例、低频写入，锁竞争可以忽略；
/// 长事务（如百万级索引重建）在各自阶段用独立连接处理。
pub struct Database {
    conn: Mutex<Connection>,
}

impl Database {
    /// 打开（或创建）数据库并应用迁移。
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("cannot open database {}", path.display()))?;
        Self::from_connection(conn)
    }

    /// 内存数据库，供单元测试使用。
    pub fn open_in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    fn from_connection(conn: Connection) -> Result<Self> {
        // WAL + NORMAL：单进程写入下可靠性足够，避免每次提交都 fsync 拖慢消息落库。
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;

        let db = Self {
            conn: Mutex::new(conn),
        };
        db.apply_migrations()?;
        Ok(db)
    }

    /// 顺序应用未执行的迁移。
    fn apply_migrations(&self) -> Result<()> {
        let mut conn = self.lock();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                 version    INTEGER PRIMARY KEY,
                 applied_at TEXT NOT NULL
             );",
        )?;

        let applied: u32 = conn
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);

        for (version, description, sql) in MIGRATIONS {
            if *version <= applied {
                continue;
            }
            debug!(version, description, "applying database migration");
            let tx = conn.transaction()?;
            tx.execute_batch(sql)
                .with_context(|| format!("migration {version} ({description}) failed"))?;
            tx.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
                params![version, now_rfc3339()],
            )?;
            tx.commit()?;
        }
        Ok(())
    }

    /// 当前迁移版本，供 `sbot doctor` 与测试使用。
    pub fn schema_version(&self) -> Result<u32> {
        let conn = self.lock();
        Ok(conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )?)
    }

    /// 读取元数据。
    pub fn meta_get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// 记录一条原始 QQ 事件（payload 已加密）。
    pub fn record_event(
        &self,
        kind: &str,
        chat: Option<&str>,
        actor: Option<u64>,
        payload: &[u8],
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO event_audit (kind, chat, actor, payload_enc, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![kind, chat, actor.map(|a| a as i64), payload, now_rfc3339()],
        )?;
        Ok(())
    }

    /// 最近的事件审计行。
    pub fn recent_events(&self, limit: usize) -> Result<Vec<EventAuditRow>> {
        let conn = self.lock();
        let mut statement = conn.prepare(
            "SELECT kind, chat, actor, payload_enc, created_at FROM event_audit
             ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = statement.query_map(params![limit as u32], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get::<_, Option<i64>>(2)?.map(|value| value as u64),
                row.get(3)?,
                row.get(4)?,
            ))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// 写入元数据（覆盖）。
    pub fn meta_set(&self, key: &str, value: &[u8]) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// 写入/覆盖一条 gate 审批记录（只存参数哈希，不存原文）。
    pub fn save_gate_approval(&self, row: &GateApprovalRow) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO gate_approvals
             (id, action, summary, params_hash, nonce, status, created_at, approved_until)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
               status = excluded.status,
               approved_until = excluded.approved_until",
            params![
                row.id,
                row.action,
                row.summary,
                row.params_hash,
                row.nonce,
                row.status,
                row.created_at,
                row.approved_until
            ],
        )?;
        Ok(())
    }

    /// 读取全部 gate 审批记录（启动恢复用）。
    pub fn gate_approvals(&self) -> Result<Vec<GateApprovalRow>> {
        let conn = self.lock();
        let mut statement = conn.prepare(
            "SELECT id, action, summary, params_hash, nonce, status, created_at, approved_until
             FROM gate_approvals ORDER BY created_at ASC",
        )?;
        Ok(statement
            .query_map([], |row| {
                Ok(GateApprovalRow {
                    id: row.get(0)?,
                    action: row.get(1)?,
                    summary: row.get(2)?,
                    params_hash: row.get(3)?,
                    nonce: row.get(4)?,
                    status: row.get(5)?,
                    created_at: row.get(6)?,
                    approved_until: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?)
    }

    /// 删除一条 gate 审批记录。
    pub fn delete_gate_approval(&self, id: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute("DELETE FROM gate_approvals WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// 记录一次媒体来源（已有记录不覆盖）。
    pub fn record_media_origin(&self, origin: &str, chat: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO media_origins (origin, chat, seen_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(origin) DO NOTHING",
            params![origin, chat, unix_seconds(Timestamp::now())],
        )?;
        Ok(())
    }

    /// 媒体第一次出现的 chat；没有记录返回 `None`。
    pub fn media_origin(&self, origin: &str) -> Result<Option<String>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                "SELECT chat FROM media_origins WHERE origin = ?1",
                params![origin],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// 校验密钥与数据库匹配；首次打开时写入 canary。
    ///
    /// 密钥换错或数据被换过时，AEAD 解密失败，直接拒绝启动——
    /// 这比“打开后读到乱码再报错”更早、更明确。
    pub fn ensure_key(&self, key: &MasterKey) -> Result<()> {
        match self.meta_get(CANARY_KEY)? {
            None => {
                let sealed =
                    key.seal(CANARY_PURPOSE, CANARY_PURPOSE.as_bytes(), CANARY_PLAINTEXT)?;
                self.meta_set(CANARY_KEY, &sealed)?;
                debug!("encryption canary written");
                Ok(())
            }
            Some(sealed) => {
                let opened = key
                    .open(CANARY_PURPOSE, CANARY_PURPOSE.as_bytes(), &sealed)
                    .context("database was created with a different master key")?;
                if opened != CANARY_PLAINTEXT {
                    bail!("encryption canary does not match; refusing to open the database");
                }
                Ok(())
            }
        }
    }

    /// 查询幂等结果。
    pub fn idempotency_get(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                "SELECT response FROM idempotency WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// 记录幂等结果。
    pub fn idempotency_put(&self, key: &str, response: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO idempotency (key, response, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO NOTHING",
            params![key, response, now_rfc3339()],
        )?;
        Ok(())
    }

    /// 取得连接锁。
    ///
    /// VFS 等模块需要自己控制事务边界；单连接 + 单互斥锁保证写路径串行，
    /// 这比按节点加锁更简单，也消除了写写冲突。调用方必须在同一作用域内完成事务。
    pub fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("database mutex poisoned")
    }

    /// 写入一条控制通道输入，返回自增 id。
    pub fn insert_control_input(&self, text_enc: &[u8], actor: &str) -> Result<i64> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO control_inputs (text_enc, actor, created_at) VALUES (?1, ?2, ?3)",
            params![text_enc, actor, now_rfc3339()],
        )?;
        Ok(conn.last_insert_rowid())
    }
}

/// 校验 canary（`sbot doctor` 只读路径使用）。
pub fn verify_canary(key: &MasterKey, sealed: &[u8]) -> bool {
    key.open(CANARY_PURPOSE, CANARY_PURPOSE.as_bytes(), sealed)
        .map(|plain| plain == CANARY_PLAINTEXT)
        .unwrap_or(false)
}

/// RFC 3339 UTC 时间戳，所有 `created_at` 统一用这个格式。
pub fn now_rfc3339() -> String {
    format_rfc3339(Timestamp::now())
}

/// 数据库及明文信封用 `+00:00` 而不是 `Z`；一些 SQLite 查询按字符串排序或比较。
pub(crate) fn format_rfc3339(timestamp: Timestamp) -> String {
    format_rfc3339_with_offset(timestamp, Offset::UTC)
}

pub(crate) fn format_rfc3339_with_offset(timestamp: Timestamp, offset: Offset) -> String {
    DateTimePrinter::new()
        .precision(Some(timestamp_precision(timestamp)))
        .timestamp_with_offset_to_string(&timestamp, offset)
}

/// 小数秒按旧格式写成整组毫秒、微秒或纳秒；不逐位精简尾零。
pub(crate) fn timestamp_precision(timestamp: Timestamp) -> u8 {
    let nanos = timestamp.subsec_nanosecond();
    if nanos == 0 {
        0
    } else if nanos % 1_000_000 == 0 {
        3
    } else if nanos % 1_000 == 0 {
        6
    } else {
        9
    }
}

/// 会话和消息的文件 id 保留相同的 UTC 前缀；不能把它当作同一秒内的排序键。
pub(crate) fn file_id_timestamp(timestamp: Timestamp) -> String {
    let format = match timestamp_precision(timestamp) {
        0 => "%Y%m%dT%H%M%SZ",
        3 => "%Y%m%dT%H%M%S%.3fZ",
        6 => "%Y%m%dT%H%M%S%.6fZ",
        _ => "%Y%m%dT%H%M%S%.9fZ",
    };
    timestamp.strftime(format).to_string()
}

/// 回合缓冲与隔离文件总是用恰好三位小数秒，整秒也保留 `.000`。
pub(crate) fn file_timestamp_millis(timestamp: Timestamp) -> String {
    timestamp.strftime("%Y%m%dT%H%M%S%.3fZ").to_string()
}

/// Unix 整数时间向下取整，不能把纪元前的零头截到下一秒或下一毫秒。
pub(crate) fn unix_seconds(timestamp: Timestamp) -> i64 {
    timestamp.as_second() - i64::from(timestamp.subsec_nanosecond() < 0)
}

pub(crate) fn unix_millis(timestamp: Timestamp) -> i64 {
    timestamp.as_millisecond() - i64::from(timestamp.subsec_nanosecond() % 1_000_000 < 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_retains_offsets_and_precision_in_storage() {
        for (utc, z, offset) in [
            (
                "2026-11-28T13:36:06+00:00",
                "2026-11-28T13:36:06Z",
                "2026-11-28T19:06:06+05:30",
            ),
            (
                "2026-11-28T13:36:06.120+00:00",
                "2026-11-28T13:36:06.120Z",
                "2026-11-28T19:06:06.120+05:30",
            ),
            (
                "2026-11-28T13:36:06.123450+00:00",
                "2026-11-28T13:36:06.123450Z",
                "2026-11-28T19:06:06.123450+05:30",
            ),
            (
                "2026-11-28T13:36:06.123456789+00:00",
                "2026-11-28T13:36:06.123456789Z",
                "2026-11-28T19:06:06.123456789+05:30",
            ),
        ] {
            let time: Timestamp = z.parse().unwrap();
            assert_eq!(format_rfc3339(time), utc);
            assert_eq!(utc.parse::<Timestamp>().unwrap(), time);
            assert_eq!(offset.parse::<Timestamp>().unwrap(), time);
        }
    }

    #[test]
    fn filenames_keep_legacy_date_and_fraction_shapes() {
        let base = "2026-11-28T13:36:06Z";
        for (time, id, millis) in [
            (base, "20261128T133606Z", "20261128T133606.000Z"),
            (
                "2026-11-28T13:36:06.120Z",
                "20261128T133606.120Z",
                "20261128T133606.120Z",
            ),
            (
                "2026-11-28T13:36:06.123450Z",
                "20261128T133606.123450Z",
                "20261128T133606.123Z",
            ),
            (
                "2026-11-28T13:36:06.123456789Z",
                "20261128T133606.123456789Z",
                "20261128T133606.123Z",
            ),
        ] {
            let time = time.parse().unwrap();
            assert_eq!(file_id_timestamp(time), id);
            assert_eq!(file_timestamp_millis(time), millis);
        }
        let time: Timestamp = base.parse().unwrap();
        assert_eq!(
            time.strftime("%Y%m%d-%H%M%S").to_string(),
            "20261128-133606"
        );
        assert_eq!(
            time.strftime("%Y%m%dT%H%M%SZ").to_string(),
            "20261128T133606Z"
        );
        let local = time.in_tz("Asia/Shanghai").unwrap();
        assert_eq!(
            local.strftime("%Y%m%dT%H%M%S").to_string(),
            "20261128T213606"
        );
        assert_eq!(
            local.strftime("%Y-%m-%d %H:%M:%S").to_string(),
            "2026-11-28 21:36:06"
        );
    }

    #[test]
    fn persisted_unix_seconds_and_millis_floor_fractional_instants() {
        let instant = "2026-11-28T13:36:06.123456789Z".parse().unwrap();
        assert_eq!(unix_seconds(instant), 1_795_872_966);
        assert_eq!(unix_millis(instant), 1_795_872_966_123);
        let before_epoch = "1969-12-31T23:59:59.999999999Z".parse().unwrap();
        assert_eq!(unix_seconds(before_epoch), -1);
        assert_eq!(unix_millis(before_epoch), -1);
    }

    fn key() -> MasterKey {
        MasterKey::from_bytes([3u8; 32])
    }

    #[test]
    fn migrations_apply_and_are_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sbot.db");

        let db = Database::open(&path).unwrap();
        let version = db.schema_version().unwrap();
        assert_eq!(version, MIGRATIONS.last().unwrap().0);
        drop(db);

        // 第二次打开不应重复执行迁移或报错。
        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), version);
    }

    /// 手工建一个停在 `version` 的数据库：依次执行到那一版为止的迁移并登记版本。
    fn database_at(path: &Path, version: u32) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                 version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
        )
        .unwrap();
        for (applied, _, sql) in MIGRATIONS
            .iter()
            .filter(|(applied, _, _)| *applied <= version)
        {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, 'then')",
                params![applied],
            )
            .unwrap();
        }
        conn
    }

    /// `sqlite_master` 里叫这个名字的对象（表或索引）有几个。
    fn objects_named(db: &Database, name: &str) -> i64 {
        db.lock()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = ?1",
                params![name],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// 迁移 13 删除 `memory_entries`：从 v12（表里有数据）升级后表不存在，其他表不受影响。
    #[test]
    fn migration_13_drops_memory_entries_from_an_existing_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sbot.db");
        database_at(&path, 12)
            .execute(
                "INSERT INTO memory_entries (slug, path, kind, source, observed_at, updated_at)
                 VALUES ('a', '/memory/a.md', 'user', 'self', '', '')",
                [],
            )
            .unwrap();

        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), MIGRATIONS.last().unwrap().0);
        assert_eq!(objects_named(&db, "memory_entries"), 0);
        assert_eq!(objects_named(&db, "memory_entries_kind"), 0);
        assert_eq!(objects_named(&db, "event_audit"), 1);
    }

    /// 迁移 14 删除 `compaction_checkpoints`：从 v13（表里有数据）升级后表不存在，同一条迁移
    /// 建的另外两张表不受影响。
    #[test]
    fn migration_14_drops_compaction_checkpoints_from_an_existing_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sbot.db");
        database_at(&path, 13)
            .execute(
                "INSERT INTO compaction_checkpoints (from_file, summary_enc, created_at)
                 VALUES ('a.jsonl', x'00', 'then')",
                [],
            )
            .unwrap();

        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), MIGRATIONS.last().unwrap().0);
        assert_eq!(objects_named(&db, "compaction_checkpoints"), 0);
        assert_eq!(objects_named(&db, "transcript_files"), 1);
        assert_eq!(objects_named(&db, "turn_buffer"), 1);
    }

    #[test]
    fn meta_roundtrip_and_overwrite() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.meta_get("k").unwrap(), None);
        db.meta_set("k", b"one").unwrap();
        assert_eq!(db.meta_get("k").unwrap().as_deref(), Some(&b"one"[..]));
        db.meta_set("k", b"two").unwrap();
        assert_eq!(db.meta_get("k").unwrap().as_deref(), Some(&b"two"[..]));
    }

    #[test]
    fn canary_accepts_same_key_and_rejects_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sbot.db");

        let db = Database::open(&path).unwrap();
        db.ensure_key(&key()).unwrap();
        drop(db);

        let db = Database::open(&path).unwrap();
        db.ensure_key(&key()).unwrap();

        let other = MasterKey::from_bytes([9u8; 32]);
        let error = db.ensure_key(&other).unwrap_err().to_string();
        assert!(error.contains("different master key"));
    }

    #[test]
    fn idempotency_roundtrip() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.idempotency_get("abc").unwrap(), None);
        db.idempotency_put("abc", "{\"ok\":true}").unwrap();
        assert_eq!(
            db.idempotency_get("abc").unwrap().as_deref(),
            Some("{\"ok\":true}")
        );
        // 重复写入不覆盖原结果。
        db.idempotency_put("abc", "{\"ok\":false}").unwrap();
        assert_eq!(
            db.idempotency_get("abc").unwrap().as_deref(),
            Some("{\"ok\":true}")
        );
    }

    #[test]
    fn control_input_gets_incrementing_ids() {
        let db = Database::open_in_memory().unwrap();
        let first = db.insert_control_input(b"x", "cli").unwrap();
        let second = db.insert_control_input(b"y", "cli").unwrap();
        assert_eq!(second, first + 1);
    }

    #[test]
    fn event_audit_roundtrips() {
        let db = Database::open_in_memory().unwrap();
        db.record_event("notice:poke", Some("group:1"), Some(42), b"sealed")
            .unwrap();
        let rows = db.recent_events(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "notice:poke");
        assert_eq!(rows[0].1.as_deref(), Some("group:1"));
        assert_eq!(rows[0].2, Some(42));
        assert_eq!(rows[0].3, b"sealed");
    }
}
