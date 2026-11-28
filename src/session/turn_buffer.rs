//! 回合缓冲（turn buffer）。
//!
//! 设计依据：设计 §8.1「回合缓冲」与「崩溃恢复」。
//!
//! 共享 transcript 允许多个 chat 的回合并行，但工具调用与结果必须连续成对。
//! 因此 assistant / tool 块先写入本回合的 buffer，回合结束才原子提交到 transcript；
//! LLM 请求 = 已提交日志前缀 + 本回合 buffer。
//!
//! 崩溃恢复：`state = open` 的回合被重放，未配对的 `tool_use` 补一条合成错误结果
//! （“interrupted; the action may or may not have taken effect”），然后提交。

use std::sync::Arc;

use anyhow::Result;
use base64::Engine;
use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::config::EncryptionMode;
use crate::storage::Database;
use crate::storage::crypto::MasterKey;
use crate::transcript::{AgentMessage, AssistantBlock, ToolResult, ToolResultMessage};

use super::SessionStore;

/// 回合状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnState {
    Open,
    Committing,
    Committed,
    Aborted,
}

impl TurnState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Committing => "committing",
            Self::Committed => "committed",
            Self::Aborted => "aborted",
        }
    }
}

/// 缓冲存储。
pub struct TurnBufferStore {
    db: Arc<Database>,
    key: Arc<MasterKey>,
    encryption: EncryptionMode,
}

impl TurnBufferStore {
    pub(crate) fn new(db: Arc<Database>, key: Arc<MasterKey>, encryption: EncryptionMode) -> Self {
        Self {
            db,
            key,
            encryption,
        }
    }

    /// 追加一个块（`seq` 在回合内单调递增）。
    ///
    /// `scope` 是回合所属的 transcript 作用域（`shared` 或 `group-<id>`）；
    /// 崩溃恢复按 scope 重放，避免把 A 聊天的未提交块写进 B 的链。
    pub(crate) fn append(
        &self,
        turn_id: &str,
        seq: u64,
        scope: &str,
        message: &AgentMessage,
    ) -> Result<()> {
        let payload = serde_json::to_vec(message)?;
        let line = match self.encryption {
            EncryptionMode::XChaCha20Poly1305 => {
                let aad = format!("turn:{turn_id}:{seq}");
                let sealed = self.key.seal("turn", aad.as_bytes(), &payload)?;
                base64::engine::general_purpose::STANDARD.encode(sealed)
            }
            EncryptionMode::None => base64::engine::general_purpose::STANDARD.encode(payload),
        };
        let conn = self.db.lock();
        conn.execute(
            "INSERT INTO turn_buffer (turn_id, seq, scope, line, state)
             VALUES (?1, ?2, ?3, ?4, 'open')
             ON CONFLICT(turn_id, seq) DO UPDATE SET line = excluded.line, scope = excluded.scope",
            params![turn_id, seq as i64, scope, line],
        )?;
        Ok(())
    }

