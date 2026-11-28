//! 运行时装配与生命周期。
//!
//! 设计依据：设计 §2.1 / §2.3 / §4 / §10。
//!
//! 启动闭环：
//! 配置与模型加载 → 单实例锁 → 主密钥与数据库 → VFS / 消息 / transcript →
//! 安全闸 → IPC → NapCat（启用时一直等到连上并登录）→ 工具 → 回合执行器。
//!
//! 控制通道先于 NapCat：等 NapCat 的那段时间里 `sbot status` / `sbot stop` 必须能用。
//! 启用 NapCat 时，登录的是哪个账号决定了 owner 与 master，不能提前建 agent；没人值守，
//! “NapCat 当时没起来就永远不连”等于永久失联。禁用时没有要等的账号，直接建 agent。
//!
//! 本模块只做**装配**；业务在 `agent`、`tools`、`qq` 等模块。

mod assembly;
mod bootstrap;
mod events;
mod maintenance;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use anyhow::Result;
use serde_json::json;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::adapters::AdapterManager;
use crate::agent::StopReason;
use crate::agent::queue::ChatQueue;
use crate::agent::runner::{Runner, RuntimeOps};
use crate::chat::{ChannelName, ChatId};
use crate::config::{AuthFile, LoadedConfig, ModelsFile, SbotConfig};
use crate::ipc::{self, AiAction, Handler, Request, RequestBody, Response};
use crate::mcp::McpManager;
use crate::monitor::MonitorManager;
use crate::paths::SbotPaths;
use crate::providers::ProviderSlot;
use crate::providers::{ThinkingOptions, build_metered, build_provider};
use crate::qq::QqClient;
use crate::qq::filter::MessageFilter;
use crate::security::gate::Gate;
use crate::session::SessionStore;
use crate::session::turn_buffer::TurnBufferStore;
use crate::storage::Database;
use crate::storage::crypto::MasterKey;
use crate::storage::messages::MessageStore;
use crate::tools::api::AgentOps;
use crate::vfs::Vfs;
use crate::vfs::sqlite::VfsStore;

use self::assembly::{
    AgentInputs, build_agent, load_models, napcat_client, open_stores, resolve_principals,
    wait_for_login,
};
use self::bootstrap::{
    InstanceLock, ensure_default_config, persist_agent_setting, remove_sentinel,
    report_missing_credentials, terminate_signal, write_sentinel,
};
use self::events::{EventAudit, spawn_qq_pipeline};

/// 回合执行所需的组件。
struct AgentRuntime {
    runner: Arc<Runner>,
    queue: Arc<ChatQueue>,
    ops: Arc<RuntimeOps>,
    monitors: Arc<MonitorManager>,
    self_id: u64,
    /// 准入过滤器；`/config/filter` 写入后原地替换。
    filter: Arc<RwLock<MessageFilter>>,
    filtered: AtomicU64,
    /// `[gate]` 的待确认队列；IPC 与主人私聊 nonce 都能批准/拒绝。
    approvals: Arc<crate::security::action_gate::ApprovalQueue>,
    /// 适配器状态与动作执行共用一个进程表。
    adapters: Arc<AdapterManager>,
    owner_qq: u64,
    master_qq: u64,
    audit: EventAudit,
}

/// stdio 工具一旦连好就登记；停止时 agent 可能还在恢复会话或安装 monitor。
#[derive(Default)]
struct ToolProcesses {
    adapters: OnceLock<Arc<AdapterManager>>,
    mcp: OnceLock<Arc<McpManager>>,
}

/// agent 走到了哪一步。
///
/// 启用 NapCat 时，agent 要等登录账号才能建，所以守护进程活着不等于 agent 在跑。
/// `sbot status` 的 `agent.state` 就是这个值。
enum AgentPhase {
    /// 还没连上 NapCat，或 NapCat 里还没有账号登录；一直在重试。
    WaitingForNapcat,
    /// 正在建 agent：NapCat 已就绪，或没有渠道要等。
    Starting,
    /// 在跑。
    Running(Arc<AgentRuntime>),
    /// 主模型用不了（不在模型清单里，或缺凭据）；改好配置后重启。
    NoProvider,
}

impl AgentPhase {
    /// `sbot status` 里 `agent.state` 的取值。
    fn name(&self) -> &'static str {
        match self {
            Self::WaitingForNapcat => "waiting_for_napcat",
            Self::Starting => "starting",
            Self::Running(_) => "running",
            Self::NoProvider => "no_provider",
        }
    }

    /// 在跑的 agent；没在跑时返回可以直接回给控制端的解释。
    fn running(&self) -> Result<Arc<AgentRuntime>, &'static str> {
        match self {
            Self::Running(agent) => Ok(Arc::clone(agent)),
            Self::WaitingForNapcat => Err(
                "the agent has not started: the daemon is still waiting for NapCat to be \
                 reachable and logged in. `sbot status` shows napcat.connected; the daemon log \
                 has the reason for each failed attempt.",
            ),
            Self::Starting => Err("the agent is still starting; try again in a moment."),
            Self::NoProvider => Err(
                "the agent cannot run: the primary model is unusable (not defined in \
                 models.json, or its credentials are missing). Fix the configuration and \
                 restart the daemon; `sbot doctor` lists what is missing.",
            ),
        }
    }
}

/// 守护进程运行时。
pub struct Runtime {
    /// 路径布局。
    pub paths: SbotPaths,
    /// 已校验的配置；`SetModel` / `SetEffort` 会就地更新。
    config: Arc<RwLock<LoadedConfig>>,
    /// 模型清单（内置 + 用户覆盖）。
    models: ModelsFile,
    /// 凭据（只读，不挂载 VFS）；`sbot doctor` 会读取。
    auth: AuthFile,
    /// SQLite。
    db: Arc<Database>,
    /// 主密钥。
    key: Arc<MasterKey>,
    /// 虚拟文件系统。
    vfs: Arc<VfsStore>,
    /// 消息归档。
    messages: Arc<MessageStore>,
    /// transcript。
    sessions: Arc<SessionStore>,
    /// 安全闸。
    gate: Arc<Gate>,
    /// LLM 调用开关（`sbot ai stop` 只停 LLM，不收消息）。
    ai_enabled: Arc<AtomicBool>,
    /// agent 走到了哪一步；跑起来之后里面是回合执行器与队列。
    agent: RwLock<AgentPhase>,
    /// NapCat 客户端；开始等 NapCat 时放进来，之后一直是这一个。
    qq: OnceLock<Arc<QqClient>>,
    tool_processes: ToolProcesses,
    /// 启动时间用于 uptime。
    started_at: jiff::Timestamp,
    /// 关闭信号。
    shutdown: watch::Sender<bool>,
    /// 单实例锁；字段本身只为保持文件句柄存活。
    _instance_lock: InstanceLock,
}

/// 守护进程为什么停下。
enum Stop {
    /// 有人要求：`sbot stop`、Ctrl-C 或终止信号。
    Requested,
    /// 控制通道建不起来或中途垮了。
    IpcFailed(anyhow::Error),
    /// 启动走不下去（见 [`Runtime::attach`]）。
    StartFailed(anyhow::Error),
}

