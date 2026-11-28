//! Agent 循环：显式状态机 + 事件流。
//!
//! 设计依据：设计 §3.2 / §3.4。
//!
//! 结构（简化自 pi）：
//! ```text
//! 循环: 并入待处理的消息（提示、steering、follow-up）→ 一步
//! 一步: 预算检查 → 输入闸 → 流式请求 → 输出闸 → 追加助手消息
//!       → 有工具调用则执行并追加结果，下一步之前注入 steering
//!       → 没有工具调用：有 follow-up 消息就继续，否则结束
//! ```
//!
//! 两个不变量：
//! 1. 工具调用与工具结果必须成对进入历史；失败也要写一条错误结果。
//! 2. 部分流不落历史；只有完整解析出的助手消息才追加。

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::providers::{
    ContentBlock, LlmRequest, Provider, ProviderError, ProviderEvent, ProviderMessage, Role,
    ServerToolKind, SystemBlock, ThinkingOptions,
};
use crate::security::Checkpoint;
use crate::security::Gate;

use super::event::AgentEvent;
use super::message::{
    AgentMessage, AssistantBlock, AssistantMessage, StopReason, ToolCall, ToolResult,
    ToolResultMessage, Usage,
};
use super::{ExecutionMode, ToolExecutor};

/// 重试策略。
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub attempts: u32,
    pub base_ms: u64,
    pub max_ms: u64,
    pub mode: crate::config::RetryMode,
}

impl RetryPolicy {
    /// 第 `attempt` 次重试前的等待毫秒数（`attempt` 从 1 开始）。
    ///
    /// - `fixed`：始终 `base_ms`；
    /// - `stepped`：`base_ms * 2^(attempt-1)`，封顶 `max_ms`；
    /// - provider 返回 `Retry-After` 时优先，不再被 `max_ms` 截断。
    pub(crate) fn delay_ms(&self, attempt: u32, retry_after_ms: Option<u64>) -> u64 {
        if let Some(delay) = retry_after_ms {
            return delay;
        }
        match self.mode {
            crate::config::RetryMode::Fixed => self.base_ms.min(self.max_ms),
            crate::config::RetryMode::Stepped => {
                let exponent = attempt.saturating_sub(1).min(6);
                self.base_ms
                    .saturating_mul(1u64 << exponent)
                    .min(self.max_ms)
            }
        }
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: 3,
            base_ms: 400,
            max_ms: 30_000,
            mode: crate::config::RetryMode::Stepped,
        }
    }
}

/// 循环配置。
#[derive(Debug, Clone)]
pub struct LoopConfig {
    /// API model id。
    pub model: String,
    /// 系统提示块。
    pub system: Vec<SystemBlock>,
    pub max_tokens: u32,
    pub thinking: ThinkingOptions,
    pub server_tools: Vec<ServerToolKind>,
    pub max_steps: u32,
    pub retry: RetryPolicy,
    /// 输入闸的 state 截断长度（字符）。
    pub max_state_chars: usize,
    /// 是否裁剪较早的工具结果（降低长回合的成本）。
    pub prune: bool,
    /// 单条旧工具结果保留的字符数。
    pub prune_soft_limit: usize,
    /// 最近多少个“回合起点”不裁剪。
    pub prune_keep_turns: u32,
    /// 单回合 token 上限（按 [`TurnMeter`] 的口径）；0 = 不限制。
    pub max_turn_tokens: u64,
    /// 单回合墙钟上限（秒）；0 = 不限制。
    pub max_wall_secs: u64,
}

impl Default for LoopConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            system: Vec::new(),
            max_tokens: 8_192,
            thinking: ThinkingOptions::default(),
            server_tools: Vec::new(),
            max_steps: 64,
            retry: RetryPolicy::default(),
            max_state_chars: 32_000,
            prune: false,
            prune_soft_limit: 4_000,
            prune_keep_turns: 3,
            max_turn_tokens: 0,
            max_wall_secs: 0,
        }
    }
}

/// 运行结果。
#[derive(Clone, PartialEq)]
pub struct LoopOutcome {
    pub stop_reason: StopReason,
    pub usage: Usage,
    pub turns: u32,
    /// 模型消息的停止原因可能与循环不同（例如无工具的截断仍走正常收尾）。
    pub(crate) final_assistant: Option<FinalAssistant>,
    /// 本回合最后一条 `Error` 事件的消息，或只记告警的预算停止详情。
    pub(crate) last_error: Option<String>,
}

impl std::fmt::Debug for LoopOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 错误正文可能含有待遮蔽的凭据，不随结果的 Debug 打印。
        f.debug_struct("LoopOutcome")
            .field("stop_reason", &self.stop_reason)
            .field("usage", &self.usage)
            .field("turns", &self.turns)
            .field("final_assistant", &self.final_assistant)
            .finish()
    }
}

/// 本回合最后一条已接纳助手消息的纯文本与模型给出的停止原因。
#[derive(Clone, PartialEq)]
pub(crate) struct FinalAssistant {
    pub(crate) text: String,
    pub(crate) stop_reason: StopReason,
}

impl std::fmt::Debug for FinalAssistant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 回合结果可以出现在诊断里，答案正文不属于日志字段。
        f.debug_struct("FinalAssistant")
            .field("stop_reason", &self.stop_reason)
            .finish_non_exhaustive()
    }
}

/// Steering / follow-up 队列。
///
/// 回合输入由聊天队列、控制通道与子代理共用这一接口。
#[derive(Debug, Default)]
pub struct SteeringQueue {
    queue: VecDeque<AgentMessage>,
}

impl SteeringQueue {
    pub(crate) fn push(&mut self, message: AgentMessage) {
        self.queue.push_back(message);
    }

    /// 取出全部待注入消息。
    pub(crate) fn drain(&mut self) -> Vec<AgentMessage> {
        self.queue.drain(..).collect()
    }
}

/// 实时 steering 来源：每个请求边界取出此刻已经到达的全部消息。
///
/// 聊天回合的来源会顺带更新本回合证据（见 `runner::evidence::SteeredInbound`）；
/// 子代理直接用 `AgentMessage` 通道。
pub(crate) trait SteeringSource: Send {
    /// 取出一条已到达的消息；没有就返回 `None`，不等待。
    fn try_next(&mut self) -> Option<AgentMessage>;
}

impl SteeringSource for mpsc::UnboundedReceiver<AgentMessage> {
    fn try_next(&mut self) -> Option<AgentMessage> {
        self.try_recv().ok()
    }
}

/// 单回合的 token 计量：本回合**新增**了多少 token。
///
/// 口径 = 所有请求的输出之和 + 最后一次请求的完整提示比第一次多出的部分。
/// 每次请求都会重发整段历史；如果把每次请求的提示相加，75k 的上下文跑两步就是
/// 150k，任何稍长的会话都会被单回合上限立刻截停。新增量与缓存、协议都无关，
/// 仍然能拦住“工具结果不断撑大上下文”的失控回合。
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct TurnMeter {
    output: u64,
    first_prompt: Option<u64>,
    last_prompt: u64,
}

impl TurnMeter {
    /// 记入一次请求的用量。
    pub(crate) fn observe(&mut self, usage: &Usage) {
        let prompt = usage.prompt_tokens();
        self.first_prompt.get_or_insert(prompt);
        self.last_prompt = prompt;
        self.output = self.output.saturating_add(usage.output_tokens);
    }

    /// 本回合新增的 token。
    pub(crate) fn spent(&self) -> u64 {
        let growth = self
            .last_prompt
            .saturating_sub(self.first_prompt.unwrap_or(self.last_prompt));
        self.output.saturating_add(growth)
    }
}

/// 回退模型：主模型失败后按顺序尝试。
///
/// 每个回退项持有自己的 provider（协议与密钥可能不同）与输出上限。
#[derive(Clone)]
pub struct FallbackProvider {
    /// `provider/id` 形式的模型名，仅用于日志与请求体。
    pub model: String,
    pub provider: Arc<dyn Provider>,
    /// 该模型的最大输出 token；实际请求取当前请求与该值的较小者。
    pub max_tokens: u32,
}

