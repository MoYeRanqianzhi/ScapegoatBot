//! 工具层：注册表与参数解析。
//!
//! 设计依据：设计 §5.1 / §5.4 / §10。
//!
//! 没有 Bash：文件能力由独立的工具补齐；QQ 操作合并为一个 `API` 工具。
//! 本模块只定义契约与注册表，具体工具在 `fs` / `api` / `monitor` 等子模块。
//!
//! 工具本身不声明权限：门禁与 `hold` 检查在 runtime（`API` 工具、动作门禁与安全闸），
//! 子代理的工具集按名字裁剪（`swarm`）。

/// `hold` 生效期间拒绝 QQ 操作（`napcat.*`）的统一文案。
pub(crate) const HOLD_DISABLED: &str = "Disabled during hold";
/// `hold` 生效期间拒绝写 `/config` 的统一文案。
pub(crate) const CONFIG_HOLD_DISABLED: &str = "Configuration is read-only during hold: \
    resolve the hold first (see `agent.status`).";
/// 动态视图只读的统一提示。
pub(crate) const DYNAMIC_READ_ONLY: &str = "Dynamic views are read-only.";
/// 运行时未挂载动态视图时的统一提示。
pub(crate) const DYNAMIC_UNAVAILABLE: &str = "Dynamic views are not available in this runtime.";

pub use crate::actions;
pub mod agent;
pub mod api;
pub mod fs;
pub mod monitor;
pub mod net;
pub mod skill;
pub mod views;
pub mod web;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use tracing::warn;

use crate::providers::ToolSpec;
use crate::transcript::{ToolCall, ToolResult};
use crate::vfs::path::ParsedTarget;
use crate::vfs::sqlite::VfsStore;
use crate::vfs::{FileContent, VfsPath};

/// 工具执行模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionMode {
    /// 与同批其它工具并行。
    Parallel,
    /// 强制整批串行（有副作用或共享状态）。
    Sequential,
}

/// 工具执行器。
///
/// 运行时的 `ToolRegistry` 实现它；测试用 fake 实现。
#[async_trait::async_trait]
pub trait ToolExecutor: Send + Sync {
    /// 当前可用工具声明，顺序稳定（影响 prompt 缓存）。
    fn specs(&self) -> Vec<ToolSpec>;

    /// 某个工具的执行模式；未知工具按并行处理。
    fn execution_mode(&self, _name: &str) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    /// 执行一次调用。实现方必须保证不 panic；错误通过 [`ToolResult::error`] 返回。
    async fn execute(&self, call: &ToolCall) -> ToolResult;
}

/// 工具执行上下文。
#[derive(Clone)]
pub struct ToolContext {
    pub vfs: Arc<VfsStore>,
    /// 动态视图（`/messages`、`/inbox`、`/sessions`、`/friends` 等）。
    /// 测试可以没有；真实运行时一定有。
    pub views: Option<Arc<views::Views>>,
    /// 安全闸；`None` 只用于单元测试。
    pub gate: Option<Arc<crate::security::gate::Gate>>,
    /// 本回合的运行时证据（owner intent / origin_chat）；门禁只消费它。
    pub evidence: crate::transcript::TurnEvidence,
    /// 调用者：`None` 是主代理，`Some(id)` 是子代理实例（`sa-…`）。子代理不能改配置、
    /// 记忆与其他代理的指令，不能删除数据（[`subagent_write_denied`]），它的 monitor 只投给
    /// 它自己（`Monitor` 工具）。
    pub subagent: Option<String>,
}

impl ToolContext {
    pub fn new(vfs: Arc<VfsStore>, views: Option<Arc<views::Views>>) -> Self {
        Self {
            vfs,
            views,
            gate: None,
            evidence: crate::transcript::TurnEvidence::default(),
            subagent: None,
        }
    }

    /// 以子代理身份调用（测试用；运行时由 [`ToolRegistry::for_subagent`] 设置）。
    #[cfg(test)]
    pub(crate) fn with_subagent(mut self, id: &str) -> Self {
        self.subagent = Some(id.to_owned());
        self
    }

    /// 注入回合证据；`API` 的 owner intent 检查读取它。
    #[cfg(test)]
    pub(crate) fn with_evidence(mut self, evidence: crate::transcript::TurnEvidence) -> Self {
        self.evidence = evidence;
        self
    }
}

