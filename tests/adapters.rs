//! 启动真正的示例进程，通过 API 测试发现、策略及重启；不启动守护进程。

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use scapegoat_bot::adapters::AdapterManager;
use scapegoat_bot::agent::{ToolResult, TurnEvidence};
use scapegoat_bot::config::{AdapterActionOverride, AdapterConfig};
use scapegoat_bot::storage::{Database, crypto::MasterKey};
use scapegoat_bot::tools::{Tool, ToolContext, api::ApiTool};
use scapegoat_bot::vfs::{quota::Limits, sqlite::VfsStore};
use serde_json::{Value, json};

const EXAMPLE: &str = include_str!("../examples/adapter_echo.py");

// 只给测试记录收到的原始请求；特殊 echo 回完后杀掉的也是此测试自己的 Python 进程。
const TRACE_REQUESTS: &str = r#"
import json
import os
import runpy
import signal
import sys

stdin = sys.stdin.buffer
with open(sys.argv[2], "ab") as log:
    class TracedStdin:
        @property
        def buffer(self):
            for line in stdin:
                log.write(line)
                log.flush()
                text = json.loads(line).get("params", {}).get("text")
                if text == "crash test process":
                    os.kill(os.getpid(), signal.SIGTERM)
                yield line
                if text == "end test process":
                    os.kill(os.getpid(), signal.SIGTERM)

    sys.stdin = TracedStdin()
    runpy.run_path(sys.argv[1], run_name="__main__")
"#;

fn python() -> Option<&'static str> {
    let program = if cfg!(windows) { "python" } else { "python3" };
    match std::process::Command::new(program)
        .arg("--version")
        .output()
    {
        Ok(output) => {
            assert!(output.status.success(), "{program} --version: {output:?}");
            Some(program)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!("Skipping adapter integration test: {program} is not on PATH.");
            None
        }
        Err(error) => panic!("cannot run {program}: {error}"),
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    script: PathBuf,
    trace: PathBuf,
    context: ToolContext,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let vfs = VfsStore::open(
            Arc::new(Database::open_in_memory().unwrap()),
            Arc::new(MasterKey::from_bytes([7; 32])),
            dir.path().join("vfs"),
            Limits::default(),
        )
        .unwrap();
        let script = dir.path().join("example.py");
        std::fs::write(&script, EXAMPLE).unwrap();
        let trace = dir.path().join("requests.jsonl");
        Self {
            _dir: dir,
            script,
            trace,
            context: ToolContext::new(Arc::new(vfs), None),
        }
    }

    fn config(&self, python: &str) -> AdapterConfig {
        AdapterConfig {
            name: "home".to_owned(),
            command: python.to_owned(),
            args: vec![
                "-c".to_owned(),
                TRACE_REQUESTS.to_owned(),
                self.script.to_str().unwrap().to_owned(),
                self.trace.to_str().unwrap().to_owned(),
            ],
            ..AdapterConfig::default()
        }
    }

    async fn call(&self, tool: &ApiTool, owner: bool, action: &str, params: Value) -> ToolResult {
        let mut context = self.context.clone();
        if owner {
            context.evidence = TurnEvidence::owner("control");
        }
        tool.execute(&context, json!({"action": action, "params": params}))
            .await
    }

    fn requests(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.trace)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    async fn kill_between_calls(&self, tool: &ApiTool) {
        let params = json!({"text":"end test process"});
        assert_eq!(
            json_result(self.call(tool, true, "home.echo", params.clone()).await),
            params
        );
        // 死亡由操作系统报告，不猜测进程退出需要等多久；列表不会重启它。
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let list = json_result(
                    self.call(tool, false, "api.list", json!({"namespace":"home"}))
                        .await,
                );
                if list["adapters"][0]["state"] == "failed" {
                    assert_eq!(list["items"], json!([]));
                    assert!(
                        list["adapters"][0]["error"]
                            .as_str()
                            .unwrap()
                            .contains("exited:")
                    );
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fixture process exits after replying");
    }
}

