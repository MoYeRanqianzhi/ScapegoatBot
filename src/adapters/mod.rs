//! 宿主机配置的动作适配器。一个进程串行发现和执行，主代理与子代理共用其状态。
//! 进程退出或流失效后，在下一次发现或调用时重启；启动失败则保留错误直到 sbot 重启。

mod protocol;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::actions::{ActionSpec, Executor};
use crate::config::AdapterConfig;
use crate::stdio::StdioStop;

use self::protocol::{Description, Process};

const STOPPING: &str = "sbot is stopping";

/// 已启用的适配器（包括启动失败的项）。失败不阻断其他进程或内置动作。
#[derive(Default)]
pub struct AdapterManager {
    adapters: BTreeMap<String, Adapter>,
    stop: StdioStop,
}

struct Adapter {
    config: AdapterConfig,
    state: Mutex<State>,
}

enum State {
    Ready {
        // 管道与子进程句柄比失败态大得多，只在连接成功时分配。
        process: Box<Process>,
        actions: Arc<Description>,
    },
    /// 等待下一次发现或调用时重启。保留旧描述和失效原因，直到一轮重启完成；
    /// 不再用旧描述授权或展示为可用。
    Restart {
        previous: Arc<Description>,
        error: String,
    },
    Failed(String),
}

/// 完成进程检查和必要的重启后，同时取出的状态与描述（或失败原因）；
/// 离开锁后仍可用来分页，不复制 schema 或等待模型读取完。
pub(crate) struct Snapshot<'a> {
    pub(crate) name: &'a str,
    pub(crate) blocked_in_hold: bool,
    pub(crate) actions: Option<Arc<Description>>,
    pub(crate) error: Option<String>,
}

impl AdapterManager {
    /// 按已校验的宿主机配置启动和发现；`enabled = false` 的项不启动。
    pub async fn connect(configs: &[AdapterConfig]) -> Self {
        let mut adapters = BTreeMap::new();
        for config in configs.iter().filter(|config| config.enabled) {
            let state = match Process::launch(config).await {
                Ok((process, actions)) => {
                    info!(adapter = %config.name, actions = actions.len(), "adapter ready");
                    State::Ready {
                        process: Box::new(process),
                        actions: Arc::new(actions),
                    }
                }
                Err(error) => {
                    warn!(adapter = %config.name, %error, "adapter failed to start");
                    State::Failed(error)
                }
            };
            adapters.insert(
                config.name.clone(),
                Adapter {
                    config: config.clone(),
                    state: Mutex::new(state),
                },
            );
        }
        Self {
            adapters,
            stop: StdioStop::default(),
        }
    }

    pub(crate) async fn shutdown(&self) {
        self.stop.request();
        for (name, adapter) in &self.adapters {
            let state = std::mem::replace(
                &mut *adapter.state.lock().await,
                State::Failed(STOPPING.to_owned()),
            );
            if let State::Ready { mut process, .. } = state {
                process.shutdown(name).await;
            }
        }
    }

    /// 按名称报告已启用的进程。状态检查不等待适配器的锁，也不发起发现或重启。
    pub fn status(&self) -> Value {
        Value::Array(
            self.adapters
                .iter()
                .map(|(name, adapter)| {
                    let Ok(mut state) = adapter.state.try_lock() else {
                        return json!({"name": name, "state": "busy"});
                    };
                    // 两次请求之间也可能退出；这里只确认退出，下一次使用才重启。
                    adapter.note_exit(&mut state);
                    match &*state {
                        State::Ready { actions, .. } => {
                            json!({"name": name, "state": "ready", "actions": actions.len()})
                        }
                        State::Restart { error, .. } => {
                            json!({"name": name, "state": "restart_pending", "error": error})
                        }
                        State::Failed(error) => {
                            json!({"name": name, "state": "failed", "error": error})
                        }
                    }
                })
                .collect(),
        )
    }

    /// 逐一取已启用项的快照。列表对每个待重启项可能等待一次 `describe` 超时（10 秒）。
    pub(crate) async fn snapshots(&self) -> Vec<Snapshot<'_>> {
        let mut snapshots = Vec::new();
        for adapter in self.adapters.values() {
            snapshots.push(adapter.snapshot(&self.stop).await);
        }
        snapshots
    }

    /// 只查看一个命名空间；若需重启，先完成发现再取就绪描述或终止错误。
    pub(crate) async fn snapshot(&self, name: &str) -> Option<Snapshot<'_>> {
        Some(self.adapters.get(name)?.snapshot(&self.stop).await)
    }

    /// 命名空间只用于查找配置项；调用的 wire 与允许的参数取自当前的注册表描述。
    /// 外层 `None` 表示没有配置这个命名空间，交给通常的未知动作提示。
    pub(crate) async fn call(
        &self,
        action: &str,
        params: Value,
        authorize: impl FnOnce(&ActionSpec<String>, bool, Value) -> Result<Value, String>,
    ) -> Option<Result<Value, String>> {
        let (name, wire) = action.split_once('.')?;
        let adapter = self.adapters.get(name)?;
        Some(tokio::select! {
            biased;
            _ = self.stop.wait() => Err(STOPPING.to_owned()),
            result = adapter.call(wire, params, authorize) => result,
        })
    }
}

