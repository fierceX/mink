use crate::agent::failure::{TurnFailureReason, tag_failure};
use crate::agent::text::truncate_str;
use crate::context::AgentSharedContext;
use crate::llm::client::LlmModelTarget;
use crate::protocol::{Event, ToolCallEvent, UsageEvent};
use crate::session::store::{build_tool_call_summary, first_line};
use crate::sse::toolcall::build_tool_call_event;
use crate::tools::runner::ToolRunner;
use crate::ui::ToolResultDisplay;
use anyhow::Result;
use futures::StreamExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod format_recovery;
mod recovery;
mod stream;
mod tools;

/// 存储 LLM 流式响应阶段（Phase 1）的输出。
struct StreamOutput {
    text: String,
    thinking: String,
    calls: Vec<ToolCallEvent>,
    stop: String,
    usage: Option<UsageEvent>,
    web: Option<crate::llm::deepseek_web::DeepSeekWebResponse>,
    /// The round must terminate as a format failure with no accepted
    /// candidate (protocol-damaged attempts already exhausted the window).
    format_abort: Option<String>,
    /// A discarded attempt in this round was response-protocol damaged.
    had_format_error: bool,
}

impl StreamOutput {
    fn format_abort(detail: String) -> Self {
        Self {
            text: String::new(),
            thinking: String::new(),
            calls: Vec::new(),
            stop: String::new(),
            usage: None,
            web: None,
            format_abort: Some(detail),
            had_format_error: true,
        }
    }
}

#[derive(Debug)]
pub(crate) struct ContextOverflowError {
    message: String,
}

impl ContextOverflowError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ContextOverflowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ContextOverflowError {}

/// 用户在请求建立阶段（等待响应头 / 自定义 backend 的 `stream()`
/// 尚未返回）中断。调用方必须映射为 `TurnDecision::Interrupted`，
/// 不能降级为普通网络失败。
#[derive(Debug)]
pub(crate) struct TurnInterrupted;

impl std::fmt::Display for TurnInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("turn interrupted during request establishment")
    }
}

impl std::error::Error for TurnInterrupted {}

/// Per-user-input state. Every field is reset between inputs by replacing
/// the whole value with `Default::default()`, so adding a new field cannot be
/// forgotten in a hand-maintained reset list.
#[derive(Default)]
struct TurnLocalState {
    tool_call_count: u32,
    /// Set after a signal injection. The next tool batch must observe before mutating.
    signal_recovery_guard: bool,
    /// 恢复守卫连续拦截计数（达到 guard_max_blocks 后绕过守卫并强制证据注入）。
    guard_blocks: usize,
    /// 守卫已达上限被绕过：下一次决策强制注入证据（即使处于冷却）。
    guard_bypassed: bool,
    /// 本输入内 Warning 级响应的累计次数；连续两次触发策略重启。
    warning_count: usize,
    /// 本输入内已尝试的策略重启次数。
    replan_attempts: usize,
    /// 当前用户输入原文，供恢复任务报告引用。
    current_user_input: String,
    todo_final_reminder_sent: bool,
    todo_progress_reminder_sent: bool,
    successful_work_calls_since_todo_advance: u32,
    final_text: String,
    final_thinking: String,
    /// 当前用户输入内的 round 序号（1-based），用于恢复诊断记录。
    round: u32,
    /// Single-request ephemeral blocks injected by `ModelRequestHook`s for the
    /// active round. Reset each round and never persisted to conversation history.
    round_ephemeral_blocks: Vec<crate::tools::rim_hooks::EphemeralContextBlock>,
    /// 本输入内 scavenge 批次序号：回收调用的 id 必须跨轮唯一，
    /// 否则 conversation.jsonl 中会出现重复 tool_use_id 干扰配对修复。
    scavenge_seq: u32,
    /// Model-initiated `SelectProjection` bookkeeping for the current user input.
    pub(super) view_reselection: ViewReselectionLedger,
}

/// Hard ceiling on model-initiated `SelectProjection` commits inside one user
/// input. A long single turn legitimately crosses several phases, so the
/// ceiling is a backstop against thrashing, not the normal limit.
pub(super) const MAX_VIEW_RESELECTIONS_PER_TURN: usize = 8;

/// The view must grow by at least this share of the input limit after a
/// committed projection before the model may commit another one: every commit
/// pays one cold-start hop, so back-to-back projections cost more than they
/// save.
pub(super) const VIEW_RESELECTION_COOLDOWN_PCT: usize = 10;

/// Why a model-initiated projection was skipped without calling the curator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ViewReselectionSkip {
    /// The per-input ceiling is reached.
    HardCap { committed: usize, cap: usize },
    /// The view has not grown enough since the last committed projection.
    Cooldown { grown: usize, need: usize },
}

/// Bookkeeping for model-initiated projections inside one user input.
///
/// Only a **committed** projection moves the ledger: an `unchanged` outcome or
/// a skipped call must never lock the next reasonable call out.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ViewReselectionLedger {
    committed: usize,
    last_after_tokens: Option<usize>,
}

impl ViewReselectionLedger {
    #[cfg(test)]
    pub(super) fn committed(&self) -> usize {
        self.committed
    }

    pub(super) fn record_committed(&mut self, after_tokens: usize) {
        self.committed = self.committed.saturating_add(1);
        self.last_after_tokens = Some(after_tokens);
    }

    pub(super) fn sync_cooldown_baseline(&mut self, after_tokens: usize) {
        self.last_after_tokens = Some(after_tokens);
    }

    pub(super) fn clear_cooldown_baseline(&mut self) {
        self.last_after_tokens = None;
    }

