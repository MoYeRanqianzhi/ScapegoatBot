//! 命令行客户端。
//!
//! 设计依据：设计 §2.1 / §2.3 / §9.5。
//!
//! CLI 是独立进程：`start` 变成守护进程本身，`backup` / `doctor` / `docs` 在本地完成，
//! 其余子命令通过 IPC 与控制通道交互。
//! 人类面输出可以本地化；这里用中文，便于主人直接阅读。

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;

use crate::config::{IpcConfig, LoadedConfig, SbotConfig};
use crate::ipc::{self, AiAction, Request, RequestBody, Response};
use crate::paths::SbotPaths;

/// 本地子命令模块：备份、诊断与内嵌文档。
pub mod backup;
pub mod docs;
pub mod doctor;
// `sbot --version` 的构建信息（目标平台、CPU 等级）。
mod version;

/// `sbot` 命令行。
#[derive(Debug, Parser)]
#[command(
    name = "sbot",
    version,
    long_version = version::long_version(),
    about = "ScapegoatBot — 一个 QQ Agent，代替用户像真人一样回复消息",
    disable_help_subcommand = true
)]
pub struct Cli {
    /// 配置文件路径；默认 `~/.sbot/sbot.toml`。
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// 启动守护进程（前台运行）。
    Start,
    /// 停止守护进程。
    Stop,
    /// 重启守护进程（停止后重新拉起）。
    Restart,
    /// 查看运行状态。
    Status,
    /// 暂停 / 恢复 LLM 调用；消息接收与存储不中断。
    Ai {
        #[command(subcommand)]
        action: AiCommand,
    },
    /// 从控制通道给 agent 发一句话。
    Chat {
        /// 消息内容。
        message: String,
        /// 这句话针对的会话（`group:<gid>` / `private:<qq>`），写进 `owner_context` 的
        /// `scope` 属性；省略则由 agent 判断。格式错误时守护进程拒绝请求。
        #[arg(long)]
        scope: Option<String>,
        /// 等待回合结束，将 agent 最后一条回复的文本打印到终端。
        #[arg(long)]
        wait: bool,
    },
    /// 暂停新回合（写 `ESTOP`）。
    Pause,
    /// 恢复新回合（删除 `ESTOP`）。
    Resume,
    /// 安全状态与恢复。
    Security {
        #[command(subcommand)]
        action: SecurityCommand,
    },
    /// `[gate]` 待确认请求：列出、批准、拒绝。
    Gate {
        #[command(subcommand)]
        action: GateCommand,
    },
    /// 模型热切换。
    Model {
        #[command(subcommand)]
        action: ModelAction,
    },
    /// effort 热切换。
    Effort {
        #[command(subcommand)]
        action: EffortAction,
    },
    /// 备份：SQLite 快照 + 文件归档（包含主密钥）。
    Backup {
        /// 输出目录；默认 `~/.sbot/backups/<timestamp>`。
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// 只读一致性自检：配置、密钥、索引、记忆对账。
    Doctor,
    /// 打印编在二进制里的使用文档（部署、使用、运维）；不带参数列出全部。
    Docs {
        /// skill 名，例如 `sbot-deploy`。
        skill: Option<String>,
        /// 该 skill 的参考文件名，例如 `configuration`。
        reference: Option<String>,
        /// 不打印，把整套文件写进这个目录（每个 skill 一个子目录）。
        #[arg(long, value_name = "DIR", conflicts_with_all = ["skill", "reference"])]
        export: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum AiCommand {
    /// 开始调用 LLM。
    Start,
    /// 停止调用 LLM。
    Stop,
}

#[derive(Debug, Subcommand)]
pub enum SecurityCommand {
    /// 查看 hold 状态与最近事件。
    Status,
    /// 用当前上下文重新过闸并尝试解除 hold。
    Resume,
}

#[derive(Debug, Subcommand)]
pub enum GateCommand {
    /// 列出等待确认的变更动作。
    Pending,
    /// 批准一个请求；批准后 120 秒内可重试一次。
    Approve {
        /// 请求 id：`sbot gate pending` 列出的 `id`。
        id: String,
    },
    /// 拒绝一个请求。
    Reject {
        /// 请求 id：`sbot gate pending` 列出的 `id`。
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum ModelAction {
    /// 切换主模型，例如 `anthropic/claude-opus-5-5`。
    Set { model: String },
    /// 列出可用模型。
    List,
}

#[derive(Debug, Subcommand)]
pub enum EffortAction {
    /// 切换 effort，例如 `high`。
    Set { level: String },
    /// 列出当前模型支持的 effort。
    List,
}

/// 入口：解析参数并分派。
pub async fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    // 文档在定位实例目录之前处理：它不需要 `~/.sbot`，连主目录都找不到的环境里也要能用。
    if let Command::Docs {
        skill,
        reference,
        export,
    } = &cli.command
    {
        docs::run(skill.as_deref(), reference.as_deref(), export.as_deref())?;
        return Ok(ExitCode::SUCCESS);
    }
    let paths = SbotPaths::discover()?;

    match cli.command {
        // `start` 是守护进程本身，不连接 IPC。
        Command::Start => crate::app::Runtime::start(cli.config).await,
        // 备份与诊断直接读本地文件：守护进程没运行时也必须可用，
        // 尤其是 `doctor`——它正是用来排查“守护进程起不来”的。
        Command::Backup { output } => {
            backup::run(cli.config, output)?;
            Ok(())
        }
        Command::Doctor => doctor::run(cli.config),
        command => return run_remote(command, &paths, cli.config).await,
    }?;
    Ok(ExitCode::SUCCESS)
}

/// 通过 IPC 与控制通道执行的子命令。
async fn run_remote(
    command: Command,
    paths: &SbotPaths,
    config: Option<PathBuf>,
) -> Result<ExitCode> {
    let daemon = Daemon {
        endpoints: ipc::Endpoint::candidates(paths, &client_ipc_config(paths, config.as_deref())),
        home: paths.home().to_path_buf(),
    };

    match command {
        Command::Start | Command::Backup { .. } | Command::Doctor | Command::Docs { .. } => {
            unreachable!("local commands are handled before the daemon connection")
        }
        Command::Status => daemon.run(RequestBody::Status).await,
        Command::Stop => daemon.run(RequestBody::Shutdown).await,
        Command::Restart => restart(&daemon, config.as_deref()).await,

        Command::Ai { action } => {
            let action = match action {
                AiCommand::Start => AiAction::Start,
                AiCommand::Stop => AiAction::Stop,
            };
            daemon.run(RequestBody::Ai { action }).await
        }

        Command::Chat {
            message,
            scope,
            wait,
        } => {
            let body = RequestBody::Chat {
                message,
                scope,
                wait,
            };
            if wait {
                let payload = daemon.send_waiting_chat(body).await?;
                return print_chat_reply(&payload, io::stdout().lock(), io::stderr().lock());
            }
            daemon.run_once(body).await
        }

        Command::Pause => daemon.run(RequestBody::Pause).await,
        Command::Resume => daemon.run(RequestBody::Resume).await,

        Command::Security { action } => match action {
            SecurityCommand::Status => daemon.run(RequestBody::SecurityStatus).await,
            SecurityCommand::Resume => daemon.run(RequestBody::SecurityResume).await,
        },

        Command::Gate { action } => match action {
            GateCommand::Pending => daemon.run(RequestBody::GatePending).await,
            GateCommand::Approve { id: approval } => {
                daemon.run(RequestBody::GateApprove { approval }).await
            }
            GateCommand::Reject { id: approval } => {
                daemon.run(RequestBody::GateReject { approval }).await
            }
        },

        Command::Model { action } => match action {
            ModelAction::Set { model } => daemon.run_once(RequestBody::SetModel { model }).await,
            // 经守护进程查询：它持有合并后的模型清单与热切换后的当前模型。
            ModelAction::List => daemon.run(RequestBody::ModelList).await,
        },

        Command::Effort { action } => match action {
            EffortAction::Set { level } => daemon.run_once(RequestBody::SetEffort { level }).await,
            EffortAction::List => daemon.run(RequestBody::EffortList).await,
        },
    }?;
    Ok(ExitCode::SUCCESS)
}

/// 控制通道的另一端：可能的端点，以及这次调用所属的实例目录。
///
/// 请求都经这里构造，实例目录不会漏带：端点名只由 `[ipc].name` 决定，两个实例用了同一个
/// 名字时，守护进程靠请求里的目录认出“这条命令不是给我的”。
struct Daemon {
    /// 依次尝试的端点（见 [`ipc::Endpoint::candidates`]）。
    endpoints: Vec<ipc::Endpoint>,
    home: PathBuf,
}

impl Daemon {
    /// 发一条请求；成功返回 payload，失败把错误码与说明一起抛出。
    ///
    /// 逐个端点试：连不上的跳过；连上了但对面是另一个实例（`wrong_instance`）的也跳过——
    /// 那不是要找的守护进程，它可能正好在下一个位置。全都不行时报第一个失败，并附上其余的。
    async fn send(&self, request: Request) -> Result<serde_json::Value> {
        let mut failures: Vec<anyhow::Error> = Vec::new();
        for endpoint in &self.endpoints {
            let response = match exchange(endpoint, &request).await {
                Ok(response) => response,
                Err(error) => {
                    failures.push(error);
                    continue;
                }
            };
            let other_instance = response
                .error
                .as_ref()
                .is_some_and(|error| error.code == "wrong_instance");
            match into_payload(response) {
                Err(error) if other_instance => failures.push(error),
                result => return result,
            }
        }
        Err(endpoint_failures(failures))
    }

    /// 等回合的请求不重放：连不上，或对方在执行前确认实例不符，才可以换端点。
    async fn send_waiting_chat(&self, body: RequestBody) -> Result<serde_json::Value> {
        let request = Request::new(body).for_home(&self.home);
        let mut failures = Vec::new();
        let mut reached_other_instance = false;
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            for endpoint in &self.endpoints {
                let mut client = match ipc::Client::connect(endpoint).await {
                    Ok(client) => client,
                    Err(error) => {
                        failures.push(error);
                        continue;
                    }
                };
                // 从开始写请求起，连接断开也不能证明回合没有执行。
                let response = client.request(&request).await?;
                let other_instance = response
                    .error
                    .as_ref()
                    .is_some_and(|error| error.code == "wrong_instance");
                match into_payload(response) {
                    Err(error) if other_instance => {
                        failures.push(error);
                        reached_other_instance = true;
                    }
                    result => return result,
                }
            }
            // 只有一次都未连上才等守护进程起来；不需要再向已拒绝的实例询问。
            if reached_other_instance {
                break;
            }
        }
        Err(endpoint_failures(failures))
    }

    /// 发一条请求并打印结果。
    async fn run(&self, body: RequestBody) -> Result<()> {
        let payload = self.send(Request::new(body).for_home(&self.home)).await?;
        print_value(&payload)
    }

    /// 发一条有副作用的请求并打印结果。传输层失败时重试一次，两次用同一个幂等键：
    /// 第一次其实已经送达时，守护进程回放原结果，不会执行两遍。
    async fn run_once(&self, body: RequestBody) -> Result<()> {
        let request = Request::new(body).for_home(&self.home);
        let key = request.id.clone();
        let request = request.with_idempotency(key);
        let payload = match self.send(request.clone()).await {
            Ok(payload) => payload,
            Err(first) => {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                match self.send(request).await {
                    Ok(payload) => payload,
                    Err(_) => return Err(first),
                }
            }
        };
        print_value(&payload)
    }
}

fn endpoint_failures(failures: Vec<anyhow::Error>) -> anyhow::Error {
    let mut failures = failures.into_iter();
    let first = failures
        .next()
        .unwrap_or_else(|| anyhow::anyhow!("no control endpoint to try"));
    failures.fold(first, |error, next| {
        error.context(format!("also tried: {next:#}"))
    })
}

/// 客户端侧只关心 IPC 端点名；配置缺失或损坏时不阻止连接尝试。
///
/// 配置损坏的完整校验由守护进程在启动时完成；CLI 只需一个名字，
/// 强行在这里报错会让 `sbot status` 在配置出错时也无法使用——那恰恰是最需要它的时候。
fn client_ipc_config(paths: &SbotPaths, explicit: Option<&Path>) -> IpcConfig {
    let path = explicit.map_or_else(|| paths.config_file(), Path::to_path_buf);
    match SbotConfig::load(&path) {
        Ok(LoadedConfig { config, .. }) => config.ipc,
        Err(_) => IpcConfig::default(),
    }
}

/// 连上一个端点，发一条请求，取回响应。
async fn exchange(endpoint: &ipc::Endpoint, request: &Request) -> Result<Response> {
    let mut client = ipc::Client::connect(endpoint).await?;
    client.request(request).await
}

fn into_payload(response: Response) -> Result<serde_json::Value> {
    if response.ok {
        Ok(response.payload.unwrap_or(serde_json::Value::Null))
    } else {
        let error = response
            .error
            .unwrap_or_else(|| ipc::ApiError::new("unknown", "no error details"));
        Err(anyhow::anyhow!("[{}] {}", error.code, error.message))
    }
}

fn print_value(value: &serde_json::Value) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(value).context("cannot render response")?
    );
    Ok(())
}

/// stdout 只装回复正文；空回复不补空行，非空回复也不改变它原有的末尾换行。
fn print_chat_reply(
    payload: &serde_json::Value,
    mut stdout: impl Write,
    mut stderr: impl Write,
) -> Result<ExitCode> {
    let Some(reply) = payload.get("reply") else {
        // 旧守护进程会忽略 wait 并照常执行；不能把缺少正文报成提交失败。
        let accepted = "the daemon did not wait for the turn; it is probably older than this sbot, restart it. \
                        The input was accepted and runs in the background";
        let id = payload["control_id"]
            .as_i64()
            .map(|id| format!(" (control_id {id})"))
            .unwrap_or_default();
        anyhow::bail!("{accepted}{id}.");
    };
    let reply = reply
        .as_str()
        .context("chat response is missing reply text")?;
    let reason = payload["stop_reason"]
        .as_str()
        .context("chat response is missing stop_reason")?;
    if !reply.is_empty() {
        stdout.write_all(reply.as_bytes())?;
        if !reply.ends_with('\n') {
            stdout.write_all(b"\n")?;
        }
    }
    if reason == "error" {
        let error = payload["error"]
            .as_str()
            .unwrap_or("the turn ended with an error (see the daemon log)");
        writeln!(stderr, "turn failed: {error}")?;
        // 失败诊断已写出；返回退出码而不是 Err，避免入口再次打印一条错误。
        return Ok(ExitCode::FAILURE);
    }
    if reason != "end_turn" {
        writeln!(stderr, "turn ended early: {reason}")?;
    }
    Ok(ExitCode::SUCCESS)
}

/// 重启：先停，等旧进程放开控制通道，再以分离进程拉起 `sbot start`。
///
/// 新进程不受任何服务管理器管理，输出也不留（stdout / stderr 接到空设备）。守护进程由
/// systemd 之类托管时应该用它的重启命令。
async fn restart(daemon: &Daemon, config: Option<&Path>) -> Result<()> {
    // 停止失败（例如本来就没在运行）不阻止继续拉起。
    let stop = daemon
        .send(Request::new(RequestBody::Shutdown).for_home(&daemon.home))
        .await;
    if stop.is_err() {
        eprintln!("提示：没有找到正在运行的实例，直接启动新进程。");
    }

    // 等待旧进程释放 IPC 与单实例锁，最多 15 秒：问到它不再应答为止。
    for _ in 0..150 {
        let probe = Request::new(RequestBody::Status).for_home(&daemon.home);
        if daemon.send(probe).await.is_err() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    let exe = std::env::current_exe().context("cannot locate the sbot executable")?;
    let mut command = start_command(&exe, config);
    command.stdin(std::process::Stdio::null());
    command.stdout(std::process::Stdio::null());
    command.stderr(std::process::Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS：子进程不继承控制台，CLI 退出后继续运行。
        command.creation_flags(0x0000_0008);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // 新会话：脱离当前终端的信号。
        command.process_group(0);
    }

    let child = command.spawn().context("cannot start a new sbot process")?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "restarted": true,
            "pid": child.id(),
        }))?
    );
    Ok(())
}

