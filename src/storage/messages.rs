//! 消息归档：按群/私聊、月、日写入加密 JSONL，SQLite 只做可重建索引。
//!
//! 设计依据：设计 §8.2 / §8.3。
//!
//! 物理布局：
//! ```text
//! messages/groups/<gid>/<YYYY-MM>/<DD>.jsonl
//! messages/private/<qq>/<YYYY-MM>/<DD>.jsonl
//! ```
//! 首行是明文文件头：`{v, kind:"header", scope, peer_id, date, encryption, created_at, file_id}`。
//! 之后每行是一条消息：
//! ```text
//! {"v":1,"kind":"message","id":55555,"ts":"...","scope":"groups","peer_id":123,
//!  "sender":"10001","nonce":"<base64>","ct":"<base64>"}
//! ```
//! AAD 绑定 `message:<scope>:<peer>:<id>:<file_id>:<line_no>`，
//! 因此行被移动、复制到别的文件或改行号都会解密失败；`id` 在明文里，
//! 索引可以在没有数据库时从 JSONL 完整重建。
//!
//! 过滤器是准入门：被拒消息根本不会走到这里。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use jiff::{SignedDuration, Timestamp, ZonedDateTime, tz::TimeZone};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::warn;

use crate::chat::ChatId;
use crate::config::EncryptionMode;
use crate::qq::event::QqMessage;
use crate::storage::crypto::MasterKey;
use crate::storage::envelope;
use crate::storage::{Database, file_id_timestamp, format_rfc3339, now_rfc3339, unix_seconds};

/// 行格式版本。
const LINE_VERSION: u32 = 1;

/// 收件箱状态（设计 §8.4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxState {
    Unread,
    Read,
    Dismissed,
}

mod codec;
mod index;
mod outbox;
mod retention;

impl InboxState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Unread => "unread",
            Self::Read => "read",
            Self::Dismissed => "dismissed",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "unread" => Self::Unread,
            "read" => Self::Read,
            "dismissed" => Self::Dismissed,
            _ => return None,
        })
    }
}

/// 清理报告。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub removed_files: u64,
    pub removed_messages: u64,
    pub freed_bytes: u64,
}

/// 消息存储。
pub struct MessageStore {
    db: Arc<Database>,
    key: Arc<MasterKey>,
    /// 数据根目录（`[storage].path`），其下是 `messages/`。
    root: PathBuf,
    /// `max_message_bytes`；0 = 不限制。
    max_bytes: u64,
    /// 与 `[storage].encryption` 一致；`none` 只用于调试。
    encryption: EncryptionMode,
    /// 串行化写入，同时缓存每个日文件的 `(字节长度, 下一行的物理行号)`。
    ///
    /// 行号进入每行的 AAD，必须等于它在文件里的物理位置。以前行号按索引里的
    /// 已提交条数计算：文件写成功、索引事务失败一次，之后同一天的行号就全部错位，
    /// 连重建索引都修不好。现在行号只看文件本身；缓存的长度与磁盘不一致时重新数。
    append_lock: Mutex<HashMap<PathBuf, (u64, usize)>>,
    /// 按年龄清理旧月份；0 = 只按配额。
    retention_days: u32,
}

/// 日文件下一条消息的物理行号，以及当时的文件长度。
///
/// 缓存的长度与磁盘一致时直接用缓存；否则数一遍换行。文件末尾没有换行说明上次写到
/// 一半，先补一个换行让残行自成一行，新消息才不会粘在它后面。
fn next_line(cache: &mut HashMap<PathBuf, (u64, usize)>, path: &Path) -> Result<(u64, usize)> {
    let length = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    if let Some(&(cached, next)) = cache.get(path)
        && cached == length
    {
        return Ok((length, next));
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", path.display())),
    };
    let mut count = bytes.iter().filter(|byte| **byte == b'\n').count();
    let mut length = bytes.len() as u64;
    if bytes.last().is_some_and(|byte| *byte != b'\n') {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        file.write_all(b"\n")?;
        file.flush()?;
        count += 1;
        length += 1;
    }
    cache.insert(path.to_path_buf(), (length, count));
    Ok((length, count))
}

/// 一行消息落在了哪里：登记索引时用。
struct Placement<'a> {
    /// 日文件相对数据根目录的路径（`messages/<scope>/<peer>/<月>/<日>.jsonl`）。
    relative: &'a str,
    /// 会话类型目录：`groups` / `private`。
    scope: &'a str,
    /// 群号或对端 QQ。
    peer: u64,
    /// `YYYY-MM`。
    month: &'a str,
    /// `YYYY-MM-DD`。
    date: &'a str,
    /// 这一行在文件里的物理行号（文件头是第 0 行）。
    line_no: usize,
    /// 这一行的字节数（含换行），计入配额。
    bytes: usize,
}

impl MessageStore {
    /// 打开存储并确保目录存在。
    pub(crate) fn open(
        db: Arc<Database>,
        key: Arc<MasterKey>,
        root: PathBuf,
        max_bytes: u64,
        encryption: EncryptionMode,
    ) -> Result<Self> {
        std::fs::create_dir_all(root.join("messages"))
            .with_context(|| format!("cannot create {}", root.join("messages").display()))?;
        Ok(Self {
            db,
            key,
            root,
            max_bytes,
            encryption,
            append_lock: Mutex::new(HashMap::new()),
            retention_days: 0,
        })
    }

    /// 设置按年龄清理的天数（0 = 关闭）；启动时也可调用 [`Self::enforce_retention`]。
    pub(crate) fn with_retention_days(mut self, days: u32) -> Self {
        self.retention_days = days;
        self
    }

