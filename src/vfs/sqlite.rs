//! VFS 的 SQLite 后端。
//!
//! 设计依据：设计 §6.4 / §6.5 / §6.9。
//!
//! 存储约定：
//! - 文本内容加密后存在 `vfs_nodes.content_enc`，AAD 绑定 `vfs:<node_id>:<version>`；
//! - 二进制按 1 MiB 分块，密文写到 `blobs/<node_id>/<idx>`，AAD 绑定 `blob:<node_id>:<idx>`；
//!   大文件可经 [`BlobStage`] 分段写入，内存里最多留一个分块（见 `stage.rs`）；
//! - 索引（路径、大小、hash、时间）明文，供 `LS` / `Glob` / `Grep` 与 SQL 查询使用；
//! - 删除先进回收站；回收站内的 `RM` 是永久删除。
//!
//! 并发：全进程单连接，写路径由 `Database::lock` 串行化；这比按节点加锁更容易验证，
//! 也满足“同一节点串行、不同节点不冲突”的要求（串行是更强的不冲突）。

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::config::StorageConfig;
use crate::storage::crypto::MasterKey;
use crate::storage::{Database, now_rfc3339 as now};

use super::path::{VfsPath, is_dynamic};
use super::quota::{Limits, Quota};
use super::{FileContent, NodeKind, NodeMeta, RemoveOutcome, Usage, Vfs, VfsError, guess_mime};

mod codec;
mod stage;
mod swap;
mod tree;

pub use stage::{BlobStage, StoragePressure};
use swap::BlobSwap;

/// 二进制分块大小：1 MiB。
const BLOB_CHUNK_BYTES: usize = 1024 * 1024;
/// 文本加密的域标签。
const TEXT_PURPOSE: &str = "vfs-text";
/// 二进制加密的域标签。
const BLOB_PURPOSE: &str = "vfs-blob";

/// 谁在写文本：决定“先读后写”协议是否适用（见 [`VfsStore::write_text_system`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Writer {
    /// agent 经工具写入：覆盖前必须完整读过当前版本，写完视为已读。
    Agent,
    /// 运行时自己写入（后台复盘）：不查也不记读取记录。
    System,
}

/// VFS 存储。
pub struct VfsStore {
    db: Arc<Database>,
    key: Arc<MasterKey>,
    /// `[storage].path` 解析后的宿主目录；blobs 放在其下。
    storage: PathBuf,
    quota: Quota,
}

impl VfsStore {
    /// 打开 VFS：准备 blob 目录并写入种子文件。
    pub fn open(
        db: Arc<Database>,
        key: Arc<MasterKey>,
        storage: PathBuf,
        limits: Limits,
    ) -> Result<Self, VfsError> {
        std::fs::create_dir_all(storage.join("blobs"))?;
        let store = Self {
            db,
            key,
            storage,
            quota: Quota::new(limits),
        };
        // 上次运行崩溃时可能留下没提交的暂存目录，或换到一半的分块目录。
        store.remove_stale_stages();
        store.recover_blob_swaps();
        store.ensure_seeds()?;
        Ok(store)
    }

    /// 从 `[storage]` 直接构造。
    pub fn from_config(
        db: Arc<Database>,
        key: Arc<MasterKey>,
        storage: PathBuf,
        config: &StorageConfig,
    ) -> Result<Self, VfsError> {
        Self::open(db, key, storage, Limits::from_config(config))
    }

    /// 种子布局（设计 §6.7）：空身份文件、记忆目录、`/agents`、`/trash`、`/tmp`。
    fn ensure_seeds(&self) -> Result<(), VfsError> {
        let mut conn = self.db.lock();
        let tx = conn.transaction()?;
        let now = now();

        for dir in [
            "/memory/topics",
            "/memory/notes",
            "/agents",
            "/skills",
            "/trash",
            "/tmp",
        ] {
            let path = VfsPath::parse(dir).expect("seed paths are valid");
            self.ensure_dir(&tx, &path, &now)?;
        }
        for file in ["/AGENTS.md", "/MEMORY.md", "/USER.md"] {
            let path = VfsPath::parse(file).expect("seed paths are valid");
            if self.lookup(&tx, &path)?.is_none() {
                let parent_id = self.ensure_parent(&tx, &path, &now)?;
                let name = path.file_name().expect("seed file has a name");
                tx.execute(
                    "INSERT INTO vfs_nodes
                        (parent_id, name, kind, content_enc, size, mime, mode, version, created_at, updated_at, hash)
                     VALUES (?1, ?2, 'text', NULL, 0, 'text/markdown', 420, 1, ?3, ?3, ?4)",
                    params![parent_id, name, now, hash_bytes(b"")],
                )?;
                let id = tx.last_insert_rowid();
                let sealed = self.seal_text(id, 1, "")?;
                tx.execute(
                    "UPDATE vfs_nodes SET content_enc = ?1 WHERE id = ?2",
                    params![sealed, id],
                )?;
            }
        }

        tx.commit()?;
        Ok(())
    }

    // ---------------------------------------------------------------------
    // 行查询
    // ---------------------------------------------------------------------

    /// 按路径查节点；`/trash` 之下允许命中已回收节点。
    fn lookup(&self, conn: &Connection, path: &VfsPath) -> Result<Option<NodeRow>, VfsError> {
        if path.is_root() {
            return Ok(conn
                .query_row(
                    "SELECT id, parent_id, name, kind, content_enc, size, mime, version, created_at,
                            updated_at, hash, trashed_at, trash_origin
                     FROM vfs_nodes WHERE id = 1",
                    [],
                    NodeRow::from_row,
                )
                .optional()?);
        }

        // 回收站里的节点 trashed_at 非空；只有 /trash 子树允许按路径访问。
        let allow_trashed = path.starts_with(&self.trash_path());
        let mut parent_id = 1i64;
        let segments = path.segments();

        for (index, segment) in segments.iter().enumerate() {
            let found: Option<NodeRow> = conn
                .query_row(
                    "SELECT id, parent_id, name, kind, content_enc, size, mime, version, created_at,
                            updated_at, hash, trashed_at, trash_origin
                     FROM vfs_nodes
                     WHERE parent_id = ?1 AND name = ?2 AND (trashed_at IS NULL OR ?3 = 1)",
                    params![parent_id, segment, allow_trashed as i32],
                    NodeRow::from_row,
                )
                .optional()?;

            let Some(node) = found else {
                return Ok(None);
            };
            // 最后一段就是目标；中间段必须是目录，否则路径不存在。
            if index + 1 == segments.len() {
                return Ok(Some(node));
            }
            if node.kind != NodeKind::Dir {
                return Ok(None);
            }
            parent_id = node.id;
        }
        Ok(None)
    }