/// 等到守护进程该停下的那一刻，返回原因：有人要求（关闭信号、Ctrl-C、终止信号），或控制
/// 通道自己垮了。
///
/// `server` 是跑 [`ipc::serve`] 的任务。它只在收到关闭信号时正常返回；在那之前返回说明控制
/// 通道建不起来（套接字目录不安全、绑定失败、管道被占用）。没有控制通道的守护进程既查不了
/// 状态也停不下来，所以算致命错误，而不是悄悄继续跑。返回 [`Stop::IpcFailed`] 时 `server`
/// 的结果已经被取走，调用方不能再等它。
async fn wait_for_stop(
    mut shutdown: watch::Receiver<bool>,
    server: &mut tokio::task::JoinHandle<Result<()>>,
) -> Stop {
    tokio::select! {
        // 按书写顺序检查，不随机挑。`sbot stop` 发出关闭信号后，`ipc::serve` 跟着正常返回：
        // 两个分支在同一次轮询里都可能就绪。随机挑的话，一部分正常的停止会落到最后那个分支，
        // 被当成“控制通道垮了”，进程以错误码退出（服务管理器会把它当成崩溃再拉起来）。
        // 关闭信号排在前面，最后一个分支就只剩“没人要求停、IPC 却结束了”这一种情况。
        biased;
        _ = shutdown.changed() => Stop::Requested,
        _ = tokio::signal::ctrl_c() => {
            info!("received Ctrl-C, shutting down");
            Stop::Requested
        }
        _ = terminate_signal() => {
            info!("received termination signal, shutting down");
            Stop::Requested
        }
        result = server => {
            let error = match result {
                Ok(Ok(())) => anyhow::anyhow!("the IPC server stopped unexpectedly"),
                Ok(Err(error)) => error.context("the IPC server failed"),
                Err(error) => anyhow::anyhow!("the IPC server task failed: {error}"),
            };
            Stop::IpcFailed(error)
        }
    }
}

/// 启动时要打开的全部存储句柄。
struct Stores {
    db: Arc<Database>,
    key: Arc<MasterKey>,
    vfs: Arc<VfsStore>,
    messages: Arc<MessageStore>,
    sessions: Arc<SessionStore>,
    turn_buffer: Arc<TurnBufferStore>,
}

/// 建安全闸并恢复上次留下的 hold。
///
/// 两种“看起来像坏了”的状态在启动时先讲清楚：hold 还开着，以及 enforce 却没有分类器。
fn open_gate(
    guard: &crate::config::GuardConfig,
    auth: &AuthFile,
    db: &Arc<Database>,
    paths: &SbotPaths,
) -> Arc<Gate> {
    let gate = Arc::new(Gate::from_config(
        guard,
        auth.guard_key().and_then(|secret| secret.value()),
        Some(Arc::clone(db)),
        paths.security_hold_file(),
    ));
    gate.restore_hold();
    if gate.hold_active() {
        warn!("starting while SECURITY_HOLD is active; outbound chat stays disabled");
    }
    // enforce 但没有可用分类器时，闸会把每条消息都按住；启动时先讲清楚，
    // 免得主人以为是 NapCat 或模型坏了。
    if guard.enabled
        && guard.mode == crate::config::GuardMode::Enforce
        && !gate.classifier_available()
        && guard.backend == crate::config::GuardBackend::Jev
    {
        warn!(
            "security.guard.mode = enforce but no classifier is configured: every new turn \
             will be held. Set security.guard.base_url plus auth.json security.guard.api_key, \
             or set security.guard.backend = \"off\" for rules-only enforce"
        );
    }
    gate
}

impl Runtime {
    /// 启动运行时。
    pub async fn start(config_path: Option<PathBuf>) -> Result<()> {
        let paths = SbotPaths::discover()?;
        paths.ensure_layout()?;

        let config_path = config_path.unwrap_or_else(|| paths.config_file());
        ensure_default_config(&config_path)?;

        let loaded = SbotConfig::load(&config_path)?;
        let models = load_models(&paths, &loaded)?;
        loaded
            .config
            .validate_with_models(&models)
            .map_err(|errors| anyhow::anyhow!("config validation failed:\n{errors}"))?;

        let auth_path = paths.resolve(&loaded.config.auth_file, &loaded.dir);
        let auth = AuthFile::load_optional(&auth_path)?;
        report_missing_credentials(&loaded.config, &auth);

        let instance_lock = InstanceLock::acquire(&paths.instance_lock())?;
        let Stores {
            db,
            key,
            vfs,
            messages,
            sessions,
            turn_buffer,
        } = open_stores(&paths, &loaded)?;

        let gate = open_gate(&loaded.config.security.guard, &auth, &db, &paths);

        let (shutdown, shutdown_rx) = watch::channel(false);
        let runtime = Arc::new(Self {
            agent: RwLock::new(if loaded.config.napcat.enabled {
                AgentPhase::WaitingForNapcat
            } else {
                AgentPhase::Starting
            }),
            paths: paths.clone(),
            config: Arc::new(RwLock::new(loaded)),
            models,
            auth,
            db,
            key,
            vfs,
            messages,
            sessions,
            gate,
            ai_enabled: Arc::new(AtomicBool::new(true)),
            qq: OnceLock::new(),
            tool_processes: ToolProcesses::default(),
            started_at: jiff::Timestamp::now(),
            shutdown,
            _instance_lock: instance_lock,
        });

        let endpoint = {
            let config = runtime.config();
            ipc::Endpoint::resolve(&paths, &config.config.ipc)
        };
        info!(endpoint = %endpoint.display(), "starting IPC server");
        let mut server = tokio::spawn({
            let handler: Arc<dyn Handler> = runtime.clone();
            let endpoint = endpoint.clone();
            let shutdown_rx = shutdown_rx.clone();
            async move { ipc::serve(&endpoint, handler, shutdown_rx).await }
        });

        let stop = {
            // 用最初那个接收端的副本：从建通道起的任何一次关闭信号它都看得到。
            let stop = wait_for_stop(shutdown_rx.clone(), &mut server);
            tokio::pin!(stop);
            // 第一段：等 NapCat、建 agent，随时可以被停下。第二段：一直跑到被停下。
            let attached = tokio::select! {
                stop = &mut stop => Err(stop),
                result = runtime.attach(turn_buffer, shutdown_rx) => Ok(result),
            };
            match attached {
                Err(stop) => stop,
                Ok(Ok(())) => stop.await,
                Ok(Err(error)) => Stop::StartFailed(error),
            }
        };
        runtime.wind_down(stop, server).await
    }

