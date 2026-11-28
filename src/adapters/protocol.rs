//! 适配器协议 v1：每个请求只读一个带相同 id 的响应。不支持事件或通知。

use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tracing::warn;

use crate::actions::{ActionSpec, Category, Executor, Reach};
use crate::config::{AdapterConfig, valid_adapter_action_name};
use crate::stdio::{
    StderrTail, StdioPeer, forward_stderr, log_start_failure, read_line_bytes, stop_child,
};

const VERSION: u64 = 1;
/// 一帧（含换行）最多 1 MiB，避免进程用未终结的长行撑爆 sbot。
const MAX_LINE_BYTES: usize = 1024 * 1024;
/// 发现动作必须在 10 秒内完成，包括写请求与等响应。
const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(10);
/// 调用等待上限 30 秒；超时并不能证明动作没有生效。
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) type Description = BTreeMap<String, DescribedAction>;

#[derive(PartialEq)]
pub(crate) struct DescribedAction {
    pub(crate) spec: ActionSpec<String>,
    /// 即使宿主机的覆盖吸收了属性变动，也要识别再次 describe 时的声明变化。
    declared: DeclaredAttributes,
}

#[derive(Deserialize, PartialEq)]
struct DeclaredAttributes {
    reach: Option<Reach>,
    requires_owner_intent: Option<bool>,
    destructive: Option<bool>,
}

#[derive(Deserialize)]
struct AdvertisedAction {
    name: String,
    summary: String,
    params: Map<String, Value>,
    #[serde(default)]
    returns: String,
    #[serde(default)]
    examples: Vec<String>,
    #[serde(flatten)]
    attributes: DeclaredAttributes,
}

#[derive(Deserialize)]
struct DescribeResult {
    protocol: u64,
    actions: Vec<AdvertisedAction>,
}

fn describe(config: &AdapterConfig, value: Value) -> Result<Description> {
    let response: DescribeResult =
        serde_json::from_value(value).context("invalid describe result")?;
    ensure!(
        response.protocol == VERSION,
        "unsupported protocol version {}; expected {VERSION}",
        response.protocol
    );
    let mut actions = BTreeMap::new();
    for action in response.actions {
        let wire = action.name.clone();
        ensure!(
            valid_adapter_action_name(&wire),
            "invalid action name {wire:?}: must match ^[a-z][a-z0-9_]{{0,63}}$"
        );
        ensure!(
            !actions.contains_key(&wire),
            "duplicate action name {wire:?}"
        );
        actions.insert(wire, action.into_spec(config));
    }
    for action in config
        .actions
        .keys()
        .filter(|name| !actions.contains_key(*name))
    {
        warn!(adapter = %config.name, %action, "adapter override names an action that was not described");
    }
    Ok(actions)
}

impl AdvertisedAction {
    fn into_spec(self, config: &AdapterConfig) -> DescribedAction {
        let mut spec = ActionSpec {
            action: format!("{}.{}", config.name, self.name),
            category: Category::Adapter,
            executor: Executor::Adapter {
                adapter: config.name.clone(),
                wire: self.name.clone(),
            },
            reach: self.attributes.reach.unwrap_or(Reach::ExternalWrite),
            summary: self.summary,
            params: Value::Object(self.params),
            returns: self.returns,
            requires_owner_intent: self.attributes.requires_owner_intent.unwrap_or(true),
            scope_field: None,
            target_field: None,
            destructive: self.attributes.destructive.unwrap_or(false),
            examples: self.examples,
        };
        if let Some(override_) = config.actions.get(&self.name) {
            if let Some(reach) = override_.reach {
                spec.reach = tighten(config, &self.name, "reach", spec.reach, reach);
            }
            if let Some(owner) = override_.requires_owner_intent {
                spec.requires_owner_intent = tighten(
                    config,
                    &self.name,
                    "requires_owner_intent",
                    spec.requires_owner_intent,
                    owner,
                );
            }
            if let Some(destructive) = override_.destructive {
                spec.destructive = tighten(
                    config,
                    &self.name,
                    "destructive",
                    spec.destructive,
                    destructive,
                );
            }
        }
        DescribedAction {
            spec,
            declared: self.attributes,
        }
    }
}

/// 每个属性独立取更严的值，放宽一个属性不妨碍同一项配置收紧另一个。
fn tighten<T: Ord>(
    config: &AdapterConfig,
    action: &str,
    attribute: &str,
    declared: T,
    custom: T,
) -> T {
    if custom < declared {
        warn!(adapter = %config.name, %action, %attribute, "ignored adapter override that would loosen an attribute");
    }
    declared.max(custom)
}