    /// 建立从根到 `path` 的目录链，返回目标目录 id。
    fn ensure_dir(&self, conn: &Connection, path: &VfsPath, now: &str) -> Result<i64, VfsError> {
        let mut current = VfsPath::root();
        let mut parent_id = 1i64;
        for segment in path.segments() {
            current = current.join(segment)?;
            match self.lookup(conn, &current)? {
                Some(row) => {
                    if row.kind != NodeKind::Dir {
                        return Err(VfsError::NotADirectory(current.to_string()));
                    }
                    parent_id = row.id;
                }
                None => {
                    conn.execute(
                        "INSERT INTO vfs_nodes
                            (parent_id, name, kind, size, mode, version, created_at, updated_at)
                         VALUES (?1, ?2, 'dir', 0, 493, 1, ?3, ?3)",
                        params![parent_id, segment, now],
                    )?;
                    parent_id = conn.last_insert_rowid();
                }
            }
        }
        Ok(parent_id)
    }

    /// 写入、编辑、复制、建目录都不能以 `/trash` 为目标：那里的节点由 `RM` / `MV` 标记为
    /// 已回收、计入回收站上限并按期清理；直接写进去的节点会是“活跃”的，三条规则都管不到。
    fn reject_trash_target(&self, path: &VfsPath) -> Result<(), VfsError> {
        if path.starts_with(&self.trash_path()) {
            return Err(VfsError::InTrash(path.to_string()));
        }
        Ok(())
    }

    /// 确保父目录存在（缺失则创建）。
    fn ensure_parent(&self, conn: &Connection, path: &VfsPath, now: &str) -> Result<i64, VfsError> {
        let parent = path
            .parent()
            .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
        self.ensure_dir(conn, &parent, now)
    }

    /// 构建元信息。
    fn meta(&self, path: &VfsPath, row: &NodeRow) -> NodeMeta {
        NodeMeta {
            path: path.clone(),
            kind: row.kind,
            size: row.size,
            mime: row.mime.clone(),
            version: row.version,
            created_at: row.created_at.clone(),
            updated_at: row.updated_at.clone(),
            hash: row.hash.clone(),
        }
    }