    /// 收尾：SessionEnd hook → 关闭信号 → 等 IPC 结束 → 回收 stdio 子进程。
    async fn wind_down(
        &self,
        stop: Stop,
        server: tokio::task::JoinHandle<Result<()>>,
    ) -> Result<()> {
        if let Stop::IpcFailed(error) | Stop::StartFailed(error) = &stop {
            tracing::error!(error = %format!("{error:#}"), "shutting down after a fatal error");
        }

        // SessionEnd hook：在关闭 IPC 与 QQ 管线之前触发，`notify` 还能发出去；最多等 5 秒。
        if let Some(agent) = self.agent() {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                agent.runner.end_session(),
            )
            .await;
        }
        let _ = self.shutdown.send(true);
        // IPC 任务已经结束（并且被取走了结果）时不能再等它一次。
        if !matches!(stop, Stop::IpcFailed(_)) {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), server).await;
        }
        // 工具表和 runner 互持引用，不能等管理器 drop 才关子进程。
        tokio::join!(
            async {
                if let Some(adapters) = self.tool_processes.adapters.get() {
                    adapters.shutdown().await;
                }
            },
            async {
                if let Some(mcp) = self.tool_processes.mcp.get() {
                    mcp.shutdown().await;
                }
            },
        );
        info!("sbot stopped");
        match stop {
            Stop::Requested => Ok(()),
            Stop::IpcFailed(error) | Stop::StartFailed(error) => Err(error),
        }
    }

    /// 建 agent；有 NapCat 时先等登录，就绪后再接上 QQ 事件。
    ///
    /// 等多久都等（[`wait_for_login`]）；调用方用 `select!` 让它可以被停止信号打断。
    /// 返回 `Err` 的都是重试没有意义的错误：NapCat 地址建不出客户端、`companion` 模式的
    /// `owner_qq` 与登录账号冲突、transcript 恢复失败。
    async fn attach(
        self: &Arc<Self>,
        turn_buffer: Arc<TurnBufferStore>,
        shutdown: watch::Receiver<bool>,
    ) -> Result<()> {
        let napcat_enabled = self.config().config.napcat.enabled;
        let napcat = if napcat_enabled {
            // 配置读锁不能跨 await：要用的先取出来。
            let (client, url) = {
                let loaded = self.config();
                (
                    napcat_client(&loaded.config, &self.auth)?,
                    loaded.config.napcat.url.clone(),
                )
            };
            // 先放进去：等待期间 `sbot status` 就能看到连接状态。
            let _ = self.qq.set(Arc::clone(&client));
            let login = wait_for_login(&client, &url).await;
            info!(qq = login.user_id, nickname = %login.nickname, "connected to NapCat");
            // 从这里起断线由客户端自己恢复（SDK 的重连有次数上限，之后由它接手）。
            client.keep_connected(shutdown.clone());
            Some((client, login))
        } else {
            info!("NapCat is disabled; the agent runs without a chat channel");
            None
        };
        self.set_phase(AgentPhase::Starting);

        // 等待期间 `sbot model set` / `sbot effort set` 可能改过配置：建 agent 用现在的。
        let loaded = self.config().clone();
        let (self_id, owner_qq, master_qq) = if let Some((_, login)) = &napcat {
            let (owner_qq, master_qq) = resolve_principals(&loaded.config, login.user_id)?;
            (login.user_id, owner_qq, master_qq)
        } else {
            (0, 0, 0)
        };
        let agent = build_agent(AgentInputs {
            loaded: &loaded,
            config_handle: Arc::clone(&self.config),
            models: &self.models,
            auth: &self.auth,
            db: Arc::clone(&self.db),
            key: Arc::clone(&self.key),
            vfs: Arc::clone(&self.vfs),
            messages: Arc::clone(&self.messages),
            sessions: Arc::clone(&self.sessions),
            turn_buffer,
            gate: Arc::clone(&self.gate),
            tool_processes: &self.tool_processes,
            qq: napcat.as_ref().map(|(client, _)| Arc::clone(client)),
            self_id,
            owner_qq,
            master_qq,
            ai_enabled: Arc::clone(&self.ai_enabled),
            estop_file: self.paths.estop_file(),
            agents_dir: self
                .paths
                .resolve(&loaded.config.swarm.agents_dir, &loaded.dir),
        })
        .await?;
        let Some(agent) = agent else {
            // 原因 `build_agent` 已经记过；重试没有用，改好配置后重启。
            warn!("the primary model is unusable: the daemon stays up but the agent cannot run");
            self.set_phase(AgentPhase::NoProvider);
            return Ok(());
        };
        self.set_phase(AgentPhase::Running(Arc::clone(&agent)));
        self.catch_up_model_settings(&loaded.config);
        info!("agent runtime ready");
        if let Some((client, login)) = napcat {
            spawn_qq_pipeline(agent, client, login, Arc::clone(&self.messages), shutdown);
        }
        Ok(())
    }

    /// 把建 agent 期间错过的 `sbot model set` / `sbot effort set` 补上。
    ///
    /// 这两个命令在 agent 还没跑起来时只能改配置（没有 runner 可以热切换）。建 agent 用的是
    /// 开始时的配置快照 `built_with`，期间的改动要在 agent 就位之后再切一遍；就位之后的
    /// 改动由命令自己热切换。必须在阶段变成 [`AgentPhase::Running`] 之后调用，这样任何一次
    /// 改动要么被这里比对出来，要么自己看得到 agent，不会两头落空。
    fn catch_up_model_settings(&self, built_with: &SbotConfig) {
        let (model, level) = {
            let loaded = self.config();
            (
                loaded.config.agent.model.clone(),
                loaded.config.agent.thinking_level.clone(),
            )
        };
        if model != built_with.agent.model
            && let Err(error) = self.set_model(&model)
        {
            warn!(%error, %model, "cannot switch to the model chosen while the agent was starting");
        }
        if level != built_with.agent.thinking_level
            && let Err(error) = self.set_effort(&level)
        {
            warn!(%error, %level, "cannot apply the thinking level chosen while the agent was starting");
        }
    }

    /// 在跑的 agent；没在跑时为 `None`。
    fn agent(&self) -> Option<Arc<AgentRuntime>> {
        self.running_agent().ok()
    }

    /// 在跑的 agent；没在跑时返回可以直接回给控制端的解释。
    fn running_agent(&self) -> Result<Arc<AgentRuntime>, &'static str> {
        self.agent.read().expect("agent lock poisoned").running()
    }

    fn set_phase(&self, phase: AgentPhase) {
        *self.agent.write().expect("agent lock poisoned") = phase;
    }

    fn config(&self) -> std::sync::RwLockReadGuard<'_, LoadedConfig> {
        self.config.read().expect("config lock poisoned")
    }

    fn estop_active(&self) -> bool {
        self.paths.estop_file().exists()
    }

    fn status_payload(&self) -> serde_json::Value {
        let loaded = self.config();
        let config = &loaded.config;
        // 阶段名与 agent 取自同一次读锁，两者不会对不上。
        let (state, agent) = {
            let phase = self.agent.read().expect("agent lock poisoned");
            (phase.name(), phase.running().ok())
        };
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "started_at": crate::storage::format_rfc3339(self.started_at),
            "uptime_secs": jiff::Timestamp::now().duration_since(self.started_at).as_secs().max(0),
            "home": self.paths.home().display().to_string(),
            "config_path": loaded.path.display().to_string(),
            "schema_version": self.db.schema_version().ok(),
            "mode": config.agent.mode,
            "model": config.agent.model,
            "thinking_level": config.agent.thinking_level,
            "available_models": config.agent.available_models,
            "ai_enabled": self.ai_enabled.load(Ordering::Relaxed),
            "estop": self.estop_active(),
            "hold": self.gate.hold_active(),
            // 启用时 WebSocket 断开会重试；禁用时 connected 恒为 false，不尝试连接。
            "napcat": {
                "enabled": config.napcat.enabled,
                "connected": self.qq.get().is_some_and(|client| client.is_connected()),
            },
            "agent": {
                // `waiting_for_napcat` / `starting` / `running` / `no_provider`。
                "state": state,
                "available": agent.is_some(),
                "self_id": agent.as_ref().map(|agent| agent.self_id).filter(|&id| id != 0),
                "adapters": agent.as_ref().map(|agent| agent.adapters.status()),
                "filtered_messages": agent.as_ref().map(|agent| agent.filtered.load(Ordering::Relaxed)),
            },
            "vfs": self.vfs.usage().ok().map(|usage| json!({
                "active_bytes": usage.active_bytes,
                "trash_bytes": usage.trash_bytes,
                "nodes": usage.nodes,
                "trash_nodes": usage.trash_nodes,
            })),
            "messages": self.messages.usage().ok().map(|(bytes, count)| json!({
                "bytes": bytes,
                "count": count,
            })),
            "unconfirmed_sends": self.messages.unconfirmed_sends().map(|rows| rows.len()).unwrap_or(0),
            "sessions": self.sessions.usage().ok().map(|(bytes, count)| json!({
                "bytes": bytes,
                "count": count,
            })),
            "guard": {
                "enabled": config.security.guard.enabled,
                "mode": config.security.guard.mode,
                "backend": config.security.guard.backend,
            },
            "gate": {
                "mode": config.gate.mode,
                "max_per_minute": config.gate.max_per_minute,
                "llm_review": config.gate.llm_review,
                "pending_approvals": agent.as_ref().map_or(0, |agent| agent.approvals.pending_count()),
            },
        })
    }

    fn set_model(&self, model: &str) -> Result<serde_json::Value> {
        let mut loaded = self.config.write().expect("config lock poisoned");
        let config = &mut loaded.config;
        if !config
            .agent
            .available_models
            .iter()
            .any(|item| item == model)
        {
            anyhow::bail!(
                "model {model:?} is not in agent.available_models; available: {:?}",
                config.agent.available_models
            );
        }
        let Some(reference) = self.models.find(model) else {
            anyhow::bail!("model {model:?} is not defined in models.json");
        };
        let agent = self.agent();
        // 先构造新 provider：失败时保持旧配置与旧 provider 不变。新 provider 接到同一个
        // 预算计量上，按新模型自己的价格记账（见 `providers::metered`）。
        let provider = match agent.as_ref().and_then(|agent| agent.runner.budget()) {
            Some(budget) => {
                let sink: Arc<dyn crate::providers::metered::UsageSink> = budget;
                build_metered(&self.models, &self.auth, model, &sink)?
            }
            None => build_provider(&self.models, &self.auth, model)?,
        };
        let api_model = reference.model.id.clone();
        let thinking = ThinkingOptions {
            enabled: reference.model.reasoning,
            effort: if reference.model.reasoning && !config.agent.thinking_level.trim().is_empty() {
                Some(config.agent.thinking_level.clone())
            } else {
                None
            },
        };
        let max_tokens = config.agent.max_output_tokens;

        let previous = std::mem::replace(&mut config.agent.model, model.to_owned());
        if let Err(error) = persist_agent_setting(&loaded.path, "model", model) {
            warn!(%error, "cannot persist agent.model; change is runtime-only");
        }
        // 热切换：下一回合使用新 provider；在飞回合继续用旧快照。窗口与图片能力随模型
        // 一起换，压缩阈值与入站图片注入立即按新模型计算。
        if let Some(agent) = agent.as_ref() {
            *agent
                .runner
                .provider_slot()
                .write()
                .expect("provider slot lock poisoned") = ProviderSlot {
                reference: model.to_owned(),
                api_model,
                provider,
                max_tokens,
                thinking,
                context_window: reference.model.context_window,
                supports_images: reference.model.accepts_images(),
            };
            *agent.ops.model.write().expect("model lock poisoned") = model.to_owned();
        }
        info!(from = %previous, to = model, "primary model switched");
        Ok(json!({
            "model": model,
            "context_window": reference.model.context_window,
            "thinking_levels": reference.model.thinking_levels,
            "note": "takes effect on the next request",
        }))
    }

    /// `sbot model list`：白名单里的每个模型，是否在 models.json 里定义，以及关键能力。
    fn model_list(&self) -> serde_json::Value {
        let loaded = self.config();
        let config = &loaded.config;
        let models: Vec<serde_json::Value> = config
            .agent
            .available_models
            .iter()
            .map(|name| match self.models.find(name) {
                Some(reference) => json!({
                    "model": name,
                    "defined": true,
                    "context_window": reference.model.context_window,
                    "images": reference.model.input.iter().any(|kind| kind == "image"),
                    "thinking_levels": reference.model.thinking_levels,
                }),
                // 白名单里有、清单里没有：切换会失败，列出来让用户看到。
                None => json!({"model": name, "defined": false}),
            })
            .collect();
        json!({"current": config.agent.model, "available": models})
    }

    /// `sbot effort list`：当前模型支持的 effort 级别与当前值。
    fn effort_list(&self) -> Result<serde_json::Value> {
        let loaded = self.config();
        let config = &loaded.config;
        let model_name = &config.agent.model;
        let Some(reference) = self.models.find(model_name) else {
            anyhow::bail!("current model {model_name:?} is not defined in models.json");
        };
        Ok(json!({
            "model": model_name,
            "current": config.agent.thinking_level,
            "reasoning": reference.model.reasoning,
            // 空表示该模型不区分级别，任何值都会被接受（不推理的模型不发送 effort）。
            "levels": reference.model.thinking_levels,
        }))
    }

    fn set_effort(&self, level: &str) -> Result<serde_json::Value> {
        let mut loaded = self.config.write().expect("config lock poisoned");
        let config = &mut loaded.config;
        let model_name = config.agent.model.clone();
        let Some(reference) = self.models.find(&model_name) else {
            anyhow::bail!("current model {model_name:?} is not defined in models.json");
        };
        if !reference.model.thinking_levels.is_empty()
            && !reference
                .model
                .thinking_levels
                .iter()
                .any(|item| item == level)
        {
            anyhow::bail!(
                "thinking level {level:?} is not supported by {model_name}; supported: {:?}",
                reference.model.thinking_levels
            );
        }
        config.agent.thinking_level = level.to_owned();
        if let Err(error) = persist_agent_setting(&loaded.path, "thinking_level", level) {
            warn!(%error, "cannot persist agent.thinking_level; change is runtime-only");
        }
        if let Some(agent) = self.agent()
            && let Ok(mut slot) = agent.runner.provider_slot().write()
        {
            slot.thinking.effort = if reference.model.reasoning {
                Some(level.to_owned())
            } else {
                None
            };
        }
        Ok(json!({ "thinking_level": level }))
    }

    /// `sbot chat`：校验并存下输入，启动独立的控制回合。失败时返回 `(错误码, 说明)`。
    ///
    /// 默认只确认“已接受”；等待模式额外返回回复、停止原因与可用的错误详情。两种模式都会写回合结果日志。
    async fn accept_chat(
        &self,
        message: String,
        scope: Option<String>,
        wait: bool,
    ) -> Result<serde_json::Value, (&'static str, String)> {
        if message.trim().is_empty() {
            return Err(("bad_request", "message must not be empty".to_owned()));
        }
        // `--scope` 在落库与启动回合之前校验，写错了直接拒绝，不会悄悄忽略。
        let scope = scope
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty());
        if scope.is_some() && !self.config().config.napcat.enabled {
            return Err((
                "bad_request",
                "--scope needs [napcat].enabled = true".to_owned(),
            ));
        }
        let scope = scope
            .map(|raw| {
                let chat = ChatId::parse(raw).ok_or_else(|| {
                    format!(r#"scope {raw:?} must be "group:<gid>" or "private:<qq>""#)
                })?;
                if chat.channel() != &ChannelName::QQ {
                    return Err(format!("unknown channel {:?}", chat.channel().as_str()));
                }
                Ok(chat)
            })
            .transpose()
            .map_err(|error| ("bad_request", error))?;
        // 跑不了就直接拒绝，什么都不存：存下来的输入不会在之后补跑，而“已接受”
        // 应当意味着它会被执行。
        let agent = self
            .running_agent()
            .map_err(|reason| ("not_ready", reason.to_owned()))?;
        if !self.ai_enabled.load(Ordering::Relaxed) {
            return Err((
                "ai_stopped",
                "model calls are stopped, so this input would not run; `sbot ai start` first"
                    .to_owned(),
            ));
        }
        let sealed = self
            .key
            .seal("control", b"control_inputs.text_enc", message.as_bytes())
            .map_err(|error| ("internal", format!("cannot encrypt input: {error}")))?;
        let control_id = self
            .db
            .insert_control_input(&sealed, "cli")
            .map_err(|error| ("internal", format!("cannot store input: {error}")))?;
        let mut accepted = json!({
            "accepted": true,
            "control_id": control_id,
            "scope": scope.as_ref().map(|chat| chat.to_string()),
        });
        let runner = Arc::clone(&agent.runner);
        // 输入已落库；等待方被取消时只会丢掉 JoinHandle，不会取消回合及其写入和日志。
        let turn = tokio::spawn(async move {
            let result = runner.run_control(&message, control_id, scope).await;
            match &result {
                Ok(outcome) => info!(
                    stop = ?outcome.stop_reason,
                    turns = outcome.turns,
                    "control turn finished"
                ),
                Err(error) => warn!(%error, "control turn failed"),
            }
            result
        });
        if wait {
            let outcome = turn
                .await
                .map_err(|error| ("turn_failed", error.to_string()))?
                .map_err(|error| ("turn_failed", error.to_string()))?;
            // 循环可能因为超限或被闸拦下而停在一条更早的助手消息之后；这些原因优先。
            let stop_reason = if outcome.stop_reason == StopReason::EndTurn
                && let Some(assistant) = &outcome.final_assistant
            {
                assistant.stop_reason
            } else {
                outcome.stop_reason
            };
            let reply = outcome
                .final_assistant
                .map(|assistant| assistant.text)
                .unwrap_or_default();
            accepted["stop_reason"] = json!(stop_reason);
            accepted["reply"] = serde_json::Value::String(reply);
            if stop_reason == StopReason::Error
                && let Some(message) = outcome.last_error
            {
                // IPC 不经过日志写入器；同样的凭据模式要在回包前遮蔽。
                accepted["error"] = json!(crate::logging::redact(&message));
            }
        }
        Ok(accepted)
    }

    async fn dispatch(&self, request: Request) -> Response {
        let id = request.id.clone();
        match request.body {
            RequestBody::Status => Response::ok(id, self.status_payload()),
            RequestBody::ModelList => Response::ok(id, self.model_list()),
            RequestBody::EffortList => match self.effort_list() {
                Ok(payload) => Response::ok(id, payload),
                Err(error) => Response::error(id, "invalid_model", error.to_string()),
            },
            RequestBody::Shutdown => {
                let shutdown = self.shutdown.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    let _ = shutdown.send(true);
                });
                Response::ok(id, json!({ "stopping": true }))
            }
            RequestBody::Ai { action } => {
                let enabled = action == AiAction::Start;
                self.ai_enabled.store(enabled, Ordering::Relaxed);
                Response::ok(id, json!({ "ai_enabled": enabled }))
            }
            RequestBody::Chat {
                message,
                scope,
                wait,
            } => match self.accept_chat(message, scope, wait).await {
                Ok(payload) => Response::ok(id, payload),
                Err((code, reason)) => Response::error(id, code, reason),
            },
            RequestBody::SetModel { model } => match self.set_model(&model) {
                Ok(payload) => Response::ok(id, payload),
                Err(error) => Response::error(id, "invalid_model", error.to_string()),
            },
            RequestBody::SetEffort { level } => match self.set_effort(&level) {
                Ok(payload) => Response::ok(id, payload),
                Err(error) => Response::error(id, "invalid_effort", error.to_string()),
            },
            RequestBody::Pause => match write_sentinel(&self.paths.estop_file()) {
                Ok(()) => Response::ok(id, json!({ "paused": true })),
                Err(error) => Response::error(id, "internal", error.to_string()),
            },
            RequestBody::Resume => match remove_sentinel(&self.paths.estop_file()) {
                Ok(()) => Response::ok(id, json!({ "paused": false })),
                Err(error) => Response::error(id, "internal", error.to_string()),
            },
            RequestBody::SecurityStatus => {
                let events = crate::security::events::recent(&self.db, 20).unwrap_or_default();
                Response::ok(
                    id,
                    json!({
                        "hold": self.gate.hold_active(),
                        "estop": self.estop_active(),
                        "events": events,
                    }),
                )
            }
            RequestBody::SecurityResume => {
                if !self.gate.hold_active() {
                    return Response::ok(id, json!({ "hold": false }));
                }
                let agent = match self.running_agent() {
                    Ok(agent) => agent,
                    Err(reason) => return Response::error(id, "not_ready", reason),
                };
                match agent.ops.resume().await {
                    Ok(payload) => Response::ok(id, payload),
                    Err(error) => Response::error(id, "hold", error),
                }
            }
            RequestBody::GatePending => {
                let agent = match self.running_agent() {
                    Ok(agent) => agent,
                    Err(reason) => return Response::error(id, "not_ready", reason),
                };
                Response::ok(id, json!({ "pending": agent.approvals.pending() }))
            }
            RequestBody::GateApprove { approval } => {
                let agent = match self.running_agent() {
                    Ok(agent) => agent,
                    Err(reason) => return Response::error(id, "not_ready", reason),
                };
                match agent.approvals.approve(&approval) {
                    Ok(payload) => Response::ok(id, payload),
                    Err(error) => Response::error(id, "gate", error),
                }
            }
            RequestBody::GateReject { approval } => {
                let agent = match self.running_agent() {
                    Ok(agent) => agent,
                    Err(reason) => return Response::error(id, "not_ready", reason),
                };
                match agent.approvals.reject(&approval) {
                    Ok(payload) => Response::ok(id, payload),
                    Err(error) => Response::error(id, "gate", error),
                }
            }
        }
    }
}

