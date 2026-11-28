//! 宿主机配置的动作适配器；与 MCP 一样，命令和环境只来自宿主机配置。

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use super::{ConfigError, non_empty};
use crate::actions::Reach;

/// 一个 `[[adapters]]` 表。进程通过 PATH 或显式路径启动，不把动作参数拼进命令行。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdapterConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    /// 像 MCP 一样追加到子进程环境里；配置视图不公开值。
    pub env: BTreeMap<String, String>,
    pub enabled: bool,
    /// 无渠道的进程默认不受 hold 影响；宿主机可以为整个适配器收紧。
    pub blocked_in_hold: bool,
    pub actions: BTreeMap<String, AdapterActionOverride>,
}

impl Default for AdapterConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            enabled: true,
            blocked_in_hold: false,
            actions: BTreeMap::new(),
        }
    }
}

/// 只在 describe 后比较是否收紧；`None` 保留该项声明或默认值。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdapterActionOverride {
    pub reach: Option<Reach>,
    pub requires_owner_intent: Option<bool>,
    pub destructive: Option<bool>,
}

// `qq` 留给内置的 NapCat 渠道，避免以后与会话的渠道名冲突。
const RESERVED: &[&str] = &["napcat", "qq", "native", "agent", "api", "local", "mcp"];

pub(in crate::config) fn validate_adapters(
    adapters: &[AdapterConfig],
    errors: &mut Vec<ConfigError>,
) {
    let mut seen = HashSet::new();
    for (index, adapter) in adapters.iter().enumerate() {
        let field = format!("adapters[{index}]");
        let name = adapter.name.as_str();
        let error = if !valid_name(name, 32) {
            Some("must match ^[a-z][a-z0-9_]{0,31}$".to_owned())
        } else if RESERVED.contains(&name) {
            Some(format!("{name:?} is a reserved namespace"))
        } else if !seen.insert(name) {
            Some(format!("{name:?} is listed more than once"))
        } else {
            None
        };
        if let Some(error) = error {
            errors.push(ConfigError::new(format!("{field}.name"), error));
        }
        non_empty(errors, format!("{field}.command"), &adapter.command);
        for action in adapter
            .actions
            .keys()
            .filter(|name| !valid_adapter_action_name(name))
        {
            errors.push(ConfigError::new(
                format!("{field}.actions.{action}"),
                "must match ^[a-z][a-z0-9_]{0,63}$",
            ));
        }
    }
}

pub(crate) fn valid_adapter_action_name(name: &str) -> bool {
    valid_name(name, 64)
}

fn valid_name(name: &str, max_len: usize) -> bool {
    let Some((first, rest)) = name.as_bytes().split_first() else {
        return false;
    };
    name.len() <= max_len
        && first.is_ascii_lowercase()
        && rest
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}