    /// 按行读取文本；`offset` / `limit` 单位是行。
    ///
    /// 与 [`Vfs::read`] 的区别：这里直接给出模型习惯的行号语义。
    /// 带 offset/limit 的读取仍记为 partial，不满足编辑前置条件。
    pub fn read_lines(
        &self,
        path: &VfsPath,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<FileContent, VfsError> {
        let conn = self.db.lock();
        let row = self
            .lookup(&conn, path)?
            .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
        if row.kind == NodeKind::Dir {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        if row.kind != NodeKind::Text {
            self.record_read(&conn, row.id, row.version, row.hash.as_deref(), false)?;
            return Ok(FileContent::Metadata(self.meta(path, &row)));
        }

        let text = self.open_text(&row)?;
        let total_bytes = text.len() as u64;
        let is_partial = offset.is_some() || limit.is_some();
        let sliced = if is_partial {
            let start = offset.unwrap_or(0) as usize;
            let take = limit.unwrap_or(u64::MAX) as usize;
            let lines: Vec<&str> = text.lines().collect();
            if start > lines.len() {
                return Err(VfsError::RangeOutOfBounds);
            }
            let end = start.saturating_add(take).min(lines.len());
            lines[start..end].join("\n")
        } else {
            text
        };

        self.record_read(&conn, row.id, row.version, row.hash.as_deref(), is_partial)?;
        Ok(FileContent::Text {
            text: sliced,
            total_bytes,
            is_partial,
        })
    }

    /// 编辑并返回替换次数。
    pub fn edit_text_count(
        &self,
        path: &VfsPath,
        old_text: &str,
        new_text: &str,
        replace_all: bool,
    ) -> Result<(NodeMeta, usize), VfsError> {
        if old_text.is_empty() {
            return Err(VfsError::EditNotFound);
        }
        let mut conn = self.db.lock();
        let tx = conn.transaction()?;
        let row = self
            .lookup(&tx, path)?
            .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
        if row.kind != NodeKind::Text {
            return Err(VfsError::Storage(format!("{path} is not a text file")));
        }
        self.check_read_before_edit(&tx, &row)?;
        let current = self.open_text(&row)?;
        let count = current.matches(old_text).count();
        if count == 0 {
            return Err(VfsError::EditNotFound);
        }
        if count > 1 && !replace_all {
            return Err(VfsError::EditNotUnique { count });
        }
        let updated = if replace_all {
            current.replace(old_text, new_text)
        } else {
            current.replacen(old_text, new_text, 1)
        };
        let replaced = if replace_all { count } else { 1 };
        let (meta, replaced_blob) = self.write_text_tx(&tx, path, &updated, None, Writer::Agent)?;
        tx.commit()?;
        self.remove_blob_dirs(replaced_blob.as_slice());
        Ok((meta, replaced))
    }

    /// 系统（不是 agent）写一个文本文件：后台复盘写 `/STYLE.md` 与记忆候选时用。
    ///
    /// 与 [`Vfs::write_text`] 的区别只在“先读后写”协议——那条协议约束的是 agent：
    /// - 覆盖已有文件不要求读过（系统不是在凭印象改一个它没看过的文件）；
    /// - 写完不记“已读”。agent 之前读过这个文件的话，它的读取记录因版本不符而失效，
    ///   下次 `Write` / `Edit` 会被要求重新读，不会在不知情的情况下覆盖系统刚写的内容。
    ///
    /// 配额、回收站与动态视图的限制照常生效。
    pub fn write_text_system(&self, path: &VfsPath, content: &str) -> Result<NodeMeta, VfsError> {
        if is_dynamic(path) {
            return Err(VfsError::Storage(format!(
                "{path} is a read-only dynamic view"
            )));
        }
        let mut conn = self.db.lock();
        let tx = conn.transaction()?;
        let (meta, replaced_blob) = self.write_text_tx(&tx, path, content, None, Writer::System)?;
        tx.commit()?;
        self.remove_blob_dirs(replaced_blob.as_slice());
        Ok(meta)
    }

    /// 解密文本但不记录“读过”。
    ///
    /// `Grep` 扫描用：只有真正出现在结果里的条目才应被标记已读（设计 §6.3）。
    pub fn read_text_unrecorded(&self, path: &VfsPath) -> Result<String, VfsError> {
        let conn = self.db.lock();
        let row = self
            .lookup(&conn, path)?
            .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
        if row.kind != NodeKind::Text {
            return Err(VfsError::Storage(format!("{path} is not a text file")));
        }
        self.open_text(&row)
    }

    /// 把某个文本节点标记为“全文读过”。
    pub fn record_read_full(&self, path: &VfsPath) -> Result<(), VfsError> {
        let conn = self.db.lock();
        let row = self
            .lookup(&conn, path)?
            .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
        self.record_read(&conn, row.id, row.version, row.hash.as_deref(), false)
    }

    /// 仅供测试：清空 Read-before-Edit 记录，模拟“外部已存在、本进程没读过”的文件。
    #[cfg(test)]
    pub fn clear_reads(&self) {
        let conn = self.db.lock();
        let _ = conn.execute("DELETE FROM vfs_reads", []);
    }

    /// 递归列出某目录下的所有节点（不含自身）。
    pub fn list_recursive(&self, path: &VfsPath) -> Result<Vec<NodeMeta>, VfsError> {
        let mut result = Vec::new();
        let mut stack = vec![path.clone()];
        while let Some(current) = stack.pop() {
            for child in self.list(&current)? {
                if child.kind == NodeKind::Dir {
                    stack.push(child.path.clone());
                }
                result.push(child);
            }
        }
        result.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(result)
    }

    /// 读取某个二进制分块；[`Vfs::read_bytes`] 逐块拼出整个文件。
    pub fn read_blob_chunk(&self, path: &VfsPath, idx: u64) -> Result<Vec<u8>, VfsError> {
        let conn = self.db.lock();
        let row = self
            .lookup(&conn, path)?
            .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
        if !row.kind.is_file() {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        let sealed = std::fs::read(self.blob_path(row.id, idx as usize))?;
        self.open_blob(row.id, idx as usize, &sealed)
    }

    // ---------------------------------------------------------------------
    // Read-before-Edit
    // ---------------------------------------------------------------------

    /// 记录一次读取。
    fn record_read(
        &self,
        conn: &Connection,
        id: i64,
        version: u64,
        hash: Option<&str>,
        is_partial: bool,
    ) -> Result<(), VfsError> {
        conn.execute(
            "INSERT INTO vfs_reads (node_id, version, content_hash, is_partial, read_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(node_id) DO UPDATE SET
                version = excluded.version,
                content_hash = excluded.content_hash,
                is_partial = excluded.is_partial,
                read_at = excluded.read_at",
            params![id, version, hash, is_partial as i32, now()],
        )?;
        Ok(())
    }

    /// 写前检查（设计 §6.5 的 1–4 步）。
    fn check_read_before_edit(&self, conn: &Connection, row: &NodeRow) -> Result<(), VfsError> {
        let record: Option<(u64, Option<String>, bool)> = conn
            .query_row(
                "SELECT version, content_hash, is_partial FROM vfs_reads WHERE node_id = ?1",
                params![row.id],
                |result| {
                    Ok((
                        result.get(0)?,
                        result.get(1)?,
                        result.get::<_, i32>(2)? != 0,
                    ))
                },
            )
            .optional()?;

        match record {
            None => Err(VfsError::NotReadYet),
            Some((_, _, true)) => Err(VfsError::PartialRead),
            Some((version, hash, false)) => {
                if version != row.version || hash.as_deref() != row.hash.as_deref() {
                    Err(VfsError::ModifiedSinceRead)
                } else {
                    Ok(())
                }
            }
        }
    }

    // ---------------------------------------------------------------------
    // 写入
    // ---------------------------------------------------------------------

    /// 活跃用量：`(文件字节数, 节点数)`，不含回收站。
    fn active_usage(&self, conn: &Connection) -> Result<(u64, u64), VfsError> {
        usage_where(conn, false)
    }

    /// 文本写入的核心逻辑，要求调用方已持有连接锁与事务。
    ///
    /// 返回值的第二项：被覆盖的是二进制节点时是它的 id。它的分块行已经在事务里删掉，磁盘
    /// 上的分块目录要等调用方**提交之后**再用 [`Self::remove_blob_dirs`] 清理——先删目录的话，
    /// 事务没提交成时节点还是二进制，内容却没了。
    fn write_text_tx(
        &self,
        conn: &Connection,
        path: &VfsPath,
        content: &str,
        origin_chat: Option<&str>,
        writer: Writer,
    ) -> Result<(NodeMeta, Option<i64>), VfsError> {
        self.reject_trash_target(path)?;
        let len = content.len() as u64;
        self.quota.check_text(len)?;
        self.quota.check_disk(&self.storage)?;

        let existing = self.lookup(conn, path)?;
        let parent_id = self.ensure_parent(conn, path, &now())?;
        let now = now();
        let name = path.file_name().expect("non-root path has a name");
        let mime = guess_mime(name).unwrap_or("text/plain");
        let hash = hash_bytes(content.as_bytes());

        let mut replaced_blob = None;
        let (id, version) = match existing {
            None => {
                let (bytes, nodes) = self.active_usage(conn)?;
                self.quota.check_growth(bytes, nodes, len, 1)?;
                conn.execute(
                    "INSERT INTO vfs_nodes
                        (parent_id, name, kind, content_enc, size, mime, mode, version,
                         origin_chat, created_at, updated_at, hash)
                     VALUES (?1, ?2, 'text', NULL, ?3, ?4, 420, 1, ?5, ?6, ?6, ?7)",
                    params![parent_id, name, len, mime, origin_chat, now, hash],
                )?;
                let id = conn.last_insert_rowid();
                let sealed = self.seal_text(id, 1, content)?;
                conn.execute(
                    "UPDATE vfs_nodes SET content_enc = ?1 WHERE id = ?2",
                    params![sealed, id],
                )?;
                (id, 1)
            }
            Some(row) => {
                if row.kind == NodeKind::Dir {
                    return Err(VfsError::IsADirectory(path.to_string()));
                }
                if writer == Writer::Agent {
                    self.check_read_before_edit(conn, &row)?;
                }
                let version = row.version + 1;
                let (bytes, nodes) = self.active_usage(conn)?;
                let delta = len.saturating_sub(row.size);
                self.quota.check_growth(bytes, nodes, delta, 0)?;
                let sealed = self.seal_text(row.id, version, content)?;
                conn.execute(
                    "UPDATE vfs_nodes
                     SET content_enc = ?1, size = ?2, mime = ?3, version = ?4,
                         updated_at = ?5, hash = ?6, kind = 'text'
                     WHERE id = ?7",
                    params![sealed, len, mime, version, now, hash, row.id],
                )?;
                // 原来是二进制：它的分块不再属于这个节点，留着只是白占空间。
                if row.kind != NodeKind::Text {
                    conn.execute("DELETE FROM vfs_chunks WHERE node_id = ?1", params![row.id])?;
                    replaced_blob = Some(row.id);
                }
                (row.id, version)
            }
        };

        // agent 自己的写入视为已读：后续编辑不必再读一遍。系统写入不动读取记录——agent
        // 没看过新内容，它的旧记录因版本不符而失效，下次改之前必须重新读。
        if writer == Writer::Agent {
            self.record_read(conn, id, version, Some(&hash), false)?;
        }

        let row = self
            .lookup(conn, path)?
            .ok_or_else(|| VfsError::Storage("just-written node disappeared".to_owned()))?;
        Ok((self.meta(path, &row), replaced_blob))
    }
}

// ---------------------------------------------------------------------------
// 数据行
// ---------------------------------------------------------------------------

/// `vfs_nodes` 的一行。
#[derive(Debug, Clone)]
struct NodeRow {
    id: i64,
    name: String,
    kind: NodeKind,
    content_enc: Option<Vec<u8>>,
    size: u64,
    mime: Option<String>,
    version: u64,
    created_at: String,
    updated_at: String,
    hash: Option<String>,
    trashed_at: Option<String>,
    trash_origin: Option<String>,
}

impl NodeRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let kind: String = row.get(3)?;
        let kind = NodeKind::parse(&kind).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                3,
                rusqlite::types::Type::Text,
                format!("unknown node kind {kind:?}").into(),
            )
        })?;
        Ok(Self {
            id: row.get(0)?,
            name: row.get(2)?,
            kind,
            content_enc: row.get(4)?,
            size: row.get(5)?,
            mime: row.get(6)?,
            version: row.get(7)?,
            created_at: row.get(8)?,
            updated_at: row.get(9)?,
            hash: row.get(10)?,
            trashed_at: row.get(11)?,
            trash_origin: row.get(12)?,
        })
    }
}