/// 请求发送成功后，适配器返回的应用错误仍是正常的协议响应，不需要重启。
enum Reply {
    Result(Value),
    Error(String),
}

impl Reply {
    fn into_result(self) -> Result<Value, String> {
        match self {
            Self::Result(value) => Ok(value),
            Self::Error(message) => Err(message),
        }
    }
}

pub(super) struct Process {
    // 抛弃部分读写的流时，句柄一同丢弃并终结子进程，不把旧响应当作新调用的响应。
    child: Child,
    writer: ChildStdin,
    reader: BufReader<ChildStdout>,
    next_id: u64,
}

impl Process {
    pub(super) async fn launch(config: &AdapterConfig) -> Result<(Self, Description), String> {
        let mut child = Command::new(&config.command)
            .args(&config.args)
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot start adapter {:?}: {e}", config.name))?;
        let writer = child.stdin.take().expect("piped adapter stdin");
        let reader = BufReader::new(child.stdout.take().expect("piped adapter stdout"));
        let tail = StderrTail::default();
        let stderr_task = child.stderr.take().map(|stderr| {
            tokio::spawn(forward_stderr(
                StdioPeer::Adapter,
                config.name.clone(),
                stderr,
                tail.clone(),
            ))
        });
        let mut process = Self {
            child,
            writer,
            reader,
            next_id: 1,
        };
        let result = process
            .request(
                &config.name,
                "describe",
                json!({"protocol": VERSION}),
                DESCRIBE_TIMEOUT,
            )
            .await
            .and_then(|reply| reply.into_result())
            .and_then(|value| {
                describe(config, value)
                    .map_err(|e| format!("adapter {:?} describe failed: {e:#}", config.name))
            });
        match result {
            Ok(actions) => Ok((process, actions)),
            Err(error) => {
                // 让 stderr 有机会读到退出前的尾部，不把它当成握手错误内容返回。
                drop(process);
                log_start_failure(StdioPeer::Adapter, &config.name, stderr_task, &tail).await;
                Err(error)
            }
        }
    }

    pub(super) fn check_alive(&mut self, name: &str) -> Result<(), String> {
        match self.child.try_wait() {
            Ok(None) => Ok(()),
            Ok(Some(status)) => Err(format!("adapter {name:?} exited: {status}")),
            Err(error) => Err(format!(
                "cannot check adapter {name:?} process status: {error}"
            )),
        }
    }

    pub(super) async fn shutdown(&mut self, name: &str) {
        stop_child(StdioPeer::Adapter, name, &mut self.child).await;
    }

    /// 外层错误表示流不可用；内层错误表示调用被拒（本地帧限制或适配器应用错误）。
    pub(super) async fn call(
        &mut self,
        name: &str,
        wire: &str,
        params: Value,
    ) -> Result<Result<Value, String>, String> {
        self.request(
            name,
            "call",
            json!({"action": wire, "params": params}),
            CALL_TIMEOUT,
        )
        .await
        .map(Reply::into_result)
    }

    async fn request(
        &mut self,
        name: &str,
        method: &str,
        mut request: Value,
        timeout: Duration,
    ) -> Result<Reply, String> {
        let id = self.next_id;
        request["id"] = json!(id);
        request["method"] = json!(method);
        let mut line = serde_json::to_vec(&request).expect("JSON values serialize");
        if line.len() >= MAX_LINE_BYTES {
            return Ok(Reply::Error(format!(
                "adapter {name:?} {method} request line exceeds 1 MiB"
            )));
        }
        line.push(b'\n');
        self.next_id += 1;
        exchange(
            &mut self.reader,
            &mut self.writer,
            &line,
            id,
            name,
            method,
            timeout,
        )
        .await
    }
}