/// 子代理不能写的路径：配置、长期记忆与主人档案，以及主代理与其他子代理的指令
/// （`/AGENTS.md`、`/agents/*.md` 能给子代理开 `allow_send`、`/hooks/context.toml` 决定主代理
/// 的上下文注入）。前缀按路径段匹配：`/memory` 覆盖 `/memory/**`。
const SUBAGENT_PROTECTED: &[&str] = &[
    "/config",
    "/config.toml",
    "/MEMORY.md",
    "/memory",
    "/USER.md",
    "/AGENTS.md",
    "/agents",
    "/hooks",
];

/// 子代理写 `path` 时返回拒绝结果；主代理与不受保护的路径返回 `None`。
pub(crate) fn subagent_write_denied(ctx: &ToolContext, path: &VfsPath) -> Option<ToolResult> {
    ctx.subagent.as_ref()?;
    let protected = SUBAGENT_PROTECTED
        .iter()
        .find(|prefix| VfsPath::parse(prefix).is_ok_and(|prefix| path.starts_with(&prefix)))?;
    Some(ToolResult::error(format!(
        "Subagents cannot modify {protected}: configuration, memory and agent instructions \
         belong to the main agent. Report what should change in your result instead."
    )))
}

/// 子代理删除数据（`RM`、`MV` 进 `/trash`）时返回拒绝结果；主代理返回 `None`。
pub(crate) fn subagent_delete_denied(ctx: &ToolContext) -> Option<ToolResult> {
    ctx.subagent.as_ref()?;
    Some(ToolResult::error(
        "Subagents cannot delete data. Report what should be removed in your result instead.",
    ))
}

/// 工具接口。
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn parameters(&self) -> Value;
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }
    async fn execute(&self, ctx: &ToolContext, args: Value) -> ToolResult;
}

/// 工具注册表。
#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<&'static str, Arc<dyn Tool>>,
    /// 执行上下文；`None` 只用于不依赖 VFS 的测试工具。
    vfs: Option<Arc<VfsStore>>,
    views: Option<Arc<views::Views>>,
    /// 安全闸；`hold` 期间据此拒绝 API 的渠道动作（`napcat.*`）、宿主机设了 `blocked_in_hold`
    /// 的适配器动作与 `/config` 写入。
    gate: Option<Arc<crate::security::gate::Gate>>,
    /// 不能做 QQ 操作的 `API` 副本（`native.*`、`api.*` 与 `reach` 为 `internal` 的适配器动作）；
    /// 没有发送权限的子代理用。
    local_api: Option<Arc<dyn Tool>>,
    /// 调用者身份，原样放进每次调用的 [`ToolContext::subagent`]；`None` = 主代理。
    subagent: Option<String>,
    /// 单次工具结果的字节上限；0 = 不限制。
    max_result_bytes: usize,
    /// 全部工具 schema 的近似 token 预算；0 = 不限制。
    max_schema_tokens: usize,
}

impl ToolRegistry {
    /// 以 VFS 作为执行上下文的注册表。
    pub(crate) fn new(vfs: Arc<VfsStore>, views: Option<Arc<views::Views>>) -> Self {
        Self {
            tools: BTreeMap::new(),
            vfs: Some(vfs),
            views,
            gate: None,
            local_api: None,
            subagent: None,
            max_result_bytes: 0,
            max_schema_tokens: 0,
        }
    }

    /// 截断超长工具结果，避免一次 `Read`/`Grep` 把上下文撑爆。
    pub(crate) fn with_max_result_bytes(mut self, bytes: usize) -> Self {
        self.max_result_bytes = bytes;
        self
    }

    /// 限制全部工具 schema 的近似 token；超限时优先压缩描述。
    pub(crate) fn with_max_schema_tokens(mut self, tokens: usize) -> Self {
        self.max_schema_tokens = tokens;
        self
    }

    /// 提供不能做 QQ 操作的 `API` 副本；[`Self::without_qq`] 用它替换完整版本。
    pub(crate) fn with_local_api(mut self, tool: Arc<dyn Tool>) -> Self {
        self.local_api = Some(tool);
        self
    }

    /// 把 `API` 换成不能做 QQ 操作的副本（没有发送权限的子代理）：只剩 `native.*`、`api.*` 与
    /// `reach` 为 `internal` 的适配器动作。
    ///
    /// 这份注册表里没有 `API`（子代理的工具集不含它）时什么都不做；有 `API` 却没有副本可换
    /// 时把 `API` 去掉：宁可少一个工具，也不能把完整的发送能力留给不该有它的子代理。
    pub(crate) fn without_qq(mut self) -> Self {
        if !self.tools.contains_key("API") {
            return self;
        }
        match &self.local_api {
            Some(api) => {
                self.tools.insert("API", Arc::clone(api));
            }
            None => {
                self.tools.remove("API");
            }
        }
        self
    }