/// 拉起守护进程的命令行：`sbot [--config <path>] start`。
///
/// `--config` 必须原样带上：漏了它，新进程会去读默认位置的配置（没有就新建一份默认的），
/// 重启就悄悄变成了“换一份配置启动”。`SBOT_HOME` 等环境变量由子进程继承。
fn start_command(exe: &Path, config: Option<&Path>) -> std::process::Command {
    let mut command = std::process::Command::new(exe);
    if let Some(config) = config {
        command.arg("--config").arg(config);
    }
    command.arg("start");
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::e2e_tests::{connect_with_retry, test_endpoint};
    use clap::CommandFactory;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::watch;

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_model_set() {
        let cli = Cli::parse_from(["sbot", "model", "set", "anthropic/claude-opus-5-5"]);
        match cli.command {
            Command::Model { action } => match action {
                ModelAction::Set { model } => assert_eq!(model, "anthropic/claude-opus-5-5"),
                _ => panic!("expected set"),
            },
            _ => panic!("expected model command"),
        }
    }

    #[test]
    fn restart_starts_the_daemon_with_the_same_config() {
        let args = |command: std::process::Command| -> Vec<String> {
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(args(start_command(Path::new("sbot"), None)), ["start"]);
        assert_eq!(
            args(start_command(
                Path::new("sbot"),
                Some(Path::new("/etc/sbot/b.toml"))
            )),
            ["--config", "/etc/sbot/b.toml", "start"]
        );
    }

    /// 只回一种结果的处理器；只统计聊天请求，不计就绪探测。
    struct Fixed {
        reply: fn(String) -> Response,
        chats: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ipc::Handler for Fixed {
        async fn handle(&self, request: Request) -> Response {
            if matches!(request.body, RequestBody::Chat { .. }) {
                self.chats.fetch_add(1, Ordering::Relaxed);
            }
            (self.reply)(request.id)
        }
    }

    /// 在端点上起一个服务端，等到它能连上。
    async fn serve_fixed(
        endpoint: &ipc::Endpoint,
        reply: fn(String) -> Response,
        shutdown: watch::Receiver<bool>,
    ) -> Arc<Fixed> {
        let handler = Arc::new(Fixed {
            reply,
            chats: AtomicUsize::new(0),
        });
        tokio::spawn({
            let endpoint = endpoint.clone();
            let handler = Arc::clone(&handler);
            async move { ipc::serve(&endpoint, handler, shutdown).await }
        });
        // 只探测连接会暂时占住唯一待接入的管道实例。等一次真正的应答后，服务端已经完成
        // 这条连接的 accept，并开始等下一个客户端。
        let mut probe = connect_with_retry(endpoint).await;
        probe
            .request(&Request::new(RequestBody::Status))
            .await
            .unwrap();
        handler
    }

    /// 没有服务的端点、后面是别的实例的端点都跳过，直到找到要找的守护进程；都不是时，
    /// 错误里既有第一个失败，也有后面试过的。
    #[tokio::test]
    async fn the_client_skips_endpoints_that_are_down_or_belong_to_another_instance() {
        let dir = tempfile::tempdir().unwrap();
        let (stop, shutdown) = watch::channel(false);
        let nobody = test_endpoint(dir.path(), "nobody");
        let stranger = test_endpoint(dir.path(), "stranger");
        let ours = test_endpoint(dir.path(), "ours");
        serve_fixed(
            &stranger,
            |id| Response::error(id, "wrong_instance", "this daemon serves /elsewhere"),
            shutdown.clone(),
        )
        .await;
        serve_fixed(
            &ours,
            |id| Response::ok(id, json!({"here": true})),
            shutdown,
        )
        .await;
        let request = || Request::new(RequestBody::Status).for_home(dir.path());

        let daemon = Daemon {
            endpoints: vec![nobody.clone(), stranger.clone(), ours],
            home: dir.path().to_path_buf(),
        };
        assert_eq!(daemon.send(request()).await.unwrap(), json!({"here": true}));

        let daemon = Daemon {
            endpoints: vec![nobody, stranger],
            home: dir.path().to_path_buf(),
        };
        let error = format!("{:#}", daemon.send(request()).await.unwrap_err());
        assert!(error.contains("Is the daemon running?"), "{error}");
        assert!(error.contains("wrong_instance"), "{error}");
        let _ = stop.send(true);
    }

    #[test]
    fn chat_wait_is_opt_in() {
        let cli = Cli::parse_from(["sbot", "chat", "test"]);
        assert!(matches!(cli.command, Command::Chat { wait: false, .. }));
        let cli = Cli::parse_from(["sbot", "chat", "test", "--wait", "--scope", "group:7"]);
        assert!(
            matches!(cli.command, Command::Chat { message, scope: Some(scope), wait: true }
            if message == "test" && scope == "group:7")
        );
    }

    #[test]
    fn chat_reply_stdout_preserves_text_and_only_supplies_a_missing_newline() {
        for (reply, expected) in [
            ("  前\r\n后 ", "  前\r\n后 \n"),
            ("answer\n", "answer\n"),
            ("answer\n\n", "answer\n\n"),
            (" \t", " \t\n"),
            ("", ""),
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let status = print_chat_reply(
                &json!({"reply": reply, "stop_reason": "end_turn"}),
                &mut stdout,
                &mut stderr,
            )
            .unwrap();
            assert_eq!(status, ExitCode::SUCCESS);
            assert_eq!(stdout, expected.as_bytes());
            assert!(stderr.is_empty());
        }
    }

    #[test]
    fn chat_reply_prints_early_stop_on_stderr_even_when_there_is_no_text() {
        for (reply, reason, expected_stdout, expected_stderr) in [
            (
                "a partial reply",
                "max_tokens",
                "a partial reply\n",
                "turn ended early: max_tokens\n",
            ),
            ("", "aborted", "", "turn ended early: aborted\n"),
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let status = print_chat_reply(
                &json!({"reply": reply, "stop_reason": reason}),
                &mut stdout,
                &mut stderr,
            )
            .unwrap();
            assert_eq!(status, ExitCode::SUCCESS);
            assert_eq!(stdout, expected_stdout.as_bytes());
            assert_eq!(stderr, expected_stderr.as_bytes());
        }
    }

    #[test]
    fn chat_reply_reports_model_errors_with_a_failing_exit_status() {
        use std::process::{ExitCode, Termination};

        for (payload, expected_stdout, expected_stderr) in [
            (
                json!({"reply": "partial", "stop_reason": "error", "error": "Auth (HTTP 403): invalid credentials"}),
                "partial\n",
                "turn failed: Auth (HTTP 403): invalid credentials\n",
            ),
            (
                json!({"reply": "", "stop_reason": "error"}),
                "",
                "turn failed: the turn ended with an error (see the daemon log)\n",
            ),
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let status = print_chat_reply(&payload, &mut stdout, &mut stderr)
                .unwrap()
                .report();
            assert_eq!(
                (status, stdout.as_slice(), stderr.as_slice()),
                (
                    ExitCode::FAILURE,
                    expected_stdout.as_bytes(),
                    expected_stderr.as_bytes()
                )
            );
        }
    }

    #[test]
    fn chat_reply_explains_that_an_older_daemon_already_accepted_the_input() {
        for (payload, expected) in [
            (
                json!({"accepted": true, "control_id": 42}),
                "the daemon did not wait for the turn; it is probably older than this sbot, restart it. The input was accepted and runs in the background (control_id 42).",
            ),
            (
                json!({"accepted": true}),
                "the daemon did not wait for the turn; it is probably older than this sbot, restart it. The input was accepted and runs in the background.",
            ),
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let error = print_chat_reply(&payload, &mut stdout, &mut stderr).unwrap_err();
            assert_eq!(error.to_string(), expected);
            assert!(stdout.is_empty());
            assert!(stderr.is_empty());
        }
    }

    fn waiting_chat_body() -> RequestBody {
        RequestBody::Chat {
            message: "test".to_owned(),
            scope: None,
            wait: true,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_chat_skips_an_endpoint_that_belongs_to_another_instance() {
        let dir = tempfile::tempdir().unwrap();
        let (stop, shutdown) = watch::channel(false);
        let stranger = test_endpoint(dir.path(), "stranger");
        let ours = test_endpoint(dir.path(), "ours");
        let rejected = serve_fixed(
            &stranger,
            |id| Response::error(id, "wrong_instance", "this daemon serves /elsewhere"),
            shutdown.clone(),
        )
        .await;
        let accepted = serve_fixed(
            &ours,
            |id| Response::ok(id, json!({"reply": "here", "stop_reason": "end_turn"})),
            shutdown,
        )
        .await;
        let daemon = Daemon {
            endpoints: vec![test_endpoint(dir.path(), "nobody"), stranger, ours],
            home: dir.path().to_path_buf(),
        };
        let payload = daemon.send_waiting_chat(waiting_chat_body()).await.unwrap();
        assert_eq!(payload, json!({"reply": "here", "stop_reason": "end_turn"}));
        assert_eq!(rejected.chats.load(Ordering::Relaxed), 1);
        assert_eq!(accepted.chats.load(Ordering::Relaxed), 1);
        stop.send(true).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_chat_skips_connect_failures_but_never_retries_a_daemon_error() {
        let dir = tempfile::tempdir().unwrap();
        let (stop, shutdown) = watch::channel(false);
        let ours = test_endpoint(dir.path(), "failure");
        let handler = serve_fixed(
            &ours,
            |id| Response::error(id, "turn_failed", "transcript unavailable"),
            shutdown,
        )
        .await;
        let daemon = Daemon {
            endpoints: vec![test_endpoint(dir.path(), "not-listening"), ours],
            home: dir.path().to_path_buf(),
        };
        let error = daemon
            .send_waiting_chat(waiting_chat_body())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "[turn_failed] transcript unavailable");
        assert_eq!(handler.chats.load(Ordering::Relaxed), 1);
        stop.send(true).unwrap();
    }

    #[tokio::test]
    async fn waiting_chat_does_not_fall_through_after_a_transport_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (stop, shutdown) = watch::channel(false);
        let fallback = test_endpoint(dir.path(), "fallback");
        let handler = serve_fixed(
            &fallback,
            |id| Response::ok(id, json!({"resent":true})),
            shutdown,
        )
        .await;
        let first = test_endpoint(dir.path(), "disconnect");
        #[cfg(windows)]
        let listener = {
            let ipc::Endpoint::Pipe(name) = &first;
            tokio::net::windows::named_pipe::ServerOptions::new()
                .first_pipe_instance(true)
                .create(name)
                .unwrap()
        };
        #[cfg(unix)]
        let listener = {
            let ipc::Endpoint::Socket(path) = &first;
            tokio::net::UnixListener::bind(path).unwrap()
        };
        // 先读完整请求再断开：回合可能已经执行，不能再发往回退端点。
        let received = tokio::spawn(async move {
            #[cfg(windows)]
            let mut stream = {
                listener.connect().await.unwrap();
                listener
            };
            #[cfg(unix)]
            let (mut stream, _) = listener.accept().await.unwrap();
            let frame = ipc::read_frame(&mut stream).await.unwrap().unwrap();
            serde_json::from_value::<Request>(frame).unwrap()
        });
        let daemon = Daemon {
            endpoints: vec![first, fallback],
            home: dir.path().to_path_buf(),
        };
        daemon
            .send_waiting_chat(waiting_chat_body())
            .await
            .unwrap_err();
        let request = received.await.unwrap();
        assert!(matches!(request.body, RequestBody::Chat { wait: true, .. }));
        assert_eq!(request.idempotency_key, None);
        assert_eq!(handler.chats.load(Ordering::Relaxed), 0);
        stop.send(true).unwrap();
    }

    #[test]
    fn parses_global_config_path() {
        let cli = Cli::parse_from(["sbot", "--config", "/tmp/x.toml", "status"]);
        assert_eq!(cli.config, Some(PathBuf::from("/tmp/x.toml")));
        assert!(matches!(cli.command, Command::Status));
    }
}