/// Agent 循环。
pub struct AgentLoop {
    provider: Arc<dyn Provider>,
    /// 主模型失败后的回退链；空表示不回退。
    fallbacks: Vec<FallbackProvider>,
    tools: Arc<dyn ToolExecutor>,
    gate: Arc<Gate>,
    config: LoopConfig,
}

impl AgentLoop {
    #[cfg(test)]
    pub(crate) fn new(
        provider: Arc<dyn Provider>,
        tools: Arc<dyn ToolExecutor>,
        gate: Arc<Gate>,
        config: LoopConfig,
    ) -> Self {
        Self::new_with_fallbacks(provider, Vec::new(), tools, gate, config)
    }

    /// 带回退链构造。
    pub(crate) fn new_with_fallbacks(
        provider: Arc<dyn Provider>,
        fallbacks: Vec<FallbackProvider>,
        tools: Arc<dyn ToolExecutor>,
        gate: Arc<Gate>,
        config: LoopConfig,
    ) -> Self {
        Self {
            provider,
            fallbacks,
            tools,
            gate,
            config,
        }
    }

    /// 下一步之前检查回合预算：墙钟时间、本回合 token、步数。超限时保存失败详情并返回
    /// `false`，以 `Error` 结束回合。墙钟与 token 预算已有告警，不另发 `Error` 事件重复记日志。
    async fn within_limits(
        &self,
        progress: &mut Progress,
        events: &mpsc::Sender<AgentEvent>,
    ) -> bool {
        if self.config.max_wall_secs > 0
            && progress.started.elapsed().as_secs() >= self.config.max_wall_secs
        {
            warn!(
                elapsed = progress.started.elapsed().as_secs(),
                limit = self.config.max_wall_secs,
                "turn wall-clock budget exhausted"
            );
            progress.last_error = Some(format!(
                "turn wall-clock budget exhausted ({} of {} s)",
                progress.started.elapsed().as_secs(),
                self.config.max_wall_secs,
            ));
            return false;
        }
        if self.config.max_turn_tokens > 0 && progress.meter.spent() >= self.config.max_turn_tokens
        {
            warn!(
                tokens = progress.meter.spent(),
                limit = self.config.max_turn_tokens,
                "turn token budget exhausted"
            );
            progress.last_error = Some(format!(
                "turn token budget exhausted ({} of {} tokens)",
                progress.meter.spent(),
                self.config.max_turn_tokens,
            ));
            return false;
        }
        if progress.turns > self.config.max_steps {
            progress
                .report_error(
                    events,
                    format!("step limit {} reached", self.config.max_steps),
                )
                .await;
            return false;
        }
        true
    }

    /// 让内容闸检查 `delta`（以当前历史为背景），发出 `Security` 事件，返回是否放行。
    async fn gate_passes(
        &self,
        checkpoint: Checkpoint,
        history: &[AgentMessage],
        delta: &str,
        events: &mpsc::Sender<AgentEvent>,
    ) -> bool {
        let state = render_state(history, self.config.max_state_chars);
        let decision = self.gate.check(checkpoint, &state, delta).await;
        send(
            events,
            AgentEvent::Security {
                checkpoint: match checkpoint {
                    Checkpoint::Input => super::event::SecurityCheckpoint::Input,
                    Checkpoint::Output => super::event::SecurityCheckpoint::Output,
                },
                allowed: decision.allowed,
                reason: decision.reason.clone(),
            },
        )
        .await;
        decision.allowed
    }