    /// 注入安全闸；hold 由 API 的 `napcat.*` 分支与 `/config` 写入执行，`native.*`、Web、MCP 不受影响。
    pub(crate) fn with_gate(mut self, gate: Arc<crate::security::gate::Gate>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// 注册一个工具；同名后注册者覆盖先注册者（用于测试替身）。
    pub(crate) fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name(), tool);
    }

    pub(crate) fn names(&self) -> Vec<&'static str> {
        self.tools.keys().copied().collect()
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    /// 标记这份注册表属于子代理实例 `id`：之后的每次调用都带上这个身份。
    pub(crate) fn for_subagent(mut self, id: String) -> Self {
        self.subagent = Some(id);
        self
    }

    /// 复制注册表，只保留 `allowed` 中的工具；上下文（VFS/视图）沿用。
    ///
    /// 子代理用它实现“工具集是父代理的子集”。
    pub(crate) fn filtered(&self, allowed: &[&'static str]) -> Self {
        let mut tools = BTreeMap::new();
        for name in allowed {
            if let Some(tool) = self.tools.get(name) {
                tools.insert(*name, Arc::clone(tool));
            }
        }
        Self {
            tools,
            vfs: self.vfs.clone(),
            views: self.views.clone(),
            gate: self.gate.clone(),
            local_api: self.local_api.clone(),
            subagent: self.subagent.clone(),
            max_result_bytes: self.max_result_bytes,
            max_schema_tokens: self.max_schema_tokens,
        }
    }

    /// 全部工具声明，顺序稳定（BTreeMap）。
    pub(crate) fn specs(&self) -> Vec<ToolSpec> {
        let specs = self
            .tools
            .values()
            .map(|tool| ToolSpec {
                name: tool.name().to_owned(),
                description: tool.description().to_owned(),
                input_schema: tool.parameters(),
            })
            .collect();
        apply_schema_budget(specs, self.max_schema_tokens)
    }
}

#[async_trait]
impl ToolExecutor for ToolRegistry {
    fn specs(&self) -> Vec<ToolSpec> {
        self.specs()
    }

    fn execution_mode(&self, name: &str) -> ExecutionMode {
        self.get(name)
            .map_or(ExecutionMode::Parallel, |tool| tool.execution_mode())
    }

    async fn execute(&self, call: &ToolCall) -> ToolResult {
        self.execute_with_evidence(call, crate::transcript::TurnEvidence::default())
            .await
    }
}

impl ToolRegistry {
    /// 带回合证据执行一次工具调用。
    ///
    /// `ToolExecutor` 的签名不带上下文；runner 用 [`crate::transcript::TurnEvidence`]
    /// 包装一层，把 owner intent 与 origin_chat 传进来。
    pub(crate) async fn execute_with_evidence(
        &self,
        call: &ToolCall,
        evidence: crate::transcript::TurnEvidence,
    ) -> ToolResult {
        let Some(tool) = self.get(&call.name) else {
            return ToolResult::error(format!(
                "Unknown tool {:?}. Available tools: {}",
                call.name,
                self.names().join(", ")
            ));
        };
        // `ToolExecutor` 的签名不带上下文，注册表在构造时固定 VFS。
        let Some(vfs) = self.vfs.clone() else {
            return ToolResult::error("Tool registry has no VFS context.");
        };
        let mut context = ToolContext::new(vfs, self.views.clone());
        context.gate = self.gate.clone();
        context.evidence = evidence;
        context.subagent = self.subagent.clone();
        let result = tool.execute(&context, call.arguments.clone()).await;
        if let Some((chat, text)) = context_source_for(&call.name, &call.arguments, &result.content)
        {
            context.evidence.record_source(chat, text);
        }
        truncate_result(result, self.max_result_bytes)
    }
}

// ---------------------------------------------------------------------------
// 参数解析
// ---------------------------------------------------------------------------

/// 必填字符串参数。
pub fn arg_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolResult> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolResult::error(format!("Missing required parameter {key:?} (string).")))
}

/// 可选字符串参数。
pub fn arg_opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

/// 可选无符号整数参数。
pub fn arg_opt_u64(args: &Value, key: &str) -> Result<Option<u64>, ToolResult> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| ToolResult::error(format!("Parameter {key:?} must be a number."))),
    }
}