/// 这条请求是不是发给本实例的。
///
/// 控制通道的端点名只由 `[ipc].name` 决定（Windows 的命名管道是全局命名空间；Unix 下设了
/// `XDG_RUNTIME_DIR` 时套接字也不在实例目录里）。两个实例用了同一个名字时，只有一个起得来，
/// 而发给没起来的那个的命令——`stop`、`chat`、`gate approve`——会被起来的这个执行。客户端
/// 带上它的实例目录，对不上就拒绝并说明怎么改；不带的（旧客户端）照常处理。
fn check_instance(
    requested: Option<&str>,
    own: &std::path::Path,
    ipc_name: &str,
) -> Result<(), String> {
    let Some(requested) = requested else {
        return Ok(());
    };
    // 两边都解析成真实路径再比：同一个目录可以有不同写法（相对路径、符号链接、大小写）。
    // 解析不了（目录不存在）时按原文比较，那样它不可能等于本实例正在用的目录。
    let resolve =
        |path: &std::path::Path| std::fs::canonicalize(path).unwrap_or(path.to_path_buf());
    if resolve(std::path::Path::new(requested)) == resolve(own) {
        return Ok(());
    }
    Err(format!(
        "this daemon serves {}, but the command was issued for {requested}. Both use the \
         control channel name {ipc_name:?}; instances that run side by side each need their \
         own [ipc].name in sbot.toml.",
        own.display()
    ))
}