    /// 读取回合内全部块（按 seq 升序）。
    pub(crate) fn load(&self, turn_id: &str) -> Result<Vec<(u64, AgentMessage)>> {
        let rows: Vec<(i64, String)> = {
            let conn = self.db.lock();
            let mut statement = conn
                .prepare("SELECT seq, line FROM turn_buffer WHERE turn_id = ?1 ORDER BY seq ASC")?;
            statement
                .query_map(params![turn_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut messages = Vec::with_capacity(rows.len());
        for (seq, line) in rows {
            messages.push((seq as u64, self.decode_line(turn_id, seq as u64, &line)?));
        }
        Ok(messages)
    }

    /// 设置整个回合的状态。
    pub(crate) fn set_state(&self, turn_id: &str, state: TurnState) -> Result<()> {
        let conn = self.db.lock();
        conn.execute(
            "UPDATE turn_buffer SET state = ?1 WHERE turn_id = ?2",
            params![state.as_str(), turn_id],
        )?;
        Ok(())
    }

    /// 列出某个作用域里需要恢复的回合（`open` 或 `committing`）。
    ///
    /// `committing` 表示崩溃发生在“已标记提交、transcript 可能只写了一部分”的窗口，
    /// 也必须重放；完全忽略它会留下永久孤儿行。
    pub(crate) fn open_turns(&self) -> Result<Vec<String>> {
        let conn = self.db.lock();
        let mut statement = conn.prepare(
            "SELECT DISTINCT turn_id FROM turn_buffer
             WHERE state IN ('open', 'committing')",
        )?;
        Ok(statement
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?)
    }

    /// 删除某个回合的缓冲（提交或放弃后）。
    pub(crate) fn clear(&self, turn_id: &str) -> Result<()> {
        let conn = self.db.lock();
        conn.execute(
            "DELETE FROM turn_buffer WHERE turn_id = ?1",
            params![turn_id],
        )?;
        Ok(())
    }

    /// 提交：把 buffer 追加到 transcript，再标记 committed 并清空。
    pub async fn commit(&self, sessions: &SessionStore, turn_id: &str) -> Result<usize> {
        let messages: Vec<AgentMessage> = self
            .load(turn_id)?
            .into_iter()
            .map(|(_, message)| message)
            .collect();
        if messages.is_empty() {
            self.clear(turn_id)?;
            return Ok(0);
        }
        self.set_state(turn_id, TurnState::Committing)?;
        sessions.append(&messages)?;
        self.set_state(turn_id, TurnState::Committed)?;
        self.clear(turn_id)?;
        Ok(messages.len())
    }

    /// 崩溃恢复：重放该作用域里的 open/committing 回合，补合成结果并提交。
    ///
    /// 已写入 transcript 的前缀按内容后缀去重：`committing` 状态下 transcript 可能
    /// 只写了一半，直接重放会重复整段，按后缀匹配只补剩余部分。
    pub async fn recover_open(&self, sessions: &SessionStore) -> Result<usize> {
        let mut recovered = 0usize;
        for turn_id in self.open_turns()? {
            let mut messages: Vec<AgentMessage> = self
                .load(&turn_id)?
                .into_iter()
                .map(|(_, message)| message)
                .collect();
            messages = fill_missing_tool_results(messages);
            if !messages.is_empty() {
                let current = sessions.current()?;
                let existing = sessions.read_segment(&current.file)?;
                let overlap = appended_prefix(&existing, &messages);
                if overlap < messages.len() {
                    sessions.append(&messages[overlap..])?;
                }
                recovered += 1;
            }
            self.set_state(&turn_id, TurnState::Committed)?;
            self.clear(&turn_id)?;
        }
        Ok(recovered)
    }

    /// 解出一个块。
    ///
    /// 与 transcript、消息归档同一条规则（见 `storage::envelope::plain_payload`）：密文块在
    /// 任何配置下都解；明文块只在配置为不加密时接受。这里的行没有标记自己是哪一种，所以
    /// 配置为不加密时先当明文解析，不成再当密文解——`[storage].encryption` 从加密改成 `none`
    /// 之后重启，崩溃前留下的密文块照样恢复得出来。
    fn decode_line(&self, turn_id: &str, seq: u64, line: &str) -> Result<AgentMessage> {
        let raw = base64::engine::general_purpose::STANDARD.decode(line)?;
        if self.encryption == EncryptionMode::None
            && let Ok(message) = serde_json::from_slice(&raw)
        {
            return Ok(message);
        }
        let aad = format!("turn:{turn_id}:{seq}");
        let plain = self.key.open("turn", aad.as_bytes(), &raw)?;
        Ok(serde_json::from_slice(&plain)?)
    }
}

/// 已写入 transcript 的 pending 前缀长度。
///
/// transcript 尾部是本回合已追加的前缀（回合按 scope 串行提交），所以拿
/// `existing` 的后缀去匹配 `pending` 的前缀；按序列化内容比较，避免给已加密的
/// transcript 行加 turn_id 字段。
fn appended_prefix(existing: &[AgentMessage], pending: &[AgentMessage]) -> usize {
    let max = existing.len().min(pending.len());
    for length in (1..=max).rev() {
        let tail = &existing[existing.len() - length..];
        let head = &pending[..length];
        let matches = tail
            .iter()
            .zip(head)
            .all(|(left, right)| serde_json::to_vec(left).ok() == serde_json::to_vec(right).ok());
        if matches {
            return length;
        }
    }
    0
}

/// 给没有结果的工具调用补合成错误结果，保证成对。
///
/// 顺序：在最后一个 assistant 块之后追加缺失结果；如果结果已经存在则不动。
pub fn fill_missing_tool_results(messages: Vec<AgentMessage>) -> Vec<AgentMessage> {
    let mut result = Vec::with_capacity(messages.len() + 1);
    let mut index = 0;
    while index < messages.len() {
        let message = messages[index].clone();
        result.push(message.clone());

        if let AgentMessage::Assistant(assistant) = &message {
            let calls: Vec<(String, String)> = assistant
                .content
                .iter()
                .filter_map(|block| match block {
                    AssistantBlock::ToolCall(call) => Some((call.id.clone(), call.name.clone())),
                    _ => None,
                })
                .collect();
            if calls.is_empty() {
                index += 1;
                continue;
            }

            // 收集紧随其后的 tool 结果。
            let mut following = Vec::new();
            let mut cursor = index + 1;
            while cursor < messages.len() {
                if let AgentMessage::Tool(tool) = &messages[cursor] {
                    following.push(tool.clone());
                    cursor += 1;
                } else {
                    break;
                }
            }

            for (id, name) in calls {
                if !following.iter().any(|tool| tool.tool_call_id == id) {
                    following.push(ToolResultMessage {
                        tool_call_id: id,
                        tool_name: name,
                        content: "interrupted; the action may or may not have taken effect"
                            .to_owned(),
                        is_error: true,
                        images: Vec::new(),
                    });
                }
            }
            for tool in following {
                result.push(AgentMessage::Tool(tool));
            }
            index = cursor;
            continue;
        }
        index += 1;
    }
    result
}

/// 便捷：把工具结果包成消息。
pub fn tool_message(call_id: &str, name: &str, result: ToolResult) -> AgentMessage {
    AgentMessage::Tool(ToolResultMessage {
        tool_call_id: call_id.to_owned(),
        tool_name: name.to_owned(),
        content: result.content,
        is_error: result.is_error,
        images: result.images,
    })
}

/// 回合 id：时间戳 + 进程内自增，便于排序与排错。
pub fn new_turn_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        crate::storage::file_timestamp_millis(jiff::Timestamp::now()),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::{AssistantMessage, StopReason, Usage};

    fn setup() -> (TurnBufferStore, SessionStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let key = Arc::new(MasterKey::from_bytes([4u8; 32]));
        let sessions = SessionStore::open(
            Arc::clone(&db),
            Arc::clone(&key),
            dir.path().to_path_buf(),
            0,
            EncryptionMode::XChaCha20Poly1305,
        )
        .unwrap();
        let buffer = TurnBufferStore::new(db, key, EncryptionMode::XChaCha20Poly1305);
        (buffer, sessions, dir)
    }

    /// 崩溃前留在缓冲里的块，重启时 `[storage].encryption` 已经改了：密文块在两种配置下都
    /// 解得出；明文块只在配置为不加密时解，配置为加密时是错误而不是被当成可信内容。
    #[test]
    fn buffered_blocks_follow_the_same_rule_as_stored_lines() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let key = Arc::new(MasterKey::from_bytes([4u8; 32]));
        let open = |mode| TurnBufferStore::new(Arc::clone(&db), Arc::clone(&key), mode);
        let sealed = open(EncryptionMode::XChaCha20Poly1305);
        let plain = open(EncryptionMode::None);
        sealed
            .append("turn-a", 0, "shared", &AgentMessage::user("sealed block"))
            .unwrap();
        plain
            .append("turn-b", 0, "shared", &AgentMessage::user("plain block"))
            .unwrap();

        let blocks = |store: &TurnBufferStore, turn: &str| {
            store.load(turn).map(|blocks| {
                blocks
                    .into_iter()
                    .map(|(_, message)| message)
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            blocks(&plain, "turn-a").unwrap(),
            [AgentMessage::user("sealed block")]
        );
        assert_eq!(
            blocks(&plain, "turn-b").unwrap(),
            [AgentMessage::user("plain block")]
        );
        assert_eq!(
            blocks(&sealed, "turn-a").unwrap(),
            [AgentMessage::user("sealed block")]
        );
        assert!(blocks(&sealed, "turn-b").is_err());
    }

    fn assistant_with_call(id: &str) -> AgentMessage {
        AgentMessage::Assistant(AssistantMessage {
            content: vec![AssistantBlock::ToolCall(crate::transcript::ToolCall {
                id: id.to_owned(),
                name: "Read".to_owned(),
                arguments: serde_json::json!({"path": "/AGENTS.md"}),
            })],
            stop_reason: StopReason::ToolUse,
            usage: Usage::default(),
            refusal: None,
        })
    }

    #[tokio::test]
    async fn buffer_roundtrip_and_commit() {
        let (buffer, sessions, _dir) = setup();
        let turn = "t1";
        buffer
            .append(turn, 0, "shared", &AgentMessage::user("hi"))
            .unwrap();
        buffer
            .append(turn, 1, "shared", &assistant_with_call("c1"))
            .unwrap();
        assert_eq!(buffer.load(turn).unwrap().len(), 2);
        assert_eq!(buffer.open_turns().unwrap(), vec![turn.to_owned()]);

        let committed = buffer.commit(&sessions, turn).await.unwrap();
        assert_eq!(committed, 2);
        assert!(buffer.load(turn).unwrap().is_empty());
        assert!(buffer.open_turns().unwrap().is_empty());

        let current = sessions.current().unwrap();
        assert_eq!(sessions.read_segment(&current.file).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn recovery_fills_missing_tool_results() {
        let (buffer, sessions, _dir) = setup();
        let turn = "t2";
        buffer
            .append(turn, 0, "shared", &AgentMessage::user("go"))
            .unwrap();
        buffer
            .append(turn, 1, "shared", &assistant_with_call("c1"))
            .unwrap();
        // 故意不写工具结果。

        let recovered = buffer.recover_open(&sessions).await.unwrap();
        assert_eq!(recovered, 1);

        let current = sessions.current().unwrap();
        let messages = sessions.read_segment(&current.file).unwrap();
        assert_eq!(messages.len(), 3);
        match &messages[2] {
            AgentMessage::Tool(tool) => {
                assert!(tool.is_error);
                assert_eq!(tool.tool_call_id, "c1");
                assert!(tool.content.contains("interrupted"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn buffer_lines_are_encrypted() {
        let (buffer, _sessions, _dir) = setup();
        buffer
            .append("t3", 0, "shared", &AgentMessage::user("secret-marker"))
            .unwrap();
        let conn = buffer.db.lock();
        let line: String = conn
            .query_row(
                "SELECT line FROM turn_buffer WHERE turn_id = 't3'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!line.contains("secret-marker"));
    }

    #[test]
    fn fill_missing_does_not_duplicate_existing_results() {
        let messages = vec![
            AgentMessage::user("go"),
            assistant_with_call("c1"),
            tool_message("c1", "Read", ToolResult::ok("done")),
        ];
        let filled = fill_missing_tool_results(messages);
        assert_eq!(filled.len(), 3);
    }

    #[tokio::test]
    async fn committing_turn_is_recovered() {
        let (buffer, sessions, _dir) = setup();
        buffer
            .append("t4", 0, "shared", &AgentMessage::user("one"))
            .unwrap();
        buffer
            .append("t4", 1, "shared", &AgentMessage::user("two"))
            .unwrap();
        buffer.set_state("t4", TurnState::Committing).unwrap();
        assert!(buffer.open_turns().unwrap().contains(&"t4".to_owned()));

        assert_eq!(buffer.recover_open(&sessions).await.unwrap(), 1);
        let current = sessions.current().unwrap();
        assert_eq!(sessions.read_segment(&current.file).unwrap().len(), 2);
        assert!(buffer.load("t4").unwrap().is_empty());
    }

    #[tokio::test]
    async fn partially_appended_committing_turn_is_completed_without_duplicates() {
        let (buffer, sessions, _dir) = setup();
        buffer
            .append("t5", 0, "shared", &AgentMessage::user("one"))
            .unwrap();
        buffer
            .append("t5", 1, "shared", &AgentMessage::user("two"))
            .unwrap();
        buffer.set_state("t5", TurnState::Committing).unwrap();
        // 模拟崩溃：只有第一个块写进了 transcript。
        sessions.append(&[AgentMessage::user("one")]).unwrap();

        assert_eq!(buffer.recover_open(&sessions).await.unwrap(), 1);
        let current = sessions.current().unwrap();
        let messages = sessions.read_segment(&current.file).unwrap();
        assert_eq!(
            messages.len(),
            2,
            "recovery must not duplicate the prefix: {messages:?}"
        );
        match (&messages[0], &messages[1]) {
            (AgentMessage::User { text: first, .. }, AgentMessage::User { text: second, .. }) => {
                assert!(first.contains("one"));
                assert!(second.contains("two"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