/// 可选布尔参数。
pub fn arg_opt_bool(args: &Value, key: &str) -> Result<bool, ToolResult> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| ToolResult::error(format!("Parameter {key:?} must be a boolean."))),
    }
}

/// 解析目标路径（可带查询串）。
pub fn parse_target(raw: &str) -> Result<ParsedTarget, ToolResult> {
    ParsedTarget::parse(raw).map_err(|error| ToolResult::error(error.to_string()))
}

/// 解析纯路径。
pub fn parse_path(raw: &str) -> Result<VfsPath, ToolResult> {
    VfsPath::parse(raw).map_err(|error| ToolResult::error(error.to_string()))
}

/// 把 VFS 错误转成工具错误。
pub fn vfs_error(error: crate::vfs::VfsError) -> ToolResult {
    ToolResult::error(error.to_string())
}

/// 把读取结果渲染成模型可读文本。
pub fn render_content(path: &VfsPath, content: FileContent) -> String {
    match content {
        FileContent::Text {
            text,
            total_bytes,
            is_partial,
        } => {
            if is_partial {
                format!("{text}\n\n[partial read of {path}; {total_bytes} bytes total]")
            } else {
                text
            }
        }
        FileContent::Metadata(meta) => format!(
            "{} {} ({} bytes{})",
            path,
            meta.kind.as_str(),
            meta.size,
            meta.mime
                .map(|mime| format!(", {mime}"))
                .unwrap_or_default()
        ),
    }
}

/// 近似估算 schema 的 token 数（JSON 字节 / 4）。
fn schema_tokens(specs: &[ToolSpec]) -> usize {
    specs
        .iter()
        .map(|spec| {
            let schema = serde_json::to_string(&spec.input_schema)
                .map(|text| text.len())
                .unwrap_or(0);
            (spec.description.len() + spec.name.len() + schema) / 4
        })
        .sum()
}

/// 超过 `max_schema_tokens` 时先截短描述，再告警；不丢工具、不改参数 schema。
fn apply_schema_budget(mut specs: Vec<ToolSpec>, limit: usize) -> Vec<ToolSpec> {
    if limit == 0 || schema_tokens(&specs) <= limit {
        return specs;
    }
    for spec in &mut specs {
        if spec.description.chars().count() > 160 {
            spec.description = spec.description.chars().take(157).collect::<String>() + "...";
        }
    }
    let estimated = schema_tokens(&specs);
    if estimated > limit {
        warn!(
            estimated,
            limit, "tool schema budget is still exceeded after trimming descriptions"
        );
    }
    specs
}

/// 从工具调用中提取“这段内容来自哪个 chat”，供跨 chat 泄露检查。
fn context_source_for(name: &str, args: &Value, content: &str) -> Option<(String, String)> {
    if name == "Read" {
        let path = args.get("path").and_then(Value::as_str)?;
        let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        return match segments.as_slice() {
            ["messages", "groups", peer, ..] => Some((format!("group:{peer}"), content.to_owned())),
            ["messages", "private", peer, ..] => {
                Some((format!("private:{peer}"), content.to_owned()))
            }
            ["inbox", chat, ..] => Some(((*chat).to_owned(), content.to_owned())),
            _ => None,
        };
    }
    if name == "API" {
        let action = args.get("action").and_then(Value::as_str)?;
        let params = args.get("params").cloned().unwrap_or(Value::Null);
        let chat = match action {
            "napcat.get_group_msg_history" | "napcat.get_group_member_list" => params
                .get("group_id")
                .and_then(Value::as_u64)
                .map(|id| format!("group:{id}")),
            "napcat.get_friend_msg_history" => params
                .get("user_id")
                .and_then(Value::as_u64)
                .map(|id| format!("private:{id}")),
            _ => None,
        };
        return chat.map(|chat| (chat, content.to_owned()));
    }
    None
}

/// 按字节上限截断工具结果；按字符边界切，避免破坏 UTF-8。
fn truncate_result(mut result: ToolResult, limit: usize) -> ToolResult {
    if limit == 0 || result.content.len() <= limit {
        return result;
    }
    let mut cut = limit;
    while cut > 0 && !result.content.is_char_boundary(cut) {
        cut -= 1;
    }
    result.content.truncate(cut);
    result
        .content
        .push_str("\n\n[result truncated: exceeded tools.max_result_bytes]");
    result
}