    /// `window` is the request input limit; `usize::MAX` (unknown) disables the
    /// growth cooldown and leaves only the ceiling.
    pub(super) fn skip(
        &self,
        estimated_tokens: usize,
        window: usize,
    ) -> Option<ViewReselectionSkip> {
        if self.committed >= MAX_VIEW_RESELECTIONS_PER_TURN {
            return Some(ViewReselectionSkip::HardCap {
                committed: self.committed,
                cap: MAX_VIEW_RESELECTIONS_PER_TURN,
            });
        }
        let after = self.last_after_tokens?;
        if window == usize::MAX {
            return None;
        }
        let need = window.saturating_mul(VIEW_RESELECTION_COOLDOWN_PCT) / 100;
        let grown = estimated_tokens.saturating_sub(after);
        (grown < need).then_some(ViewReselectionSkip::Cooldown { grown, need })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnEntryMode {
    Human,
    PrePersistedInternal { consume_inbox: bool },
}

impl TurnEntryMode {
    fn consumes_inbox(self) -> bool {
        match self {
            Self::Human => true,
            Self::PrePersistedInternal { consume_inbox } => consume_inbox,
        }
    }
}

pub(crate) struct TurnExecutionScope {
    pub curator: bool,
    pub entry_mode: TurnEntryMode,
    pub count_as_user_turn: bool,
    pub enable_belief: bool,
    pub disable_native_web: bool,
    pub tool_mask: Option<crate::tools::policy_hook::ToolExecutionMask>,
    pub effect_journal: Option<Arc<dyn crate::tools::policy_hook::ToolEffectJournal>>,
    pub tool_observer: Option<Arc<dyn crate::tools::policy_hook::ToolCallObserver>>,
    pub budget_check: Option<Arc<dyn Fn() -> anyhow::Result<()> + Send + Sync>>,
    pub stop_when: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub continue_prompt_when_not_stopped: Option<String>,
}

impl Default for TurnExecutionScope {
    fn default() -> Self {
        Self {
            curator: false,
            entry_mode: TurnEntryMode::Human,
            count_as_user_turn: true,
            enable_belief: true,
            disable_native_web: false,
            tool_mask: None,
            effect_journal: None,
            tool_observer: None,
            budget_check: None,
            stop_when: None,
            continue_prompt_when_not_stopped: None,
        }
    }
}

impl TurnExecutionScope {
    pub(crate) fn from_internal_request(req: &crate::runtime::ext::InternalTurnRequest) -> Self {
        Self {
            curator: false,
            entry_mode: TurnEntryMode::PrePersistedInternal {
                consume_inbox: req.policy.consume_inbox,
            },
            count_as_user_turn: req.policy.count_as_user_turn,
            enable_belief: req.policy.enable_belief,
            disable_native_web: req.policy.disable_native_web,
            tool_mask: req.policy.tool_mask.clone(),
            effect_journal: req.policy.effect_journal.clone(),
            tool_observer: req.policy.tool_observer.clone(),
            budget_check: req.policy.budget_check.clone(),
            stop_when: req.policy.stop_when.clone(),
            continue_prompt_when_not_stopped: req.policy.continue_prompt_when_not_stopped.clone(),
        }
    }
}

/// TurnExecutor runs a single "turn" of the agent loop:
///   Stream (LLM response) → Persist → Tools → Decide (continue/stop)
pub struct TurnExecutor {
    ctx: Arc<AgentSharedContext>,
    scope: TurnExecutionScope,
    model_name: String,
    model_alias: Option<String>,
    tools: Arc<ToolRunner>,
    prefix: crate::agent::prefix::PrefixManager,
    compactor: crate::agent::compactor::TurnCompactor,
    signal_processor: crate::agent::tool_signals::ToolSignalProcessor,
    sub_agents: crate::agent::sub_coordinator::SubAgentCoordinator,
    local: TurnLocalState,
    /// 决策引擎（含冷却逻辑，由引擎内部管理）。
    decision_engine: crate::agent::decision::DecisionEngine,
    policy_error: Option<String>,
    recovery_policy: crate::agent::recovery_policy::RecoveryPolicy,
    /// 恢复子代理配置副本，包含当前活动模型。
    sub_agent_config: crate::config::ResolvedConfig,
}

/// Turn-level side effects are already-formatting info messages.
pub type TurnEffect = &'static str;

#[derive(Debug, PartialEq)]
pub enum TurnDecision {
    Stop,
    Interrupted,
    MaxTurnsExceeded,
    Failed {
        reason: TurnFailureReason,
        detail: String,
    },
}

impl TurnExecutor {
    fn curator_final_round(&self) -> bool {
        self.scope.curator && self.local.round as i32 == self.ctx.max_turns()
    }

    /// Build an executor for the session's configured model.
    pub fn new(ctx: Arc<AgentSharedContext>) -> Self {
        let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);
        Self::new_for_model(ctx, resolved)
    }

    /// Build an executor for one resolved model target; this is the single
    /// construction path (no post-construction model override).
    pub(crate) fn new_for_model(
        ctx: Arc<AgentSharedContext>,
        resolved: crate::config::ResolvedModel,
    ) -> Self {
        Self::for_scope(ctx, resolved, TurnExecutionScope::default())
    }

    pub(crate) fn for_scope(
        ctx: Arc<AgentSharedContext>,
        resolved: crate::config::ResolvedModel,
        scope: TurnExecutionScope,
    ) -> Self {
        let mut tool_context = crate::context::ToolContext::from_shared(&ctx);
        if let Some(mask) = &scope.tool_mask {
            tool_context.tool_mask = Some(match tool_context.tool_mask {
                Some(existing) => existing.intersect(mask),
                None => mask.clone(),
            });
        }
        // Scoped internal orchestrators (e.g. Goal verification/recovery turns)
        // deliberately supply their own durable effect journal for that turn.
        if let Some(journal) = &scope.effect_journal {
            tool_context.effect_journal = Some(journal.clone());
        }
        if let Some(observer) = &scope.tool_observer {
            tool_context.tool_observer = Some(match tool_context.tool_observer {
                Some(existing) => {
                    Arc::new(crate::tools::policy_hook::CompositeToolCallObserver::new(
                        vec![existing, observer.clone()],
                    ))
                }
                None => observer.clone(),
            });
        }
        let policy_error = tool_context.policy_error.clone();
        let allow_native_web = !scope.disable_native_web
            && !tool_context
                .tool_mask
                .as_ref()
                .is_some_and(|m| m.disable_native_web);
        let tools = Arc::new(ToolRunner::new(Arc::new(tool_context)));
        let prefix =
            crate::agent::prefix::PrefixManager::with_native_web(ctx.clone(), allow_native_web);
        let mut sub_agent_config = ctx.config.clone();
        if let Some(alias) = resolved.alias.as_deref() {
            sub_agent_config
                .model_aliases
                .insert(alias.to_string(), resolved.actual.clone());
            sub_agent_config.model = alias.to_string();
        } else {
            sub_agent_config.model = resolved.actual.clone();
        }
        Self {
            ctx: ctx.clone(),
            scope,
            model_name: resolved.actual,
            model_alias: resolved.alias,
            tools,
            prefix: prefix.clone(),
            compactor: crate::agent::compactor::TurnCompactor::new(ctx.clone(), prefix.clone()),
            signal_processor: crate::agent::tool_signals::ToolSignalProcessor::from_config(
                &ctx.config.signal,
            ),
            sub_agents: crate::agent::sub_coordinator::SubAgentCoordinator::new(ctx.clone()),
            sub_agent_config,
            local: TurnLocalState::default(),
            decision_engine: crate::agent::decision::DecisionEngine::from_config(
                &ctx.config.signal,
            ),
            policy_error,
            recovery_policy:
                crate::agent::recovery_policy::RecoveryPolicy::from_resolved_for_surface(
                    &ctx.tools.tool_capabilities,
                    crate::tools::catalog::ToolCatalog::builtin()
                        .expect("built-in tool catalog was validated during context construction"),
                    &ctx.tools.tool_surface,
                ),
        }
    }

    fn model_label(&self) -> &str {
        self.model_alias.as_deref().unwrap_or(&self.model_name)
    }

    /// Return the total number of tool calls made during this turn.
    pub fn tool_call_count(&self) -> u32 {
        self.local.tool_call_count
    }

    /// Number of tool calls that produced at least one tool_error signal.
    pub fn tool_error_count(&self) -> u32 {
        self.signal_processor.tool_error_count()
    }

    /// Model-output format failures observed in this turn (bad tool argument
    /// decoding); counted separately from execution failures.
    pub fn format_error_count(&self) -> u32 {
        self.signal_processor.format_error_count()
    }

    pub fn text(&self) -> &str {
        &self.local.final_text
    }

    pub fn thinking(&self) -> &str {
        &self.local.final_thinking
    }

    fn reset_local_state(&mut self, user_input: &str) {
        self.tools.reset_storm();
        self.compactor.reset();
        self.signal_processor.reset();
        self.decision_engine.reset();
        self.ctx
            .media
            .this_turn_image_ids
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.local = TurnLocalState {
            current_user_input: user_input.to_string(),
            ..TurnLocalState::default()
        };
    }
}

pub(super) fn project_messages_with_ephemeral<'a>(
    messages: &'a [serde_json::Value],
    blocks: &[crate::tools::rim_hooks::EphemeralContextBlock],
) -> std::borrow::Cow<'a, [serde_json::Value]> {
    if blocks.is_empty() {
        return std::borrow::Cow::Borrowed(messages);
    }
    let rendered = blocks
        .iter()
        .map(|block| {
            format!(
                "<rim-context tag=\"{}\">\n{}\n</rim-context>",
                block.tag, block.content
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut projected = messages.to_vec();
    projected.push(serde_json::json!({
        "role": "user",
        "content": rendered,
        "_mink": { "internal": true, "ephemeral": true }
    }));
    std::borrow::Cow::Owned(projected)
}

// `prepare_request` 的强制压缩循环不设次数上限：每次迭代必须严格降低投影估算
// （否则 break），有限整数度量自然终止；不得用隐藏常量给用户输入封顶。

// 一个 round 的 overflow 收缩不设次数上限：每次收缩必须严格缩小（否则报错/
// 转应急），并由 round 绝对期限约束总时长；不得用隐藏常量给恢复封顶。

impl TurnExecutor {
    async fn evaluate_model_request_hooks(
        &self,
        round: u32,
        messages: &[serde_json::Value],
        system_prompt: &str,
        tools_json: &[serde_json::Value],
    ) -> Result<Vec<crate::tools::rim_hooks::EphemeralContextBlock>> {
        let hooks = self
            .ctx
            .tools
            .tool_hooks
            .snapshot_model_request_hooks_for(&self.ctx.scope_path);
        if hooks.is_empty() {
            return Ok(Vec::new());
        }
        if self.ctx.cancel.is_cancelled() || self.ctx.interrupt.is_set() {
            return Err(anyhow::Error::new(TurnInterrupted));
        }
        let openai_tools = crate::llm::transport::convert_tools_to_openai(tools_json);
        let estimated_prefix_tokens =
            crate::llm::transport::estimate_openai_converted(&[], &openai_tools, system_prompt)
                .unwrap_or(0);
        let hook_ctx = crate::tools::rim_hooks::ModelRequestHookContext {
            session_id: &self.ctx.config.session_id,
            scope_path: &self.ctx.scope_path,
            round,
            model_name: &self.model_name,
            is_sub_agent: self.ctx.delegation.is_sub_agent,
            message_count: messages.len(),
            estimated_prefix_tokens,
        };
        let mut patch = crate::tools::rim_hooks::ModelRequestPatch::default();
        for hook in hooks {
            if self.ctx.cancel.is_cancelled() || self.ctx.interrupt.is_set() {
                return Err(anyhow::Error::new(TurnInterrupted));
            }
            patch.clear_step_flag();
            let prev_len = patch.blocks().len();
            let child_cancel = self.ctx.cancel.linked_child_token();
            let timeout = hook.timeout();
            let outcome = {
                let hook_fut = hook.before_request(&hook_ctx, &mut patch, &child_cancel);
                tokio::pin!(hook_fut);
                let sleep_fut = tokio::time::sleep(timeout);
                tokio::pin!(sleep_fut);

                tokio::select! {
                    biased;
                    _ = self.ctx.cancel.cancelled() => {
                        child_cancel.cancel();
                        return Err(anyhow::Error::new(TurnInterrupted));
                    }
                    _ = self.ctx.interrupt.notified() => {
                        child_cancel.cancel();
                        return Err(anyhow::Error::new(TurnInterrupted));
                    }
                    res = &mut hook_fut => res.map_err(|error| (false, error)),
                    _ = &mut sleep_fut => {
                        child_cancel.cancel();
                        Err((
                            true,
                            anyhow::anyhow!(
                                "model request hook '{}' timed out after {}ms",
                                hook.id(),
                                timeout.as_millis()
                            ),
                        ))
                    }
                }
            };

            match outcome {
                Ok(()) => {
                    let added = patch.blocks().len() > prev_len;
                    if added || patch.is_mutated() {
                        let code = patch
                            .code
                            .take()
                            .unwrap_or_else(|| "MODEL_REQUEST_CONTEXT_INJECTED".to_string());
                        let reason = patch.reason.take();
                        self.ctx
                            .log_critical_event(crate::events::EventLog::PolicyEffect {
                                version: Some(1),
                                anchor: "before_model_request".to_string(),
                                policy_id: hook.id().to_string(),
                                call_id: format!("round-{round}"),
                                tool_name: self.model_name.clone(),
                                action: "inject".to_string(),
                                code,
                                reason,
                                is_sub_agent: self.ctx.delegation.is_sub_agent,
                                is_ptc_nested: false,
                            })
                            .await?;
                    }
                }
                Err((timed_out, error)) => {
                    let (action, code) = if timed_out {
                        ("timeout_fail_closed", "MODEL_REQUEST_HOOK_TIMEOUT")
                    } else {
                        ("error_fail_closed", "MODEL_REQUEST_HOOK_ERROR")
                    };
                    let _ = self
                        .ctx
                        .log_critical_event(crate::events::EventLog::PolicyEffect {
                            version: Some(1),
                            anchor: "before_model_request".to_string(),
                            policy_id: hook.id().to_string(),
                            call_id: format!("round-{round}"),
                            tool_name: self.model_name.clone(),
                            action: action.to_string(),
                            code: code.to_string(),
                            reason: Some(format!("{error:#}")),
                            is_sub_agent: self.ctx.delegation.is_sub_agent,
                            is_ptc_nested: false,
                        })
                        .await;
                    return Err(error);
                }
            }
        }
        Ok(patch.blocks().to_vec())
    }

    /// Execute a full turn: send user input, stream response, execute tools, decide next.
    /// Phase 0 for one inner iteration: auto compaction, forced compaction and
    /// the hard input-budget check.
    ///
    /// Compaction is repeatable inside one user input: a projection that does
    /// not fit the request budget is compacted again until it fits, no further
    /// legal cut exists, or a compaction stops reducing it. The final check
    /// stays fail-closed — an over-budget request is never sent.
    async fn prepare_request(
        &mut self,
        messages: &mut Vec<serde_json::Value>,
        system_prompt: &mut String,
        tools_json: &mut Vec<serde_json::Value>,
        round_deadline: Option<std::time::Instant>,
    ) -> Result<Arc<crate::llm::request::RequestProjection>> {
        if let Some(check) = &self.scope.budget_check {
            check()?;
        }
        self.local.round_ephemeral_blocks = self
            .evaluate_model_request_hooks(self.local.round, messages, system_prompt, tools_json)
            .await?;
        if self.scope.curator {
            let remaining = self.ctx.max_turns().saturating_sub(self.local.round as i32);
            let hint = match remaining {
                1 => Some(
                    "This is your last inspection opportunity. Prefer returning the projection now.",
                ),
                0 => Some(
                    "Final round. Do not call tools. Return only <projection-proposal>...</projection-proposal> using the available evidence.",
                ),
                _ => None,
            };
            if let Some(content) = hint {
                self.local.round_ephemeral_blocks.push(
                    crate::tools::rim_hooks::EphemeralContextBlock {
                        tag: "curator".into(),
                        content: content.into(),
                    },
                );
            }
        }
        let projected_messages =
            project_messages_with_ephemeral(messages, &self.local.round_ephemeral_blocks);
        let mut projection = Arc::new(crate::llm::request::RequestProjection::build_for(
            self.ctx.config.replay_scope().as_deref(),
            &projected_messages,
            system_prompt,
            tools_json,
        )?);
        drop(projected_messages);

        let input_limit = crate::session::compaction::request_input_limit(&self.ctx.config);
        // Entry B (Threshold Fork Curator): runs before auto-compaction while the
        // window still has headroom (<= input_limit), subject to cooldown.
        if self.ctx.tools.tool_resolution_context.context_strategy()
            == crate::config::ContextStrategy::ForkCurator
            && self.ctx.config.max_context_tokens > 0
            && projection.estimated_tokens <= input_limit
        {
            let curator_threshold =
                crate::session::compaction_cut::curator_trigger_tokens(&self.ctx.config);
            if projection.estimated_tokens >= curator_threshold {
                let shape = crate::session::compaction::MainRequestShape {
                    system_prompt: &projection.system_prompt,
                    tools: &projection.runtime_tools,
                    openai_tools: Some(&projection.openai_tools),
                };
                // Estimate without round_ephemeral_blocks so Gate 3 and the
                // cooldown baseline share the exact same unit as `after_tokens`.
                let base_tokens = if self.local.round_ephemeral_blocks.is_empty() {
                    projection.estimated_tokens
                } else {
                    crate::session::compaction::estimate_candidate_tokens(shape, messages, None)?
                };
                let committed_len = self.ctx.stores.store.committed_len().await?;
                if base_tokens >= curator_threshold
                    && self.compactor.should_attempt_threshold_curator(
                        committed_len,
                        base_tokens,
                        self.ctx.config.max_context_tokens,
                    )
                {
                    let state = self.ctx.stores.compaction.current_state()?;
                    let raw_tail = self.ctx.stores.store.lines_from(state.active_start).await?;
                    let history_end = state.active_start.saturating_add(raw_tail.len());
                    // Plan/todo state is protected by `is_unforgettable_message`. Protect
                    // only the most recent completed working exchange so earlier completed
                    // turns and earlier tool exchanges stay eligible as omission candidates.
                    let protected_tail_start =
                        history_end.saturating_sub(2).max(state.active_start);
                    let todo_snapshot = self.ctx.stores.todo_store.snapshot();
                    let todo_state =
                        crate::agent::compactor::todo_candidate_state(&self.ctx, &todo_snapshot);
                    let parent_prefix = Arc::new((system_prompt.clone(), tools_json.clone()));
                    let curator_budget = self
                        .scope
                        .budget_check
                        .clone()
                        .or_else(|| self.ctx.stores.budget_check.clone());
                    match crate::agent::curator::run_fork_projection_curator(
                        &self.ctx,
                        "auto_threshold",
                        "active context reached curator soft threshold",
                        None,
                        parent_prefix,
                        None,
                        protected_tail_start,
                        history_end,
                        base_tokens,
                        shape,
                        todo_state.as_ref(),
                        &self.model_name,
                        round_deadline,
                        curator_budget,
                    )
                    .await
                    {
                        Ok(crate::agent::curator::CuratorOutcome::Updated(res)) => {
                            // Sync the model path's cooldown baseline without
                            // consuming its per-turn SelectProjection cap.
                            self.local
                                .view_reselection
                                .sync_cooldown_baseline(res.after_tokens);
                            self.compactor
                                .record_curator_attempt(committed_len, res.after_tokens);
                            *messages = self.ctx.stores.compaction.active_messages().await?;
                            self.reconcile_todo_state(messages).await?;
                            let projected_messages = project_messages_with_ephemeral(
                                messages,
                                &self.local.round_ephemeral_blocks,
                            );
                            projection =
                                Arc::new(crate::llm::request::RequestProjection::build_for(
                                    self.ctx.config.replay_scope().as_deref(),
                                    &projected_messages,
                                    system_prompt,
                                    tools_json,
                                )?);
                        }
                        Ok(crate::agent::curator::CuratorOutcome::Unchanged { reason }) => {
                            self.compactor
                                .record_curator_attempt(committed_len, base_tokens);
                            self.ctx.io.display.render_info(&format!(
                                "Context curator unchanged ({reason}); continuing with standard compaction checks."
                            ));
                        }
                        Err(error)
                            if crate::session::compaction::is_compaction_interrupted(&error) =>
                        {
                            return Err(anyhow::Error::new(TurnInterrupted));
                        }
                        Err(error)
                            if crate::session::compaction::is_compaction_deadline_expired(
                                &error,
                            ) =>
                        {
                            return Err(error);
                        }
                        Err(error) => {
                            // Propagate durability faults, fall back on non-fatal curator errors.
                            self.ctx.stores.persistence_fault.check()?;
                            self.compactor
                                .record_curator_attempt(committed_len, base_tokens);
                            self.ctx.io.display.render_info(&format!(
                                "Context curator failed ({error}); continuing with standard compaction."
                            ));
                        }
                    }
                }
            }
        }

        // Phase 0: 上下文压缩（auto 按压力阈值触发，可多次）。可选提前压缩失败不得
        // 阻断本来可以发送的请求：只有摘要不可用类错误被放行并继续。
        let auto_compacted = match self
            .try_compact(
                "auto",
                messages,
                system_prompt,
                tools_json,
                &projection,
                round_deadline,
            )
            .await
        {
            Ok((compacted, _)) => compacted,
            Err(error) if crate::session::compaction::is_compaction_interrupted(&error) => {
                return Err(anyhow::Error::new(TurnInterrupted));
            }
            // 共享 round 期限耗尽（类型化）：主请求终态 timeout，不得因摘要失败继续压缩或转应急。
            Err(error) if crate::session::compaction::is_compaction_deadline_expired(&error) => {
                return Err(error);
            }
            Err(error) if crate::session::compaction::is_summary_unavailable(&error) => {
                let reason = crate::session::compaction::summary_unavailable_reason(&error)
                    .unwrap_or("unavailable");
                self.ctx.io.display.render_info(&format!(
                    "Context summary unavailable ({reason}); continuing without compaction."
                ));
                false
            }
            Err(error) => return Err(error),
        };
        if auto_compacted {
            let projected_messages =
                project_messages_with_ephemeral(messages, &self.local.round_ephemeral_blocks);
            projection = Arc::new(crate::llm::request::RequestProjection::build_for(
                self.ctx.config.replay_scope().as_deref(),
                &projected_messages,
                system_prompt,
                tools_json,
            )?);
        }
        // 硬闸门：反复强制压缩，直到装得下、压无可压或压缩不再降低估算。
        let mut forced_attempts = 0usize;
        let mut last_detail: Option<String> = None;
        let mut summary_failure: Option<String> = None;
        while projection.estimated_tokens > input_limit {
            let before = projection.estimated_tokens;
            let compacted = match self
                .try_compact(
                    "preflight",
                    messages,
                    system_prompt,
                    tools_json,
                    &projection,
                    round_deadline,
                )
                .await
            {
                Ok((compacted, detail)) => {
                    last_detail = Some(detail);
                    compacted
                }
                Err(error) if crate::session::compaction::is_compaction_interrupted(&error) => {
                    return Err(anyhow::Error::new(TurnInterrupted));
                }
                // 共享期限耗尽不可转应急：直接以主请求终态 timeout 结束。
                Err(error)
                    if crate::session::compaction::is_compaction_deadline_expired(&error) =>
                {
                    return Err(error);
                }
                Err(error) if crate::session::compaction::is_summary_unavailable(&error) => {
                    summary_failure = Some(format!("{error}"));
                    break;
                }
                Err(error) => return Err(error),
            };
            forced_attempts += 1;
            if !compacted {
                break;
            }
            let projected_messages =
                project_messages_with_ephemeral(messages, &self.local.round_ephemeral_blocks);
            projection = Arc::new(crate::llm::request::RequestProjection::build_for(
                self.ctx.config.replay_scope().as_deref(),
                &projected_messages,
                system_prompt,
                tools_json,
            )?);
            if projection.estimated_tokens >= before {
                // 压缩没有带来净收益：同一投影上继续摘要不会改变结果。
                break;
            }
        }
        // 正常压缩（含 LLM 摘要）无法让请求装下时，退化为确定性应急 checkpoint：
        // 不调用 LLM，把可变历史折成有界摘录，保证上下文故障之后仍有继续路径。
        let mut emergency = false;
        // 应急尝试返回 false 表示“最小工作空间不可用”：诊断必须由失败原因驱动，
        // 不能只在 committed==true 时附加提示。
        let mut emergency_refused = false;
        if projection.estimated_tokens > input_limit {
            let reason = summary_failure
                .clone()
                .or_else(|| last_detail.clone())
                .unwrap_or_else(|| "over_budget_without_cut".to_string());
            emergency = match self
                .commit_emergency_checkpoint(
                    &reason,
                    messages,
                    system_prompt,
                    tools_json,
                    None,
                    round_deadline,
                )
                .await
            {
                Ok(committed) => committed,
                Err(error) if crate::session::compaction::is_compaction_interrupted(&error) => {
                    // 应急路径的取消/中断必须映射为 Interrupted，而不是普通失败。
                    return Err(anyhow::Error::new(TurnInterrupted));
                }
                Err(error) => return Err(error),
            };
            emergency_refused = !emergency;
            if emergency {
                let projected_messages =
                    project_messages_with_ephemeral(messages, &self.local.round_ephemeral_blocks);
                projection = Arc::new(crate::llm::request::RequestProjection::build_for(
                    self.ctx.config.replay_scope().as_deref(),
                    &projected_messages,
                    system_prompt,
                    tools_json,
                )?);
            }
        }
        if projection.estimated_tokens > input_limit {
            return Err(tag_failure(
                TurnFailureReason::ContextUnavailable,
                anyhow::anyhow!(
                    "context remains over the request input budget: estimated {} tokens, \
                     limit {input_limit}; {} summary compaction(s) and {} emergency checkpoint(s) committed \
                     and {forced_attempts} forced attempt(s) in this input; emergency checkpoint {} (last: {}){}",
                    projection.estimated_tokens,
                    self.compactor.compactions_this_turn(),
                    self.compactor.emergency_commits_this_turn(),
                    if emergency {
                        "committed but still over budget"
                    } else {
                        "unavailable"
                    },
                    summary_failure
                        .or(last_detail)
                        .unwrap_or_else(|| "none".to_string()),
                    if emergency_refused {
                        " (minimal working space unavailable: even the smallest checkpoint does not fit)"
                    } else if emergency {
                        " (emergency checkpoint committed but the request is still over budget)"
                    } else {
                        ""
                    }
                ),
            ));
        }

        // Decision-point ephemeral pressure hint: non-persistent tail block when
        // context usage >= 50% of input_limit under ForkCurator strategy.
        self.local
            .round_ephemeral_blocks
            .retain(|b| b.tag != "context-pressure");
        if self.ctx.tools.tool_resolution_context.context_strategy()
            == crate::config::ContextStrategy::ForkCurator
            && self.ctx.tools.tool_surface.has_wire("SelectProjection")
            && self
                .scope
                .tool_mask
                .as_ref()
                .is_none_or(|mask| mask.allowed_tools.contains("SelectProjection"))
            && self.ctx.config.max_context_tokens > 0
            && input_limit != usize::MAX
            && self
                .local
                .view_reselection
                .skip(projection.estimated_tokens, input_limit)
                .is_none()
            && projection.estimated_tokens.saturating_mul(100) >= input_limit.saturating_mul(50)
            && projection.estimated_tokens.saturating_add(64) <= input_limit
        {
            let pct = projection.estimated_tokens.saturating_mul(100) / input_limit;
            self.local
                .round_ephemeral_blocks
                .push(crate::tools::rim_hooks::EphemeralContextBlock {
                    tag: "context-pressure".to_string(),
                    content: format!(
                        "Active context is at {pct}% (~{} / {input_limit} tokens). Call SelectProjection at the start of a new phase, once the previous phase's report is out; not when the only step left is writing the conclusion, unless `focus` already lists the evidence it must cite.",
                        projection.estimated_tokens
                    ),
                });
            let projected_messages =
                project_messages_with_ephemeral(messages, &self.local.round_ephemeral_blocks);
            let hinted = Arc::new(crate::llm::request::RequestProjection::build_for(
                self.ctx.config.replay_scope().as_deref(),
                &projected_messages,
                system_prompt,
                tools_json,
            )?);
            if hinted.estimated_tokens <= input_limit {
                projection = hinted;
            } else {
                self.local.round_ephemeral_blocks.pop();
            }
        }

        Ok(projection)
    }

    pub async fn execute(
        &mut self,
        input: &str,
        belief: Option<&mut crate::agent::belief::BeliefTracker>,
    ) -> Result<(TurnDecision, Vec<TurnEffect>)> {
        self.execute_input(input, belief, false).await
    }

    pub(super) async fn execute_human(
        &mut self,
        input: &str,
        belief: Option<&mut crate::agent::belief::BeliefTracker>,
    ) -> Result<(TurnDecision, Vec<TurnEffect>)> {
        self.execute_input(input, belief, true).await
    }

    async fn execute_input(
        &mut self,
        user_input: &str,
        mut belief: Option<&mut crate::agent::belief::BeliefTracker>,
        human: bool,
    ) -> Result<(TurnDecision, Vec<TurnEffect>)> {
        if let Some(error) = &self.policy_error {
            anyhow::bail!("{error}");
        }
        if !self.scope.enable_belief {
            belief = None;
        }
        // A latched persistence fault means the session must not accept new
        // work: refuse before the model request, history append or tools.
        self.ctx.stores.persistence_fault.check()?;
        // New user intent: compiler-enforced full local-state reset.
        self.reset_local_state(user_input);

        // A previous turn may have failed after changing plan.md but before
        // durably appending its tool result/transition. Replay or roll back
        // that journal before constructing any new model-visible history.
        self.tools.recover_plan_transactions().await?;

        let mut messages = self.ctx.stores.compaction.active_messages().await?;
        self.reconcile_todo_state(&mut messages).await?;
        let mut primary = None;
        match self.scope.entry_mode {
            TurnEntryMode::PrePersistedInternal { consume_inbox } => {
                if consume_inbox && self.ctx.stores.input_inbox.active_turn().is_some() {
                    self.ctx
                        .stores
                        .input_inbox
                        .apply_pending(&self.ctx.stores.store, || {
                            self.ctx.cancel.is_cancelled() || self.ctx.interrupt.is_set()
                        })
                        .await?;
                }
            }
            TurnEntryMode::Human => {
                if self.ctx.stores.input_inbox.active_turn().is_some() {
                    self.ctx
                        .stores
                        .input_inbox
                        .apply_pending(&self.ctx.stores.store, || {
                            self.ctx.cancel.is_cancelled() || self.ctx.interrupt.is_set()
                        })
                        .await?;
                    if human {
                        primary = self.ctx.stores.input_inbox.active_primary();
                    }
                } else {
                    self.ctx.stores.store.add_user(user_input).await?;
                }
            }
        }
        let user_input = match primary.as_ref() {
            Some(receipt) if receipt.status == crate::runtime::InputStatus::Applied => {
                self.local
                    .current_user_input
                    .clone_from(&receipt.input.text);
                receipt.input.text.as_str()
            }
            Some(_) => {
                self.ctx.io.display.render_stop("interrupted");
                return Ok((TurnDecision::Interrupted, Vec::new()));
            }
            None => user_input,
        };
        if self.scope.count_as_user_turn {
            self.ctx.stores.stats.record_turn().await;
            self.ctx.log_event(crate::events::EventLog::UserInput {
                version: None,
                content: user_input.to_string(),
            });
        }

        let mut turn = 0;
        let mut effects = Vec::new();
        if human && let Some((name, argument)) = crate::tools::web::command(user_input) {
            let decision = self.run_web_command(name, argument, &mut effects).await?;
            return Ok((decision, effects));
        }
        let max_turns = self.ctx.max_turns() as usize;

        let (mut system_prompt, mut tools_json) = match self.ensure_prefix().await {
            Ok(prefix) => prefix,
            Err(error) if error.downcast_ref::<TurnInterrupted>().is_some() => {
                self.ctx.io.display.render_stop("interrupted");
                return Ok((TurnDecision::Interrupted, effects));
            }
            Err(error) => return Err(error),
        };
        messages = self.ctx.stores.compaction.active_messages().await?;

        // Every user turn owns a fresh format window; compaction never clears
        // it and a sub-agent executor owns its own. State stays in memory.
        let recovery_policy = self.ctx.config.llm_recovery;
        let mut format_window = format_recovery::FormatRecoveryWindow::new(
            recovery_policy.format_window_size,
            recovery_policy.format_max_errors,
        );

        while turn < max_turns {
            if self.ctx.cancel.is_cancelled() || self.ctx.interrupt.is_set() {
                self.ctx.io.display.render_stop("interrupted");
                return Ok((TurnDecision::Interrupted, effects));
            }
            if self.scope.entry_mode.consumes_inbox()
                && self
                    .ctx
                    .stores
                    .input_inbox
                    .apply_pending(&self.ctx.stores.store, || {
                        self.ctx.cancel.is_cancelled() || self.ctx.interrupt.is_set()
                    })
                    .await?
                    > 0
            {
                messages = self.ctx.stores.compaction.active_messages().await?;
            }
            if self.ctx.cancel.is_cancelled() || self.ctx.interrupt.is_set() {
                self.ctx.io.display.render_stop("interrupted");
                return Ok((TurnDecision::Interrupted, effects));
            }
            turn += 1;
            self.local.round = turn as u32;
            self.local.round_ephemeral_blocks.clear();

            // 一个 round = 一个逻辑请求：绝对期限在 round 入口创建，stream、overflow
            // 收缩与它们的摘要请求都共享；`request_timeout_secs` 未配置时为 None。
            let round_deadline = self.ctx.config.llm_recovery.request_deadline();

            let mut projection = match self
                .prepare_request(
                    &mut messages,
                    &mut system_prompt,
                    &mut tools_json,
                    round_deadline,
                )
                .await
            {
                Ok(projection) => projection,
                Err(error) if error.downcast_ref::<TurnInterrupted>().is_some() => {
                    // Cancellation during request preparation (including a
                    // prefix snapshot commit waiting on the event log) keeps
                    // the "interrupted" classification.
                    self.ctx.io.display.render_stop("interrupted");
                    return Ok((TurnDecision::Interrupted, effects));
                }
                Err(error) => return Err(error),
            };

            // provider overflow 的收缩额度只作用于**当前逻辑请求**（本 round）：
            // 长任务里每个 round 都应有自己的恢复机会，不能共享一个终身额度；
            // 次数不再设硬上限（每轮必须严格缩小），总时长由 round 绝对期限约束。
            let mut overflow_shrink_attempts = 0usize;
            // Phase 1: LLM 流式响应（同 round 内可含多次 attempt 重试）
            let stream_output = loop {
                match self
                    .stream_llm_response(&format_window, &projection, round_deadline)
                    .await
                {
                    Ok(output) => break output,
                    Err(error) if error.downcast_ref::<TurnInterrupted>().is_some() => {
                        // 建立阶段的中断必须先于 context-overflow 等
                        // 字符串式识别处理：用户中断不能伪装成网络失败。
                        self.ctx.io.display.render_stop("interrupted");
                        return Ok((TurnDecision::Interrupted, effects));
                    }
                    Err(error) if error.downcast_ref::<ContextOverflowError>().is_some() => {
                        overflow_shrink_attempts += 1;
                        // 被拒请求的完整本地估算与固定前缀开销：可变额度折半作为
                        // 本次更小的目标（固定前缀不参与折半）。
                        let rejected_tokens = projection.estimated_tokens;
                        let prefix_tokens = projection.fixed_tokens;
                        let shrink_target = prefix_tokens
                            .saturating_add(rejected_tokens.saturating_sub(prefix_tokens) / 2);
                        let compacted = match self
                            .try_compact(
                                "overflow",
                                &mut messages,
                                &mut system_prompt,
                                &mut tools_json,
                                &projection,
                                round_deadline,
                            )
                            .await
                        {
                            Ok((compacted, _)) => compacted,
                            Err(error)
                                if crate::session::compaction::is_compaction_interrupted(
                                    &error,
                                ) =>
                            {
                                self.ctx.io.display.render_stop("interrupted");
                                return Ok((TurnDecision::Interrupted, effects));
                            }
                            // 共享期限耗尽不可转应急：直接以主请求终态 timeout 结束。
                            Err(error)
                                if crate::session::compaction::is_compaction_deadline_expired(
                                    &error,
                                ) =>
                            {
                                return Err(error);
                            }
                            Err(error)
                                if crate::session::compaction::is_summary_unavailable(&error) =>
                            {
                                let reason =
                                    crate::session::compaction::summary_unavailable_reason(&error)
                                        .unwrap_or("unavailable");
                                self.ctx.io.display.render_info(&format!(
                                    "Context summary unavailable ({reason}); falling back to an emergency checkpoint."
                                ));
                                false
                            }
                            Err(error) => return Err(error),
                        };
                        if compacted {
                            self.ctx.io.display.render_info(
                                "Context summary committed; verifying the request actually shrank.",
                            );
                            let projected_messages = project_messages_with_ephemeral(
                                &messages,
                                &self.local.round_ephemeral_blocks,
                            );
                            projection =
                                Arc::new(crate::llm::request::RequestProjection::build_for(
                                    self.ctx.config.replay_scope().as_deref(),
                                    &projected_messages,
                                    &system_prompt,
                                    &tools_json,
                                )?);
                        }
                        // 「完成一次摘要」不等于恢复成功：必须看重新投影后的真实大小。
                        let mut retried_tokens = projection.estimated_tokens;
                        if retried_tokens >= rejected_tokens {
                            // 摘要不可用、没有收益或反而变大时，应急 checkpoint 是唯一
                            // 不依赖 LLM 的缩小手段（按折半目标构造）。
                            let committed = match self
                                .commit_emergency_checkpoint(
                                    "provider_overflow",
                                    &mut messages,
                                    &system_prompt,
                                    &tools_json,
                                    Some(shrink_target),
                                    round_deadline,
                                )
                                .await
                            {
                                Ok(committed) => committed,
                                Err(error)
                                    if crate::session::compaction::is_compaction_interrupted(
                                        &error,
                                    ) =>
                                {
                                    self.ctx.io.display.render_stop("interrupted");
                                    return Ok((TurnDecision::Interrupted, effects));
                                }
                                Err(error) => return Err(error),
                            };
                            if !committed {
                                return Err(error);
                            }
                            let projected_messages = project_messages_with_ephemeral(
                                &messages,
                                &self.local.round_ephemeral_blocks,
                            );
                            projection =
                                Arc::new(crate::llm::request::RequestProjection::build_for(
                                    self.ctx.config.replay_scope().as_deref(),
                                    &projected_messages,
                                    &system_prompt,
                                    &tools_json,
                                )?);
                            retried_tokens = projection.estimated_tokens;
                        }
                        if retried_tokens >= rejected_tokens {
                            // 没有变得更小：再发同样的请求只会再次被拒。
                            return Err(error);
                        }
                        self.ctx.io.display.render_info(&format!(
                            "Context overflow detected; shrank the request ({} -> {} tokens) and retrying (round shrink #{overflow_shrink_attempts}).",
                            rejected_tokens, retried_tokens
                        ));
                    }
                    Err(error) => return Err(error),
                }
            };
            let StreamOutput {
                text,
                thinking,
                mut calls,
                mut stop,
                usage,
                web,
                format_abort,
                had_format_error: stream_format_error,
            } = stream_output;
            let mut had_format_error = stream_format_error;
            // Native web usage aggregates several provider-side inference steps.
            // That sum does not measure the submitted prompt projection.
            let calibratable_usage = if web.is_some() {
                self.ctx.stores.compaction.clear_prompt_usage();
                &None
            } else {
                &usage
            };

            if let Some(detail) = format_abort {
                // Response damage exhausted the format window: the single
                // round-end commit happens here and the turn fails with the
                // stable reason prefix.
                let _ = format_window.commit(true);
                self.ctx.io.display.render_error(&detail);
                return Ok((
                    TurnDecision::Failed {
                        reason: TurnFailureReason::FormatRecoveryExhausted,
                        detail,
                    },
                    effects,
                ));
            }

            if self.ctx.cancel.is_cancelled() || self.ctx.interrupt.is_set() {
                self.ctx.io.display.render_stop("interrupted");
                return Ok((TurnDecision::Interrupted, effects));
            }

            // Phase 1b: 从 thinking/text 回收漏报的工具调用
            let recovered_calls;
            (calls, recovered_calls) = self.scavenge_calls(&thinking, &text, calls);
            // Enforce the boundary even for custom providers and wrapped calls.
            if self.curator_final_round() && !calls.is_empty() && stop != "interrupted" {
                self.record_discarded_usage(&usage).await;
                return Ok((
                    TurnDecision::Failed {
                        reason: TurnFailureReason::ProviderStopped,
                        detail: "curator final round rejected tool calls".into(),
                    },
                    effects,
                ));
            }
            if recovered_calls
                && !calls.is_empty()
                && matches!(stop.as_str(), "end_turn" | "stop" | "done")
            {
                stop = "tool_use".into();
            }

            // 结束判定顺序（不能只看 finish_reason）：拒绝 → 截断 →
            // 调用身份 → 可配对调用 → 无调用完成/不可确认。
            let kind = if stop == "interrupted" {
                RoundKind::Interrupted
            } else if is_terminal_stop(&stop) {
                RoundKind::Terminal
            } else if is_truncated_stop(&stop) {
                RoundKind::Truncated
            } else if let Some(reason) = validate_tool_call_identity(&calls) {
                RoundKind::IdentityInvalid(reason)
            } else if !calls.is_empty() {
                RoundKind::ConsumeCalls
            } else if matches!(stop.as_str(), "end_turn" | "stop" | "done") && !text.is_empty() {
                RoundKind::Complete
            } else {
                RoundKind::Unconfirmed
            };

            // Round body: persist/execute and compute this round's window
            // outcome. No branch continues on its own — the single round tail
            // below settles the window, runs the branch decisions and only then
            // refreshes the history.
            let window_error = match &kind {
                RoundKind::Interrupted => {
                    self.ctx.io.display.render_stop("interrupted");
                    return Ok((TurnDecision::Interrupted, effects));
                }
                RoundKind::Terminal => {
                    // Terminal stop: explicit provider error/refusal — the candidate
                    // calls never execute and the content is never re-prompted
                    // as a "format error".
                    self.persist_assistant(&text, &thinking, &[], &usage, web.as_ref())
                        .await?;
                    self.record_agent_calibration(calibratable_usage);
                    self.local.final_text.push_str(&text);
                    self.local.final_thinking.push_str(&thinking);
                    self.ctx.io.display.render_stop(&stop);
                    return Ok((
                        TurnDecision::Failed {
                            reason: TurnFailureReason::ProviderStopped,
                            detail: format!("stop: {stop}"),
                        },
                        effects,
                    ));
                }
                RoundKind::Truncated => {
                    // Truncated candidate: discarded as a whole
                    // (text and every call, however complete it looks). Only
                    // the provider bill remains.
                    self.record_discarded_usage(&usage).await;
                    let mut diagnostic = format!(
                        "<output-truncated>The previous response hit the output limit (stop: {}). Continue with one smaller, focused step.",
                        truncate_str(&stop, 80)
                    );
                    // DeepSeek looks for links in the last user message. Repeat
                    // the read targets in this feedback while discarding the
                    // truncated assistant candidate and its replay payload.
                    if let Some(web) = &web {
                        let urls = web.read_link_urls();
                        if !urls.is_empty() {
                            diagnostic.push_str("\nLinks from the original request:\n");
                            diagnostic.push_str(&urls.join("\n"));
                            diagnostic.push('\n');
                        }
                    }
                    diagnostic.push_str("</output-truncated>");
                    self.ctx.stores.store.add_runtime_user(&diagnostic).await?;
                    true
                }
                RoundKind::IdentityInvalid(reason) => {
                    // Identity-invalid batch: cannot be paired
                    // reliably. Drop every call; never write an illegal tool
                    // call or invent results for it.
                    self.persist_assistant(&text, &thinking, &[], &usage, web.as_ref())
                        .await?;
                    self.record_agent_calibration(calibratable_usage);
                    self.local.final_text.push_str(&text);
                    self.local.final_thinking.push_str(&thinking);
                    let diagnostic = format!(
                        "<tool-call-format-error>The previous response could not be executed: {reason}. No tool was run. Resend the intended tool call(s) with an explicit tool name and one unique id per call.</tool-call-format-error>"
                    );
                    self.ctx.stores.store.add_runtime_user(&diagnostic).await?;
                    true
                }
                RoundKind::Unconfirmed => {
                    // Unconfirmed response: empty/thinking-only body, tool_calls without
                    // calls, or empty/unknown reason — never a silent empty
                    // success, never a text-bearing "success" either.
                    self.persist_assistant(&text, &thinking, &[], &usage, web.as_ref())
                        .await?;
                    self.record_agent_calibration(calibratable_usage);
                    self.local.final_text.push_str(&text);
                    self.local.final_thinking.push_str(&thinking);
                    let diagnostic = format!(
                        "<incomplete-response>The previous assistant response could not be confirmed as complete (stop reason: {:?}, no tool calls). State the next step explicitly or resend the intended tool call(s).</incomplete-response>",
                        truncate_str(&stop, 80)
                    );
                    self.ctx.stores.store.add_runtime_user(&diagnostic).await?;
                    true
                }
                RoundKind::Complete => {
                    self.persist_assistant(&text, &thinking, &[], &usage, web.as_ref())
                        .await?;
                    self.record_agent_calibration(calibratable_usage);
                    self.local.final_text.push_str(&text);
                    self.local.final_thinking.push_str(&thinking);
                    had_format_error
                }
                RoundKind::ConsumeCalls => {
                    self.persist_assistant(&text, &thinking, &calls, &usage, web.as_ref())
                        .await?;
                    self.record_agent_calibration(calibratable_usage);
                    self.local.final_text.push_str(&text);
                    self.local.final_thinking.push_str(&thinking);
                    // Formal ToolCall display/events are deferred to the
                    // accepted response: discarded candidates never
                    // surface as executed calls.
                    self.announce_tool_calls(&calls);
                    // Real tool results are persisted before the single
                    // round-end window commit: an exhausted format budget
                    // must not roll back legal side effects.
                    let (tool_format_error, _) = self
                        .execute_tools_inner(calls, belief.as_deref_mut(), &mut effects)
                        .await?;
                    had_format_error |= tool_format_error;
                    if self.ctx.cancel.is_cancelled() || self.ctx.interrupt.is_set() {
                        self.ctx.io.display.render_stop("interrupted");
                        return Ok((TurnDecision::Interrupted, effects));
                    }
                    had_format_error
                }
            };

            // Single round tail: one window slot, then the branch
            // decisions (which may append a todo reminder or `[trajectory]`
            // evidence), then a history refresh AFTER every append so the next
            // request sees diagnostics, tool results and injected state alike.
            if format_window.commit(window_error) {
                return Ok((
                    TurnDecision::Failed {
                        reason: TurnFailureReason::FormatRecoveryExhausted,
                        detail: self.format_exhausted_reason(),
                    },
                    effects,
                ));
            }
            if let Some(stop_when) = &self.scope.stop_when {
                if stop_when() {
                    return Ok((TurnDecision::Stop, effects));
                }
                if matches!(kind, RoundKind::Complete)
                    && let Some(prompt) = &self.scope.continue_prompt_when_not_stopped
                {
                    self.ctx.stores.store.add_runtime_user(prompt).await?;
                }
                messages = self.ctx.stores.compaction.active_messages().await?;
                continue;
            }
            match &kind {
                RoundKind::ConsumeCalls => {
                    let signal_enabled = self.ctx.config.signal_policy.enabled();
                    if let Some(decision) = self
                        .decide_signal_recovery(signal_enabled, belief.as_deref_mut())
                        .await?
                    {
                        return Ok((decision, effects));
                    }
                }
                RoundKind::Complete => {
                    if let Some(decision) = self
                        .decide_next(&stop, belief.as_deref_mut(), turn >= max_turns)
                        .await?
                    {
                        let should_stop = decision != TurnDecision::Stop
                            || !self.scope.entry_mode.consumes_inbox()
                            || self.ctx.stores.input_inbox.close_if_empty();
                        if should_stop {
                            if decision == TurnDecision::Stop {
                                self.ctx.io.display.render_stop(&stop);
                            }
                            return Ok((decision, effects));
                        }
                    }
                }
                _ => {}
            }
            messages = self.ctx.stores.compaction.active_messages().await?;
        }

        Ok((TurnDecision::MaxTurnsExceeded, effects))
    }

    /// Stable terminal reason for an exhausted format window.
    fn format_exhausted_reason(&self) -> String {
        let policy = self.ctx.config.llm_recovery;
        format!(
            "format_recovery_exhausted: more than {} format error(s) within the last {} round(s)",
            policy.format_max_errors, policy.format_window_size
        )
    }

    /// Update the provider prompt-usage calibration baseline for a finally
    /// accepted response. Session stats are recorded by `persist_assistant`;
    /// calibration must not be fed by discarded candidates.
    fn record_agent_calibration(&self, usage: &Option<UsageEvent>) {
        if let Some(usage) = usage {
            self.ctx.stores.compaction.record_agent_usage(usage);
        }
    }

    /// Bill a discarded candidate: the provider bill still stands, but it must
    /// not calibrate later requests or dilute the format window.
    async fn record_discarded_usage(&self, usage: &Option<UsageEvent>) {
        if let Some(usage) = usage {
            self.ctx.stores.stats.record_usage(usage).await;
        }
    }
}

/// End-decision shape for one accepted candidate.
enum RoundKind {
    Interrupted,
    Terminal,
    Truncated,
    IdentityInvalid(String),
    ConsumeCalls,
    Complete,
    Unconfirmed,
}

/// Explicit provider refusal/error stop reasons: report plainly, never induce a
/// resend as a format error.
fn is_terminal_stop(stop: &str) -> bool {
    matches!(stop, "content_filter" | "error")
}

fn is_truncated_stop(stop: &str) -> bool {
    matches!(stop, "length" | "max_tokens")
}

/// The whole candidate tool batch is unusable when calls cannot be paired
/// reliably: missing name, missing id, or duplicate ids.
fn validate_tool_call_identity(calls: &[ToolCallEvent]) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    for call in calls {
        if call.name.is_empty() {
            let id = if call.id.is_empty() {
                "(no id)"
            } else {
                &call.id
            };
            let detail = match &call.parse_error {
                Some(error) => format!(" (the payload is unparsable: {error})"),
                None => String::new(),
            };
            return Some(format!(
                "a candidate tool call ({id}) is missing a tool name{detail}"
            ));
        }
        if call.id.is_empty() {
            return Some(format!("tool call '{}' is missing a call id", call.name));
        }
        if !seen.insert(call.id.as_str()) {
            return Some(format!("tool call id '{}' appears more than once", call.id));
        }
    }
    None
}

#[cfg(test)]
use crate::llm::recovery::is_context_overflow_message;

pub(crate) fn positive_duration(seconds: i32) -> Option<Duration> {
    (seconds > 0).then(|| Duration::from_secs(seconds as u64))
}

fn blocked_by_signal_recovery(
    call: ToolCallEvent,
    content: String,
) -> crate::tools::runner::ToolExecution {
    crate::tools::runner::ToolExecution {
        tool_use_id: call.id,
        tool_name: call.name,
        tool_args: call.fields,
        content,
        conv_content: String::new(),
        spawns_sub_agent: false,
        sub_agent_prompt: None,
        sub_agent_fork: false,
        sub_agent_label: None,
        sub_agent_model: None,
        exit_code: None,
        status: crate::tools::metadata::ToolStatus::Blocked(
            crate::tools::metadata::ToolBlocker::RecoveryGuard,
        ),
        result_kind: crate::tools::metadata::ToolResultKind::Control,
        presentation: None,
        artifacts: Vec::new(),
        signals: Vec::new(),
        failure_source: None,
        plan_command: None,
        context_view_command: None,
        needs_finalization: false,
        state_metadata: None,
        image_attachment: None,
        extra_image_attachments: Vec::new(),
        todo_advanced: false,
        edited_paths: Vec::new(),
        policy_effects: Vec::new(),
        started_at_ms: None,
        duration_ms: None,
    }
}

#[cfg(test)]
#[path = "turn_tests.rs"]
mod tests;