async fn api(config: AdapterConfig) -> ApiTool {
    ApiTool::new(None, None, 0, 0, None, Vec::new(), None)
        .with_adapters(Arc::new(AdapterManager::connect(&[config]).await))
}

fn json_result(result: ToolResult) -> Value {
    assert!(!result.is_error, "{}", result.content);
    serde_json::from_str(&result.content).unwrap()
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn capture_logs() -> (LogBuffer, tracing::subscriber::DefaultGuard) {
    let output = LogBuffer::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    (output, tracing::subscriber::set_default(subscriber))
}

fn logs(buffer: &LogBuffer) -> String {
    String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap()
}

#[tokio::test]
async fn example_actions_are_discovered_checked_and_called() {
    let Some(python) = python() else {
        return;
    };
    let fixture = Fixture::new();
    let (output, _subscriber) = capture_logs();
    let mut config = fixture.config(python);
    config.actions.insert(
        "echo".to_owned(),
        AdapterActionOverride {
            requires_owner_intent: Some(false),
            destructive: Some(true),
            ..AdapterActionOverride::default()
        },
    );
    config
        .actions
        .insert("unlisted".to_owned(), AdapterActionOverride::default());
    let tool = api(config).await;
    let logs = logs(&output);
    assert!(
        logs.lines().any(|line| line.contains("WARN")
            && line.contains("ignored adapter override that would loosen an attribute")
            && line.contains("adapter=home")
            && line.contains("action=echo")
            && line.contains("attribute=requires_owner_intent")),
        "{logs}"
    );
    assert!(
        logs.lines()
            .any(|line| line.contains("WARN") && line.contains("action=unlisted")),
        "{logs}"
    );

    let list = json_result(
        fixture
            .call(
                &tool,
                false,
                "api.list",
                json!({"namespace":"home", "category":"adapter", "limit":1, "offset":1}),
            )
            .await,
    );
    assert_eq!(list["total"], 2);
    assert_eq!(list["adapters"], json!([{"name":"home", "state":"ready"}]));
    assert_eq!(
        list["items"],
        json!([{
            "action":"home.shout", "category":"adapter", "reach":"external_write", "summary":"Uppercase text.",
            "hold_allowed":true, "requires_owner_intent":true, "destructive":false
        }])
    );
    let help = json_result(
        fixture
            .call(&tool, false, "api.help", json!({"action":"home.echo"}))
            .await,
    );
    assert_eq!(help["reach"], "internal");
    assert_eq!(help["requires_owner_intent"], true);
    assert_eq!(help["destructive"], true);
    assert_eq!(help["params"], json!({"text":{"type":"string"}}));
    assert_eq!(help["target_field"], Value::Null);
    assert_eq!(help["scope_field"], Value::Null);

    let describe = json!({"id": 1, "method": "describe", "protocol": 1});
    assert_eq!(fixture.requests(), vec![describe.clone()]);
    let denied = fixture
        .call(&tool, false, "home.shout", json!({"text":"no"}))
        .await;
    assert!(
        denied.is_error
            && denied
                .content
                .starts_with("owner_intent_required: home.shout"),
        "{denied:?}"
    );
    let unknown = fixture
        .call(&tool, true, "home.echo", json!({"extra":"no"}))
        .await;
    assert!(
        unknown.is_error
            && unknown
                .content
                .contains("home.echo does not accept [\"extra\"]"),
        "{unknown:?}"
    );
    assert_eq!(fixture.requests(), vec![describe]);

    let text = json!({"text":"Héllo"});
    assert_eq!(
        json_result(fixture.call(&tool, true, "home.echo", text.clone()).await),
        text
    );
    let app_error = fixture.call(&tool, true, "home.shout", json!({})).await;
    assert!(
        app_error.is_error
            && app_error
                .content
                .ends_with("shout requires a string text parameter"),
        "{app_error:?}"
    );
    assert_eq!(
        json_result(fixture.call(&tool, true, "home.shout", text).await),
        "HÉLLO"
    );
    let requests = fixture.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[1],
        json!({"id":2, "method":"call", "action":"echo", "params":{"text":"Héllo"}})
    );
    assert_eq!(requests[3]["id"], 4);

    fixture.kill_between_calls(&tool).await;
    assert_eq!(
        json_result(fixture.call(&tool, true, "home.echo", json!({})).await),
        json!({})
    );
    let requests = fixture.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request["method"] == "describe")
            .count(),
        2
    );
    assert_eq!(requests.last().unwrap()["id"], 2);

    // 已收到请求才崩溃时，不能知道动作是否生效，不能在同一次调用里重发。
    let count = requests.len();
    let crash = fixture
        .call(
            &tool,
            true,
            "home.echo",
            json!({"text":"crash test process"}),
        )
        .await;
    assert!(
        crash.is_error && crash.content.contains("adapter \"home\" call failed"),
        "{crash:?}"
    );
    assert_eq!(fixture.requests().len(), count + 1);
    assert_eq!(
        json_result(fixture.call(&tool, true, "home.echo", json!({})).await),
        json!({})
    );
    assert_eq!(fixture.requests().len(), count + 3);
}