/// SHA-256 十六进制摘要。
fn hash_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

impl VfsStore {
    /// 写二进制节点之前、不需要查数据库的检查：节点类型、只读视图、回收站与配额。
    fn check_blob_target(&self, path: &VfsPath, kind: NodeKind, len: u64) -> Result<(), VfsError> {
        if kind == NodeKind::Dir {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        // 文本节点的内容在 `content_enc` 列里；按分块写会得到一个读不出来的文本节点。
        if kind == NodeKind::Text {
            return Err(VfsError::Storage(format!(
                "{path}: text content must be written with write_text, not as blob chunks"
            )));
        }
        if is_dynamic(path) {
            return Err(VfsError::Storage(format!(
                "{path} is a read-only dynamic view"
            )));
        }
        self.reject_trash_target(path)?;
        self.quota.check_blob(len)?;
        self.quota.check_disk(&self.storage)
    }

    /// 把分块加密后写进暂存目录、换掉节点的分块索引行，写完后把暂存目录换到正式位置。
    ///
    /// 出错时调用方负责 `swap.rollback()` 并让事务回滚。
    fn stage_chunks(
        &self,
        conn: &rusqlite::Connection,
        swap: &mut BlobSwap,
        id: i64,
        chunks: &mut dyn Iterator<Item = Result<Cow<'_, [u8]>, VfsError>>,
    ) -> Result<(), VfsError> {
        conn.execute("DELETE FROM vfs_chunks WHERE node_id = ?1", params![id])?;
        let mut offset = 0u64;
        for (index, chunk) in chunks.enumerate() {
            let chunk = chunk?;
            let sealed = self.seal_blob(id, index, &chunk)?;
            std::fs::write(swap.staging().join(index.to_string()), sealed)?;
            conn.execute(
                "INSERT INTO vfs_chunks (node_id, idx, offset, length, hash)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    id,
                    index as i64,
                    offset as i64,
                    chunk.len() as i64,
                    hash_bytes(&chunk)
                ],
            )?;
            offset += chunk.len() as u64;
        }
        swap.install()?;
        Ok(())
    }

    /// 写入二进制节点的公共实现：整块写入与分段提交共用。
    ///
    /// `chunks` 依次给出 1 MiB 的明文分块（最后一块可以更短），总长必须是 `len`、
    /// 整体 SHA-256 必须是 `hash`。失败时节点保持写之前的样子：数据库的改动随事务回滚，
    /// 磁盘上的旧分块原样留着（见 `swap.rs`）。
    fn write_binary_chunks(
        &self,
        path: &VfsPath,
        kind: NodeKind,
        len: u64,
        hash: &str,
        chunks: &mut dyn Iterator<Item = Result<Cow<'_, [u8]>, VfsError>>,
    ) -> Result<NodeMeta, VfsError> {
        self.check_blob_target(path, kind, len)?;

        let mut conn = self.db.lock();
        let tx = conn.transaction()?;

        let existing = self.lookup(&tx, path)?;
        if let Some(row) = &existing {
            if row.kind == NodeKind::Dir {
                return Err(VfsError::IsADirectory(path.to_string()));
            }
            self.check_read_before_edit(&tx, row)?;
        }
        let parent_id = self.ensure_parent(&tx, path, &now())?;
        let name = path.file_name().expect("non-root path has a name");
        let now_value = now();
        let mime = guess_mime(name).unwrap_or("application/octet-stream");

        let (bytes, nodes) = self.active_usage(&tx)?;
        let delta = len.saturating_sub(existing.as_ref().map_or(0, |row| row.size));
        self.quota
            .check_growth(bytes, nodes, delta, u64::from(existing.is_none()))?;

        let (id, version) = match &existing {
            None => {
                tx.execute(
                    "INSERT INTO vfs_nodes
                        (parent_id, name, kind, size, mime, mode, version, created_at, updated_at, hash)
                     VALUES (?1, ?2, ?3, ?4, ?5, 420, 1, ?6, ?6, ?7)",
                    params![parent_id, name, kind.as_str(), len, mime, now_value, hash],
                )?;
                (tx.last_insert_rowid(), 1u64)
            }
            Some(row) => (row.id, row.version + 1),
        };

        // 磁盘上的分块目录与数据库事务同进退（见 `swap.rs`）：新分块先写进暂存目录，换到
        // 正式位置时旧目录留作备份，事务提交之后才删；提交之前任何一步失败都恢复原状。
        let old_version = existing.as_ref().map(|row| row.version);
        let mut swap = BlobSwap::begin(&self.storage.join("blobs"), id, old_version)?;
        let written = (|| -> Result<(), VfsError> {
            self.stage_chunks(&tx, &mut swap, id, chunks)?;
            // `content_enc` 清空：被覆盖的是文本节点时，那里还留着旧文本的密文。
            tx.execute(
                "UPDATE vfs_nodes
                 SET size = ?1, mime = ?2, version = ?3, updated_at = ?4, hash = ?5, kind = ?6,
                     content_enc = NULL
                 WHERE id = ?7",
                params![len, mime, version, now_value, hash, kind.as_str(), id],
            )?;
            self.record_read(&tx, id, version, Some(hash), false)
        })();
        match written.and_then(|()| tx.commit().map_err(VfsError::from)) {
            Ok(()) => swap.finish(),
            // 没提交的事务在返回时回滚，数据库回到旧的分块行；磁盘跟着恢复。
            Err(error) => {
                swap.rollback();
                return Err(error);
            }
        }
        // 先释放连接锁再重新读取，否则会自锁。
        drop(conn);

        let conn = self.db.lock();
        let row = self
            .lookup(&conn, path)?
            .ok_or_else(|| VfsError::Storage("just-written binary disappeared".to_owned()))?;
        Ok(self.meta(path, &row))
    }
}

