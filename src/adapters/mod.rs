//! 宿主机配置的动作适配器。一个进程串行发现和执行，主代理与子代理共用其状态。

mod protocol;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::actions::{ActionSpec, Executor};
use crate::config::AdapterConfig;

use self::protocol::{Description, Process};

/// 已启用的适配器（包括启动失败的项）。失败不阻断其他进程或内置动作。
#[derive(Default)]
pub struct AdapterManager {
    adapters: BTreeMap<String, Adapter>,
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
    /// 保留旧描述供重启时比较，不再用它授权或展示为可用。
    Restart {
        previous: Arc<Description>,
        error: String,
    },
    Failed(String),
}

/// 同时取出的状态和描述；离开锁后仍可用来分页，不复制 schema 或等待模型读取完。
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
                Ok((process, actions)) => State::Ready {
                    process: Box::new(process),
                    actions: Arc::new(actions),
                },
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
        Self { adapters }
    }

    pub(crate) async fn snapshots(&self) -> Vec<Snapshot<'_>> {
        let mut snapshots = Vec::new();
        for adapter in self.adapters.values() {
            snapshots.push(adapter.snapshot().await);
        }
        snapshots
    }

    pub(crate) async fn snapshot(&self, name: &str) -> Option<Snapshot<'_>> {
        Some(self.adapters.get(name)?.snapshot().await)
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
        Some(adapter.call(wire, params, authorize).await)
    }
}

impl Adapter {
    async fn snapshot(&self) -> Snapshot<'_> {
        let mut state = self.state.lock().await;
        self.note_exit(&mut state);
        let (actions, error) = match &*state {
            State::Ready { actions, .. } => (Some(Arc::clone(actions)), None),
            State::Restart { error, .. } | State::Failed(error) => (None, Some(error.clone())),
        };
        Snapshot {
            name: &self.config.name,
            blocked_in_hold: self.config.blocked_in_hold,
            actions,
            error,
        }
    }

    /// 已退出的进程不能算就绪。若调用发出前已知道它退出，可安全重启后再调用一次。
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

    async fn restart_if_needed(&self, state: &mut State) {
        let State::Restart { previous, .. } = state else {
            return;
        };
        let previous = Arc::clone(previous);
        // 重启只尝试一次。若等待重启的调用被取消，也不能让另一调用再尝试同一次重启。
        let name = &self.config.name;
        *state = State::Failed(format!(
            "adapter {name:?} restart was cancelled; restart sbot to retry"
        ));
        match Process::launch(&self.config).await {
            Ok((process, actions)) => {
                if *previous != actions {
                    info!(adapter = %name, "adapter description changed after restart");
                }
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