async fn exchange(
    reader: &mut (impl AsyncBufRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
    line: &[u8],
    id: u64,
    name: &str,
    method: &str,
    timeout: Duration,
) -> Result<Reply, String> {
    let result = tokio::time::timeout(timeout, async {
        writer
            .write_all(line)
            .await
            .context("cannot write request")?;
        writer.flush().await.context("cannot flush request")?;
        let raw = read_line_bytes(reader, MAX_LINE_BYTES, "response line exceeds 1 MiB")
            .await
            .context("cannot read response")?;
        read_reply(&raw, id)
    })
    .await;
    let failure = |detail: &str| format!("adapter {name:?} {method} failed: {detail}");
    match result {
        Ok(Ok(Reply::Error(message))) => Ok(Reply::Error(failure(&message))),
        Ok(Ok(reply)) => Ok(reply),
        Ok(Err(error)) => Err(failure(&format!("{error:#}"))),
        Err(_) => Err(format!(
            "adapter {name:?} {method} timed out after {} s",
            timeout.as_secs()
        )),
    }
}

fn read_reply(raw: &[u8], id: u64) -> Result<Reply> {
    ensure!(!raw.is_empty(), "process closed stdout before replying");
    ensure!(raw.ends_with(b"\n"), "response is not newline-terminated");
    let text = std::str::from_utf8(raw).context("response is not UTF-8")?;
    let mut object: Map<String, Value> =
        serde_json::from_str(text).context("response must be a JSON object")?;
    ensure!(
        object.get("id").and_then(Value::as_u64) == Some(id),
        "response id does not match request id {id}"
    );
    match (object.remove("result"), object.remove("error")) {
        // `null` 是合法结果，不能用 Option<Value> 把它和缺少 result 混为一谈。
        (Some(value), None) => Ok(Reply::Result(value)),
        (None, Some(error)) => error
            .get("message")
            .and_then(Value::as_str)
            .map(|message| Reply::Error(message.to_owned()))
            .ok_or_else(|| anyhow!("response error must contain a string message")),
        _ => bail!("response must contain exactly one of result or error"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, sink, split};

    #[test]
    fn response_requires_matching_id_one_payload_and_utf8_newline() {
        let null = read_reply(b"{\"id\":2,\"result\":null,\"extra\":123}\n", 2).unwrap();
        assert_eq!(null.into_result().unwrap(), Value::Null);
        for (frame, detail) in [
            (b"".as_slice(), "process closed stdout"),
            (
                b"{\"id\":2,\"result\":1}".as_slice(),
                "not newline-terminated",
            ),
            (b"{\"id\":2,\"result\":\"\xff\"}\n".as_slice(), "not UTF-8"),
            (
                b"{\"id\":1,\"result\":1}\n".as_slice(),
                "does not match request id 2",
            ),
            (b"{\"id\":2}\n".as_slice(), "exactly one of result or error"),
            (
                b"{\"id\":2,\"result\":null,\"error\":{\"message\":\"no\"}}\n".as_slice(),
                "exactly one of result or error",
            ),
            (
                b"{\"id\":2,\"error\":{}}\n".as_slice(),
                "contain a string message",
            ),
        ] {
            let error = read_reply(frame, 2).err().unwrap();
            assert!(error.to_string().contains(detail), "{error:#}");
        }
    }

    #[test]
    fn describe_rejects_bad_names_duplicates_and_non_object_params() {
        let config = AdapterConfig::default();
        let action = json!({"name":"echo", "summary":"Echo params", "params":{"text":{"type":"string"}}, "ignored":123});
        let response = |actions| json!({"protocol":1,"actions":actions, "ignored":["yes"]});
        let ok = describe(&config, response(json!([action]))).unwrap();
        assert_eq!(ok["echo"].spec.reach, Reach::ExternalWrite);
        let duplicate = describe(&config, response(json!([action, action])))
            .err()
            .unwrap();
        assert_eq!(duplicate.to_string(), "duplicate action name \"echo\"");
        let mut invalid = action;
        invalid["name"] = json!("echo.bad");
        let bad_name = describe(&config, response(json!([invalid]))).err().unwrap();
        assert!(
            bad_name
                .to_string()
                .starts_with("invalid action name \"echo.bad\"")
        );
        invalid["name"] = json!("echo");
        invalid["params"] = json!([]);
        let bad_params = describe(&config, response(json!([invalid]))).err().unwrap();
        assert!(format!("{bad_params:#}").starts_with("invalid describe result: invalid type"));
    }

    #[tokio::test]
    async fn transport_rejects_an_oversized_line() {
        let raw = vec![b'x'; MAX_LINE_BYTES + 1];
        let mut reader = raw.as_slice();
        let error = exchange(
            &mut reader,
            &mut sink(),
            b"{}\n",
            1,
            "home",
            "call",
            CALL_TIMEOUT,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(
            error,
            "adapter \"home\" call failed: cannot read response: response line exceeds 1 MiB"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn describe_and_call_time_out_while_waiting_for_reply() {
        for (method, duration, seconds) in [
            ("describe", DESCRIBE_TIMEOUT, 10),
            ("call", CALL_TIMEOUT, 30),
        ] {
            let (client, _peer) = duplex(64);
            let (read, mut write) = split(client);
            let started = tokio::time::Instant::now();
            let error = exchange(
                &mut BufReader::new(read),
                &mut write,
                b"{}\n",
                1,
                "home",
                method,
                duration,
            )
            .await
            .err()
            .unwrap();
            assert_eq!(started.elapsed(), Duration::from_secs(seconds));
            assert_eq!(
                error,
                format!("adapter \"home\" {method} timed out after {seconds} s")
            );
        }
    }
}