// ---------------------------------------------------------------------------
// Vfs 实现
// ---------------------------------------------------------------------------

impl Vfs for VfsStore {
    fn read_bytes(&self, path: &VfsPath) -> Result<Vec<u8>, VfsError> {
        let meta = self.stat(path)?;
        if !meta.kind.is_file() {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        // 文本节点的内容在 `content_enc` 列里，没有 blob 分块；按 UTF-8 字节返回。
        if meta.kind == NodeKind::Text {
            return self.read_text_unrecorded(path).map(String::into_bytes);
        }
        let chunks = meta.size.div_ceil(1024 * 1024);
        let mut out = Vec::with_capacity(meta.size as usize);
        for index in 0..chunks {
            out.extend(self.read_blob_chunk(path, index)?);
        }
        Ok(out)
    }

    fn stat(&self, path: &VfsPath) -> Result<NodeMeta, VfsError> {
        let conn = self.db.lock();
        let row = self
            .lookup(&conn, path)?
            .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
        Ok(self.meta(path, &row))
    }

    fn list(&self, path: &VfsPath) -> Result<Vec<NodeMeta>, VfsError> {
        let conn = self.db.lock();
        let row = self
            .lookup(&conn, path)?
            .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
        if row.kind != NodeKind::Dir {
            return Err(VfsError::NotADirectory(path.to_string()));
        }

        let under_trash = path.starts_with(&self.trash_path());
        let mut statement = conn.prepare(
            "SELECT id, parent_id, name, kind, content_enc, size, mime, version, created_at,
                    updated_at, hash, trashed_at, trash_origin
             FROM vfs_nodes
             WHERE parent_id = ?1 AND (trashed_at IS NULL OR ?2 = 1)
             ORDER BY name ASC",
        )?;
        let rows = statement
            .query_map(params![row.id, under_trash as i32], NodeRow::from_row)?
            .collect::<Result<Vec<_>, _>>()?;

        let mut result = Vec::with_capacity(rows.len());
        for child in rows {
            let child_path = path.join(&child.name)?;
            result.push(self.meta(&child_path, &child));
        }
        Ok(result)
    }

    fn read(
        &self,
        path: &VfsPath,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<FileContent, VfsError> {
        let conn = self.db.lock();
        let row = self
            .lookup(&conn, path)?
            .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
        if row.kind == NodeKind::Dir {
            return Err(VfsError::IsADirectory(path.to_string()));
        }

        if row.kind == NodeKind::Text {
            let text = self.open_text(&row)?;
            let total = text.len() as u64;
            let full = offset.is_none() && limit.is_none();
            let (sliced, is_partial) = if full {
                (text.clone(), false)
            } else {
                let start = offset.unwrap_or(0) as usize;
                let end = match limit {
                    Some(limit) => start.saturating_add(limit as usize),
                    None => usize::MAX,
                };
                let chars: Vec<char> = text.chars().collect();
                if start > chars.len() {
                    return Err(VfsError::RangeOutOfBounds);
                }
                let end = end.min(chars.len());
                (chars[start..end].iter().collect(), true)
            };

            self.record_read(&conn, row.id, row.version, row.hash.as_deref(), is_partial)?;
            Ok(FileContent::Text {
                text: sliced,
                total_bytes: total,
                is_partial,
            })
        } else {
            // 二进制只返回元信息；读取元信息视为完整读取，允许后续覆盖。
            self.record_read(&conn, row.id, row.version, row.hash.as_deref(), false)?;
            Ok(FileContent::Metadata(self.meta(path, &row)))
        }
    }

    fn write_text(
        &self,
        path: &VfsPath,
        content: &str,
        origin_chat: Option<&str>,
    ) -> Result<NodeMeta, VfsError> {
        if is_dynamic(path) {
            return Err(VfsError::Storage(format!(
                "{path} is a read-only dynamic view"
            )));
        }
        let mut conn = self.db.lock();
        let tx = conn.transaction()?;
        let (meta, replaced_blob) =
            self.write_text_tx(&tx, path, content, origin_chat, Writer::Agent)?;
        tx.commit()?;
        self.remove_blob_dirs(replaced_blob.as_slice());
        Ok(meta)
    }

    fn edit_text(
        &self,
        path: &VfsPath,
        old_text: &str,
        new_text: &str,
        replace_all: bool,
    ) -> Result<NodeMeta, VfsError> {
        self.edit_text_count(path, old_text, new_text, replace_all)
            .map(|(meta, _)| meta)
    }

    fn write_binary(
        &self,
        path: &VfsPath,
        data: &[u8],
        kind: NodeKind,
    ) -> Result<NodeMeta, VfsError> {
        let hash = hash_bytes(data);
        let mut chunks = data
            .chunks(BLOB_CHUNK_BYTES)
            .map(|chunk| Ok(Cow::Borrowed(chunk)));
        self.write_binary_chunks(path, kind, data.len() as u64, &hash, &mut chunks)
    }

    fn mkdir_all(&self, path: &VfsPath) -> Result<(), VfsError> {
        if is_dynamic(path) {
            return Err(VfsError::Storage(format!(
                "{path} is a read-only dynamic view"
            )));
        }
        self.reject_trash_target(path)?;
        let mut conn = self.db.lock();
        let tx = conn.transaction()?;
        let now = now();
        self.ensure_dir(&tx, path, &now)?;
        tx.commit()?;
        Ok(())
    }

    fn remove(&self, path: &VfsPath, permanent: bool) -> Result<RemoveOutcome, VfsError> {
        self.remove_entry(path, permanent)
    }

    fn rename(&self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        self.rename_entry(from, to)
    }

    fn copy(&self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        self.copy_entry(from, to)
    }

    fn usage(&self) -> Result<Usage, VfsError> {
        let conn = self.db.lock();
        let (active_bytes, nodes) = usage_where(&conn, false)?;
        let (trash_bytes, trash_nodes) = usage_where(&conn, true)?;
        Ok(Usage {
            active_bytes,
            trash_bytes,
            nodes,
            trash_nodes,
        })
    }

    fn purge_trash(&self) -> Result<u64, VfsError> {
        self.purge_trash_entries()
    }
}

/// 活跃（`trashed = false`）或回收站里（`true`）的 `(文件字节数, 节点数)`；目录不计字节。
fn usage_where(conn: &Connection, trashed: bool) -> Result<(u64, u64), VfsError> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(CASE WHEN kind != 'dir' THEN size ELSE 0 END), 0), COUNT(*)
         FROM vfs_nodes WHERE (trashed_at IS NOT NULL) = ?1",
        [trashed],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// 只读解密节点文本，供 `sbot doctor` 对账使用。
///
/// 与 [`VfsStore::open_text`] 使用同一用途域与 AAD；不写 `vfs_reads`，
/// 因此不会把诊断行为伪装成模型读过文件。
pub(crate) fn decrypt_node_text(
    key: &MasterKey,
    id: i64,
    version: u64,
    sealed: &[u8],
) -> Option<String> {
    let aad = format!("vfs:{id}:{version}");
    let plain = key.open(TEXT_PURPOSE, aad.as_bytes(), sealed).ok()?;
    String::from_utf8(plain).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with(limits: Limits) -> (VfsStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let key = Arc::new(MasterKey::from_bytes([7u8; 32]));
        let store = VfsStore::open(db, key, dir.path().to_path_buf(), limits).unwrap();
        (store, dir)
    }

    fn store() -> (VfsStore, tempfile::TempDir) {
        store_with(Limits::default())
    }

    fn path(raw: &str) -> VfsPath {
        VfsPath::parse(raw).unwrap()
    }

    #[test]
    fn seeds_exist() {
        let (store, _dir) = store();
        for file in ["/AGENTS.md", "/MEMORY.md", "/USER.md"] {
            let meta = store.stat(&path(file)).unwrap();
            assert_eq!(meta.kind, NodeKind::Text);
            assert_eq!(meta.size, 0);
        }
        for dir in [
            "/memory/topics",
            "/memory/notes",
            "/agents",
            "/skills",
            "/trash",
            "/tmp",
        ] {
            assert_eq!(store.stat(&path(dir)).unwrap().kind, NodeKind::Dir);
        }
    }

    #[test]
    fn write_then_read_roundtrip() {
        let (store, _dir) = store();
        let meta = store
            .write_text(&path("/notes/a.md"), "hello 世界", None)
            .unwrap();
        assert_eq!(meta.size, "hello 世界".len() as u64);
        assert_eq!(meta.version, 1);

        let content = store.read(&path("/notes/a.md"), None, None).unwrap();
        match content {
            FileContent::Text {
                text,
                total_bytes,
                is_partial,
            } => {
                assert_eq!(text, "hello 世界");
                assert_eq!(total_bytes, "hello 世界".len() as u64);
                assert!(!is_partial);
            }
            _ => panic!("expected text"),
        }
    }

    #[test]
    fn text_content_is_encrypted_at_rest() {
        let (store, _dir) = store();
        store
            .write_text(&path("/secret.md"), "plaintext-marker", None)
            .unwrap();
        let conn = store.db.lock();
        let sealed: Vec<u8> = conn
            .query_row(
                "SELECT content_enc FROM vfs_nodes WHERE name = 'secret.md'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            !sealed
                .windows(16)
                .any(|window| window == b"plaintext-marker")
        );
    }

    #[test]
    fn overwrite_requires_a_full_read() {
        let (store, _dir) = store();
        store.write_text(&path("/a.md"), "one", None).unwrap();

        // 写入本身会记录“已读”；清除记录模拟外部已存在、本进程没读过的文件。
        {
            let conn = store.db.lock();
            conn.execute("DELETE FROM vfs_reads", []).unwrap();
        }
        let error = store.write_text(&path("/a.md"), "two", None).unwrap_err();
        assert_eq!(error, VfsError::NotReadYet);

        store.read(&path("/a.md"), None, None).unwrap();
        let meta = store.write_text(&path("/a.md"), "two", None).unwrap();
        assert_eq!(meta.version, 2);
    }

    /// 系统写入不经过“先读后写”：没读过也能覆盖；写完不替 agent 记“已读”，所以 agent
    /// 之前的读取记录失效，必须重新读才能改——不会不知情地盖掉系统刚写的内容。
    #[test]
    fn system_writes_skip_the_read_protocol_and_invalidate_the_agents_read() {
        let (store, _dir) = store();
        store.write_text(&path("/STYLE.md"), "v1", None).unwrap();
        {
            let conn = store.db.lock();
            conn.execute("DELETE FROM vfs_reads", []).unwrap();
        }
        // agent 没读过：agent 写入被拒绝，系统写入可以。
        assert_eq!(
            store.write_text(&path("/STYLE.md"), "agent", None),
            Err(VfsError::NotReadYet)
        );
        let meta = store.write_text_system(&path("/STYLE.md"), "v2").unwrap();
        assert_eq!(meta.version, 2);
        assert_eq!(
            store.write_text(&path("/STYLE.md"), "agent", None),
            Err(VfsError::NotReadYet)
        );

        // agent 读过 v2 之后系统又写了 v3：agent 手里的是旧版本，必须重读。
        store.read(&path("/STYLE.md"), None, None).unwrap();
        store.write_text_system(&path("/STYLE.md"), "v3").unwrap();
        assert_eq!(
            store.write_text(&path("/STYLE.md"), "agent", None),
            Err(VfsError::ModifiedSinceRead)
        );
        store.read(&path("/STYLE.md"), None, None).unwrap();
        assert!(store.write_text(&path("/STYLE.md"), "agent", None).is_ok());

        // 新建文件、回收站与动态视图的规则与普通写入一致。
        assert!(store.write_text_system(&path("/new/file.md"), "x").is_ok());
        assert!(matches!(
            store.write_text_system(&path("/trash/x.md"), "x"),
            Err(VfsError::InTrash(_))
        ));
        assert!(
            store
                .write_text_system(&path("/messages/x.md"), "x")
                .is_err()
        );
    }

    #[test]
    fn partial_read_does_not_satisfy_edit() {
        let (store, _dir) = store();
        store
            .write_text(&path("/a.md"), "0123456789", None)
            .unwrap();
        let content = store.read(&path("/a.md"), Some(0), Some(4)).unwrap();
        match content {
            FileContent::Text { is_partial, .. } => assert!(is_partial),
            _ => panic!("expected text"),
        }
        assert_eq!(
            store.write_text(&path("/a.md"), "x", None).unwrap_err(),
            VfsError::PartialRead
        );
    }

    #[test]
    fn stale_read_is_rejected() {
        let (store, _dir) = store();
        store.write_text(&path("/a.md"), "one", None).unwrap();
        store.read(&path("/a.md"), None, None).unwrap();

        // 模拟外部修改：直接改版本号，读取记录保持不变。
        {
            let conn = store.db.lock();
            conn.execute(
                "UPDATE vfs_nodes SET version = version + 1 WHERE name = 'a.md'",
                [],
            )
            .unwrap();
        }
        assert_eq!(
            store.write_text(&path("/a.md"), "two", None).unwrap_err(),
            VfsError::ModifiedSinceRead
        );
    }

    #[test]
    fn edit_requires_unique_match_unless_replace_all() {
        let (store, _dir) = store();
        store.write_text(&path("/a.md"), "foo foo", None).unwrap();
        store.read(&path("/a.md"), None, None).unwrap();

        assert_eq!(
            store
                .edit_text(&path("/a.md"), "foo", "bar", false)
                .unwrap_err(),
            VfsError::EditNotUnique { count: 2 }
        );
        let meta = store.edit_text(&path("/a.md"), "foo", "bar", true).unwrap();
        assert_eq!(meta.version, 2);

        let content = store.read(&path("/a.md"), None, None).unwrap();
        match content {
            FileContent::Text { text, .. } => assert_eq!(text, "bar bar"),
            _ => panic!("expected text"),
        }
    }

    #[test]
    fn edit_missing_text_reports_not_found() {
        let (store, _dir) = store();
        store.write_text(&path("/a.md"), "abc", None).unwrap();
        store.read(&path("/a.md"), None, None).unwrap();
        assert_eq!(
            store
                .edit_text(&path("/a.md"), "zzz", "y", false)
                .unwrap_err(),
            VfsError::EditNotFound
        );
    }

    #[test]
    fn mkdir_list_and_stat() {
        let (store, _dir) = store();
        store.mkdir_all(&path("/projects/alpha")).unwrap();
        store
            .write_text(&path("/projects/alpha/README.md"), "hi", None)
            .unwrap();

        let listing = store.list(&path("/projects/alpha")).unwrap();
        assert_eq!(listing.len(), 1);
        assert_eq!(listing[0].path, path("/projects/alpha/README.md"));

        assert_eq!(
            store.list(&path("/projects/alpha/README.md")).unwrap_err(),
            VfsError::NotADirectory("/projects/alpha/README.md".to_owned())
        );
    }

    #[test]
    fn remove_moves_to_trash_and_restores() {
        let (store, _dir) = store();
        store
            .write_text(&path("/notes/a.md"), "keep me", None)
            .unwrap();

        let outcome = store.remove(&path("/notes/a.md"), false).unwrap();
        let trashed = outcome.trashed_to.unwrap();
        assert!(trashed.to_string().starts_with("/trash/"));
        assert!(store.stat(&path("/notes/a.md")).is_err());
        assert!(store.stat(&trashed).is_ok());

        store.rename(&trashed, &path("/notes/a.md")).unwrap();
        assert!(store.stat(&path("/notes/a.md")).is_ok());
        assert!(store.list(&path("/trash")).unwrap().is_empty());
    }

    #[test]
    fn permanent_remove_deletes_subtree() {
        let (store, _dir) = store();
        store.mkdir_all(&path("/dir")).unwrap();
        store.write_text(&path("/dir/a.md"), "a", None).unwrap();
        store.write_text(&path("/dir/b.md"), "b", None).unwrap();

        let outcome = store.remove(&path("/dir"), true).unwrap();
        assert!(outcome.recursive);
        assert_eq!(outcome.removed_nodes, 3);
        assert!(store.stat(&path("/dir")).is_err());
    }

    #[test]
    fn binary_chunks_roundtrip_and_encrypted() {
        let (store, _dir) = store();
        let data = vec![7u8; BLOB_CHUNK_BYTES + 123];
        let meta = store
            .write_binary(&path("/media/big.bin"), &data, NodeKind::File)
            .unwrap();
        assert_eq!(meta.size, data.len() as u64);

        let first = store.read_blob_chunk(&path("/media/big.bin"), 0).unwrap();
        let second = store.read_blob_chunk(&path("/media/big.bin"), 1).unwrap();
        assert_eq!(first.len(), BLOB_CHUNK_BYTES);
        assert_eq!(second.len(), 123);
        assert!(first.iter().all(|byte| *byte == 7));

        // 直接扫描 blob 目录，确认落盘内容是密文。
        let raw = std::fs::read_dir(_dir.path().join("blobs"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let chunk_file = std::fs::read_dir(raw.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let bytes = std::fs::read(chunk_file.path()).unwrap();
        assert!(
            !bytes.iter().all(|byte| *byte == 7),
            "chunk must be encrypted"
        );
    }

    #[test]
    fn binary_overwrite_requires_read() {
        let (store, _dir) = store();
        store
            .write_binary(&path("/x.bin"), b"one", NodeKind::File)
            .unwrap();
        {
            let conn = store.db.lock();
            conn.execute("DELETE FROM vfs_reads", []).unwrap();
        }
        assert_eq!(
            store
                .write_binary(&path("/x.bin"), b"two", NodeKind::File)
                .unwrap_err(),
            VfsError::NotReadYet
        );
        store.read(&path("/x.bin"), None, None).unwrap();
        let meta = store
            .write_binary(&path("/x.bin"), b"two", NodeKind::File)
            .unwrap();
        assert_eq!(meta.version, 2);
    }

    #[test]
    fn copy_copies_text_and_binary() {
        let (store, _dir) = store();
        store.write_text(&path("/a.md"), "text", None).unwrap();
        store
            .write_binary(&path("/b.bin"), b"bytes", NodeKind::File)
            .unwrap();
        store.mkdir_all(&path("/dst")).unwrap();

        store.copy(&path("/a.md"), &path("/dst/a.md")).unwrap();
        store.copy(&path("/b.bin"), &path("/dst/b.bin")).unwrap();

        match store.read(&path("/dst/a.md"), None, None).unwrap() {
            FileContent::Text { text, .. } => assert_eq!(text, "text"),
            _ => panic!("expected text"),
        }
        assert_eq!(
            store.read_blob_chunk(&path("/dst/b.bin"), 0).unwrap(),
            b"bytes"
        );
    }

    #[test]
    fn copy_respects_the_total_byte_quota() {
        let (store, _dir) = store_with(Limits {
            max_total_bytes: 25,
            min_free_bytes: 0,
            ..Limits::default()
        });
        store
            .write_text(&path("/a.md"), "0123456789", None)
            .unwrap();
        // 10 + 10 = 20，仍在配额内。
        store.copy(&path("/a.md"), &path("/b.md")).unwrap();
        // 再复制 10 字节会超过 25。
        assert!(matches!(
            store.copy(&path("/a.md"), &path("/c.md")).unwrap_err(),
            VfsError::QuotaExceeded { .. }
        ));
        assert!(store.stat(&path("/c.md")).is_err());
    }

    /// 只有 RM / MV 能把东西放进 /trash；直接写入、编辑、复制、建目录都拒绝。
    #[test]
    fn writes_cannot_target_the_trash() {
        let (store, _dir) = store();
        let file = VfsPath::parse("/docs/a.md").unwrap();
        store.write_text(&file, "hello", None).unwrap();
        for target in ["/trash/a.md", "/trash/sub/b.md"] {
            let target = VfsPath::parse(target).unwrap();
            assert!(matches!(
                store.write_text(&target, "x", None),
                Err(VfsError::InTrash(_))
            ));
            assert!(matches!(
                store.write_binary(&target, b"x", NodeKind::Binary),
                Err(VfsError::InTrash(_))
            ));
            assert!(matches!(
                store.copy(&file, &target),
                Err(VfsError::InTrash(_))
            ));
        }
        assert!(matches!(
            store.mkdir_all(&VfsPath::parse("/trash/dir").unwrap()),
            Err(VfsError::InTrash(_))
        ));
        // RM 仍然把文件移进回收站，MV 仍然能把它取出来。
        let outcome = store.remove(&file, false).unwrap();
        let trashed = outcome.trashed_to.unwrap();
        store.rename(&trashed, &file).unwrap();
        assert!(store.stat(&file).is_ok());
    }

    #[test]
    fn rename_rejects_move_into_self() {
        let (store, _dir) = store();
        store.mkdir_all(&path("/a")).unwrap();
        assert_eq!(
            store.rename(&path("/a"), &path("/a/b")).unwrap_err(),
            VfsError::MoveIntoItself
        );
    }

    #[test]
    fn usage_separates_active_and_trash() {
        let (store, _dir) = store();
        store.write_text(&path("/a.md"), "1234", None).unwrap();
        store.write_text(&path("/b.md"), "5678", None).unwrap();
        store.remove(&path("/b.md"), false).unwrap();

        let usage = store.usage().unwrap();
        assert_eq!(usage.active_bytes, 4);
        assert_eq!(usage.trash_bytes, 4);
        assert_eq!(usage.trash_nodes, 1);
    }

    #[test]
    fn quota_is_enforced() {
        let (store, _dir) = store_with(Limits {
            max_text_bytes: 4,
            max_blob_bytes: 4,
            max_total_bytes: 4,
            max_nodes: 100,
            min_free_bytes: 0,
        });
        assert!(store.write_text(&path("/a.md"), "12345", None).is_err());
        assert!(
            store
                .write_binary(&path("/a.bin"), b"12345", NodeKind::File)
                .is_err()
        );
        assert!(store.write_text(&path("/a.md"), "1234", None).is_ok());
        assert!(store.write_text(&path("/b.md"), "x", None).is_err());
    }

    #[test]
    fn dynamic_views_are_not_writable() {
        let (store, _dir) = store();
        assert!(
            store
                .write_text(&path("/messages/x.md"), "x", None)
                .is_err()
        );
        assert!(store.mkdir_all(&path("/sessions/x")).is_err());
    }

    #[test]
    fn trash_purge_removes_old_entries() {
        let (store, _dir) = store();
        store.write_text(&path("/a.md"), "x", None).unwrap();
        let trashed = store
            .remove(&path("/a.md"), false)
            .unwrap()
            .trashed_to
            .unwrap();

        // 手动把 trashed_at 改成 31 天前，触发保留期清理。
        {
            let conn = store.db.lock();
            let old = crate::storage::format_rfc3339(
                Timestamp::now() - SignedDuration::from_hours(31 * 24),
            );
            conn.execute(
                "UPDATE vfs_nodes SET trashed_at = ?1 WHERE name = ?2",
                params![old, trashed.file_name().unwrap()],
            )
            .unwrap();
        }
        let removed = store.purge_trash().unwrap();
        assert_eq!(removed, 1);
        assert!(store.stat(&trashed).is_err());
    }

    fn limits(max_total_bytes: u64, max_nodes: u64) -> Limits {
        Limits {
            max_total_bytes,
            max_nodes,
            min_free_bytes: 0,
            ..Limits::default()
        }
    }

    #[test]
    fn the_trash_is_capped_at_a_tenth_of_the_byte_quota() {
        // 总量 100 字节 → 回收站最多 10 字节。
        let (store, _dir) = store_with(limits(100, 0));
        store.write_text(&path("/a.md"), "aaaaaaaa", None).unwrap();
        let first = store.remove(&path("/a.md"), false).unwrap();
        let first = first.trashed_to.expect("8 bytes fit in the trash");
        store.write_text(&path("/b.md"), "bbbbbbbb", None).unwrap();
        let second = store.remove(&path("/b.md"), false).unwrap();
        // 16 字节超过上限：最早移入的 a 被清除，刚移入的 b 保留。
        assert!(store.stat(&first).is_err());
        assert!(store.stat(&second.trashed_to.unwrap()).is_ok());
        assert_eq!(store.usage().unwrap().trash_bytes, 8);

        // 单独就超过上限的条目无处可放：如实报告为永久删除。
        store
            .write_text(&path("/big.md"), &"x".repeat(20), None)
            .unwrap();
        let big = store.remove(&path("/big.md"), false).unwrap();
        assert!(big.trashed_to.is_none());
        assert_eq!(big.removed_nodes, 1);
    }

    #[test]
    fn the_trash_is_capped_at_a_tenth_of_the_node_quota() {
        // 节点上限 60 → 回收站最多 6 个节点；空文件不占字节，只能按节点数限制。
        let (store, _dir) = store_with(limits(0, 60));
        for index in 0..8 {
            store
                .write_text(&path(&format!("/many/{index}.md")), "", None)
                .unwrap();
        }
        let outcome = store.remove(&path("/many"), false).unwrap();
        assert!(outcome.trashed_to.is_none(), "9 nodes exceed the cap of 6");
        assert_eq!(outcome.removed_nodes, 9);
        assert_eq!(store.usage().unwrap().trash_nodes, 0);
    }

    #[test]
    fn restoring_from_the_trash_respects_the_quota() {
        let (store, _dir) = store_with(limits(1000, 0));
        store
            .write_text(&path("/a.md"), &"a".repeat(60), None)
            .unwrap();
        let trashed = store
            .remove(&path("/a.md"), false)
            .unwrap()
            .trashed_to
            .unwrap();
        // 删除释放了活跃配额，于是又写满了它。
        store
            .write_text(&path("/b.md"), &"b".repeat(960), None)
            .unwrap();
        let error = store.rename(&trashed, &path("/a.md")).unwrap_err();
        assert!(matches!(error, VfsError::QuotaExceeded { .. }), "{error:?}");
        // 腾出空间后可以恢复。
        store.remove(&path("/b.md"), true).unwrap();
        store.rename(&trashed, &path("/a.md")).unwrap();
        assert!(store.stat(&path("/a.md")).is_ok());
    }
}