impl AgentRuntime {
    /// 准入过滤（消息、notice、request）；拒收的事件计入 `filtered`。
    fn admit(&self, event: &crate::qq::event::QqEvent) -> bool {
        let accept = self
            .filter
            .read()
            .expect("filter lock poisoned")
            .check_event(event, self.self_id)
            .is_accept();
        if !accept {
            self.filtered.fetch_add(1, Ordering::Relaxed);
        }
        accept
    }
}

// ---------------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------------

#[async_trait::async_trait]
impl Handler for Runtime {
    async fn handle(&self, request: Request) -> Response {
        if let Err(reason) = check_instance(
            request.home.as_deref(),
            self.paths.home(),
            &self.config().config.ipc.name,
        ) {
            return Response::error(request.id, "wrong_instance", reason);
        }
        let idempotency_key = if request.wants_idempotency() {
            request.idempotency_key.clone()
        } else {
            None
        };
        if let Some(key) = idempotency_key.as_deref() {
            match self.db.idempotency_get(key) {
                Ok(Some(stored)) => {
                    return serde_json::from_str(&stored).unwrap_or_else(|_| {
                        Response::error(
                            request.id,
                            "internal",
                            "stored idempotent response is corrupt",
                        )
                    });
                }
                Ok(None) => {}
                Err(error) => warn!(%error, "idempotency lookup failed"),
            }
        }
        let response = self.dispatch(request).await;
        if response.ok
            && let Some(key) = idempotency_key
            && let Ok(serialized) = serde_json::to_string(&response)
            && let Err(error) = self.db.idempotency_put(&key, &serialized)
        {
            warn!(%error, "cannot store idempotent response");
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `sbot stop` 之后关闭信号与“IPC 任务正常结束”同时就绪：必须算作有人要求停下，守护
    /// 进程以 0 退出。曾经随机挑分支，约四分之一的正常停止被报成“IPC 意外停止”并以 1 退出。
    #[tokio::test]
    async fn a_requested_stop_is_not_reported_as_an_ipc_failure() {
        // 随机挑分支时每一轮有一半以上的概率挑错，64 轮足以稳定地暴露它。
        for _ in 0..64 {
            let (shutdown, shutdown_rx) = watch::channel(false);
            // 与真实流程一样：IPC 任务看到关闭信号后正常返回。
            let mut server = tokio::spawn({
                let mut shutdown_rx = shutdown_rx.clone();
                async move {
                    let _ = shutdown_rx.changed().await;
                    Ok(())
                }
            });
            shutdown.send(true).unwrap();
            // 等 IPC 任务真的结束，两个分支才同时就绪。
            while !server.is_finished() {
                tokio::task::yield_now().await;
            }
            let stop = wait_for_stop(shutdown_rx, &mut server).await;
            assert!(matches!(stop, Stop::Requested));
            // 结果没有被取走：之后还能等这个任务一次（`start` 在关闭时就这么做）。
            assert!(server.await.unwrap().is_ok());
        }
    }

    /// 没人要求停、IPC 任务却结束了：不管它返回的是 `Ok` 还是错误，都是致命错误。
    #[tokio::test]
    async fn an_ipc_server_that_ends_on_its_own_is_fatal() {
        for result in [Ok(()), Err(anyhow::anyhow!("cannot bind"))] {
            let failed = result.is_err();
            // 发送端留着：通道关闭也会让 `changed()` 返回，那是另一回事。
            let (_shutdown, shutdown_rx) = watch::channel(false);
            let mut server = tokio::spawn(async move { result });
            let stop = wait_for_stop(shutdown_rx, &mut server).await;
            let Stop::IpcFailed(error) = stop else {
                panic!("expected an IPC failure");
            };
            let text = format!("{error:#}");
            if failed {
                assert!(
                    text.contains("the IPC server failed: cannot bind"),
                    "{text}"
                );
            } else {
                assert!(text.contains("stopped unexpectedly"), "{text}");
            }
        }
    }

    /// 发给别的实例的命令被拒绝，并说明两边各是哪个目录、该改什么；同一个目录的不同写法
    /// 与不带目录的旧客户端照常放行。
    #[test]
    fn commands_for_another_instance_are_refused() {
        let own = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let own_text = own.path().display().to_string();

        assert!(check_instance(None, own.path(), "scapegoat-bot").is_ok());
        assert!(check_instance(Some(&own_text), own.path(), "scapegoat-bot").is_ok());
        // 同一个目录，写法不同。
        let dotted = own.path().join(".").display().to_string();
        assert!(check_instance(Some(&dotted), own.path(), "scapegoat-bot").is_ok());

        let other_text = other.path().display().to_string();
        let reason = check_instance(Some(&other_text), own.path(), "scapegoat-bot").unwrap_err();
        assert!(reason.contains(&own_text), "{reason}");
        assert!(reason.contains(&other_text), "{reason}");
        assert!(reason.contains("[ipc].name"), "{reason}");
        assert!(reason.contains("\"scapegoat-bot\""), "{reason}");

        // 不存在的目录不可能是本实例。
        let missing = own.path().join("missing").display().to_string();
        assert!(check_instance(Some(&missing), own.path(), "scapegoat-bot").is_err());
    }

    mod chat {
        use super::*;
        use crate::agent::{AgentMessage, Usage};
        use crate::config::BudgetConfig;
        use crate::config::models::Protocol;
        use crate::ipc::e2e_tests::{connect_with_retry, test_endpoint};
        use crate::providers::{EventReceiver, LlmRequest, Provider, ProviderError, ProviderEvent};
        use std::collections::VecDeque;
        use std::path::Path;
        use std::sync::Mutex;
        use std::time::Duration;
        use tokio::sync::Notify;
        use tokio::time::timeout;

        #[derive(Default)]
        struct BlockedModel {
            entered: Notify,
            release: Notify,
        }

        struct ScriptedProvider {
            turns: Mutex<VecDeque<Vec<ProviderEvent>>>,
            block: Option<Arc<BlockedModel>>,
        }

        #[async_trait::async_trait]
        impl Provider for ScriptedProvider {
            fn protocol(&self) -> Protocol {
                Protocol::Chat
            }

            fn model_id(&self) -> &str {
                "test"
            }

            async fn stream(&self, _: LlmRequest) -> Result<EventReceiver, ProviderError> {
                if let Some(block) = &self.block {
                    block.entered.notify_one();
                    block.release.notified().await;
                }
                let events = self
                    .turns
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("unexpected model request");
                let (tx, rx) = tokio::sync::mpsc::channel(events.len());
                for event in events {
                    tx.try_send(event).unwrap();
                }
                Ok(rx)
            }
        }

        /// 正常装配 transcript、runner 和运行态，只替换模型流；不启动 NapCat 或辅助模型。
        /// 每个会触发控制回合日志的测试都带线程内订阅者，否则并行时先发日志的线程可能把该
        /// 日志点注册为不感兴趣，导致别的测试读不到日志。
        async fn runtime(
            dir: &Path,
            turns: Vec<Vec<ProviderEvent>>,
            block: Option<Arc<BlockedModel>>,
        ) -> (Arc<Runtime>, ChatLog, tracing::subscriber::DefaultGuard) {
            let paths = SbotPaths::from_home(dir);
            paths.ensure_layout().unwrap();
            let mut config = SbotConfig::default();
            config.storage.path = "data".to_owned();
            config.agent.model = "test/test".to_owned();
            config.agent.fallback_models.clear();
            config.agent.max_steps = 2;
            config.security.guard.enabled = false;
            config.memory.enabled = false;
            config.memory.review = crate::config::MemoryReviewMode::Off;
            config.swarm.enabled = false;
            let loaded = LoadedConfig {
                config,
                path: paths.config_file(),
                dir: dir.to_path_buf(),
                overrides: Vec::new(),
            };
            let models = ModelsFile::parse(
                r#"{"providers":{"test":{
                "api":"chat","base_url":"http://127.0.0.1:0","models":[{"id":"test"}]
            }}}"#,
            )
            .unwrap();
            let auth = AuthFile::parse(r#"{"providers":{"test":{"api_key":"fixture"}}}"#).unwrap();
            let lock = InstanceLock::acquire(&paths.instance_lock()).unwrap();
            let Stores {
                db,
                key,
                vfs,
                messages,
                sessions,
                turn_buffer,
            } = open_stores(&paths, &loaded).unwrap();
            let gate = open_gate(&loaded.config.security.guard, &auth, &db, &paths);
            let handle = Arc::new(RwLock::new(loaded.clone()));
            let ai_enabled = Arc::new(AtomicBool::new(true));
            let tool_processes = ToolProcesses::default();
            let agent = build_agent(AgentInputs {
                loaded: &loaded,
                config_handle: Arc::clone(&handle),
                models: &models,
                auth: &auth,
                db: Arc::clone(&db),
                key: Arc::clone(&key),
                vfs: Arc::clone(&vfs),
                messages: Arc::clone(&messages),
                sessions: Arc::clone(&sessions),
                turn_buffer,
                gate: Arc::clone(&gate),
                tool_processes: &tool_processes,
                qq: Some(Arc::new(QqClient::new("ws://127.0.0.1:0", None).unwrap())),
                self_id: 10,
                owner_qq: 10,
                master_qq: 10,
                ai_enabled: Arc::clone(&ai_enabled),
                estop_file: paths.estop_file(),
                agents_dir: dir.join("agents"),
            })
            .await
            .unwrap()
            .unwrap();
            agent.runner.provider_slot().write().unwrap().provider = Arc::new(ScriptedProvider {
                turns: Mutex::new(turns.into()),
                block,
            });
            let runtime = Arc::new(Runtime {
                paths,
                config: handle,
                models,
                auth,
                db,
                key,
                vfs,
                messages,
                sessions,
                gate,
                ai_enabled,
                agent: RwLock::new(AgentPhase::Running(agent)),
                qq: OnceLock::new(),
                tool_processes,
                started_at: jiff::Timestamp::now(),
                shutdown: watch::channel(false).0,
                _instance_lock: lock,
            });
            let (log, subscriber) = ChatLog::capture();
            (runtime, log, subscriber)
        }

        fn chat(wait: bool) -> Request {
            Request::new(RequestBody::Chat {
                message: "test input".to_owned(),
                scope: Some("group:7".to_owned()),
                wait,
            })
        }

        fn stop(reason: StopReason) -> ProviderEvent {
            ProviderEvent::Stop {
                reason,
                refusal: None,
            }
        }

        fn text_turn(text: &str, reason: StopReason) -> Vec<ProviderEvent> {
            vec![ProviderEvent::TextDelta(text.to_owned()), stop(reason)]
        }

        #[tokio::test]
        async fn chat_scope_rejects_an_unknown_channel() {
            let dir = tempfile::tempdir().unwrap();
            let (runtime, _log, _subscriber) = runtime(dir.path(), Vec::new(), None).await;
            let response = runtime
                .handle(Request::new(RequestBody::Chat {
                    message: "test input".to_owned(),
                    scope: Some("x/group:1".to_owned()),
                    wait: false,
                }))
                .await;
            assert!(!response.ok);
            let error = response.error.unwrap();
            assert_eq!(error.code, "bad_request");
            assert_eq!(error.message, r#"unknown channel "x""#);
        }

        #[tokio::test]
        async fn waiting_chat_returns_only_the_last_assistant_message() {
            let dir = tempfile::tempdir().unwrap();
            let script = vec![
                vec![
                    ProviderEvent::TextDelta("earlier text".to_owned()),
                    ProviderEvent::ToolCallStart {
                        index: 0,
                        id: "call".to_owned(),
                        name: "missing".to_owned(),
                    },
                    ProviderEvent::ToolCallArgumentsDelta {
                        index: 0,
                        delta: "{}".to_owned(),
                    },
                    stop(StopReason::ToolUse),
                ],
                vec![
                    ProviderEvent::TextDelta("  前".to_owned()),
                    ProviderEvent::ThinkingDelta("hidden thinking".to_owned()),
                    ProviderEvent::TextDelta("后\n\n".to_owned()),
                    stop(StopReason::EndTurn),
                ],
            ];
            let (runtime, _log, _subscriber) = runtime(dir.path(), script, None).await;
            let response = runtime
                .handle(chat(true).with_idempotency("chat-test"))
                .await;
            assert!(response.ok);
            assert_eq!(
                response.payload.unwrap(),
                json!({
                    "accepted": true, "control_id": 1, "scope": "group:7", "stop_reason": "end_turn", "reply": "  前后\n\n"
                })
            );
            // 即使请求带了幂等键，明文应答也不能进表；输入仍用原用途与 AAD 加密。
            assert_eq!(runtime.db.idempotency_get("chat-test").unwrap(), None);
            let sealed: Vec<u8> = runtime
                .db
                .lock()
                .query_row(
                    "SELECT text_enc FROM control_inputs WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                runtime
                    .key
                    .open("control", b"control_inputs.text_enc", &sealed)
                    .unwrap(),
                b"test input"
            );
        }

        #[tokio::test]
        async fn waiting_chat_does_not_fall_back_to_an_earlier_answer() {
            let dir = tempfile::tempdir().unwrap();
            let (runtime, _log, _subscriber) = runtime(
                dir.path(),
                vec![
                    text_turn("earlier text in this turn", StopReason::PauseTurn),
                    vec![
                        ProviderEvent::ThinkingDelta("thinking only".to_owned()),
                        stop(StopReason::EndTurn),
                    ],
                    text_turn("a previous turn's answer", StopReason::EndTurn),
                    vec![ProviderEvent::Error(ProviderError::from_status(
                        403,
                        "invalid credentials; Authorization: Bearer sk-ant-FAKEKEY123; access_token=fixture-query",
                    ))],
                ],
                None,
            )
            .await;
            let payload = runtime.handle(chat(true)).await.payload.unwrap();
            assert_eq!(payload["stop_reason"], "end_turn");
            assert_eq!(payload["reply"], "");
            let payload = runtime.handle(chat(true)).await.payload.unwrap();
            assert_eq!(payload["reply"], "a previous turn's answer");
            let payload = runtime.handle(chat(true)).await.payload.unwrap();
            assert_eq!(payload["stop_reason"], "error");
            assert_eq!(payload["reply"], "");
            assert_eq!(
                payload["error"],
                "Auth (HTTP 403): invalid credentials; Authorization: Bearer <redacted>; access_token=<redacted>"
            );
        }

        #[tokio::test]
        async fn waiting_chat_reports_text_truncation_without_changing_the_loop_log() {
            let dir = tempfile::tempdir().unwrap();
            let (runtime, log, _subscriber) = runtime(
                dir.path(),
                vec![text_turn("partial answer", StopReason::MaxTokens)],
                None,
            )
            .await;
            let response = runtime.handle(chat(true)).await;
            assert!(response.ok);
            let payload = response.payload.unwrap();
            assert_eq!(payload["stop_reason"], "max_tokens");
            assert_eq!(payload["reply"], "partial answer");
            let log = log.text();
            assert!(
                log.contains("control turn finished stop=EndTurn turns=1"),
                "{log}"
            );
            assert!(!log.contains("partial answer"), "{log}");
        }

        #[tokio::test]
        async fn waiting_chat_prefers_the_loop_reason_when_a_limit_ends_the_turn() {
            let dir = tempfile::tempdir().unwrap();
            let (runtime, _log, _subscriber) = runtime(
                dir.path(),
                vec![
                    text_turn("before pause", StopReason::PauseTurn),
                    text_turn("at the limit", StopReason::PauseTurn),
                ],
                None,
            )
            .await;
            let payload = runtime.handle(chat(true)).await.payload.unwrap();
            assert_eq!(payload["stop_reason"], "error");
            assert_eq!(payload["reply"], "at the limit");
            assert_eq!(payload["error"], "step limit 2 reached");
        }

        #[tokio::test]
        async fn waiting_chat_names_the_turn_token_budget() {
            let dir = tempfile::tempdir().unwrap();
            let limit = BudgetConfig::default().turn_tokens;
            let spent = limit + 10_000;
            let mut turn = text_turn("at the token limit", StopReason::PauseTurn);
            turn.insert(
                1,
                ProviderEvent::Usage(Usage {
                    output_tokens: spent,
                    ..Usage::default()
                }),
            );
            let (runtime, log, _subscriber) = runtime(dir.path(), vec![turn], None).await;
            let payload = runtime.handle(chat(true)).await.payload.unwrap();
            assert_eq!(payload["stop_reason"], "error");
            assert_eq!(
                payload["error"],
                format!("turn token budget exhausted ({spent} of {limit} tokens)")
            );
            let log = log.text();
            assert!(log.contains("turn token budget exhausted"), "{log}");
            assert!(!log.contains("agent error"), "{log}");
        }

        #[tokio::test(start_paused = true)]
        async fn waiting_chat_names_the_wall_clock_budget() {
            let dir = tempfile::tempdir().unwrap();
            let limit = BudgetConfig::default().round_trip_wall_secs;
            let block = Arc::new(BlockedModel::default());
            let (runtime, log, _subscriber) = runtime(
                dir.path(),
                vec![text_turn("at the wall-clock limit", StopReason::PauseTurn)],
                Some(block.clone()),
            )
            .await;
            let (response, ()) = tokio::join!(runtime.handle(chat(true)), async {
                timeout(Duration::from_secs(5), block.entered.notified())
                    .await
                    .unwrap();
                // 先让本次请求可完成，再在同一轮 poll 推进时钟：先取已就绪的流，
                // 下一步才命中回合预算，而不是把这次请求变成超时。
                block.release.notify_one();
                tokio::time::advance(Duration::from_secs(limit)).await;
            });
            let payload = response.payload.unwrap();
            assert_eq!(payload["stop_reason"], "error");
            assert_eq!(
                payload["error"],
                format!("turn wall-clock budget exhausted ({limit} of {limit} s)")
            );
            let log = log.text();
            assert!(log.contains("turn wall-clock budget exhausted"), "{log}");
            assert!(!log.contains("agent error"), "{log}");
        }

        #[tokio::test]
        async fn waiting_chat_returns_turn_failed_if_the_transcript_cannot_be_written() {
            let dir = tempfile::tempdir().unwrap();
            let (runtime, log, _subscriber) = runtime(dir.path(), Vec::new(), None).await;
            runtime
                .db
                .lock()
                .execute_batch(
                    "CREATE TRIGGER fail_chat_transcript BEFORE UPDATE ON transcript_files
                 BEGIN SELECT RAISE(ABORT, 'chat transcript unavailable'); END;",
                )
                .unwrap();
            let response = runtime.handle(chat(true)).await;
            assert!(!response.ok, "a failed turn was acknowledged: {response:?}");
            let error = response.error.unwrap();
            assert_eq!(error.code, "turn_failed");
            assert!(error.message.contains("chat transcript unavailable"));
            assert!(log.text().contains("control turn failed"));
        }

        /// 两条真实连接；只有在收到 status 后才放行 provider，防止测试不经意变成串行。
        #[tokio::test]
        async fn status_on_another_connection_completes_while_chat_is_waiting() {
            let dir = tempfile::tempdir().unwrap();
            let block = Arc::new(BlockedModel::default());
            let (runtime, _log, _subscriber) = runtime(
                dir.path(),
                vec![text_turn("finished", StopReason::EndTurn)],
                Some(block.clone()),
            )
            .await;
            let endpoint = test_endpoint(dir.path(), "chat");
            let server = tokio::spawn({
                let endpoint = endpoint.clone();
                let shutdown = runtime.shutdown.subscribe();
                let runtime = Arc::clone(&runtime);
                async move { ipc::serve(&endpoint, runtime, shutdown).await }
            });
            let mut client = connect_with_retry(&endpoint).await;
            let waiter = tokio::spawn(async move { client.request(&chat(true)).await.unwrap() });
            timeout(Duration::from_secs(5), async {
                block.entered.notified().await;
                let mut client = connect_with_retry(&endpoint).await;
                let status = client
                    .request(&Request::new(RequestBody::Status))
                    .await
                    .unwrap();
                assert!(status.ok);
                assert_eq!(status.payload.unwrap()["agent"]["state"], "running");
                assert!(!waiter.is_finished());
                block.release.notify_one();
                assert_eq!(waiter.await.unwrap().payload.unwrap()["reply"], "finished");
            })
            .await
            .expect("status must finish before the model is released");
            runtime.shutdown.send(true).unwrap();
            server.await.unwrap().unwrap();
        }

        #[derive(Clone, Default)]
        struct ChatLog {
            bytes: Arc<Mutex<Vec<u8>>>,
            finished: Arc<Notify>,
        }

        impl std::io::Write for ChatLog {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.bytes.lock().unwrap().extend_from_slice(buf);
                if String::from_utf8_lossy(buf).contains("control turn finished") {
                    self.finished.notify_one();
                }
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl ChatLog {
            fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
                let log = Self::default();
                let writer = log.clone();
                let subscriber = tracing_subscriber::fmt()
                    .without_time()
                    .with_ansi(false)
                    .with_writer(move || writer.clone())
                    .finish();
                (log, tracing::subscriber::set_default(subscriber))
            }

            fn text(&self) -> String {
                String::from_utf8(self.bytes.lock().unwrap().clone()).unwrap()
            }
        }

        #[tokio::test(start_paused = true)]
        async fn dropping_the_chat_waiter_keeps_the_turn_running() {
            let dir = tempfile::tempdir().unwrap();
            let block = Arc::new(BlockedModel::default());
            let (runtime, log, _subscriber) = runtime(
                dir.path(),
                vec![text_turn("detached answer", StopReason::EndTurn)],
                Some(block.clone()),
            )
            .await;
            let waiter = tokio::spawn({
                let runtime = Arc::clone(&runtime);
                async move { runtime.handle(chat(true)).await }
            });
            timeout(Duration::from_secs(5), block.entered.notified())
                .await
                .unwrap();
            // 直接丢弃 Handler future：仅关掉 IPC 客户端时，连接任务可能仍在等 Handler。
            waiter.abort();
            assert!(waiter.await.unwrap_err().is_cancelled());
            block.release.notify_one();
            timeout(Duration::from_secs(5), log.finished.notified())
                .await
                .unwrap();
            let segment = runtime.sessions.current().unwrap();
            let messages = runtime.sessions.read_segment(&segment.file).unwrap();
            assert!(
                matches!(messages.last(), Some(AgentMessage::Assistant(reply)) if reply.text() == "detached answer")
            );
            assert!(!log.text().contains("detached answer"));
        }

        #[tokio::test(start_paused = true)]
        async fn no_wait_chat_still_acknowledges_without_waiting_for_the_model() {
            let dir = tempfile::tempdir().unwrap();
            let block = Arc::new(BlockedModel::default());
            let (runtime, log, _subscriber) = runtime(
                dir.path(),
                vec![text_turn("background answer", StopReason::EndTurn)],
                Some(block.clone()),
            )
            .await;
            let response = timeout(
                Duration::from_secs(5),
                runtime.handle(chat(false).with_idempotency("chat-test")),
            )
            .await
            .unwrap();
            assert_eq!(
                response.payload.unwrap(),
                json!({ "accepted": true, "control_id": 1, "scope": "group:7" })
            );
            assert!(runtime.db.idempotency_get("chat-test").unwrap().is_some());
            block.release.notify_one();
            timeout(Duration::from_secs(5), log.finished.notified())
                .await
                .unwrap();
        }
    }
}