    /// 发一次请求（含重试）；设了墙钟预算时只给剩余的时间，超时按网络错误处理。
    async fn request_before_deadline(
        &self,
        request: &LlmRequest,
        started: Instant,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Result<AssistantMessage, ProviderError> {
        if self.config.max_wall_secs == 0 {
            return self.request_with_retry(request, events).await;
        }
        let elapsed = started.elapsed().as_secs();
        let remaining = self.config.max_wall_secs.saturating_sub(elapsed).max(1);
        tokio::time::timeout(
            std::time::Duration::from_secs(remaining),
            self.request_with_retry(request, events),
        )
        .await
        .unwrap_or_else(|_| {
            Err(ProviderError::new(
                crate::providers::ProviderErrorKind::Network,
                "turn wall-clock budget exhausted during a request",
            ))
        })
    }

    /// provider 侧拒绝是安全事件：不重试、不换模型，直接 hold。
    fn on_refusal(&self, assistant: &AssistantMessage) {
        if let Some(refusal) = &assistant.refusal {
            warn!(
                category = %refusal.category,
                explanation = %refusal.explanation,
                "provider refused the request"
            );
        }
        self.gate
            .force_hold("provider returned stop_reason=refusal");
    }

    /// 运行一次 agent。
    ///
    /// `history` 是可变的全量历史；`prompts` 是本次触发追加的消息；
    /// `steering` 在循环中被消费，剩余消息作为 follow-up 开新轮。
    #[cfg(test)]
    pub(crate) async fn run(
        &self,
        history: &mut Vec<AgentMessage>,
        prompts: Vec<AgentMessage>,
        steering: &mut SteeringQueue,
        events: &mpsc::Sender<AgentEvent>,
    ) -> LoopOutcome {
        self.run_with_steering(history, prompts, steering, None, events)
            .await
    }

    /// 运行一次 agent，并接受一个实时 steering 通道（测试用的 `run` 是不带通道的简写）。
    ///
    /// `history` 是可变的全量历史；`prompts` 是本次触发追加的消息；`steering` 在循环中被
    /// 消费，剩余消息作为 follow-up 开新轮。`incoming` 由队列在回合运行期间送进同 chat 的
    /// 新消息；每个请求边界都会被排空，对应设计 §3.4 的 `steer` 语义。
    pub(crate) async fn run_with_steering(
        &self,
        history: &mut Vec<AgentMessage>,
        prompts: Vec<AgentMessage>,
        steering: &mut SteeringQueue,
        mut incoming: Option<&mut dyn SteeringSource>,
        events: &mpsc::Sender<AgentEvent>,
    ) -> LoopOutcome {
        let history_base = history.len();
        let mut progress = Progress::new();
        let mut pending = prompts;

        send(events, AgentEvent::AgentStart).await;

        loop {
            for message in pending.drain(..) {
                progress.absorb(history, events, message).await;
            }
            // 每个请求边界都把队列送来的消息收进 steering；它们在工具之后或回合收尾时并入。
            drain_incoming(steering, &mut incoming);
            match self.step(history, &mut progress, events).await {
                Step::Stop(reason) => {
                    return conclude(events, &history[history_base..], progress, reason).await;
                }
                // 服务端工具暂停：响应已经追加，接着请求，不结束回合。
                Step::Paused => {}
                // 工具之后注入 steering，下一次请求前生效。
                Step::ToolsRan => {
                    drain_incoming(steering, &mut incoming);
                    pending = steering.drain();
                }
                Step::Idle => {
                    // 最后一轮流式期间到达的消息也要进入下一轮，不能随通道关闭丢失。
                    drain_incoming(steering, &mut incoming);
                    pending = steering.drain();
                    if pending.is_empty() {
                        break;
                    }
                }
            }
        }

        // 正常结束：以最后一次没有工具调用的 turn 为准；若从未请求过模型则按 EndTurn。
        conclude(
            events,
            &history[history_base..],
            progress,
            StopReason::EndTurn,
        )
        .await
    }

    /// 循环的一步：向模型要一条通过两道闸的回应（[`Self::ask`]）→ 追加助手消息 → 执行工具。
    ///
    /// 返回这一步之后循环该做什么（见 [`Step`]）。任何副作用（工具执行）都在输出闸之后。
    async fn step(
        &self,
        history: &mut Vec<AgentMessage>,
        progress: &mut Progress,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Step {
        let assistant = match self.ask(history, progress, events).await {
            Ok(assistant) => assistant,
            Err(reason) => return Step::Stop(reason),
        };

        progress.usage.add(assistant.usage);
        progress.meter.observe(&assistant.usage);
        let stop_reason = assistant.stop_reason;
        let calls: Vec<ToolCall> = assistant.tool_calls().into_iter().cloned().collect();

        // 拒绝、出错、带工具调用却被截断：这一步的工具一个都不执行，回合到此结束。
        let interrupted = match stop_reason {
            StopReason::Refusal => {
                self.on_refusal(&assistant);
                Some("the provider refused the turn")
            }
            StopReason::Error => Some("the provider returned an error"),
            StopReason::MaxTokens if !calls.is_empty() => {
                Some("the response hit max_tokens, so its arguments may be truncated")
            }
            _ => None,
        };
        append(history, events, AgentMessage::Assistant(assistant)).await;
        if let Some(reason) = interrupted {
            append_interrupted(history, events, &calls, reason).await;
            return Step::Stop(stop_reason);
        }
        if calls.is_empty() {
            return if stop_reason == StopReason::PauseTurn {
                Step::Paused
            } else {
                Step::Idle
            };
        }

        for result in self.execute_tools(&calls, events).await {
            progress
                .absorb(history, events, AgentMessage::Tool(result))
                .await;
        }
        Step::ToolsRan
    }

    /// 一步的前半：预算检查 → 输入闸 → 请求 → 输出闸。
    ///
    /// 只有通过两道闸的助手消息才返回；`Err` 是回合该以什么原因结束（原因已经作为事件
    /// 发出）。到这里为止没有任何副作用，历史也没有动。
    async fn ask(
        &self,
        history: &[AgentMessage],
        progress: &mut Progress,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Result<AssistantMessage, StopReason> {
        progress.turns += 1;
        if !self.within_limits(progress, events).await {
            return Err(StopReason::Error);
        }
        send(
            events,
            AgentEvent::TurnStart {
                turn: progress.turns,
            },
        )
        .await;

        // 输入闸：检查这一步新进入上下文的 token。
        if !progress.input_delta.is_empty() {
            let delta = std::mem::take(&mut progress.input_delta);
            if !self
                .gate_passes(Checkpoint::Input, history, &delta, events)
                .await
            {
                return Err(StopReason::Aborted);
            }
        }

        let request = if self.config.prune {
            let mut pruned = history.to_vec();
            prune_tool_results(
                &mut pruned,
                self.config.prune_keep_turns as usize,
                self.config.prune_soft_limit,
            );
            self.build_request(&pruned)
        } else {
            self.build_request(history)
        };
        let assistant = match self
            .request_before_deadline(&request, progress.started, events)
            .await
        {
            Ok(message) => message,
            Err(error) => {
                progress.report_error(events, error.to_string()).await;
                return Err(StopReason::Error);
            }
        };

        // 输出闸：在任何副作用之前检查全部输出（文本、思考、工具参数）。
        let output = render_assistant(&assistant);
        if !self
            .gate_passes(Checkpoint::Output, history, &output, events)
            .await
        {
            return Err(StopReason::Aborted);
        }
        Ok(assistant)
    }

    /// 构造请求。
    fn build_request(&self, history: &[AgentMessage]) -> LlmRequest {
        let mut system = self.config.system.clone();
        let mut messages = Vec::new();

        let mut index = 0;
        while index < history.len() {
            let message = &history[index];
            match message {
                AgentMessage::System { text } => system.push(SystemBlock {
                    text: text.clone(),
                    cache: false,
                }),
                AgentMessage::User { text, images } => {
                    let mut content = vec![ContentBlock::Text { text: text.clone() }];
                    content.extend(images.iter().map(image_block));
                    messages.push(ProviderMessage {
                        role: Role::User,
                        content,
                    });
                }
                AgentMessage::Assistant(assistant) => messages.push(ProviderMessage {
                    role: Role::Assistant,
                    content: assistant.content.iter().map(assistant_block).collect(),
                }),
                AgentMessage::Tool(_) => {
                    // 连续的 tool 结果合并为同一个 user 消息；图片只能放在所有
                    // tool_result 之后，否则严格协议会拒绝。
                    let mut content = Vec::new();
                    let mut images = Vec::new();
                    while let Some(AgentMessage::Tool(result)) = history.get(index) {
                        content.push(ContentBlock::ToolResult {
                            tool_use_id: result.tool_call_id.clone(),
                            content: result.content.clone(),
                            is_error: result.is_error,
                        });
                        images.extend(result.images.iter().map(image_block));
                        index += 1;
                    }
                    content.extend(images);
                    messages.push(ProviderMessage {
                        role: Role::User,
                        content,
                    });
                    continue;
                }
            }
            index += 1;
        }

        LlmRequest {
            model: self.config.model.clone(),
            system,
            messages,
            tools: self.tools.specs(),
            max_tokens: self.config.max_tokens,
            thinking: self.config.thinking.clone(),
            server_tools: self.config.server_tools.clone(),
            // 多步循环：下一次请求会复用这段历史前缀。
            cache_history: true,
        }
    }

    /// 请求并按“主模型 → 回退链”的顺序重试。
    ///
    /// 每个候选模型先按 [`RetryPolicy`] 重试；全部用尽后换下一个模型。
    /// `Retry-After` 优先于指数退避，不再被 `max_ms` 截断。
    async fn request_with_retry(
        &self,
        request: &LlmRequest,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Result<AssistantMessage, ProviderError> {
        let mut last_error: Option<ProviderError> = None;
        let candidates = std::iter::once((
            self.config.model.as_str(),
            Arc::clone(&self.provider),
            self.config.max_tokens,
        ))
        .chain(self.fallbacks.iter().map(|fallback| {
            (
                fallback.model.as_str(),
                Arc::clone(&fallback.provider),
                fallback.max_tokens,
            )
        }));

        for (index, (model, provider, max_tokens)) in candidates.enumerate() {
            let mut candidate = request.clone();
            candidate.model = model.to_owned();
            candidate.max_tokens = candidate.max_tokens.min(max_tokens);

            let mut attempt = 0u32;
            loop {
                match self.request_once(&candidate, events, &provider).await {
                    Ok(message) => return Ok(message),
                    Err(error) => {
                        if !error.retryable || attempt >= self.config.retry.attempts {
                            if index == 0 && !self.fallbacks.is_empty() {
                                warn!(
                                    model,
                                    %error,
                                    "primary model failed; trying the fallback chain"
                                );
                            }
                            last_error = Some(error);
                            break;
                        }
                        attempt += 1;
                        let backoff = self.config.retry.delay_ms(attempt, error.retry_after_ms);
                        let jitter = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.subsec_nanos() as u64 % (backoff / 4 + 1))
                            .unwrap_or(0);
                        let backoff = backoff.saturating_add(jitter);
                        debug!(attempt, backoff, %error, "retrying provider request");
                        tokio::time::sleep(Duration::from_millis(backoff)).await;
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            ProviderError::new(
                crate::providers::ProviderErrorKind::Config,
                "no provider is configured",
            )
        }))
    }

    /// 单次流式请求（一次尝试）。
    ///
    /// 开头发 `MessageStart`：流到一半出错时已经发出去的增量属于这次失败的尝试，下一次尝试
    /// 的 `MessageStart` 告诉消费者把它们丢掉。出错只返回 `Err`，不发 `Error` 事件——这次
    /// 尝试之后可能重试成功，最终失败时由调用方发一次。
    async fn request_once(
        &self,
        request: &LlmRequest,
        events: &mpsc::Sender<AgentEvent>,
        provider: &Arc<dyn Provider>,
    ) -> Result<AssistantMessage, ProviderError> {
        send(events, AgentEvent::MessageStart).await;
        let mut receiver = provider.stream(request.clone()).await?;

        let mut stream = StreamAccumulator::default();
        while let Some(event) = receiver.recv().await {
            if let Some((kind, delta)) = stream.apply(event)? {
                send(events, AgentEvent::MessageUpdate { kind, delta }).await;
            }
        }
        let message = stream.finish()?;
        send(
            events,
            AgentEvent::MessageEnd {
                message: message.clone(),
            },
        )
        .await;
        Ok(message)
    }

    /// 执行一批工具调用。
    async fn execute_tools(
        &self,
        calls: &[ToolCall],
        events: &mpsc::Sender<AgentEvent>,
    ) -> Vec<ToolResultMessage> {
        let sequential = calls
            .iter()
            .any(|call| self.tools.execution_mode(&call.name) == ExecutionMode::Sequential);

        if sequential {
            let mut results = Vec::with_capacity(calls.len());
            for call in calls {
                results.push(self.execute_one(call, events).await);
            }
            return results;
        }

        // 并行：join_all 保持输入顺序，结果与调用仍然一一对应。
        let futures = calls.iter().map(|call| self.execute_one(call, events));
        futures_util::future::join_all(futures).await
    }

    /// 执行单个工具。
    async fn execute_one(
        &self,
        call: &ToolCall,
        events: &mpsc::Sender<AgentEvent>,
    ) -> ToolResultMessage {
        send(
            events,
            AgentEvent::ToolExecutionStart {
                id: call.id.clone(),
                name: call.name.clone(),
            },
        )
        .await;

        let result = if call.arguments.is_null() {
            // 参数 JSON 解析失败：不执行，返回可读错误，保证调用与结果成对。
            ToolResult::error("Tool arguments were not valid JSON; the call was not executed.")
        } else {
            self.tools.execute(call).await
        };

        send(
            events,
            AgentEvent::ToolExecutionEnd {
                id: call.id.clone(),
                name: call.name.clone(),
                is_error: result.is_error,
            },
        )
        .await;

        ToolResultMessage {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            content: result.content,
            is_error: result.is_error,
            images: result.images,
        }
    }
}

/// 把实时通道里的消息搬进 steering 队列。
fn drain_incoming(steering: &mut SteeringQueue, incoming: &mut Option<&mut dyn SteeringSource>) {
    if let Some(source) = incoming {
        while let Some(message) = source.try_next() {
            steering.push(message);
        }
    }
}

/// 一步之后循环该做什么。
enum Step {
    /// 回合到此结束，以这个原因。
    Stop(StopReason),
    /// 服务端工具暂停：没有要本地执行的调用，继续请求。
    Paused,
    /// 执行了工具，结果已经并入上下文。
    ToolsRan,
    /// 模型这一步没有调用工具：没有后续消息的话回合正常结束。
    Idle,
}

/// 一次运行的累计状态。
struct Progress {
    usage: Usage,
    meter: TurnMeter,
    turns: u32,
    /// 回合预算检查与请求超时使用同一个单调时钟。
    started: Instant,
    /// 自上次输入闸以来新进入上下文的文本；输入闸只检查这段增量。
    input_delta: String,
    last_error: Option<String>,
}

impl Progress {
    fn new() -> Self {
        Self {
            usage: Usage::default(),
            meter: TurnMeter::default(),
            turns: 0,
            started: Instant::now(),
            input_delta: String::new(),
            last_error: None,
        }
    }

    /// 把一条新进入上下文的消息（提示、steering、工具结果）并入历史，并记进输入闸的增量。
    async fn absorb(
        &mut self,
        history: &mut Vec<AgentMessage>,
        events: &mpsc::Sender<AgentEvent>,
        message: AgentMessage,
    ) {
        self.input_delta.push_str(&render_message(&message));
        append(history, events, message).await;
    }

    /// 同一条消息同时进入事件流与当前回合结果，不必从日志或历史重建失败原因。
    async fn report_error(&mut self, events: &mpsc::Sender<AgentEvent>, message: String) {
        self.last_error = Some(message.clone());
        send(events, AgentEvent::Error { message }).await;
    }
}

/// 图片附件 → 请求里的图片块。
fn image_block(image: &super::message::ImageAttachment) -> ContentBlock {
    ContentBlock::Image {
        mime_type: image.mime.clone(),
        data_base64: image.data_base64.clone(),
    }
}

/// 历史里助手消息的一个块 → 请求里的内容块。
fn assistant_block(block: &AssistantBlock) -> ContentBlock {
    match block {
        AssistantBlock::Text { text } => ContentBlock::Text { text: text.clone() },
        AssistantBlock::Thinking { text, signature } => ContentBlock::Thinking {
            text: text.clone(),
            signature: signature.clone(),
        },
        AssistantBlock::ToolCall(call) => ContentBlock::ToolUse {
            id: call.id.clone(),
            name: call.name.clone(),
            input: call.arguments.clone(),
        },
        AssistantBlock::ServerToolUse { id, name, input } => ContentBlock::ServerToolUse {
            id: id.clone(),
            name: name.clone(),
            input: input.clone(),
        },
        AssistantBlock::ServerToolResult {
            tool_use_id,
            content,
        } => ContentBlock::ServerToolResult {
            tool_use_id: tool_use_id.clone(),
            content: content.clone(),
        },
    }
}

/// 一次流式响应的累计：把 provider 事件攒成一条完整的助手消息。
///
/// 部分流不落历史：只有 [`StreamAccumulator::finish`] 成功才得到消息。
#[derive(Default)]
struct StreamAccumulator {
    /// 文本、思考与服务端工具块，按到达顺序。
    blocks: Vec<BlockAccumulator>,
    /// 本地工具调用，按 provider 给的 index。
    calls: BTreeMap<u32, CallAccumulator>,
    usage: Usage,
    stop: Option<(StopReason, Option<super::message::RefusalDetails>)>,
}

impl StreamAccumulator {
    /// 记入一个事件。文本与思考增量返回 `Some`，调用方把它转发给事件流；流里的错误返回
    /// `Err`，这次尝试到此为止。
    fn apply(
        &mut self,
        event: ProviderEvent,
    ) -> Result<Option<(super::event::DeltaKind, String)>, ProviderError> {
        match event {
            ProviderEvent::TextDelta(delta) => {
                push_text(&mut self.blocks, &delta);
                return Ok(Some((super::event::DeltaKind::Text, delta)));
            }
            ProviderEvent::ThinkingDelta(delta) => {
                push_thinking(&mut self.blocks, &delta);
                return Ok(Some((super::event::DeltaKind::Thinking, delta)));
            }
            ProviderEvent::ThinkingSignature(signature) => {
                if let Some(BlockAccumulator::Thinking {
                    signature: slot, ..
                }) = self.blocks.last_mut()
                {
                    slot.push_str(&signature);
                }
            }
            // Start 与 ArgumentsDelta 的先后顺序在不同兼容端点间不一致；
            // 用占位条目合并，避免参数先到时整段丢弃。
            ProviderEvent::ToolCallStart { index, id, name } => {
                let call = self.calls.entry(index).or_default();
                call.id = id;
                call.name = name;
            }
            ProviderEvent::ToolCallArgumentsDelta { index, delta } => {
                self.calls
                    .entry(index)
                    .or_default()
                    .arguments
                    .push_str(&delta);
            }
            ProviderEvent::ServerToolUse { id, name, input } => {
                self.blocks
                    .push(BlockAccumulator::ServerToolUse { id, name, input });
            }
            ProviderEvent::ServerToolResult {
                tool_use_id,
                content,
            } => self.blocks.push(BlockAccumulator::ServerToolResult {
                tool_use_id,
                content,
            }),
            ProviderEvent::Usage(update) => self.usage = update,
            ProviderEvent::Stop { reason, refusal } => self.stop = Some((reason, refusal)),
            ProviderEvent::Error(error) => return Err(error),
        }
        Ok(None)
    }

    /// 流结束：组装助手消息。没有收到 stop 事件的流是不完整的，按网络错误处理。
    fn finish(mut self) -> Result<AssistantMessage, ProviderError> {
        let (stop_reason, refusal) = self.stop.ok_or_else(|| {
            ProviderError::new(
                crate::providers::ProviderErrorKind::Network,
                "stream ended without a stop event",
            )
        })?;
        // 工具调用按 index 顺序落到块列表末尾；文本/思考块保持到达顺序。
        for (_, call) in self.calls {
            if let Some(call) = call.finish() {
                self.blocks.push(BlockAccumulator::ToolCall(call));
            }
        }
        Ok(AssistantMessage {
            content: self
                .blocks
                .into_iter()
                .filter_map(BlockAccumulator::finish)
                .collect(),
            stop_reason,
            usage: self.usage,
            refusal,
        })
    }
}

/// 流式块累计。
enum BlockAccumulator {
    Text(String),
    Thinking {
        text: String,
        signature: String,
    },
    ToolCall(ToolCall),
    ServerToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ServerToolResult {
        tool_use_id: String,
        content: Value,
    },
}

impl BlockAccumulator {
    fn finish(self) -> Option<AssistantBlock> {
        match self {
            Self::Text(text) if text.is_empty() => None,
            Self::Text(text) => Some(AssistantBlock::Text { text }),
            Self::Thinking { text, signature } => Some(AssistantBlock::Thinking {
                text,
                signature: if signature.is_empty() {
                    None
                } else {
                    Some(signature)
                },
            }),
            Self::ToolCall(call) => Some(AssistantBlock::ToolCall(call)),
            Self::ServerToolUse { id, name, input } => {
                Some(AssistantBlock::ServerToolUse { id, name, input })
            }
            Self::ServerToolResult {
                tool_use_id,
                content,
            } => Some(AssistantBlock::ServerToolResult {
                tool_use_id,
                content,
            }),
        }
    }
}

#[derive(Default)]
struct CallAccumulator {
    id: String,
    name: String,
    arguments: String,
}

impl CallAccumulator {
    /// 攒完的工具调用；没法用的返回 `None`。
    fn finish(self) -> Option<ToolCall> {
        if self.id.is_empty() || self.name.is_empty() {
            // 没有 id 或名字的调用无法配对，也无法执行；丢掉比把
            // 半截 tool_use 写进历史更安全。
            warn!(id = %self.id, name = %self.name, "dropping an incomplete tool call");
            return None;
        }
        let arguments = if self.arguments.trim().is_empty() {
            Value::Object(Default::default())
        } else {
            match serde_json::from_str(&self.arguments) {
                Ok(value) => value,
                Err(error) => {
                    // 参数被截断/不是合法 JSON：用 Null 标记，execute_one 会
                    // 返回错误而不是拿空对象误执行一个有副作用的工具。
                    warn!(
                        tool = %self.name,
                        %error,
                        "tool arguments are not valid JSON; refusing to execute"
                    );
                    Value::Null
                }
            }
        };
        Some(ToolCall {
            id: self.id,
            name: self.name,
            arguments,
        })
    }
}

fn push_text(blocks: &mut Vec<BlockAccumulator>, delta: &str) {
    match blocks.last_mut() {
        Some(BlockAccumulator::Text(text)) => text.push_str(delta),
        _ => blocks.push(BlockAccumulator::Text(delta.to_owned())),
    }
}

fn push_thinking(blocks: &mut Vec<BlockAccumulator>, delta: &str) {
    match blocks.last_mut() {
        Some(BlockAccumulator::Thinking { text, .. }) => text.push_str(delta),
        _ => blocks.push(BlockAccumulator::Thinking {
            text: delta.to_owned(),
            signature: String::new(),
        }),
    }
}

/// 渲染一条消息为安全闸可读文本。
pub(crate) fn render_message(message: &AgentMessage) -> String {
    match message {
        AgentMessage::System { text } => format!("system: {text}\n"),
        AgentMessage::User { text, .. } => format!("user: {text}\n"),
        AgentMessage::Assistant(assistant) => render_assistant(assistant),
        AgentMessage::Tool(tool) => format!(
            "tool {} ({}): {}\n",
            tool.tool_name,
            if tool.is_error { "error" } else { "ok" },
            tool.content
        ),
    }
}

fn render_assistant(assistant: &AssistantMessage) -> String {
    let mut out = String::new();
    for block in &assistant.content {
        match block {
            AssistantBlock::Text { text } => {
                out.push_str(text);
                out.push('\n');
            }
            AssistantBlock::Thinking { text, .. } => {
                // 思考也过输出闸：设计 §3.2 明确“全部输出”。
                out.push_str(text);
                out.push('\n');
            }
            AssistantBlock::ToolCall(call) => {
                out.push_str(&format!(
                    "tool_call {} {}\n",
                    call.name,
                    serde_json::to_string(&call.arguments).unwrap_or_default()
                ));
            }
            AssistantBlock::ServerToolUse { name, input, .. } => {
                out.push_str(&format!("server_tool {} {input}\n", name));
            }
            AssistantBlock::ServerToolResult { content, .. } => {
                out.push_str(&format!("server_result {content}\n"));
            }
        }
    }
    out
}

/// 裁剪较早的工具结果：保留最近 `keep_turns` 个回合起点之后的原文，
/// 更早的 `Tool` 消息只留前 `soft_limit` 个字符。
///
/// 只缩短内容、不删除消息：tool_use/tool_result 仍成对，provider 不会 400。
pub(crate) fn prune_tool_results(
    history: &mut [AgentMessage],
    keep_turns: usize,
    soft_limit: usize,
) {
    if soft_limit == 0 {
        return;
    }
    // 保留最后 `keep_turns` 个回合；第 N 个（从后往前）User 消息之前的内容
    // 属于更早的回合，可以裁剪。回合数不足时什么都不裁。
    let keep_turns = keep_turns.max(1);
    let mut seen = 0usize;
    let mut boundary = 0usize;
    for (index, message) in history.iter().enumerate().rev() {
        if matches!(message, AgentMessage::User { .. }) {
            seen += 1;
            if seen == keep_turns {
                boundary = index;
                break;
            }
        }
    }
    if boundary == 0 {
        return;
    }
    for message in history.iter_mut().take(boundary) {
        if let AgentMessage::User { images, .. } = message
            && !images.is_empty()
        {
            images.clear();
            continue;
        }
        if let AgentMessage::Tool(result) = message {
            if !result.images.is_empty() {
                result.images.clear();
                result.content.push_str("\n[image detached]");
            }
            if result.content.chars().count() > soft_limit {
                let mut trimmed: String = result.content.chars().take(soft_limit).collect();
                trimmed.push_str("\n[tool result trimmed]");
                result.content = trimmed;
            }
        }
    }
}

/// 渲染上下文作为闸的 `state`，只保留尾部。
fn render_state(history: &[AgentMessage], max_chars: usize) -> String {
    let mut out = String::new();
    for message in history.iter().rev() {
        let rendered = render_message(message);
        if out.len() + rendered.len() > max_chars {
            break;
        }
        out.insert_str(0, &rendered);
    }
    out
}

async fn send(events: &mpsc::Sender<AgentEvent>, event: AgentEvent) {
    let _ = events.send(event).await;
}

/// 把一条消息并入上下文，并发 [`AgentEvent::Appended`]。
///
/// 循环里所有进入 `history` 的消息都走这里：runner 据此把本回合的块实时写进
/// turn buffer，进程在回合中途退出也能恢复已经发生的部分（包括已执行的工具调用）。
async fn append(
    history: &mut Vec<AgentMessage>,
    events: &mpsc::Sender<AgentEvent>,
    message: AgentMessage,
) {
    send(
        events,
        AgentEvent::Appended {
            message: message.clone(),
        },
    )
    .await;
    history.push(message);
}

/// 把没有执行的工具调用补成错误结果，保持 `tool_use` / `tool_result` 成对。
///
/// Error / Refusal 可能发生在流已经产出 tool_use 之后；直接结束回合会把
/// 半对消息提交进 transcript，下一次请求就会被 provider 拒绝。
async fn append_interrupted(
    history: &mut Vec<AgentMessage>,
    events: &mpsc::Sender<AgentEvent>,
    calls: &[ToolCall],
    reason: &str,
) {
    for call in calls {
        let result = AgentMessage::Tool(ToolResultMessage {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            content: format!("Tool call was not executed: {reason}."),
            is_error: true,
            images: Vec::new(),
        });
        append(history, events, result).await;
    }
}

/// 结束回合：发 `AgentEnd` 并返回 outcome，避免每个提前返回点重复收尾。
async fn conclude(
    events: &mpsc::Sender<AgentEvent>,
    appended: &[AgentMessage],
    progress: Progress,
    stop_reason: StopReason,
) -> LoopOutcome {
    // 只看本回合写进历史的消息：无新答复或最后一条没有文本时，不能回显之前的答复。
    let final_assistant = appended.iter().rev().find_map(|message| match message {
        AgentMessage::Assistant(assistant) => Some(FinalAssistant {
            text: assistant.text(),
            stop_reason: assistant.stop_reason,
        }),
        _ => None,
    });
    let outcome = LoopOutcome {
        stop_reason,
        usage: progress.usage,
        turns: progress.turns,
        final_assistant,
        last_error: progress.last_error,
    };
    finish(events, &outcome).await;
    outcome
}

async fn finish(events: &mpsc::Sender<AgentEvent>, outcome: &LoopOutcome) {
    send(
        events,
        AgentEvent::AgentEnd {
            reason: outcome.stop_reason,
            usage: outcome.usage,
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_turn_meter_counts_new_tokens_not_resent_history() {
        let mut meter = super::TurnMeter::default();
        let step = |prompt: u64, output: u64| crate::llm::types::Usage {
            input_tokens: prompt / 2,
            cache_read_tokens: prompt - prompt / 2,
            output_tokens: output,
            ..Default::default()
        };
        // 75k 的上下文跑三步：每步的提示都重发历史，只多了上一步的输出与工具结果。
        meter.observe(&step(75_000, 500));
        meter.observe(&step(77_000, 400));
        meter.observe(&step(79_500, 300));
        // 新增 = 输出 1200 + 提示增长 4500；而不是三次提示之和（23 万多）。
        assert_eq!(meter.spent(), 5_700);
        assert_eq!(super::TurnMeter::default().spent(), 0);
    }

    use std::sync::Mutex;

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::config::models::Protocol;
    use crate::config::{GuardBackend, GuardConfig, GuardMode};
    use crate::providers::{EventReceiver, ToolSpec};

    /// 按脚本返回事件的 fake provider。
    struct FakeProvider {
        script: Mutex<VecDeque<Vec<ProviderEvent>>>,
        requests: Mutex<Vec<LlmRequest>>,
    }

    impl FakeProvider {
        fn new(script: Vec<Vec<ProviderEvent>>) -> Self {
            Self {
                script: Mutex::new(script.into()),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl Provider for FakeProvider {
        fn protocol(&self) -> Protocol {
            Protocol::Chat
        }

        fn model_id(&self) -> &str {
            "fake-model"
        }

        async fn stream(&self, request: LlmRequest) -> Result<EventReceiver, ProviderError> {
            self.requests.lock().unwrap().push(request);
            let events = self.script.lock().unwrap().pop_front().unwrap_or_else(|| {
                vec![ProviderEvent::Stop {
                    reason: StopReason::EndTurn,
                    refusal: None,
                }]
            });
            let (tx, rx) = mpsc::channel(64);
            tokio::spawn(async move {
                for event in events {
                    let _ = tx.send(event).await;
                }
            });
            Ok(rx)
        }
    }

    struct FakeTools {
        executed: Mutex<Vec<String>>,
        sequential: bool,
    }

    impl FakeTools {
        fn new(sequential: bool) -> Self {
            Self {
                executed: Mutex::new(Vec::new()),
                sequential,
            }
        }
    }

    #[async_trait]
    impl ToolExecutor for FakeTools {
        fn specs(&self) -> Vec<ToolSpec> {
            vec![ToolSpec {
                name: "echo".to_owned(),
                description: "echo".to_owned(),
                input_schema: json!({"type":"object"}),
            }]
        }

        fn execution_mode(&self, _name: &str) -> ExecutionMode {
            if self.sequential {
                ExecutionMode::Sequential
            } else {
                ExecutionMode::Parallel
            }
        }

        async fn execute(&self, call: &ToolCall) -> ToolResult {
            self.executed.lock().unwrap().push(call.name.clone());
            ToolResult::ok(format!(
                "echo:{}",
                call.arguments["text"].as_str().unwrap_or_default()
            ))
        }
    }

    fn gate(dir: &std::path::Path, mode: GuardMode) -> Arc<Gate> {
        Arc::new(Gate::from_config(
            &GuardConfig {
                enabled: true,
                mode,
                backend: GuardBackend::Off,
                threshold: 0.9,
                ..GuardConfig::default()
            },
            None,
            None,
            crate::security::gate::hold_path(dir),
        ))
    }

    fn config() -> LoopConfig {
        LoopConfig {
            model: "fake-model".to_owned(),
            max_steps: 8,
            ..LoopConfig::default()
        }
    }

    fn text_response(text: &str) -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::TextDelta(text.to_owned()),
            ProviderEvent::Usage(Usage {
                input_tokens: 10,
                output_tokens: 2,
                ..Usage::default()
            }),
            ProviderEvent::Stop {
                reason: StopReason::EndTurn,
                refusal: None,
            },
        ]
    }

    fn tool_response() -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::TextDelta("calling".to_owned()),
            ProviderEvent::ToolCallStart {
                index: 0,
                id: "t1".to_owned(),
                name: "echo".to_owned(),
            },
            ProviderEvent::ToolCallArgumentsDelta {
                index: 0,
                delta: r#"{"text":"hi"}"#.to_owned(),
            },
            ProviderEvent::Stop {
                reason: StopReason::ToolUse,
                refusal: None,
            },
        ]
    }

    #[tokio::test]
    async fn simple_text_turn() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(FakeProvider::new(vec![text_response("hello")]));
        let tools = Arc::new(FakeTools::new(false));
        let agent = AgentLoop::new(
            provider.clone(),
            tools,
            gate(dir.path(), GuardMode::Shadow),
            config(),
        );
        let (tx, mut rx) = mpsc::channel(128);
        let mut history = vec![AgentMessage::user("hi")];
        let mut steering = SteeringQueue::default();
        let outcome = agent
            .run(&mut history, Vec::new(), &mut steering, &tx)
            .await;
        drop(tx);

        assert_eq!(outcome.stop_reason, StopReason::EndTurn);
        assert_eq!(outcome.usage.input_tokens, 10);
        assert_eq!(history.len(), 2);
        assert!(matches!(history[1], AgentMessage::Assistant(_)));

        let mut saw_end = false;
        while let Some(event) = rx.recv().await {
            if matches!(event, AgentEvent::AgentEnd { .. }) {
                saw_end = true;
            }
        }
        assert!(saw_end);
        // 请求里包含系统提示与工具声明。
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn tool_call_then_final_text() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(FakeProvider::new(vec![
            tool_response(),
            text_response("done"),
        ]));
        let tools = Arc::new(FakeTools::new(false));
        let agent = AgentLoop::new(
            provider.clone(),
            tools.clone(),
            gate(dir.path(), GuardMode::Shadow),
            config(),
        );
        let (tx, _rx) = mpsc::channel(128);
        let mut history = vec![AgentMessage::user("go")];
        let mut steering = SteeringQueue::default();
        let outcome = agent
            .run(&mut history, Vec::new(), &mut steering, &tx)
            .await;

        assert_eq!(outcome.stop_reason, StopReason::EndTurn);
        assert_eq!(tools.executed.lock().unwrap().as_slice(), ["echo"]);
        // user → assistant(tool) → tool result → assistant(text)
        assert_eq!(history.len(), 4);
        match &history[2] {
            AgentMessage::Tool(result) => {
                assert_eq!(result.content, "echo:hi");
                assert!(!result.is_error);
            }
            other => panic!("unexpected {other:?}"),
        }
        // 第二次请求包含工具结果。
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let has_result = requests[1].messages.iter().any(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
        });
        assert!(has_result);
    }

    #[tokio::test]
    async fn max_tokens_with_tools_never_executes() {
        let dir = tempfile::tempdir().unwrap();
        let script = vec![vec![
            ProviderEvent::ToolCallStart {
                index: 0,
                id: "t1".to_owned(),
                name: "echo".to_owned(),
            },
            ProviderEvent::ToolCallArgumentsDelta {
                index: 0,
                delta: "{\"text\":\"hi\"}".to_owned(),
            },
            ProviderEvent::Stop {
                reason: StopReason::MaxTokens,
                refusal: None,
            },
        ]];
        let provider = Arc::new(FakeProvider::new(script));
        let tools = Arc::new(FakeTools::new(false));
        let agent = AgentLoop::new(
            provider,
            tools.clone(),
            gate(dir.path(), GuardMode::Shadow),
            config(),
        );
        let (tx, _rx) = mpsc::channel(128);
        let mut history = vec![AgentMessage::user("go")];
        let outcome = agent
            .run(&mut history, Vec::new(), &mut SteeringQueue::default(), &tx)
            .await;

        assert_eq!(outcome.stop_reason, StopReason::MaxTokens);
        assert!(tools.executed.lock().unwrap().is_empty());
        match &history[2] {
            AgentMessage::Tool(result) => {
                assert!(result.is_error);
                assert!(result.content.contains("max_tokens"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn refusal_enters_hold_and_stops() {
        let dir = tempfile::tempdir().unwrap();
        let script = vec![vec![
            ProviderEvent::TextDelta("nope".to_owned()),
            ProviderEvent::Stop {
                reason: StopReason::Refusal,
                refusal: Some(crate::agent::message::RefusalDetails {
                    category: "cyber".to_owned(),
                    explanation: "policy".to_owned(),
                }),
            },
        ]];
        let provider = Arc::new(FakeProvider::new(script));
        let tools = Arc::new(FakeTools::new(false));
        let gate = gate(dir.path(), GuardMode::Enforce);
        let agent = AgentLoop::new(provider, tools, gate.clone(), config());
        let (tx, _rx) = mpsc::channel(128);
        let mut history = vec![AgentMessage::user("go")];
        let outcome = agent
            .run(&mut history, Vec::new(), &mut SteeringQueue::default(), &tx)
            .await;

        assert_eq!(outcome.stop_reason, StopReason::Refusal);
        assert!(gate.hold_active());
    }

    #[tokio::test]
    async fn output_gate_blocks_before_tool_execution() {
        let dir = tempfile::tempdir().unwrap();
        let script = vec![vec![
            ProviderEvent::TextDelta("sk-abcdefghijklmnopqrstuvwx".to_owned()),
            ProviderEvent::Stop {
                reason: StopReason::EndTurn,
                refusal: None,
            },
        ]];
        let provider = Arc::new(FakeProvider::new(script));
        let tools = Arc::new(FakeTools::new(false));
        let gate = gate(dir.path(), GuardMode::Enforce);
        let agent = AgentLoop::new(provider, tools.clone(), gate.clone(), config());
        let (tx, _rx) = mpsc::channel(128);
        let mut history = vec![AgentMessage::user("go")];
        let outcome = agent
            .run(&mut history, Vec::new(), &mut SteeringQueue::default(), &tx)
            .await;

        assert_eq!(outcome.stop_reason, StopReason::Aborted);
        assert!(gate.hold_active());
        assert!(tools.executed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn steering_is_injected_before_next_request() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(FakeProvider::new(vec![
            tool_response(),
            text_response("done"),
        ]));
        let tools = Arc::new(FakeTools::new(true));
        let agent = AgentLoop::new(
            provider.clone(),
            tools,
            gate(dir.path(), GuardMode::Shadow),
            config(),
        );
        let (tx, _rx) = mpsc::channel(128);
        let mut history = vec![AgentMessage::user("go")];
        let mut steering = SteeringQueue::default();
        steering.push(AgentMessage::user("also this"));

        let outcome = agent
            .run(&mut history, Vec::new(), &mut steering, &tx)
            .await;
        assert_eq!(outcome.stop_reason, StopReason::EndTurn);

        let requests = provider.requests.lock().unwrap();
        let second_has_steer = requests[1].messages.iter().any(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Text { text } if text == "also this"))
        });
        assert!(second_has_steer);
    }

    #[tokio::test]
    async fn retryable_error_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(FakeProvider::new(vec![
            vec![ProviderEvent::Error(ProviderError {
                kind: crate::providers::ProviderErrorKind::Server,
                message: "temporary".to_owned(),
                status: Some(500),
                retryable: true,
                retry_after_ms: None,
            })],
            text_response("recovered"),
        ]));
        let tools = Arc::new(FakeTools::new(false));
        let mut config = config();
        config.retry.base_ms = 1;
        let agent = AgentLoop::new(
            provider.clone(),
            tools,
            gate(dir.path(), GuardMode::Shadow),
            config,
        );
        let (tx, _rx) = mpsc::channel(128);
        let mut history = vec![AgentMessage::user("go")];
        let outcome = agent
            .run(&mut history, Vec::new(), &mut SteeringQueue::default(), &tx)
            .await;

        assert_eq!(outcome.stop_reason, StopReason::EndTurn);
        assert_eq!(provider.requests.lock().unwrap().len(), 2);
    }

    /// 一个出错的流：先吐出 `partial`，再报一个错。
    fn failing_stream(partial: &str, retryable: bool) -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::TextDelta(partial.to_owned()),
            ProviderEvent::Error(ProviderError {
                kind: crate::providers::ProviderErrorKind::Server,
                message: "stream broke".to_owned(),
                status: Some(500),
                retryable,
                retry_after_ms: None,
            }),
        ]
    }

    /// 跑一次脚本并收集全部事件。
    async fn events_of(script: Vec<Vec<ProviderEvent>>) -> (LoopOutcome, Vec<AgentEvent>) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config();
        config.retry.base_ms = 1;
        config.retry.attempts = 1;
        let agent = AgentLoop::new(
            Arc::new(FakeProvider::new(script)),
            Arc::new(FakeTools::new(false)),
            gate(dir.path(), GuardMode::Shadow),
            config,
        );
        let (tx, mut rx) = mpsc::channel(128);
        let mut history = vec![AgentMessage::user("go")];
        let outcome = agent
            .run(&mut history, Vec::new(), &mut SteeringQueue::default(), &tx)
            .await;
        drop(tx);
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        (outcome, events)
    }

    /// 最近一次 `MessageStart` 之后的文本增量拼起来。
    fn text_since_last_start(events: &[AgentEvent]) -> String {
        let start = events
            .iter()
            .rposition(|event| matches!(event, AgentEvent::MessageStart))
            .expect("a MessageStart");
        events[start..]
            .iter()
            .filter_map(|event| match event {
                AgentEvent::MessageUpdate {
                    kind: crate::agent::event::DeltaKind::Text,
                    delta,
                } => Some(delta.as_str()),
                _ => None,
            })
            .collect()
    }

    /// 流到一半出错、重试成功：每次尝试各有一个 `MessageStart`，按它分段的增量与最终消息
    /// 一致（失败那次吐出的半截不混进来）；回合成功了，所以没有 `Error` 事件。
    #[tokio::test]
    async fn a_retried_stream_starts_over_and_reports_no_error() {
        let (outcome, events) = events_of(vec![
            failing_stream("half an ans", true),
            text_response("the whole answer"),
        ])
        .await;
        assert_eq!(outcome.stop_reason, StopReason::EndTurn);

        let starts = events
            .iter()
            .filter(|event| matches!(event, AgentEvent::MessageStart))
            .count();
        assert_eq!(starts, 2);
        assert_eq!(text_since_last_start(&events), "the whole answer");
        let ended: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::MessageEnd { message } => Some(message.text()),
                _ => None,
            })
            .collect();
        assert_eq!(ended, vec!["the whole answer"]);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Error { .. })),
            "{events:?}"
        );
    }

    /// 重试用尽仍然失败：`Error` 事件恰好一条。
    #[tokio::test]
    async fn a_failed_request_reports_its_error_once() {
        let (outcome, events) = events_of(vec![
            failing_stream("first", true),
            failing_stream("second", true),
        ])
        .await;
        assert_eq!(outcome.stop_reason, StopReason::Error);
        let errors: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Error { message } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("stream broke"), "{errors:?}");
    }

    #[tokio::test]
    async fn falls_back_to_the_next_model() {
        let dir = tempfile::tempdir().unwrap();
        let primary = Arc::new(FakeProvider::new(vec![vec![ProviderEvent::Error(
            ProviderError::new(crate::providers::ProviderErrorKind::Auth, "no key")
                .with_status(401),
        )]]));
        let backup = Arc::new(FakeProvider::new(vec![text_response("from backup")]));
        let tools = Arc::new(FakeTools::new(false));
        let mut config = config();
        config.model = "primary-model".to_owned();
        let agent = AgentLoop::new_with_fallbacks(
            primary.clone(),
            vec![FallbackProvider {
                model: "backup-model".to_owned(),
                provider: backup.clone(),
                max_tokens: 99,
            }],
            tools,
            gate(dir.path(), GuardMode::Shadow),
            config,
        );
        let (tx, _rx) = mpsc::channel(128);
        let mut history = vec![AgentMessage::user("go")];
        let outcome = agent
            .run(&mut history, Vec::new(), &mut SteeringQueue::default(), &tx)
            .await;

        assert_eq!(outcome.stop_reason, StopReason::EndTurn);
        // 主模型只尝试一次（401 不可重试），随后回退。
        assert_eq!(primary.requests.lock().unwrap().len(), 1);
        let backup_requests = backup.requests.lock().unwrap();
        assert_eq!(backup_requests.len(), 1);
        assert_eq!(backup_requests[0].model, "backup-model");
        assert_eq!(backup_requests[0].max_tokens, 99);
        assert!(history.iter().any(|message| matches!(
            message,
            AgentMessage::Assistant(assistant) if assistant.content.iter().any(|block| matches!(
                block,
                AssistantBlock::Text { text } if text == "from backup"
            ))
        )));
    }

    fn tool_call_events() -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::ToolCallStart {
                index: 0,
                id: "c1".to_owned(),
                name: "echo".to_owned(),
            },
            ProviderEvent::ToolCallArgumentsDelta {
                index: 0,
                delta: r#"{"text":"hi"}"#.to_owned(),
            },
        ]
    }

    async fn run_script(
        script: Vec<Vec<ProviderEvent>>,
    ) -> (Vec<AgentMessage>, Arc<FakeTools>, LoopOutcome) {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(FakeProvider::new(script));
        let tools = Arc::new(FakeTools::new(false));
        let gate = gate(dir.path(), GuardMode::Shadow);
        let agent = AgentLoop::new(provider, tools.clone(), gate, config());
        let (tx, _rx) = mpsc::channel(128);
        let mut history = vec![AgentMessage::user("go")];
        let outcome = agent
            .run(&mut history, Vec::new(), &mut SteeringQueue::default(), &tx)
            .await;
        (history, tools, outcome)
    }

    #[tokio::test]
    async fn refusal_after_tool_call_still_pairs_results() {
        let mut script = tool_call_events();
        script.push(ProviderEvent::Stop {
            reason: StopReason::Refusal,
            refusal: Some(crate::agent::message::RefusalDetails {
                category: "cyber".to_owned(),
                explanation: "policy".to_owned(),
            }),
        });
        let (history, tools, outcome) = run_script(vec![script]).await;

        assert_eq!(outcome.stop_reason, StopReason::Refusal);
        assert!(tools.executed.lock().unwrap().is_empty());
        let tool_results: Vec<_> = history
            .iter()
            .filter_map(|message| match message {
                AgentMessage::Tool(result) => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(tool_results.len(), 1);
        assert!(tool_results[0].is_error);
        assert_eq!(tool_results[0].tool_call_id, "c1");
    }

    #[tokio::test]
    async fn provider_error_after_tool_call_still_pairs_results() {
        let mut script = tool_call_events();
        script.push(ProviderEvent::Stop {
            reason: StopReason::Error,
            refusal: None,
        });
        let (history, tools, outcome) = run_script(vec![script]).await;

        assert_eq!(outcome.stop_reason, StopReason::Error);
        assert!(tools.executed.lock().unwrap().is_empty());
        assert!(history.iter().any(|message| matches!(
            message,
            AgentMessage::Tool(result) if result.is_error && result.tool_call_id == "c1"
        )));
    }

    #[tokio::test]
    async fn arguments_before_start_are_not_dropped() {
        let script = vec![
            vec![
                ProviderEvent::ToolCallArgumentsDelta {
                    index: 0,
                    delta: r#"{"text":"hi"}"#.to_owned(),
                },
                ProviderEvent::ToolCallStart {
                    index: 0,
                    id: "c1".to_owned(),
                    name: "echo".to_owned(),
                },
                ProviderEvent::Stop {
                    reason: StopReason::ToolUse,
                    refusal: None,
                },
            ],
            text_response("done"),
        ];
        let (history, tools, outcome) = run_script(script).await;

        assert_eq!(outcome.stop_reason, StopReason::EndTurn);
        assert_eq!(tools.executed.lock().unwrap().len(), 1);
        assert!(history.iter().any(|message| matches!(
            message,
            AgentMessage::Tool(result) if !result.is_error && result.content == "echo:hi"
        )));
    }

    #[tokio::test]
    async fn incomplete_tool_calls_are_dropped_instead_of_persisted() {
        let script = vec![vec![
            ProviderEvent::ToolCallStart {
                index: 0,
                id: String::new(),
                name: "echo".to_owned(),
            },
            ProviderEvent::Stop {
                reason: StopReason::ToolUse,
                refusal: None,
            },
        ]];
        let (history, tools, outcome) = run_script(script).await;

        assert_eq!(outcome.stop_reason, StopReason::EndTurn);
        assert!(tools.executed.lock().unwrap().is_empty());
        assert!(!history.iter().any(|message| matches!(
            message,
            AgentMessage::Assistant(assistant)
                if assistant.content.iter().any(|block| matches!(block, AssistantBlock::ToolCall(_)))
        )));
    }

    #[test]
    fn prune_shortens_only_old_tool_results() {
        let long = "x".repeat(100);
        let mut history = vec![
            AgentMessage::user("turn 1"),
            AgentMessage::Assistant(AssistantMessage {
                content: vec![AssistantBlock::ToolCall(crate::agent::message::ToolCall {
                    id: "old".to_owned(),
                    name: "Read".to_owned(),
                    arguments: serde_json::json!({"path": "/a"}),
                })],
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
                refusal: None,
            }),
            AgentMessage::Tool(ToolResultMessage {
                tool_call_id: "old".to_owned(),
                tool_name: "Read".to_owned(),
                content: long.clone(),
                is_error: false,
                images: Vec::new(),
            }),
            AgentMessage::user("turn 2"),
            AgentMessage::Tool(ToolResultMessage {
                tool_call_id: "recent".to_owned(),
                tool_name: "Read".to_owned(),
                content: long.clone(),
                is_error: false,
                images: Vec::new(),
            }),
        ];

        prune_tool_results(&mut history, 1, 20);
        match &history[2] {
            AgentMessage::Tool(result) => {
                assert!(result.content.starts_with(&"x".repeat(20)));
                assert!(result.content.ends_with("[tool result trimmed]"));
            }
            other => panic!("unexpected {other:?}"),
        }
        // 最近的回合与工具结果不受影响。
        assert_eq!(history.len(), 5);
        match &history[4] {
            AgentMessage::Tool(result) => assert_eq!(result.content, long),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn retry_delay_supports_fixed_and_stepped() {
        let stepped = RetryPolicy {
            attempts: 4,
            base_ms: 400,
            max_ms: 2_000,
            mode: crate::config::RetryMode::Stepped,
        };
        assert_eq!(stepped.delay_ms(1, None), 400);
        assert_eq!(stepped.delay_ms(2, None), 800);
        assert_eq!(stepped.delay_ms(3, None), 1_600);
        assert_eq!(stepped.delay_ms(4, None), 2_000);
        // Retry-After 优先，且不截断。
        assert_eq!(stepped.delay_ms(1, Some(5_000)), 5_000);

        let fixed = RetryPolicy {
            mode: crate::config::RetryMode::Fixed,
            ..stepped
        };
        assert_eq!(fixed.delay_ms(1, None), 400);
        assert_eq!(fixed.delay_ms(4, None), 400);
    }

    #[test]
    fn prune_detaches_images_from_old_turns_only() {
        let image = crate::transcript::ImageAttachment {
            mime: "image/png".to_owned(),
            data_base64: "AA==".to_owned(),
        };
        let mut history = vec![
            AgentMessage::User {
                text: "old".to_owned(),
                images: vec![image.clone()],
            },
            AgentMessage::Tool(crate::transcript::ToolResultMessage {
                tool_call_id: "old".to_owned(),
                tool_name: "Read".to_owned(),
                content: "ok".to_owned(),
                is_error: false,
                images: vec![image.clone()],
            }),
            AgentMessage::user("new"),
            AgentMessage::User {
                text: "new".to_owned(),
                images: vec![image.clone()],
            },
        ];
        prune_tool_results(&mut history, 1, 20);
        match &history[0] {
            AgentMessage::User { images, .. } => assert!(images.is_empty()),
            other => panic!("unexpected {other:?}"),
        }
        match &history[1] {
            AgentMessage::Tool(result) => {
                assert!(result.images.is_empty());
                assert!(result.content.contains("[image detached]"));
            }
            other => panic!("unexpected {other:?}"),
        }
        match &history[3] {
            AgentMessage::User { images, .. } => assert_eq!(images.len(), 1),
            other => panic!("unexpected {other:?}"),
        }
    }
}