    /// 追加一条消息；已存在（同 chat + message_id）时返回 `false`。
    ///
    /// 返回 `true` 表示新写入，调用方才应触发去抖与回合。
    pub(crate) fn append(&self, message: &QqMessage) -> Result<bool> {
        let mut lines = self
            .append_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let conn = self.db.lock();
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM messages WHERE chat = ?1 AND message_id = ?2",
                params![message.chat.to_string(), message.message_id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if exists {
            return Ok(false);
        }
        drop(conn);

        let (scope, peer) = scope_peer(&message.chat)?;
        // 超配额时先清理最旧的完整月份，再写入。
        self.make_room()?;

        let local = message.time.to_zoned_datetime(TimeZone::system());
        let month = local.strftime("%Y-%m").to_string();
        let day_number = local.strftime("%d").to_string();
        let date = local.strftime("%Y-%m-%d").to_string();
        let relative = format!("messages/{scope}/{peer}/{month}/{day_number}.jsonl");
        let path = self.root.join(&relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let file_id = self.ensure_header(&path, scope, peer, &date)?;
        // 文件头占第 0 行，消息从第 1 行开始；行号就是写入前文件里的行数。
        let (length, line_no) = next_line(&mut lines, &path)?;
        let line = self.encode_line(message, scope, peer, &file_id, line_no)?;
        let written = {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .with_context(|| format!("cannot open {}", path.display()))?;
            file.write_all(line.as_bytes()).and_then(|()| file.flush())
        };
        match written {
            Ok(()) => {
                lines.insert(path.clone(), (length + line.len() as u64, line_no + 1));
            }
            Err(error) => {
                // 可能写了一半：丢掉缓存，下次按磁盘重新数（并修复残行）。
                lines.remove(&path);
                return Err(error.into());
            }
        }
        // 索引写在文件之后。索引写不进去时把刚写的那一行截掉：留着它，这条消息再投递一次
        // 会通过上面的去重检查（索引里没有它），在文件里再写一行。进程恰好死在两步之间时
        // 那一行会留下来，由 `rebuild_index` 补进索引。
        let placement = Placement {
            relative: &relative,
            scope,
            peer,
            month: &month,
            date: &date,
            line_no,
            bytes: line.len(),
        };
        if let Err(error) = self.index_appended(message, &placement) {
            let truncated = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_len(length));
            match truncated {
                Ok(()) => {
                    lines.insert(path, (length, line_no));
                }
                Err(truncate_error) => {
                    // 截不掉就按磁盘重新数行号；那一行等 `rebuild_index` 收进索引。
                    lines.remove(&path);
                    warn!(%truncate_error, file = %relative, "cannot remove a message line whose index entry failed");
                }
            }
            return Err(error);
        }
        Ok(true)
    }

    /// 把刚写进文件的一行登记进索引：`messages`、收件箱状态、文件的条数与字节数、媒体来源，
    /// 在一个事务里。
    fn index_appended(&self, message: &QqMessage, placement: &Placement<'_>) -> Result<()> {
        let now = now_rfc3339();
        let mut conn = self.db.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO messages
                (chat, message_id, sender, ts, day, file_path, line_no, reply_to, is_self)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(chat, message_id) DO NOTHING",
            params![
                message.chat.to_string(),
                message.message_id,
                message.sender.label(),
                format_rfc3339(message.time),
                placement.date,
                placement.relative,
                placement.line_no as i64,
                message.reply_to,
                message.is_self as i32
            ],
        )?;
        // 自身消息一入库就是已读（它们不算未读、不出现在 `/inbox` 里）；其它消息默认未读。
        tx.execute(
            "INSERT INTO inbox_state (chat, message_id, state, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(chat, message_id) DO NOTHING",
            params![
                message.chat.to_string(),
                message.message_id,
                if message.is_self { "read" } else { "unread" },
                now
            ],
        )?;
        tx.execute(
            "INSERT INTO message_files (path, scope, peer, month, day, count, bytes, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7)
             ON CONFLICT(path) DO UPDATE SET
                count = message_files.count + 1,
                bytes = message_files.bytes + ?6,
                updated_at = excluded.updated_at",
            params![
                placement.relative,
                placement.scope,
                placement.peer as i64,
                placement.month,
                placement.date,
                placement.bytes as i64,
                now
            ],
        )?;
        let seen_at = unix_seconds(Timestamp::now());
        for origin in message.media_origins() {
            tx.execute(
                "INSERT INTO media_origins (origin, chat, seen_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(origin) DO NOTHING",
                params![origin, message.chat.to_string(), seen_at],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 按 message_id 找它所属的 chat；`get_msg` 没有 chat 参数时用它做范围校验。
    pub(crate) fn chat_for_message(&self, message_id: i64) -> Result<Option<ChatId>> {
        let conn = self.db.lock();
        let chat: Option<String> = conn
            .query_row(
                "SELECT chat FROM messages WHERE message_id = ?1 LIMIT 1",
                params![message_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(chat.and_then(|chat| ChatId::parse(&chat)))
    }

    /// 按 chat + message_id 读取消息。
    pub(crate) fn load(&self, chat: &ChatId, message_id: i64) -> Result<Option<QqMessage>> {
        let row: Option<(String, i64)> = {
            let conn = self.db.lock();
            conn.query_row(
                "SELECT file_path, line_no FROM messages WHERE chat = ?1 AND message_id = ?2",
                params![chat.to_string(), message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
        };
        let Some((file_path, line_no)) = row else {
            return Ok(None);
        };
        self.read_line(
            &self.root.join(file_path),
            line_no as usize,
            Some(message_id),
        )
    }

    /// 某天某 chat 的全部消息（按时间升序）。
    pub(crate) fn messages_for_day(&self, chat: &ChatId, day: &str) -> Result<Vec<QqMessage>> {
        self.load_indexed(
            "SELECT file_path, line_no, message_id FROM messages
             WHERE chat = ?1 AND day = ?2 ORDER BY ts ASC",
            params![chat.to_string(), day],
        )
    }

    /// 最近 N 条（按时间升序返回）。
    pub(crate) fn recent(&self, chat: &ChatId, limit: u32) -> Result<Vec<QqMessage>> {
        let mut messages = self.load_indexed(
            "SELECT file_path, line_no, message_id FROM messages
             WHERE chat = ?1 ORDER BY ts DESC LIMIT ?2",
            params![chat.to_string(), limit],
        )?;
        messages.reverse();
        Ok(messages)
    }

    /// 全部未读（可按 chat 过滤），按时间升序。
    pub(crate) fn unread(&self, chat: Option<&ChatId>) -> Result<Vec<QqMessage>> {
        match chat {
            Some(chat) => self.load_indexed(
                "SELECT m.file_path, m.line_no, m.message_id FROM messages m
                 JOIN inbox_state s ON s.chat = m.chat AND s.message_id = m.message_id
                 WHERE m.chat = ?1 AND s.state = 'unread'
                 ORDER BY m.ts ASC",
                params![chat.to_string()],
            ),
            None => self.load_indexed(
                "SELECT m.file_path, m.line_no, m.message_id FROM messages m
                 JOIN inbox_state s ON s.chat = m.chat AND s.message_id = m.message_id
                 WHERE s.state = 'unread'
                 ORDER BY m.ts ASC",
                params![],
            ),
        }
    }

    /// 每个来源的未读数。
    pub(crate) fn unread_counts(&self) -> Result<Vec<(ChatId, u64)>> {
        let conn = self.db.lock();
        let mut statement = conn.prepare(
            "SELECT chat, COUNT(*) FROM inbox_state WHERE state = 'unread'
             GROUP BY chat ORDER BY chat ASC",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(chat, count)| ChatId::parse(&chat).map(|chat| (chat, count)))
            .collect())
    }

    /// 查询某条消息的收件箱状态。
    pub(crate) fn state(&self, chat: &ChatId, message_id: i64) -> Result<Option<InboxState>> {
        let conn = self.db.lock();
        let raw: Option<String> = conn
            .query_row(
                "SELECT state FROM inbox_state WHERE chat = ?1 AND message_id = ?2",
                params![chat.to_string(), message_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw.as_deref().and_then(InboxState::parse))
    }

    /// 某个 chat 某一天全部消息的收件箱状态（`message_id` → 状态），一次查询取完。
    ///
    /// 本账号发出的消息入库时就是已读。没有状态记录的消息不出现在结果里。
    pub(crate) fn states_for_day(
        &self,
        chat: &ChatId,
        day: &str,
    ) -> Result<std::collections::HashMap<i64, InboxState>> {
        let conn = self.db.lock();
        let mut statement = conn.prepare(
            "SELECT s.message_id, s.state FROM inbox_state s
             JOIN messages m ON m.chat = s.chat AND m.message_id = s.message_id
             WHERE m.chat = ?1 AND m.day = ?2",
        )?;
        let rows = statement
            .query_map(params![chat.to_string(), day], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        // 认不出的状态字符串（理论上不会出现）按“没有状态”处理。
        Ok(rows
            .into_iter()
            .filter_map(|(id, state)| InboxState::parse(&state).map(|state| (id, state)))
            .collect())
    }

    /// 设置状态；`dismissed` 不会被后续 `read` 覆盖。
    pub(crate) fn set_state(
        &self,
        chat: &ChatId,
        message_id: i64,
        state: InboxState,
    ) -> Result<()> {
        let conn = self.db.lock();
        conn.execute(
            "INSERT INTO inbox_state (chat, message_id, state, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(chat, message_id) DO UPDATE SET
                state = CASE
                    WHEN inbox_state.state = 'dismissed' AND excluded.state = 'read' THEN 'dismissed'
                    ELSE excluded.state
                END,
                updated_at = excluded.updated_at",
            params![
                chat.to_string(),
                message_id,
                state.as_str(),
                now_rfc3339()
            ],
        )?;
        Ok(())
    }

    /// 批量标记已读；“内容进入上下文就算读过”。
    pub(crate) fn mark_read(&self, chat: &ChatId, ids: &[i64]) -> Result<usize> {
        let mut marked = 0;
        for id in ids {
            if self.state(chat, *id)? == Some(InboxState::Unread) {
                self.set_state(chat, *id, InboxState::Read)?;
                marked += 1;
            }
        }
        Ok(marked)
    }

    /// 批量忽略；返回实际忽略的条数。
    pub(crate) fn dismiss(&self, chat: &ChatId, ids: &[i64]) -> Result<usize> {
        let mut count = 0;
        for id in ids {
            self.set_state(chat, *id, InboxState::Dismissed)?;
            count += 1;
        }
        Ok(count)
    }

    /// 更新断线游标。
    pub(crate) fn set_cursor(&self, chat: &ChatId, message_id: i64, ts: &str) -> Result<()> {
        let conn = self.db.lock();
        conn.execute(
            "INSERT INTO chat_cursors (chat, last_message_id, last_ts, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(chat) DO UPDATE SET
                last_message_id = excluded.last_message_id,
                last_ts = excluded.last_ts,
                updated_at = excluded.updated_at",
            params![chat.to_string(), message_id, ts, now_rfc3339()],
        )?;
        Ok(())
    }

    /// 已知的最近活跃 chat（供断线重连补消息）。
    #[cfg(test)]
    pub(crate) fn known_chats(&self) -> Result<Vec<ChatId>> {
        let conn = self.db.lock();
        let mut statement = conn.prepare(
            "SELECT chat FROM chat_cursors UNION SELECT chat FROM messages GROUP BY chat",
        )?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows.iter().filter_map(|chat| ChatId::parse(chat)).collect())
    }

    /// 某 chat 有数据的月份（升序）。
    pub(crate) fn months(&self, chat: &ChatId) -> Result<Vec<String>> {
        let (scope, peer) = scope_peer(chat)?;
        let conn = self.db.lock();
        let mut statement = conn.prepare(
            "SELECT DISTINCT month FROM message_files
             WHERE scope = ?1 AND peer = ?2 ORDER BY month ASC",
        )?;
        Ok(statement
            .query_map(params![scope, peer as i64], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?)
    }

    /// 某 chat 某月有数据的日子（`DD`，升序）。
    pub(crate) fn days(&self, chat: &ChatId, month: &str) -> Result<Vec<String>> {
        let (scope, peer) = scope_peer(chat)?;
        let conn = self.db.lock();
        let mut statement = conn.prepare(
            "SELECT DISTINCT day FROM message_files
             WHERE scope = ?1 AND peer = ?2 AND month = ?3 ORDER BY day ASC",
        )?;
        Ok(statement
            .query_map(params![scope, peer as i64, month], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?)
    }

    /// 某个 scope（groups / private）下出现过的 peer。
    pub(crate) fn peers(&self, scope: &str) -> Result<Vec<u64>> {
        let conn = self.db.lock();
        let mut statement = conn.prepare(
            "SELECT DISTINCT peer FROM message_files WHERE scope = ?1 ORDER BY peer ASC",
        )?;
        Ok(statement
            .query_map(params![scope], |row| row.get::<_, u64>(0))?
            .collect::<Result<Vec<_>, _>>()?)
    }
}

/// QQ 归档路径中的 scope 与 peer；不能把别的渠道的数字 id 当成 QQ 号写入旧目录。
fn scope_peer(chat: &ChatId) -> Result<(&'static str, u64)> {
    let peer = chat
        .qq_id()
        .with_context(|| format!("{chat} is not a QQ chat"))?;
    let scope = if chat.is_group() { "groups" } else { "private" };
    Ok((scope, peer))
}

/// 读取文件头里的 `file_id`。
fn read_file_id(path: &Path) -> Result<Option<String>> {
    let file = std::fs::File::open(path)?;
    let Some(first) = BufReader::new(file).lines().next() else {
        return Ok(None);
    };
    let first = first?;
    let Ok(value) = serde_json::from_str::<Value>(&first) else {
        return Ok(None);
    };
    Ok(value
        .get("file_id")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

/// 文件 id 用 UTC 时间加随机后缀，不作排序键；整秒的 `Z` 反而排在同秒小数点之后。
/// 列表查 SQL 的 `ts`，分区和保留查本地日期或月份；这里的 id 绑定进加密行的 AAD。
fn new_file_id() -> String {
    let mut suffix = [0u8; 4];
    let _ = getrandom::fill(&mut suffix);
    format!(
        "{}-{}",
        file_id_timestamp(Timestamp::now()),
        hex::encode(suffix)
    )
}

/// 递归列出目录下的消息文件（`*.jsonl`），按路径排序。
///
/// 别的文件不算：系统或编辑器留在目录里的东西（`.DS_Store`、备份文件）不是消息文件，把它们
/// 数进去的话，磁盘上的文件数永远比索引多，每次启动都会白白重建一遍索引。
fn walk_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// 当前本地月份，供测试与状态展示。
pub fn current_month() -> String {
    ZonedDateTime::now().strftime("%Y-%m").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qq::event::Sender;
    use jiff::civil::date;

    fn store() -> (MessageStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let key = Arc::new(MasterKey::from_bytes([5u8; 32]));
        let store = MessageStore::open(
            db,
            key,
            dir.path().to_path_buf(),
            0,
            EncryptionMode::XChaCha20Poly1305,
        )
        .unwrap();
        (store, dir)
    }

    fn message(chat: &ChatId, id: i64, text: &str) -> QqMessage {
        QqMessage {
            message_id: id,
            chat: chat.clone(),
            sender: Sender {
                qq: Some(10001),
                nickname: "Alice".to_owned(),
                card: String::new(),
                role: "member".to_owned(),
            },
            time: date(2026, 10, 29)
                .at(21, 4, 3, 0)
                .to_zoned_datetime(TimeZone::system())
                .unwrap()
                .timestamp(),
            segments: vec![crate::qq::event::Segment::Text {
                text: text.to_owned(),
            }],
            reply_to: None,
            is_self: false,
            raw: Value::Null,
        }
    }

    // 原始明文归档行，分别含九位小数秒和越界年；ct 里的 time 才是读取的消息时间。
    const OLD_MESSAGE_LINE: &str = concat!(
        r#"{"ct":"eyJtZXNzYWdlX2lkIjoxLCJjaGF0Ijp7ImtpbmQiOiJncm91cCIsImlkIjo0Mn0sInNlbmRlciI6eyJxcSI6MTAwMDEsI"#,
        r#"m5pY2tuYW1lIjoiIiwiY2FyZCI6IiIsInJvbGUiOiIifSwidGltZSI6IjIwMjYtMTEtMjhUMTM6MzY6MDYuMTIzNDU2Nzg5WiIsI"#,
        r#"nNlZ21lbnRzIjpbeyJ0eXBlIjoidGV4dCIsInRleHQiOiJoZWxsbyBhcmNoaXZlIn1dLCJyZXBseV90byI6bnVsbCwiaXNfc2VsZ"#,
        r#"iI6ZmFsc2UsInJhdyI6eyJncm91cF9pZCI6NDIsIm1lc3NhZ2UiOlt7ImRhdGEiOnsidGV4dCI6ImhlbGxvIGFyY2hpdmUifSwid"#,
        r#"HlwZSI6InRleHQifV0sIm1lc3NhZ2VfaWQiOjEsIm1lc3NhZ2VfdHlwZSI6Imdyb3VwIiwicG9zdF90eXBlIjoibWVzc2FnZSIsI"#,
        r#"nNlbGZfaWQiOjEwMDAwLCJ0aW1lIjoxNzk1ODcyOTY2LCJ1c2VyX2lkIjoxMDAwMX19","id":1,"kind":"message","nonce""#,
        r#":"","peer_id":42,"scope":"groups","sender":"10001","ts":"2026-11-28T13:36:06.123456789+00:00","v":1}"#,
    );

    const UNUSABLE_TIME_LINE: &str = concat!(
        r#"{"ct":"eyJtZXNzYWdlX2lkIjoyLCJjaGF0Ijp7ImtpbmQiOiJncm91cCIsImlkIjo0Mn0sInNlbmRlciI6eyJxcSI6MTAwMDEsI"#,
        r#"m5pY2tuYW1lIjoiIiwiY2FyZCI6IiIsInJvbGUiOiIifSwidGltZSI6IisxMDAwMC0wMS0wMVQwMDowMDowMFoiLCJzZWdtZW50c"#,
        r#"yI6W3sidHlwZSI6InRleHQiLCJ0ZXh0IjoiaGVsbG8gYXJjaGl2ZSJ9XSwicmVwbHlfdG8iOm51bGwsImlzX3NlbGYiOmZhbHNlL"#,
        r#"CJyYXciOnsiZ3JvdXBfaWQiOjQyLCJtZXNzYWdlIjpbeyJkYXRhIjp7InRleHQiOiJoZWxsbyBhcmNoaXZlIn0sInR5cGUiOiJ0Z"#,
        r#"Xh0In1dLCJtZXNzYWdlX2lkIjoyLCJtZXNzYWdlX3R5cGUiOiJncm91cCIsInBvc3RfdHlwZSI6Im1lc3NhZ2UiLCJzZWxmX2lkI"#,
        r#"joxMDAwMCwidGltZSI6MjUzNDAyMzAwODAwLCJ1c2VyX2lkIjoxMDAwMX19","id":2,"kind":"message","nonce":"","pee"#,
        r#"r_id":42,"scope":"groups","sender":"10001","ts":"+10000-01-01T00:00:00+00:00","v":1}"#,
    );

    fn plaintext_archive() -> (MessageStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let key = Arc::new(MasterKey::from_bytes([5u8; 32]));
        let store =
            MessageStore::open(db, key, dir.path().to_path_buf(), 0, EncryptionMode::None).unwrap();
        (store, dir)
    }

    #[test]
    fn qq_archive_paths_headers_aad_and_index_are_byte_stable() {
        let (store, dir) = store();
        for (chat, chat_text, relative, header_fields, aad_prefix) in [
            (
                ChatId::qq_group(42),
                "group:42",
                "messages/groups/42/2026-10/29.jsonl",
                r#""peer_id":42,"scope":"groups""#,
                "message:groups:42:1:",
            ),
            (
                ChatId::qq_private(7),
                "private:7",
                "messages/private/7/2026-10/29.jsonl",
                r#""peer_id":7,"scope":"private""#,
                "message:private:7:1:",
            ),
        ] {
            let message = message(&chat, 1, "legacy archive");
            assert!(store.append(&message).unwrap());

            let file = std::fs::read_to_string(dir.path().join(relative)).unwrap();
            let mut lines = file.lines();
            let header = lines.next().unwrap();
            let fields: Value = serde_json::from_str(header).unwrap();
            let created_at = fields["created_at"].as_str().unwrap();
            let file_id = fields["file_id"].as_str().unwrap();
            assert_eq!(
                header,
                format!(
                    concat!(
                        r#"{{"created_at":"{}","date":"2026-10-29","encryption":"xchacha20poly1305","#,
                        r#""file_id":"{}","kind":"header",{},"v":1}}"#
                    ),
                    created_at, file_id, header_fields,
                )
            );
            let encoded: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
            assert!(lines.next().is_none());
            // 独立用旧 AAD 解封，避免写端与读端一起改了格式却仍能通过往返测试。
            let payload = envelope::open(
                &store.key,
                "message",
                format!("{aad_prefix}{file_id}:1").as_bytes(),
                encoded["nonce"].as_str().unwrap(),
                encoded["ct"].as_str().unwrap(),
            )
            .unwrap();
            assert_eq!(payload, serde_json::to_vec(&message).unwrap());

            let indexed: (String, i64) = store
                .db
                .lock()
                .query_row(
                    "SELECT chat, line_no FROM messages WHERE file_path = ?1",
                    [relative],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(indexed, (chat_text.to_owned(), 1));
            assert_eq!(store.load(&chat, 1).unwrap(), Some(message));
        }
    }

    #[test]
    fn qq_zero_chat_is_still_archived() {
        let (store, dir) = plaintext_archive();
        let chat = ChatId::qq_group(0);
        let message = message(&chat, 1, "zero group");
        assert!(store.append(&message).unwrap());
        assert!(
            dir.path()
                .join("messages/groups/0/2026-10/29.jsonl")
                .is_file()
        );
        let key: String = store
            .db
            .lock()
            .query_row("SELECT chat FROM messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(key, "group:0");
        assert_eq!(store.load(&chat, 1).unwrap(), Some(message));
    }

    #[test]
    fn old_archive_timestamp_line_roundtrips() {
        let (store, dir) = plaintext_archive();
        let path = dir.path().join("messages/groups/42/2026-11/28.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file_id = store
            .ensure_header(&path, "groups", 42, "2026-11-28")
            .unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(format!("{OLD_MESSAGE_LINE}\n").as_bytes())
            .unwrap();
        assert_eq!(store.rebuild_index().unwrap(), 1);
        let message = store.load(&ChatId::qq_group(42), 1).unwrap().unwrap();
        assert_eq!(message.plain_text(), "hello archive");
        assert_eq!(
            serde_json::to_value(&message).unwrap()["time"],
            "2026-11-28T13:36:06.123456789Z"
        );
        assert_eq!(
            store
                .encode_line(&message, "groups", 42, &file_id, 1)
                .unwrap()
                .trim_end(),
            OLD_MESSAGE_LINE
        );
    }

    #[test]
    fn unusable_time_in_archive_skips_only_its_line() {
        let (store, dir) = plaintext_archive();
        let chat = ChatId::qq_group(42);
        for id in 1..=3 {
            store.append(&message(&chat, id, "readable")).unwrap();
        }
        let path = dir.path().join("messages/groups/42/2026-10/29.jsonl");
        let text = std::fs::read_to_string(&path).unwrap();
        let mut lines: Vec<_> = text.lines().collect();
        lines[2] = UNUSABLE_TIME_LINE;
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let subscriber = tracing_subscriber::fmt()
            .with_test_writer()
            .without_time()
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            // 旧索引还指向坏行时同样只跳过它；不能只测试重建后已不存在的索引行。
            let ids = |messages: Vec<QqMessage>| {
                messages
                    .into_iter()
                    .map(|m| m.message_id)
                    .collect::<Vec<_>>()
            };
            let mut loaded = ids(store.recent(&chat, 10).unwrap());
            loaded.sort_unstable();
            assert_eq!(loaded, [1, 3]);
            {
                let conn = store.db.lock();
                conn.execute("DELETE FROM messages", []).unwrap();
                conn.execute("DELETE FROM inbox_state", []).unwrap();
            }
            assert_eq!(store.rebuild_index().unwrap(), 2);
            let mut loaded = ids(store.recent(&chat, 10).unwrap());
            loaded.sort_unstable();
            assert_eq!(loaded, [1, 3]);
        });
    }

    #[test]
    fn append_deduplicates_and_roundtrips() {
        let (store, dir) = store();
        let chat = ChatId::qq_group(123);
        assert!(store.append(&message(&chat, 1, "hello")).unwrap());
        assert!(!store.append(&message(&chat, 1, "hello")).unwrap());

        let loaded = store.load(&chat, 1).unwrap().unwrap();
        assert_eq!(loaded.plain_text(), "hello");

        // 文件存在、头行明文、正文不可见。
        let path = dir.path().join("messages/groups/123/2026-10/29.jsonl");
        let text = std::fs::read_to_string(&path).unwrap();
        let header: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(header["kind"], "header");
        assert_eq!(header["encryption"], "xchacha20poly1305");
        assert!(!text.contains("hello"));
        assert!(text.contains("\"id\":1"));
    }

    #[test]
    fn recent_and_day_views_are_ordered() {
        let (store, _dir) = store();
        let chat = ChatId::qq_private(42);
        for id in 1..=3 {
            let mut message = message(&chat, id, &format!("m{id}"));
            message.time = format!("2026-10-29T20:{id:02}:00Z").parse().unwrap();
            store.append(&message).unwrap();
        }
        let recent = store.recent(&chat, 2).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].plain_text(), "m2");
        assert_eq!(recent[1].plain_text(), "m3");

        // 分区按本地日期；测试机时区不一定是 UTC，按实际本地日查询。
        let local_day = recent[0]
            .time
            .to_zoned_datetime(TimeZone::system())
            .strftime("%Y-%m-%d")
            .to_string();
        let day = store.messages_for_day(&chat, &local_day).unwrap();
        assert_eq!(day.len(), 3);
    }

    #[test]
    fn unread_mark_read_and_dismiss() {
        let (store, _dir) = store();
        let chat = ChatId::qq_group(123);
        store.append(&message(&chat, 1, "a")).unwrap();
        store.append(&message(&chat, 2, "b")).unwrap();
        assert_eq!(store.unread_counts().unwrap(), vec![(chat.clone(), 2)]);
        assert_eq!(store.unread(None).unwrap().len(), 2);

        assert_eq!(store.mark_read(&chat, &[1]).unwrap(), 1);
        assert_eq!(store.state(&chat, 1).unwrap(), Some(InboxState::Read));
        assert_eq!(store.unread_counts().unwrap(), vec![(chat.clone(), 1)]);

        store.dismiss(&chat, &[2]).unwrap();
        assert_eq!(store.state(&chat, 2).unwrap(), Some(InboxState::Dismissed));
        // dismissed 不会被 read 覆盖。
        store.set_state(&chat, 2, InboxState::Read).unwrap();
        assert_eq!(store.state(&chat, 2).unwrap(), Some(InboxState::Dismissed));
        assert!(store.unread_counts().unwrap().is_empty());
    }

    #[test]
    fn self_messages_never_enter_inbox() {
        let (store, _dir) = store();
        let mut message = message(&ChatId::qq_group(123), 9, "self");
        message.is_self = true;
        message.sender.qq = None;
        store.append(&message).unwrap();
        assert!(store.unread_counts().unwrap().is_empty());
        assert_eq!(
            store.state(&ChatId::qq_group(123), 9).unwrap(),
            Some(InboxState::Read)
        );
    }

    #[test]
    fn set_cursor_registers_the_chat() {
        let (store, _dir) = store();
        let chat = ChatId::qq_group(1);
        assert!(store.known_chats().unwrap().is_empty());
        store.set_cursor(&chat, 7, "2026-10-29T00:00:00Z").unwrap();
        assert_eq!(store.known_chats().unwrap(), vec![chat]);
    }

    #[test]
    fn outbound_ledger_tracks_unconfirmed() {
        let (store, _dir) = store();
        let chat = ChatId::qq_private(42);
        store.begin_send("i1", &chat, "hello").unwrap();
        assert_eq!(store.unconfirmed_sends().unwrap().len(), 1);
        store.finish_send("i1", "sent", Some(100)).unwrap();
        assert!(store.unconfirmed_sends().unwrap().is_empty());
    }

    #[test]
    fn rebuild_index_recovers_missing_rows() {
        let (store, _dir) = store();
        let chat = ChatId::qq_group(123);
        store.append(&message(&chat, 1, "a")).unwrap();
        store.append(&message(&chat, 2, "b")).unwrap();

        {
            let conn = store.db.lock();
            conn.execute("DELETE FROM messages", []).unwrap();
        }
        assert!(store.recent(&chat, 10).unwrap().is_empty());
        let repaired = store.rebuild_index().unwrap();
        assert_eq!(repaired, 2);
        assert_eq!(store.recent(&chat, 10).unwrap().len(), 2);
    }

    /// 一行解不开（损坏 / 篡改 / 密钥不符）只跳过这一行：同一文件的其他行与其他文件
    /// 照样补回，重建不失败（以前一个 `?` 让整个重建中止，启动时每次都重试、每次都失败）。
    #[test]
    fn rebuild_index_skips_undecodable_lines() {
        let (store, dir) = store();
        let first = ChatId::qq_group(1);
        let second = ChatId::qq_group(2);
        store.append(&message(&first, 1, "a1")).unwrap();
        store.append(&message(&first, 2, "a2")).unwrap();
        store.append(&message(&second, 3, "b1")).unwrap();

        // 找到第一个群的文件（文件头 peer_id = 1），把第一条消息的密文换成别的字节。
        let file = walk(dir.path())
            .into_iter()
            .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .find(|path| {
                let text = std::fs::read_to_string(path).unwrap();
                let header: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
                header["peer_id"] == 1
            })
            .unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let mut line: Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(line["id"], 1);
        line["ct"] = Value::String("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned());
        lines[1] = line.to_string();
        std::fs::write(&file, lines.join("\n") + "\n").unwrap();

        {
            let conn = store.db.lock();
            conn.execute("DELETE FROM messages", []).unwrap();
            conn.execute("DELETE FROM inbox_state", []).unwrap();
        }
        assert_eq!(store.rebuild_index().unwrap(), 2);
        let texts: Vec<String> = store
            .recent(&first, 10)
            .unwrap()
            .iter()
            .map(QqMessage::plain_text)
            .collect();
        assert_eq!(texts, vec!["a2"]);
        assert_eq!(store.recent(&second, 10).unwrap().len(), 1);
    }

    /// 文件写成功、索引事务丢失一次（崩溃在两者之间）：之后的行号仍然等于物理位置，
    /// 新消息照常可读，重建能把丢失的那条补回来。
    #[test]
    fn a_lost_index_commit_does_not_shift_later_line_numbers() {
        let (store, _dir) = store();
        let chat = ChatId::qq_group(123);
        store.append(&message(&chat, 1, "a")).unwrap();
        store.append(&message(&chat, 2, "b")).unwrap();
        {
            let conn = store.db.lock();
            conn.execute("DELETE FROM messages WHERE message_id = 2", [])
                .unwrap();
            conn.execute("UPDATE message_files SET count = count - 1", [])
                .unwrap();
        }
        store.append(&message(&chat, 3, "c")).unwrap();
        let texts: Vec<String> = store
            .recent(&chat, 10)
            .unwrap()
            .iter()
            .map(QqMessage::plain_text)
            .collect();
        assert_eq!(texts, vec!["a", "c"]);
        assert_eq!(store.rebuild_index().unwrap(), 1);
        assert_eq!(store.recent(&chat, 10).unwrap().len(), 3);
    }

    /// 文件写成功、索引写失败：这次追加报错，文件里不留下那一行；同一条消息再投递一次只
    /// 写一份。留着那一行的话，重投能通过去重检查（索引里没有它），文件里就有两行同一条消息。
    #[test]
    fn a_failed_index_write_leaves_no_line_behind() {
        let (store, dir) = store();
        let chat = ChatId::qq_group(123);
        store.append(&message(&chat, 1, "a")).unwrap();
        let file = walk(dir.path())
            .into_iter()
            .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .unwrap();
        let before = std::fs::read(&file).unwrap();

        // 让事务里靠后的一条语句失败：前面的 `messages` / `inbox_state` 两条要一起回滚。
        store
            .db
            .lock()
            .execute_batch(
                "CREATE TRIGGER fail_update BEFORE UPDATE ON message_files
                 BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
            )
            .unwrap();
        let error = store.append(&message(&chat, 2, "b")).unwrap_err();
        assert!(
            format!("{error:#}").contains("injected failure"),
            "{error:#}"
        );
        assert_eq!(std::fs::read(&file).unwrap(), before);
        assert_eq!(store.recent(&chat, 10).unwrap().len(), 1);
        assert!(store.unread(Some(&chat)).unwrap().len() == 1);

        store
            .db
            .lock()
            .execute_batch("DROP TRIGGER fail_update")
            .unwrap();
        assert!(store.append(&message(&chat, 2, "b")).unwrap());
        store.append(&message(&chat, 3, "c")).unwrap();
        // 文件头 + 三条消息，各一行；行号与物理位置一致，三条都读得出来。
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(text.lines().count(), 4);
        let texts: Vec<String> = store
            .recent(&chat, 10)
            .unwrap()
            .iter()
            .map(QqMessage::plain_text)
            .collect();
        assert_eq!(texts, vec!["a", "b", "c"]);
        // 索引与文件一致：没有可补的行，条数与字节数等于文件里的消息行。
        assert_eq!(store.rebuild_index().unwrap(), 0);
        let header_len = text.find('\n').unwrap() + 1;
        assert_eq!(
            store.usage().unwrap(),
            ((text.len() - header_len) as u64, 3)
        );
    }

    /// 上次写到一半的残行不会和下一条消息粘在一起。
    #[test]
    fn a_torn_last_line_is_isolated_before_the_next_append() {
        let (store, dir) = store();
        let chat = ChatId::qq_group(123);
        store.append(&message(&chat, 1, "a")).unwrap();
        let file = walk(dir.path())
            .into_iter()
            .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .unwrap();
        {
            use std::io::Write;
            let mut handle = std::fs::OpenOptions::new()
                .append(true)
                .open(&file)
                .unwrap();
            handle.write_all(b"{\"v\":1,\"kind\":\"mess").unwrap();
        }
        store.append(&message(&chat, 2, "b")).unwrap();
        assert_eq!(store.recent(&chat, 10).unwrap().len(), 2);
    }

    /// 递归列出目录下的文件。
    fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
        out
    }

    #[test]
    fn concurrent_appends_keep_distinct_line_numbers() {
        let (store, dir) = store();
        let store = std::sync::Arc::new(store);
        let chat = ChatId::qq_group(1);
        std::thread::scope(|scope| {
            for id in 1..=16i64 {
                let store = std::sync::Arc::clone(&store);
                let chat = &chat;
                scope.spawn(move || {
                    store
                        .append(&message(chat, id, &format!("body-{id}")))
                        .unwrap();
                });
            }
        });

        for id in 1..=16i64 {
            let loaded = store.load(&chat, id).unwrap();
            assert!(loaded.is_some(), "message {id} disappeared");
            let loaded = loaded.unwrap();
            assert_eq!(loaded.message_id, id);
            match &loaded.segments[0] {
                crate::qq::event::Segment::Text { text } => assert_eq!(text, &format!("body-{id}")),
                other => panic!("unexpected {other:?}"),
            }
        }

        // 文件里除表头外恰好 16 行，没有因为并发写重行号而丢行。
        let path = dir.path().join("messages/groups/1/2026-10/29.jsonl");
        let lines = std::fs::read_to_string(path).unwrap().lines().count();
        assert_eq!(lines, 17);
    }

    #[test]
    fn index_drift_does_not_return_the_wrong_message() {
        let (store, _dir) = store();
        let chat = ChatId::qq_group(1);
        store.append(&message(&chat, 1, "first")).unwrap();
        store.append(&message(&chat, 2, "second")).unwrap();

        {
            // 模拟崩溃后索引错位：id 2 指向 id 1 的行。
            let conn = store.db.lock();
            conn.execute(
                "UPDATE messages SET line_no = 1 WHERE chat = ?1 AND message_id = 2",
                params![chat.to_string()],
            )
            .unwrap();
        }

        assert!(store.load(&chat, 2).unwrap().is_none());
        assert!(
            store
                .recent(&chat, 10)
                .unwrap()
                .iter()
                .all(|m| m.message_id != 2)
        );
    }

    /// `[storage].encryption` 在两次启动之间改掉之后，同一个消息文件接着被追加，里面密文行
    /// 与明文行都有。密文行在哪种配置下都读得出；明文行只在配置为不加密时读——配置为加密时
    /// 不认没有认证的内容，文件头写着什么都不算数。
    #[test]
    fn sealed_lines_are_always_readable_and_plain_lines_only_without_encryption() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let key = Arc::new(MasterKey::from_bytes([6u8; 32]));
        let chat = ChatId::qq_group(1);
        let root = dir.path().to_path_buf();
        let open = |mode| {
            MessageStore::open(Arc::clone(&db), Arc::clone(&key), root.clone(), 0, mode).unwrap()
        };
        let text_of = |store: &MessageStore, id: i64| {
            let loaded = store.load(&chat, id).unwrap().unwrap();
            match &loaded.segments[0] {
                crate::qq::event::Segment::Text { text } => text.clone(),
                other => panic!("unexpected {other:?}"),
            }
        };

        open(EncryptionMode::XChaCha20Poly1305)
            .append(&message(&chat, 1, "sealed first"))
            .unwrap();

        // 按“明文”配置重新打开：旧的密文行照样解密，新的一行写成明文、落在同一个文件里。
        let plain = open(EncryptionMode::None);
        plain.append(&message(&chat, 2, "plain second")).unwrap();
        assert_eq!(text_of(&plain, 1), "sealed first");
        assert_eq!(text_of(&plain, 2), "plain second");

        // 再改回加密：两条密文都读得出，中间那条明文不读。
        let sealed = open(EncryptionMode::XChaCha20Poly1305);
        sealed.append(&message(&chat, 3, "sealed third")).unwrap();
        assert_eq!(text_of(&sealed, 1), "sealed first");
        assert_eq!(text_of(&sealed, 3), "sealed third");
        let error = sealed.load(&chat, 2).unwrap_err().to_string();
        assert!(error.contains("unencrypted line"), "{error}");
        // 三条确实在同一个文件里（同一个会话、同一天），不是各写各的文件。
        let files: i64 = db
            .lock()
            .query_row("SELECT COUNT(*) FROM message_files", [], |row| row.get(0))
            .unwrap();
        assert_eq!(files, 1);
    }

    #[test]
    fn rebuild_restores_file_counts_and_inbox_state() {
        let (store, _dir) = store();
        let chat = ChatId::qq_group(1);
        store.append(&message(&chat, 1, "a")).unwrap();
        store.append(&message(&chat, 2, "b")).unwrap();
        {
            let conn = store.db.lock();
            conn.execute("DELETE FROM message_files", []).unwrap();
            conn.execute("DELETE FROM inbox_state", []).unwrap();
            conn.execute("DELETE FROM messages", []).unwrap();
        }
        assert!(store.unread(None).unwrap().is_empty());

        assert_eq!(store.rebuild_index().unwrap(), 2);
        assert_eq!(store.load(&chat, 1).unwrap().unwrap().message_id, 1);
        assert_eq!(store.unread_counts().unwrap(), vec![(chat, 2)]);
        let (disk, indexed) = store.index_file_counts().unwrap();
        assert_eq!(disk, indexed);
        assert_eq!(disk, 1);
    }

    /// 消息目录里不是 `.jsonl` 的文件不算消息文件：不计入磁盘文件数（否则每次启动都判定
    /// 索引过期），重建时也不去读它。
    #[test]
    fn stray_files_are_not_message_files() {
        let (store, dir) = store();
        let chat = ChatId::qq_group(1);
        store.append(&message(&chat, 1, "a")).unwrap();
        let day_dir = std::fs::read_dir(dir.path().join("messages/groups/1"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::write(day_dir.join(".DS_Store"), b"not a message file").unwrap();
        std::fs::write(day_dir.join("29.jsonl.bak"), b"an editor backup").unwrap();
        std::fs::write(dir.path().join("messages/notes.txt"), b"notes").unwrap();

        let (disk, indexed) = store.index_file_counts().unwrap();
        assert_eq!((disk, indexed), (1, 1));
        // 重建不受它们影响：没有新补的行，文件数仍然一致。
        assert_eq!(store.rebuild_index().unwrap(), 0);
        assert_eq!(store.index_file_counts().unwrap(), (1, 1));
        assert_eq!(store.load(&chat, 1).unwrap().unwrap().message_id, 1);
    }

    #[test]
    fn configured_retention_days_clean_on_append() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let key = Arc::new(MasterKey::from_bytes([13u8; 32]));
        let store = MessageStore::open(
            db,
            key,
            dir.path().to_path_buf(),
            0,
            EncryptionMode::XChaCha20Poly1305,
        )
        .unwrap()
        .with_retention_days(30);
        let chat = ChatId::qq_group(1);
        let mut old = message(&chat, 1, "old");
        old.time = Timestamp::now() - SignedDuration::from_hours(90 * 24);
        store.append(&old).unwrap();

        let mut current = message(&chat, 2, "new");
        current.time = Timestamp::now();
        store.append(&current).unwrap();

        assert!(store.load(&chat, 1).unwrap().is_none());
        assert!(store.load(&chat, 2).unwrap().is_some());
    }

    #[test]
    fn retention_removes_orphan_inbox_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let key = Arc::new(MasterKey::from_bytes([7u8; 32]));
        let store = MessageStore::open(
            db,
            key,
            dir.path().to_path_buf(),
            1,
            EncryptionMode::XChaCha20Poly1305,
        )
        .unwrap();
        let mut old = message(&ChatId::qq_group(1), 1, "old");
        old.time = "2026-01-05T00:00:00Z".parse().unwrap();
        store.append(&old).unwrap();
        assert_eq!(store.unread_counts().unwrap().len(), 1);

        store.enforce_retention(0).unwrap();
        assert!(store.unread_counts().unwrap().is_empty());
    }

    #[test]
    fn tampered_line_fails_to_decrypt() {
        let (store, dir) = store();
        let chat = ChatId::qq_group(1);
        store.append(&message(&chat, 1, "a")).unwrap();
        store.append(&message(&chat, 2, "b")).unwrap();
        let path = dir.path().join("messages/groups/1/2026-10/29.jsonl");
        let text = std::fs::read_to_string(&path).unwrap();
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        lines.swap(1, 2); // 交换两行：AAD 里的 line_no 不匹配。
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
        // 行内 id 与索引不一致：宁可当作缺失，也不能返回错误的消息。
        assert!(store.load(&chat, 1).unwrap().is_none());
        assert!(store.load(&chat, 2).unwrap().is_none());
    }

    #[test]
    fn stale_pending_sends_become_unknown() {
        let (store, _dir) = store();
        let chat = ChatId::qq_group(1);
        store.begin_send("i1", &chat, "send_group_msg").unwrap();
        {
            let conn = store.db.lock();
            conn.execute(
                "UPDATE outbound_intents SET created_at = '2020-01-01T00:00:00+00:00' WHERE id = 'i1'",
                [],
            )
            .unwrap();
        }
        assert_eq!(store.mark_stale_intents(60).unwrap(), 1);
        // 不是 pending 了，但仍然是“未确认”，不会被误当作可安全重试。
        let unconfirmed = store.unconfirmed_sends().unwrap();
        assert_eq!(unconfirmed.len(), 1);
        assert_eq!(unconfirmed[0].0, "i1");
    }

    #[test]
    fn retention_never_removes_current_month() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let key = Arc::new(MasterKey::from_bytes([5u8; 32]));
        let store = MessageStore::open(
            db,
            key,
            dir.path().to_path_buf(),
            1,
            EncryptionMode::XChaCha20Poly1305,
        )
        .unwrap();

        // 用相对时间，避免测试在跨月后失败：旧消息至少早 40 天，必然落在别的月份。
        let mut old = message(&ChatId::qq_group(1), 1, "old");
        old.time = Timestamp::now() - SignedDuration::from_hours(40 * 24);
        store.append(&old).unwrap();

        let mut current = message(&ChatId::qq_group(1), 2, "now");
        current.time = Timestamp::now();
        store.append(&current).unwrap();

        // `append` 在写入前已经按配额清掉了旧月份；这里再跑一次应无事可做，
        // 关键是当前月份的消息始终保留。
        let report = store.enforce_retention(0).unwrap();
        assert_eq!(report.removed_files, 0);
        assert!(store.load(&ChatId::qq_group(1), 2).unwrap().is_some());
        assert!(store.load(&ChatId::qq_group(1), 1).unwrap().is_none());
    }

    #[test]
    fn age_retention_removes_old_months() {
        let (store, _dir) = store();
        let mut old = message(&ChatId::qq_group(1), 1, "old");
        old.time = "2020-01-05T00:00:00Z".parse().unwrap();
        store.append(&old).unwrap();
        let current = message(&ChatId::qq_group(1), 2, "now");
        store.append(&current).unwrap();

        let report = store.enforce_retention(30).unwrap();
        assert_eq!(report.removed_messages, 1);
        assert!(store.load(&ChatId::qq_group(1), 1).unwrap().is_none());
        assert!(store.load(&ChatId::qq_group(1), 2).unwrap().is_some());
    }

    #[test]
    fn plaintext_mode_is_readable_and_marked() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let key = Arc::new(MasterKey::from_bytes([5u8; 32]));
        let store =
            MessageStore::open(db, key, dir.path().to_path_buf(), 0, EncryptionMode::None).unwrap();
        let chat = ChatId::qq_group(1);
        store.append(&message(&chat, 1, "visible")).unwrap();
        let path = dir.path().join("messages/groups/1/2026-10/29.jsonl");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"encryption\":\"none\""));
        assert_eq!(
            store.load(&chat, 1).unwrap().unwrap().plain_text(),
            "visible"
        );
    }
}