impl Adapter {
    /// 检查进程和推进重启使用同一把锁，其他发现或调用不会在同一轮重启里再启动进程。
    async fn snapshot(&self, stop: &StdioStop) -> Snapshot<'_> {
        let describe = async {
            let mut state = self.state.lock().await;
            self.note_exit(&mut state);
            self.restart_if_needed(&mut state).await;
            match &*state {
                State::Ready { actions, .. } => (Some(Arc::clone(actions)), None),
                State::Failed(error) => (None, Some(error.clone())),
                State::Restart { error, .. } => {
                    unreachable!(
                        "restart always resolves to ready or failed (pending cause: {error})"
                    )
                }
            }
        };
        let (actions, error) = tokio::select! {
            biased;
            _ = stop.wait() => (None, Some(STOPPING.to_owned())),
            result = describe => result,
        };
        Snapshot {
            name: &self.config.name,
            blocked_in_hold: self.config.blocked_in_hold,
            actions,
            error,
        }
    }

    /// 如果发现进程已退出，丢弃其流并标记为待重启，此时还没发送任何新请求。
    fn note_exit(&self, state: &mut State) {
        if let State::Ready { process, actions } = state
            && let Err(error) = process.check_alive(&self.config.name)
        {
            *state = State::Restart {
                previous: Arc::clone(actions),
                error,
            };
        }
    }

    /// 持锁等待启动与发现，只在结果返回后更新状态。一轮完整的重启若失败，则不再尝试。
    /// 取消等待会终结半启动的子进程，但不是失败结果；保留原状态以便下次重试。
    async fn restart_if_needed(&self, state: &mut State) {
        let State::Restart { previous, .. } = state else {
            return;
        };
        let name = &self.config.name;
        match Process::launch(&self.config).await {
            Ok((process, actions)) => {
                if previous.as_ref() != &actions {
                    info!(adapter = %name, "adapter description changed after restart");
                }
                info!(adapter = %name, actions = actions.len(), "adapter ready");
                *state = State::Ready {
                    process: Box::new(process),
                    actions: Arc::new(actions),
                };
            }
            Err(error) => {
                warn!(adapter = %name, %error, "adapter restart failed");
                *state = State::Failed(format!(
                    "adapter {name:?} restart failed: {error}; restart sbot to retry"
                ));
            }
        }
    }

    async fn call(
        &self,
        wire: &str,
        params: Value,
        authorize: impl FnOnce(&ActionSpec<String>, bool, Value) -> Result<Value, String>,
    ) -> Result<Value, String> {
        let name = &self.config.name;
        let mut state = self.state.lock().await;
        self.note_exit(&mut state);
        self.restart_if_needed(&mut state).await;
        let actions = match &*state {
            State::Ready { actions, .. } => Arc::clone(actions),
            State::Failed(error) => return Err(error.clone()),
            State::Restart { .. } => unreachable!("restart always resolves to ready or failed"),
        };
        let Some(action) = actions.get(wire) else {
            let action = format!("{name}.{wire}");
            return Err(format!(
                "unknown_action: {action:?} is not registered. Try api.list."
            ));
        };
        let Executor::Adapter { adapter, wire } = &action.spec.executor else {
            unreachable!("a described action is executed by its adapter");
        };
        // describe 可能改变权限或参数。在同一把锁内使用新描述授权，避免另一调用更换进程。
        let params = authorize(&action.spec, self.config.blocked_in_hold, params)?;
        let pending = State::Restart {
            previous: Arc::clone(&actions),
            error: format!("adapter {name:?} call was cancelled"),
        };
        let State::Ready { mut process, .. } = std::mem::replace(&mut *state, pending) else {
            unreachable!("authorization used a ready adapter");
        };
        // 取消/超时可能留下未读的响应，且不能确定动作是否生效；丢弃流，不重发调用。
        match process.call(adapter, wire, params).await {
            Ok(result) => {
                *state = State::Ready { process, actions };
                result
            }
            Err(error) => {
                *state = State::Restart {
                    previous: actions,
                    error: error.clone(),
                };
                Err(error)
            }
        }
    }
}