#[tokio::test]
async fn restart_rechecks_changed_attributes_and_failure_is_terminal() {
    let Some(python) = python() else {
        return;
    };
    let fixture = Fixture::new();
    let before = EXAMPLE.replace(
        "\"reach\": \"internal\"",
        "\"reach\": \"internal\", \"requires_owner_intent\": False",
    );
    assert_ne!(before, EXAMPLE);
    std::fs::write(&fixture.script, before).unwrap();
    let (output, _subscriber) = capture_logs();
    let tool = api(fixture.config(python)).await;
    assert_eq!(
        json_result(fixture.call(&tool, false, "home.echo", json!({})).await),
        json!({})
    );

    fixture.kill_between_calls(&tool).await;
    std::fs::write(&fixture.script, EXAMPLE).unwrap();
    let count = fixture.requests().len();
    let denied = fixture.call(&tool, false, "home.echo", json!({})).await;
    assert!(
        denied.is_error
            && denied
                .content
                .starts_with("owner_intent_required: home.echo"),
        "{denied:?}"
    );
    assert_eq!(
        fixture.requests()[count..],
        [json!({"id":1, "method":"describe", "protocol":1})]
    );
    let logs = logs(&output);
    assert!(
        logs.lines().any(|line| line.contains("INFO")
            && line.contains("adapter=home")
            && line.contains("adapter description changed after restart")),
        "{logs}"
    );
    assert_eq!(
        json_result(fixture.call(&tool, true, "home.echo", json!({})).await),
        json!({})
    );

    fixture.kill_between_calls(&tool).await;
    let invalid = EXAMPLE.replace("return {\"protocol\": 1", "return {\"protocol\": 2");
    assert_ne!(invalid, EXAMPLE);
    std::fs::write(&fixture.script, invalid).unwrap();
    let count = fixture.requests().len();
    let failure = fixture.call(&tool, true, "home.echo", json!({})).await;
    assert!(
        failure.is_error
            && failure.content.contains("adapter \"home\" restart failed")
            && failure
                .content
                .contains("unsupported protocol version 2; expected 1"),
        "{failure:?}"
    );
    assert_eq!(fixture.requests().len(), count + 1);
    std::fs::write(&fixture.script, EXAMPLE).unwrap();
    let still_failed = fixture.call(&tool, true, "home.echo", json!({})).await;
    assert!(still_failed.is_error);
    assert_eq!(still_failed.content, failure.content);
    assert_eq!(fixture.requests().len(), count + 1);
    let list = json_result(
        fixture
            .call(&tool, false, "api.list", json!({"namespace":"home"}))
            .await,
    );
    assert_eq!(list["items"], json!([]));
    assert_eq!(
        list["adapters"],
        json!([{"name":"home", "state":"failed", "error":failure.content}])
    );
}