/// 工具声明里常见的参数骨架：避免每个工具重复写。
pub fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arg_helpers_report_errors() {
        let args = json!({"path": "/a", "limit": 5, "flag": true});
        assert_eq!(arg_str(&args, "path").unwrap(), "/a");
        assert_eq!(arg_opt_u64(&args, "limit").unwrap(), Some(5));
        assert!(arg_opt_u64(&args, "path").is_err());
        assert!(arg_opt_bool(&args, "flag").unwrap());
        assert!(!arg_opt_bool(&args, "missing").unwrap());
        assert!(arg_str(&args, "missing").is_err());
    }

    #[test]
    fn read_and_api_results_record_their_source_chat() {
        assert_eq!(
            context_source_for(
                "Read",
                &json!({"path": "/messages/groups/123/2026-11/04.md"}),
                "text"
            ),
            Some(("group:123".to_owned(), "text".to_owned()))
        );
        assert_eq!(
            context_source_for("Read", &json!({"path": "/inbox/group:5/index.md"}), "text"),
            Some(("group:5".to_owned(), "text".to_owned()))
        );
        assert_eq!(
            context_source_for(
                "API",
                &json!({"action": "napcat.get_group_msg_history", "params": {"group_id": 7}}),
                "text"
            ),
            Some(("group:7".to_owned(), "text".to_owned()))
        );
        assert!(context_source_for("Grep", &json!({"root": "/messages"}), "text").is_none());
    }

    #[test]
    fn schema_budget_trims_long_descriptions() {
        let spec = ToolSpec {
            name: "x".to_owned(),
            description: "d".repeat(400),
            input_schema: json!({"type": "object"}),
        };
        let trimmed = apply_schema_budget(vec![spec], 1);
        assert!(trimmed[0].description.chars().count() <= 160);
        assert!(trimmed[0].description.ends_with("..."));
    }

    #[test]
    fn long_tool_results_are_truncated_on_char_boundaries() {
        let result = ToolResult::ok("你".repeat(10));
        let truncated = truncate_result(result, 10);
        assert!(truncated.content.starts_with("你你你"));
        assert!(truncated.content.contains("result truncated"));
        assert!(std::str::from_utf8(truncated.content.as_bytes()).is_ok());
        // 未超限时原样返回。
        let small = truncate_result(ToolResult::ok("ok"), 10);
        assert_eq!(small.content, "ok");
    }

    /// 只有名字与描述的工具替身：描述用来区分“完整的 API”与“子代理副本”。
    struct Named(&'static str, &'static str);

    #[async_trait]
    impl Tool for Named {
        fn name(&self) -> &'static str {
            self.0
        }
        fn description(&self) -> &'static str {
            self.1
        }
        fn parameters(&self) -> Value {
            object_schema(json!({}), &[])
        }
        async fn execute(&self, _ctx: &ToolContext, _args: Value) -> ToolResult {
            ToolResult::ok(self.1)
        }
    }

    /// `without_qq`：有副本就换成副本；没有副本就去掉 `API`（不能把完整的发送能力留下）；
    /// 工具集里本来没有 `API` 时不凭空加进去。
    #[test]
    fn without_qq_swaps_or_drops_the_api_tool() {
        let full = || -> Arc<dyn Tool> { Arc::new(Named("API", "full")) };
        let local = || -> Arc<dyn Tool> { Arc::new(Named("API", "local")) };
        let read = || -> Arc<dyn Tool> { Arc::new(Named("Read", "read")) };

        let mut registry = ToolRegistry::default();
        registry.register(full());
        registry.register(read());
        let registry = registry.with_local_api(local());

        let swapped = registry.filtered(&["API", "Read"]).without_qq();
        assert_eq!(swapped.names(), vec!["API", "Read"]);
        assert_eq!(swapped.get("API").unwrap().description(), "local");
        // 没有调用 `without_qq` 的（allow_send 的自定义子代理）保留完整版本。
        let kept = registry.filtered(&["API", "Read"]);
        assert_eq!(kept.get("API").unwrap().description(), "full");

        let no_api = registry.filtered(&["Read"]).without_qq();
        assert_eq!(no_api.names(), vec!["Read"]);

        let mut bare = ToolRegistry::default();
        bare.register(full());
        bare.register(read());
        assert_eq!(bare.without_qq().names(), vec!["Read"]);
    }

    #[test]
    fn schemas_are_objects() {
        let schema = object_schema(json!({"path": {"type": "string"}}), &["path"]);
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"][0], "path");
    }
}
