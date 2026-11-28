//! 外部 stdio 进程共用的有界读行、stderr 转发与退出。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Child;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// 进程类型只影响日志的标签，管道与退出操作不依赖协议。
#[derive(Clone, Copy, Debug)]
pub(crate) enum StdioPeer {
    Mcp,
    Adapter,
}

/// 协议事务会持锁等管道；先取消这些等待，退出才能拿到子进程句柄。
/// 信号保留给后来进入的事务，以免刚关掉进程又触发一次重启。
#[derive(Default)]
pub(crate) struct StdioStop(watch::Sender<bool>);

impl StdioStop {
    pub(crate) fn request(&self) {
        self.0.send_replace(true);
    }

    pub(crate) async fn wait(&self) {
        let _ = self.0.subscribe().wait_for(|&requested| requested).await;
    }
}

/// Windows 的子进程管道读在阻塞线程里；先终结子进程使管道读到 EOF，再结束运行时。
pub(crate) async fn stop_child(peer: StdioPeer, name: &str, child: &mut Child) {
    let error = match tokio::time::timeout(Duration::from_secs(2), child.kill()).await {
        Ok(Ok(())) => return,
        Ok(Err(error)) => error.to_string(),
        Err(_) => "timed out waiting for process exit".to_owned(),
    };
    tracing::warn!(?peer, %name, %error, "cannot finish shutting down stdio process");
}

/// stderr 一行最多留下的字节数；超出的部分读掉丢弃。
pub(crate) const MAX_STDERR_LINE_BYTES: usize = 4 * 1024;
/// 为启动失败的诊断留下的 stderr 行数。
pub(crate) const STDERR_TAIL_LINES: usize = 20;

/// 一个 stdio 子进程 stderr 的最近几行。
pub(crate) type StderrTail = Arc<Mutex<std::collections::VecDeque<String>>>;

/// 读子进程的 stderr 直到它关闭：逐行写进日志（`debug` 级），最近几行留在 `tail`。
///
/// stderr 必须一直有人读：管道写满后，服务器会卡在写诊断输出上。所以超长的行截断后接着
/// 读，不因为它停下。
pub(crate) async fn forward_stderr(
    peer: StdioPeer,
    name: String,
    stderr: impl AsyncRead + Unpin,
    tail: StderrTail,
) {
    let mut reader = BufReader::new(stderr);
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match read_capped_line(&mut reader, &mut raw, MAX_STDERR_LINE_BYTES).await {
            Ok(true) => {}
            Ok(false) | Err(_) => return,
        }
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        // 抽出共用读取器不改变 MCP 的日志过滤目标。
        match peer {
            StdioPeer::Mcp => {
                tracing::debug!(target: "scapegoat_bot::mcp", server = %name, "MCP stderr: {line}")
            }
            StdioPeer::Adapter => {
                tracing::debug!(target: "scapegoat_bot::adapters", adapter = %name, "Adapter stderr: {line}")
            }
        }
        let mut kept = tail.lock().expect("stderr tail lock");
        if kept.len() == STDERR_TAIL_LINES {
            kept.pop_front();
        }
        kept.push_back(line.to_owned());
    }
}

/// 读一行到 `raw`，最多留 `limit` 字节，超出的读掉丢弃。流已经结束、什么都没读到时返回
/// `false`。
pub(crate) async fn read_capped_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    raw: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<bool> {
    let mut read_any = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(read_any);
        }
        read_any = true;
        let (chunk, done) = match available.iter().position(|byte| *byte == b'\n') {
            Some(position) => (&available[..=position], true),
            None => (available, false),
        };
        let consumed = chunk.len();
        let room = limit.saturating_sub(raw.len());
        raw.extend_from_slice(&chunk[..consumed.min(room)]);
        reader.consume(consumed);
        if done {
            return Ok(true);
        }
    }
}

/// 握手失败时可能已退出，也可能还没关闭 stderr；最多多等半秒以收集诊断。
/// 尾部只出现在日志里，stderr 不是协议输出，不能拼入模型可读的错误。
pub(crate) async fn log_start_failure(
    peer: StdioPeer,
    name: &str,
    task: Option<JoinHandle<()>>,
    tail: &StderrTail,
) {
    if let Some(task) = task {
        let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
    }
    let tail = tail
        .lock()
        .expect("stderr tail lock")
        .iter()
        .cloned()
        .collect::<Vec<_>>();
    if !tail.is_empty() {
        let text = tail.join("\n");
        match peer {
            StdioPeer::Mcp => {
                tracing::warn!(target: "scapegoat_bot::mcp", server = %name, "MCP server stderr before it failed:\n{text}")
            }
            StdioPeer::Adapter => {
                tracing::warn!(target: "scapegoat_bot::adapters", adapter = %name, "Adapter stderr before it failed:\n{text}")
            }
        }
    }
}

/// 分块读一行，超限即拒绝，不为攻击者未终结的行分配无界内存。
/// 返回所读字节（包括读到的换行）；由各协议决定如何校验编码和行尾。
pub(crate) async fn read_line_bytes(
    reader: &mut (impl AsyncBufRead + Unpin),
    limit: usize,
    overflow_message: &'static str,
) -> std::io::Result<Vec<u8>> {
    let mut raw = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            break;
        }
        let (chunk, done) = match available.iter().position(|byte| *byte == b'\n') {
            Some(position) => (&available[..=position], true),
            None => (available, false),
        };
        let consumed = chunk.len();
        if raw.len().saturating_add(consumed) > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                overflow_message,
            ));
        }
        raw.extend_from_slice(chunk);
        reader.consume(consumed);
        if done {
            break;
        }
    }
    Ok(raw)
}
