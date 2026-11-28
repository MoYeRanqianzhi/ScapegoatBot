//! 用真实守护进程和控制通道跑一回合。模型由本地 SSE 应答，不需要 QQ、NapCat 或外部 API。

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use scapegoat_bot::config::AdapterConfig;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};

const TIMEOUT: Duration = Duration::from_secs(20);

/// Python 不是运行 sbot 的依赖；有它就把同一份示例适配器接到这个实例上。
fn example_adapter(home: &Path) -> Option<AdapterConfig> {
    let command = if cfg!(windows) { "python" } else { "python3" };
    match std::process::Command::new(command)
        .arg("--version")
        .output()
    {
        Ok(output) => assert!(output.status.success(), "{command} --version: {output:?}"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => panic!("cannot run {command}: {error}"),
    }
    let script = home.join("adapter_echo.py");
    std::fs::write(
        &script,
        include_str!("../skills/sbot-adapters/references/adapter_echo.py"),
    )
    .unwrap();
    Some(AdapterConfig {
        name: "home".to_owned(),
        command: command.to_owned(),
        args: vec![script.to_str().unwrap().to_owned()],
        blocked_in_hold: true,
        ..AdapterConfig::default()
    })
}

fn sbot(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sbot"));
    command
        .env("SBOT_HOME", home)
        .env_remove("XDG_RUNTIME_DIR")
        .env("RUST_LOG", "info")
        .kill_on_drop(true);
    command
}

fn launch(home: &Path, listener: &TcpListener) -> (Child, bool) {
    let name = format!("sbot-{}", home.file_name().unwrap().to_str().unwrap());
    // 地址故意无效：即使只是构造客户端而不等登录，启动也不应碰这个地址。
    let text = format!(
        r#"
[ipc]
name = "{name}"
[napcat]
enabled = false
url = "not a websocket URL"
[agent]
mode = "companion"
model = "fixture/test"
available_models = ["fixture/test"]
receive_scopes = ["private:123"]
send_scopes = ["group:456"]
[security.guard]
enabled = false
[memory]
enabled = false
review = "off"
[skills]
curator = false
[[monitor]]
name = "security-watch"
source = {{ internal = {{ kind = "security" }} }}
"#
    );
    let mut config = toml::from_str::<toml::Table>(&text).unwrap();
    let adapter = example_adapter(home);
    let has_adapter = adapter.is_some();
    if let Some(adapter) = adapter {
        config.insert(
            "adapters".into(),
            toml::Value::try_from(vec![adapter]).unwrap(),
        );
    }
    std::fs::write(home.join("sbot.toml"), toml::to_string(&config).unwrap()).unwrap();
    let models = json!({"providers": {"fixture": {
        "api": "chat",
        "base_url": format!("http://{}", listener.local_addr().unwrap()),
        "models": [{"id": "test"}]
    }}});
    std::fs::write(home.join("models.json"), models.to_string()).unwrap();
    std::fs::write(
        home.join("auth.json"),
        r#"{"providers":{"fixture":{"api_key":"test"}}}"#,
    )
    .unwrap();

    let logs = std::fs::File::create(home.join("daemon.log")).unwrap();
    let child = sbot(home)
        .arg("start")
        .stdout(Stdio::from(logs.try_clone().unwrap()))
        .stderr(Stdio::from(logs))
        .spawn()
        .unwrap();
    (child, has_adapter)
}

/// 每个 HTTP 连接只回一个有限 SSE 流，同时保留模型实际收到的 system 与工具结果。
async fn scripted_model(listener: TcpListener) -> [Value; 3] {
    let calls = json!({"tool_calls": [
        {"index": 0, "id": "listing", "function": {
            "name": "API", "arguments": "{\"action\":\"api.list\",\"params\":{\"limit\":100}}"
        }},
        {"index": 1, "id": "monitors", "function": {
            "name": "Monitor", "arguments": "{\"op\":\"list\"}"
        }}
    ]});
    let mut captured = [Value::Null, Value::Null, Value::Null];
    for (request, (delta, reason)) in captured.iter_mut().zip([
        (calls, "tool_calls"),
        (
            json!({"content": "Hello from the control channel."}),
            "stop",
        ),
        (json!({"content": "Hello from the background."}), "stop"),
    ]) {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut length = None;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((key, value)) = line.split_once(':')
                && key.eq_ignore_ascii_case("content-length")
            {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; length.unwrap()];
        reader.read_exact(&mut body).await.unwrap();
        *request = serde_json::from_slice(&body).unwrap();
        let choice = json!({"choices": [{"delta": delta, "finish_reason": reason}]});
        let sse = format!("data: {choice}\n\ndata: [DONE]\n\n");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
            sse.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    }
    captured
}

async fn running(child: &mut Child, home: &Path) -> Value {
    let log = || std::fs::read_to_string(home.join("daemon.log")).unwrap();
    tokio::time::timeout(TIMEOUT, async {
        loop {
            assert!(
                child.try_wait().unwrap().is_none(),
                "daemon exited:\n{}",
                log()
            );
            let output = sbot(home).arg("status").output().await.unwrap();
            if output.status.success() {
                let status: Value = serde_json::from_slice(&output.stdout).unwrap();
                match status["agent"]["state"].as_str() {
                    Some("running") => break status,
                    Some("starting") => {}
                    other => panic!("unexpected agent state {other:?}:\n{}", log()),
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("daemon not ready:\n{}", log()))
}

#[tokio::test]
async fn daemon_runs_a_control_turn_without_napcat() {
    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut child, has_adapter) = launch(home.path(), &listener);
    let model = tokio::spawn(scripted_model(listener));
    let status = running(&mut child, home.path()).await;
    assert_eq!(
        status["napcat"],
        json!({"enabled": false, "connected": false})
    );
    assert_eq!(status["agent"]["self_id"], Value::Null);
    if has_adapter {
        assert_eq!(
            status["agent"]["adapters"],
            json!([{"name": "home", "state": "ready", "actions": 2}])
        );
    }

    for wait in [false, true] {
        let mut command = sbot(home.path());
        command.args(["chat", "Say hello", "--scope", "group:456"]);
        if wait {
            command.arg("--wait");
        }
        let output = tokio::time::timeout(TIMEOUT, command.output())
            .await
            .unwrap()
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("[bad_request] --scope needs [napcat].enabled = true"),
            "{error}"
        );
    }
    let output = tokio::time::timeout(
        TIMEOUT,
        sbot(home.path())
            .args(["chat", "Say hello", "--wait"])
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"Hello from the control channel.\n");
    assert!(output.stderr.is_empty());

    let output = sbot(home.path())
        .args(["chat", "Say hello in the background"])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let accepted: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(accepted["accepted"], true);
    // 只有等待和后台这两条合法输入落库；带 scope 的请求没占用序号。
    assert_eq!(accepted["control_id"], 2);

    let [initial, after_tools, background] =
        tokio::time::timeout(TIMEOUT, model).await.unwrap().unwrap();
    assert!(
        background["messages"]
            .to_string()
            .contains("Say hello in the background")
    );
    let messages = initial["messages"].as_array().unwrap();
    let prompt = messages[0]["content"].as_str().unwrap();
    let expected = include_str!("../assets/system_prompt_no_channel.txt").replace("\r\n", "\n");
    assert!(
        prompt
            .strip_prefix(expected.trim_end())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with("\n\n"))
    );
    let runtime = messages
        .iter()
        .filter_map(|message| message["content"].as_str())
        .find(|text| text.starts_with("<runtime_context>"))
        .unwrap();
    for field in [
        "mode: no_channel",
        "account_qq: 0",
        "owner_qq: 0",
        "master_qq: 0",
        "receive_scopes: private:123",
        "send_scopes: group:456",
    ] {
        assert!(
            runtime.lines().any(|line| line == field),
            "{field}: {runtime}"
        );
    }
    assert!(!runtime.contains("reply there by default"));

    let result = |id| {
        after_tools["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["tool_call_id"] == id)
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };
    let list: Value = serde_json::from_str(result("listing")).unwrap();
    let items = list["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .all(|item| !item["action"].as_str().unwrap().starts_with("napcat."))
    );
    assert!(items.iter().any(|item| item["action"] == "agent.status"));
    if has_adapter {
        let echo = items
            .iter()
            .find(|item| item["action"] == "home.echo")
            .unwrap();
        assert_eq!(echo["hold_allowed"], false);
    }
    let monitors = result("monitors");
    assert!(monitors.contains("security-watch"), "{monitors}");
    assert!(
        !monitors.contains("wake-on-mention") && !monitors.contains("wake-on-owner"),
        "{monitors}"
    );

    // 这是启动与回合的验收；结束测试守护进程后，示例适配器读到 stdin EOF 即退出。
    child.kill().await.unwrap();
    let logs = std::fs::read_to_string(home.path().join("daemon.log")).unwrap();
    assert_eq!(
        logs.matches("NapCat is disabled; the agent runs without a chat channel")
            .count(),
        1,
        "{logs}"
    );
}
