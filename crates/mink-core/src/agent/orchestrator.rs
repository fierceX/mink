use crate::agent::belief::BeliefTracker;
use crate::agent::failure::{TurnFailureReason, classify_turn_error};
use crate::agent::turn::{TurnDecision, TurnEffect, TurnExecutor};
use crate::context::AgentSharedContext;
use crate::errors;
use crate::session::usage::{UsageRecord, UsageSummary};
use anyhow::Result;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};

/// OrchActor is the central orchestrator: receives user inputs,
/// dispatches them to TurnExecutor, and manages the lifecycle.
pub struct OrchActor {
    ctx: Arc<AgentSharedContext>,
    cmd_rx: mpsc::UnboundedReceiver<OrchCmd>,
    belief: BeliefTracker,
    forced_model: Option<String>,
}

pub(crate) struct InternalTurnExecution {
    pub request: crate::runtime::ext::InternalTurnRequest,
}

/// Commands received by the orchestrator.
pub enum OrchCmd {
    UserInput {
        input: String,
        internal: Option<Box<InternalTurnExecution>>,
        turn_id: crate::runtime::TurnId,
        emitter: std::sync::Arc<crate::runtime::TurnEventEmitter>,
        done: oneshot::Sender<TurnRunResult>,
    },
    RunScopedInternalTurn {
        permit: crate::runtime::ext::TurnPermit,
        request: Box<crate::runtime::ext::InternalTurnRequest>,
        done: oneshot::Sender<anyhow::Result<TurnRunResult>>,
    },
    SetModel {
        model: String,
        done: oneshot::Sender<anyhow::Result<crate::runtime::ModelSwitchOutcome>>,
    },
    Compact {
        done: oneshot::Sender<anyhow::Result<crate::runtime::CompactOutcome>>,
    },
}

#[derive(Debug, Clone)]
pub struct TurnRunResult {
    pub billing_turn_id: String,
    pub status: TurnStatus,
    pub failure: Option<TurnFailureReason>,
    pub tool_call_count: u32,
    pub tool_error_count: u32,
    pub error: Option<String>,
    pub usage_records: Vec<UsageRecord>,
    pub usage: UsageSummary,
    pub text: String,
    pub thinking: String,
    pub start_seq: usize,
    pub end_seq: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Ok,
    Failed,
    Interrupted,
    MaxTurnsExceeded,
}

impl TurnStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TurnStatus::Ok => "ok",
            TurnStatus::Failed => "failed",
            TurnStatus::Interrupted => "interrupted",
            TurnStatus::MaxTurnsExceeded => "max_turns_exceeded",
        }
    }
}

impl TurnRunResult {
    pub fn failed(error: impl Into<String>) -> Self {
        Self::failed_with(TurnFailureReason::Internal, error)
    }

    pub fn failed_with(reason: TurnFailureReason, error: impl Into<String>) -> Self {
        Self {
            billing_turn_id: String::new(),
            status: TurnStatus::Failed,
            failure: Some(reason),
            tool_call_count: 0,
            tool_error_count: 0,
            error: Some(error.into()),
            usage_records: Vec::new(),
            usage: UsageSummary::default(),
            text: String::new(),
            thinking: String::new(),
            start_seq: 0,
            end_seq: 0,
        }
    }

    pub(crate) fn from_decision(decision: &TurnDecision, executor: &TurnExecutor) -> Self {
        let (status, failure, error) = match decision {
            TurnDecision::Stop => (TurnStatus::Ok, None, None),
            TurnDecision::Interrupted => (
                TurnStatus::Interrupted,
                None,
                Some("interrupted".to_string()),
            ),
            TurnDecision::MaxTurnsExceeded => (
                TurnStatus::MaxTurnsExceeded,
                Some(TurnFailureReason::MaxTurnsExceeded),
                Some("max_turns exhausted before end_turn".to_string()),
            ),
            TurnDecision::Failed { reason, detail } => {
                (TurnStatus::Failed, Some(*reason), Some(detail.clone()))
            }
        };
        Self {
            billing_turn_id: String::new(),
            status,
            failure,
            tool_call_count: executor.tool_call_count(),
            tool_error_count: executor.tool_error_count(),
            error,
            usage_records: Vec::new(),
            usage: UsageSummary::default(),
            text: executor.text().to_string(),
            thinking: executor.thinking().to_string(),
            start_seq: 0,
            end_seq: 0,
        }
    }
}

impl OrchActor {
    async fn append_internal_turn_row(
        &self,
        req: &crate::runtime::ext::InternalTurnRequest,
    ) -> anyhow::Result<()> {
        let mut meta = match &req.metadata {
            serde_json::Value::Object(map) => map.clone(),
            _ => serde_json::Map::new(),
        };
        meta.insert("internal".into(), serde_json::Value::Bool(true));
        meta.insert(
            "source".into(),
            serde_json::Value::String(req.source_tag.clone()),
        );
        let message = serde_json::json!({
            "role": "user",
            "content": req.content,
            "_mink": serde_json::Value::Object(meta),
        });
        self.ctx
            .stores
            .store
            .append_runtime_message_durable(message)
            .await
    }
}

impl OrchActor {
    /// 当前活跃投影（含即将出现的 TodoSync）是否超过主请求输入预算。
    async fn projection_over_budget(
        ctx: &AgentSharedContext,
        shape: crate::session::compaction::MainRequestShape<'_>,
    ) -> Result<bool> {
        let limit = crate::session::compaction::request_input_limit(&ctx.config);
        if limit == usize::MAX {
            return Ok(false);
        }
        let projected = ctx.stores.compaction.active_messages().await?;
        let snapshot = ctx.stores.todo_store.snapshot();
        let todo_candidate = crate::agent::compactor::todo_candidate_state(ctx, &snapshot);
        let tokens = crate::session::compaction::estimate_candidate_tokens(
            shape,
            &projected,
            todo_candidate.as_ref(),
        )?;
        Ok(tokens > limit)
    }
}

impl OrchActor {
    pub fn new(ctx: Arc<AgentSharedContext>, cmd_rx: mpsc::UnboundedReceiver<OrchCmd>) -> Self {
        let (window, alpha, beta) = (
            ctx.config.signal.window_size,
            ctx.config.signal.alpha_prior,
            ctx.config.signal.beta_prior,
        );
        Self {
            ctx,
            cmd_rx,
            belief: BeliefTracker::new_with_priors(window, alpha, beta),
            forced_model: None,
        }
    }

    /// Run the orchestrator loop until shutdown.
    pub async fn run(mut self) -> Result<()> {
        loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => match cmd {
                    Some(OrchCmd::UserInput {
                        input,
                        internal,
                        turn_id,
                        emitter,
                        done,
                    }) => {
                        emitter.emit(crate::runtime::AgentEventKind::TurnStarted);
                        self.ctx.log_event(crate::events::EventLog::RuntimeTurnStarted {
                            turn_id: turn_id.to_string(),
                        });
                        let started_at = Instant::now();
                        let started_at_rfc3339 = crate::session::stats::chrono_now_rfc3339();
                        let start_seq = self
                            .ctx
                            .stores
                            .store
                            .committed_len()
                            .await
                            .unwrap_or(0);
                        let fallback_user = internal
                            .as_deref()
                            .map(|exec| exec.request.content.clone())
                            .unwrap_or_else(|| input.clone());
                        let prepared = match &internal {
                            Some(exec) => self.append_internal_turn_row(&exec.request).await,
                            None => Ok(()),
                        };
                        let mut result = match prepared {
                            Ok(()) => self.handle_user_input(input, internal.as_deref()).await,
                            Err(error) => {
                                let finish_error = self.ctx.stores.input_inbox.finish().err();
                                TurnRunResult::failed_with(
                                    TurnFailureReason::Persistence,
                                    match finish_error {
                                        Some(finish) => format!("{error:#}; inbox settlement failed: {finish:#}"),
                                        None => format!("{error:#}"),
                                    },
                                )
                            }
                        };
                        result.start_seq = start_seq;
                        result.end_seq = self
                            .ctx
                            .stores
                            .store
                            .committed_len()
                            .await
                            .unwrap_or(start_seq);
                        let result = self
                            .run_internal_settlement(internal.as_deref(), result)
                            .await;
                        let elapsed_ms = started_at.elapsed().as_millis() as u64;
                        crate::session::turns::append_turn_projection(
                            &self.ctx,
                            crate::session::turns::TurnProjectionSpec {
                                billing_turn_id: result.billing_turn_id.clone(),
                                started_at: started_at_rfc3339,
                                completed_at: crate::session::stats::chrono_now_rfc3339(),
                                elapsed_ms,
                                internal: internal.is_some(),
                                status: result.status,
                                fallback_user,
                                fallback_assistant: result.text.clone(),
                                tool_call_count: Some(result.tool_call_count),
                                tool_error_count: Some(result.tool_error_count),
                                start_seq: result.start_seq,
                                end_seq: result.end_seq,
                            },
                        )
                        .await;
                        self.log_turn_final(&result, elapsed_ms).await;
                        let _ = done.send(result);
                    }
                    Some(OrchCmd::RunScopedInternalTurn { request, done, permit }) => {
                        let result = self.handle_scoped_internal_turn(*request).await;
                        drop(permit);
                        let _ = done.send(result);
                    }
                    Some(OrchCmd::SetModel { model, done }) => {
                        let result = self.handle_model_command(&model).await;
                        let _ = done.send(result);
                    }
                    Some(OrchCmd::Compact { done }) => {
                        let outcome = match self.handle_compact().await {
                            Ok(outcome) => Ok(outcome),
                            Err(error) => {
                                // 失败只交付一次原始诊断：可恢复错误与取消不再结束 actor；
                                // 闩锁会话由 handle_compact 入口检查拒绝后续命令。
                                self.ctx.log_event(crate::events::EventLog::Compact {
                                    version: Some(2),
                                    trigger: crate::events::compaction_trigger::MANUAL.into(),
                                    result: format!("failed: {error:#}"),
                                });
                                self.ctx.io.display.render_error(&format!("Compact failed: {error}"));
                                Err(error)
                            }
                        };
                        self.ctx.io.display.render_stop("end_turn");
                        if let Err(error) = self.ctx.flush_event_log().await {
                            self.ctx
                                .io.display
                                .render_error(&format!("Event log flush failed: {error}"));
                        }
                        let _ = done.send(outcome);
                    }
                    None => break,
                },
                _ = self.ctx.cancel.cancelled() => {
                    self.ctx.io.display.render_info("Shutting down...");
                    break;
                }
            }
        }

        if let Err(error) = self.ctx.flush_event_log().await {
            self.ctx
                .io
                .display
                .render_error(&format!("Event log flush failed: {error}"));
        }
        let _ = self.ctx.stores.stats.flush().await;
        Ok(())
    }

    /// Manual compaction as a self-contained operation: the actor loop only
    /// receives the command, delivers the result exactly once and keeps
    /// running. Recoverable failures and cancellations reach the caller with
    /// their original diagnostic; a latched session refuses new work here
    /// (before any prefix/history/LLM access) instead of dying with a
    /// channel-closed error.
    async fn handle_compact(&mut self) -> Result<crate::runtime::CompactOutcome> {
        self.ctx.stores.persistence_fault.check()?;
        self.ctx.io.display.render_info("Compressing...");
        let active_model = self.resolve_active();

        // manual 与每次真实请求同源：无条件经唯一的 PrefixManager 获取前缀形状
        // （缓存命中校验、依赖指纹与宿主 PrefixSource 都在其中）。前缀失败原样
        // 返回调用方，不得降级为“无预算验收”继续压缩。
        let (system_prompt, tools) = crate::agent::prefix::PrefixManager::new(self.ctx.clone())
            .ensure()
            .await
            .map_err(|error| {
                // 前缀构建阶段的取消/中断与压缩中断同义（沿用既有错误文案）。
                if error
                    .downcast_ref::<crate::agent::turn::TurnInterrupted>()
                    .is_some()
                {
                    crate::session::compaction::CompactionInterrupted::error()
                } else {
                    error
                }
            })?;
        let shape = crate::session::compaction::MainRequestShape {
            system_prompt: &system_prompt,
            tools: &tools,
            openai_tools: None,
        };
        let target = crate::llm::client::LlmModelTarget::new(
            &active_model.actual,
            active_model.alias.as_deref(),
        );
        let todo_snapshot = self.ctx.stores.todo_store.snapshot();
        let todo_candidate =
            crate::agent::compactor::todo_candidate_state(&self.ctx, &todo_snapshot);
        // manual 不传伪 0：用与真实请求同源的投影估算本次输入（含预演 TodoSync），
        // 否则「已超预算」永远不会启用 degraded 切点，也不会收紧尾部。
        let projected = self.ctx.stores.compaction.active_messages().await?;
        let context_tokens = crate::session::compaction::estimate_candidate_tokens(
            shape,
            &projected,
            todo_candidate.as_ref(),
        )?;
        let mut result = self
            .ctx
            .stores
            .compaction
            .evaluate_and_compact_with_prefix(
                crate::events::compaction_trigger::MANUAL,
                context_tokens,
                target,
                None,
                None,
                // manual 不在某个用户输入内：不携带本轮序号，也不带
                // 当前请求原文（不得伪造）。
                None,
                Some(shape),
                todo_candidate,
            )
            .await;
        // 手动压缩的失败分流与 turn 一致：摘要侧不可用时，投影本来就
        // 超预算就转确定性应急 checkpoint（明确原因），投影仍能发送就返回
        // 清晰的 Skipped，不伪装摘要成功；取消/持久化错误原样传播。
        let mut emergency_committed = false;
        let summary_error = match &result {
            Err(error) if crate::session::compaction::is_summary_unavailable(error) => {
                Some(format!("{error:#}"))
            }
            _ => None,
        };
        {
            let needs_emergency = match &result {
                Ok((compacted, _)) => {
                    !*compacted && Self::projection_over_budget(&self.ctx, shape).await?
                }
                Err(error) if crate::session::compaction::is_summary_unavailable(error) => {
                    Self::projection_over_budget(&self.ctx, shape).await?
                }
                Err(_) => false,
            };
            if needs_emergency {
                let reason = if summary_error.is_some() {
                    "manual_summary_unavailable"
                } else {
                    "manual_projection_over_budget"
                };
                emergency_committed = crate::agent::compactor::commit_emergency_checkpoint(
                    &self.ctx,
                    reason,
                    shape,
                    None,
                    None,
                    // manual 不在某个 round 内：没有共享绝对期限。
                    None,
                    &self.ctx.stores.compaction.active_messages().await?,
                )
                .await?;
                if emergency_committed {
                    self.ctx
                        .io
                        .display
                        .render_info("Manual compaction fell back to an emergency checkpoint.");
                    result = Ok((true, "manual emergency checkpoint committed".to_string()));
                }
            }
        }
        if !emergency_committed && let Some(error) = summary_error {
            result = Ok((false, format!("summary unavailable: {error}")));
        }

        match result {
            Ok((true, _reason)) => {
                if let Some(summary) = self.ctx.stores.compaction.read_summary().await {
                    let trimmed = summary.trim();
                    if !trimmed.is_empty() {
                        self.ctx.io.display.render_text(trimmed);
                        if !trimmed.ends_with('\n') {
                            self.ctx.io.display.render_text("\n");
                        }
                    }
                }
                self.refresh_title().await;
                Ok(crate::runtime::CompactOutcome::Compacted { reason: _reason })
            }
            Ok((false, reason)) => {
                self.ctx
                    .io
                    .display
                    .render_info(&format!("Compact skipped: {reason}"));
                // 跳过也要留痕：摘要不可用等失败不能只在终端出现。
                self.ctx.log_event(crate::events::EventLog::Compact {
                    version: Some(2),
                    trigger: crate::events::compaction_trigger::MANUAL.into(),
                    result: format!("skipped: {reason}"),
                });
                Ok(crate::runtime::CompactOutcome::Skipped { reason })
            }
            Err(error) => Err(error),
        }
    }
    async fn handle_user_input(
        &mut self,
        input: String,
        internal: Option<&InternalTurnExecution>,
    ) -> TurnRunResult {
        let human = internal.is_none();
        let (billing_turn_id, own_billing) =
            match internal.and_then(|exec| exec.request.billing_turn_id_override.clone()) {
                Some(id) => (id, false),
                None => (self.ctx.stores.usage.begin_turn(), true),
            };
        if let Some(exec) = internal
            && let Some(hook) = &exec.request.hooks.on_billing_started
            && let Err(error) = hook(&billing_turn_id)
        {
            let _ = self.ctx.stores.input_inbox.finish();
            return self.finish_usage(
                TurnRunResult::failed(format!("turn billing hook failed: {error:#}")),
                &billing_turn_id,
                own_billing,
            );
        }
        // Session-level publish fault: refuse the operation up front instead
        // of requesting the model, touching history or executing tools.
        if let Err(error) = self.ctx.stores.persistence_fault.check() {
            let _ = self.ctx.stores.input_inbox.finish();
            self.ctx.io.display.render_error(&format!("{error:#}"));
            self.refresh_title().await;
            let result = self.finish_usage(
                TurnRunResult::failed_with(TurnFailureReason::Persistence, format!("{error:#}")),
                &billing_turn_id,
                own_billing,
            );
            return result;
        }
        // 跨轮重复失败可累积升级，单次偶然失败自然消退。
        let enable_belief = internal.is_none_or(|exec| exec.request.policy.enable_belief);
        if enable_belief {
            self.belief.decay(self.ctx.config.signal.decay_per_input);
        }
        self.refresh_title().await;
        let scope = internal.map(|exec| {
            crate::agent::turn::TurnExecutionScope::from_internal_request(&exec.request)
        });
        let (model, mut executor) = self.prepare_turn_with_scope(scope);

        let belief_arg = if enable_belief {
            Some(&mut self.belief)
        } else {
            None
        };
        let has_billing_override = internal
            .and_then(|exec| exec.request.billing_turn_id_override.as_ref())
            .is_some();
        let decision = if human {
            executor.execute_human(&input, belief_arg).await
        } else if has_billing_override {
            self.ctx
                .stores
                .usage
                .with_billing_scope(
                    billing_turn_id.clone(),
                    executor.execute(&input, belief_arg),
                )
                .await
        } else {
            executor.execute(&input, belief_arg).await
        };
        let result = match decision {
            Ok((decision, effects)) => {
                self.post_process_turn(decision, effects, &executor, &model)
                    .await
            }
            Err(e) => self.handle_turn_error(e, &executor, &model).await,
        };

        let mut result = result;
        if let Err(error) = self.ctx.stores.input_inbox.finish() {
            result.status = TurnStatus::Failed;
            result.failure = Some(TurnFailureReason::Persistence);
            result.error = Some(format!("{error:#}"));
        }
        let result = self.finish_usage(result, &billing_turn_id, own_billing);
        self.refresh_title().await;
        result
    }

    async fn handle_scoped_internal_turn(
        &mut self,
        request: crate::runtime::ext::InternalTurnRequest,
    ) -> anyhow::Result<TurnRunResult> {
        self.ctx.stores.persistence_fault.check()?;
        let started_at = Instant::now();
        let started_at_rfc3339 = crate::session::stats::chrono_now_rfc3339();
        let start_seq = self.ctx.stores.store.committed_len().await?;
        self.append_internal_turn_row(&request).await?;
        let (billing_turn_id, own_billing) = match request.billing_turn_id_override.clone() {
            Some(id) => (id, false),
            None => (self.ctx.stores.usage.begin_turn(), true),
        };
        if let Some(hook) = &request.hooks.on_billing_started
            && let Err(error) = hook(&billing_turn_id)
        {
            let mut run_result = self.finish_usage(
                TurnRunResult::failed(format!("turn billing hook failed: {error:#}")),
                &billing_turn_id,
                own_billing,
            );
            run_result.start_seq = start_seq;
            run_result.end_seq = self
                .ctx
                .stores
                .store
                .committed_len()
                .await
                .unwrap_or(start_seq);
            let run_result = self
                .run_before_final_hook(request.hooks.on_before_final.as_ref(), run_result)
                .await;
            let elapsed_ms = started_at.elapsed().as_millis() as u64;
            self.log_turn_final(&run_result, elapsed_ms).await;
            return Ok(run_result);
        }
        if request.policy.enable_belief {
            self.belief.decay(self.ctx.config.signal.decay_per_input);
        }
        let scope = crate::agent::turn::TurnExecutionScope::from_internal_request(&request);
        let (model, mut executor) = self.prepare_turn_with_scope(Some(scope));
        let belief_arg = request.policy.enable_belief.then_some(&mut self.belief);
        let exec_result = self
            .ctx
            .stores
            .usage
            .with_billing_scope(
                billing_turn_id.clone(),
                executor.execute(&request.content, belief_arg),
            )
            .await;
        let mut run_result = match exec_result {
            Ok((decision, effects)) => {
                self.post_process_turn(decision, effects, &executor, &model)
                    .await
            }
            Err(error) => self.handle_turn_error(error, &executor, &model).await,
        };
        run_result.start_seq = start_seq;
        run_result.end_seq = self
            .ctx
            .stores
            .store
            .committed_len()
            .await
            .unwrap_or(start_seq);
        let run_result = self.finish_usage(run_result, &billing_turn_id, own_billing);
        let run_result = self
            .run_before_final_hook(request.hooks.on_before_final.as_ref(), run_result)
            .await;
        let elapsed_ms = started_at.elapsed().as_millis() as u64;
        crate::session::turns::append_turn_projection(
            &self.ctx,
            crate::session::turns::TurnProjectionSpec {
                billing_turn_id: run_result.billing_turn_id.clone(),
                started_at: started_at_rfc3339,
                completed_at: crate::session::stats::chrono_now_rfc3339(),
                elapsed_ms,
                internal: true,
                status: run_result.status,
                fallback_user: request.content,
                fallback_assistant: run_result.text.clone(),
                tool_call_count: Some(run_result.tool_call_count),
                tool_error_count: Some(run_result.tool_error_count),
                start_seq: run_result.start_seq,
                end_seq: run_result.end_seq,
            },
        )
        .await;
        self.log_turn_final(&run_result, elapsed_ms).await;
        Ok(run_result)
    }

    async fn run_internal_settlement(
        &self,
        internal: Option<&InternalTurnExecution>,
        result: TurnRunResult,
    ) -> TurnRunResult {
        self.run_before_final_hook(
            internal.and_then(|exec| exec.request.hooks.on_before_final.as_ref()),
            result,
        )
        .await
    }

    async fn run_before_final_hook(
        &self,
        hook: Option<&crate::runtime::internal_turn::TurnSettlementHook>,
        mut result: TurnRunResult,
    ) -> TurnRunResult {
        let Some(hook) = hook else {
            return result;
        };
        let ctx = crate::runtime::ext::TurnSettlementContext {
            billing_turn_id: result.billing_turn_id.clone(),
            status: result.status,
            failure: result.failure,
            error: result.error.clone(),
            text: result.text.clone(),
            usage_records: result.usage_records.clone(),
            interrupted_without_runtime_cancel: result.status == TurnStatus::Interrupted
                && !self.ctx.cancel.is_cancelled(),
            start_seq: result.start_seq,
            end_seq: result.end_seq,
        };
        if let Err(error) = hook(ctx).await {
            let error = self.ctx.stores.persistence_fault.raise(
                self.ctx.stores.store.path(),
                format!("internal turn settlement failed: {error:#}"),
            );
            result.status = TurnStatus::Failed;
            result.failure = Some(TurnFailureReason::Persistence);
            result.error = Some(format!("{error:#}"));
        }
        result
    }

    fn finish_usage(
        &self,
        mut result: TurnRunResult,
        billing_turn_id: &str,
        end_turn: bool,
    ) -> TurnRunResult {
        result.billing_turn_id = billing_turn_id.to_string();
        match self.ctx.stores.usage.records_for(billing_turn_id) {
            Ok(records) => {
                result.usage = UsageSummary::from_records(&records);
                result.usage_records = records;
            }
            Err(error) => {
                self.ctx.io.display.render_error(&format!(
                    "Failed to read usage records for turn {billing_turn_id}: {error}"
                ));
            }
        }
        if end_turn {
            self.ctx.stores.usage.end_turn(billing_turn_id);
        }
        result
    }

    fn prepare_turn_with_scope(
        &mut self,
        scope: Option<crate::agent::turn::TurnExecutionScope>,
    ) -> (String, TurnExecutor) {
        let resolved = self.resolve_active();
        *self
            .ctx
            .active_model
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = resolved.clone();

        self.ctx.log_event(crate::events::EventLog::TurnStart {
            model: resolved.actual.clone(),
            model_alias: resolved.alias.clone(),
            belief: self.belief.belief(),
            forced_model: self.forced_model.clone(),
        });

        let model = resolved.actual.clone();
        let executor = match scope {
            Some(scope) => TurnExecutor::for_scope(self.ctx.clone(), resolved, scope),
            None => TurnExecutor::new_for_model(self.ctx.clone(), resolved),
        };
        (model, executor)
    }

    async fn post_process_turn(
        &mut self,
        decision: TurnDecision,
        effects: Vec<TurnEffect>,
        executor: &TurnExecutor,
        model: &str,
    ) -> TurnRunResult {
        for effect in &effects {
            self.ctx.io.display.render_info(effect);
        }

        self.log_turn_tracking(executor, &decision, model);

        if let TurnDecision::Failed { ref detail, .. } = decision
            && detail != "interrupted"
        {
            self.ctx.io.display.render_error(detail);
        }
        if decision == TurnDecision::MaxTurnsExceeded {
            self.ctx
                .io
                .display
                .render_error("max_turns exhausted before end_turn");
        }
        TurnRunResult::from_decision(&decision, executor)
    }

    fn log_turn_tracking(&self, executor: &TurnExecutor, decision: &TurnDecision, model: &str) {
        let decision_str = match decision {
            TurnDecision::Stop => "Stop",
            TurnDecision::Interrupted => "Interrupted",
            TurnDecision::MaxTurnsExceeded => "MaxTurnsExceeded",
            TurnDecision::Failed { .. } => "Failed",
        };
        self.ctx.log_event(crate::events::EventLog::TurnTracking {
            version: None,
            decision: decision_str.into(),
            tool_call_count: executor.tool_call_count(),
            tool_error_count: executor.tool_error_count(),
            belief: self.belief.belief(),
            model: model.into(),
        });
    }

    async fn log_turn_final(&self, result: &TurnRunResult, elapsed_ms: u64) {
        self.ctx.log_event(crate::events::EventLog::TurnFinal {
            billing_turn_id: result.billing_turn_id.clone(),
            status: result.status.as_str().into(),
            failure: result.failure,
            tool_call_count: result.tool_call_count,
            tool_error_count: result.tool_error_count,
            elapsed_ms,
            error: result.error.clone(),
            usage: result.usage.clone(),
        });
        if let Err(error) = self.ctx.flush_event_log().await {
            self.ctx
                .io
                .display
                .render_error(&format!("Event log flush failed: {error}"));
        }
    }

    async fn handle_turn_error(
        &mut self,
        e: anyhow::Error,
        executor: &TurnExecutor,
        model: &str,
    ) -> TurnRunResult {
        let info = errors::classify_anyhow(&e);
        let failure = classify_turn_error(&e);
        let error = format!("{e}");
        self.ctx.log_event(crate::events::EventLog::TurnError {
            error: error.clone(),
            category: format!("{:?}", info.category),
            severity: Some(format!("{:?}", info.severity)),
            belief: Some(self.belief.belief()),
            model: Some(model.into()),
            elapsed_ms: None,
            idle_ms: None,
            failure: Some(failure),
        });
        if info.severity == errors::ErrorSeverity::Fatal {
            self.ctx
                .io
                .display
                .render_error(&format!("Fatal error: {e}"));
        } else {
            self.ctx
                .io
                .display
                .render_error(&format!("Turn execution error: {e}"));
        }
        TurnRunResult {
            billing_turn_id: String::new(),
            status: TurnStatus::Failed,
            failure: Some(failure),
            tool_call_count: executor.tool_call_count(),
            tool_error_count: executor.tool_error_count(),
            error: Some(error),
            usage_records: Vec::new(),
            usage: UsageSummary::default(),
            text: executor.text().to_string(),
            thinking: executor.thinking().to_string(),
            start_seq: 0,
            end_seq: 0,
        }
    }

    async fn refresh_title(&self) {
        let label = self.active_model_label();
        crate::ui::render_title_snapshot(&self.ctx, &label, self.belief.belief()).await;
    }

    async fn handle_model_command(
        &mut self,
        model: &str,
    ) -> anyhow::Result<crate::runtime::ModelSwitchOutcome> {
        let model = model.trim();
        if model.is_empty() {
            self.ctx
                .io
                .display
                .render_error("Model name must not be empty.");
            anyhow::bail!("Model name must not be empty.");
        }
        let mut candidate =
            crate::capabilities::model_capabilities::SessionModelCapabilities::resolve(
                model,
                &self.ctx.config,
                self.ctx.llm_backend.as_ref(),
            );
        use crate::capabilities::model_capabilities::{capabilities_path, save_capabilities};
        use crate::runtime::RuntimeWarningCode as Warning;
        let previous = self.ctx.model_capabilities();
        candidate
            .environment_fingerprint
            .clone_from(&previous.environment_fingerprint);
        let dir = self
            .ctx
            .paths
            .events_path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("missing session directory"))?;
        self.ctx.stores.persistence_fault.check()?;
        save_capabilities(&capabilities_path(dir), &candidate)?;
        let resolved = crate::config::model_resolver(&self.ctx.config).resolve(model);
        {
            let mut active = self
                .ctx
                .active_model
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *self
                .ctx
                .switched_caps
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(candidate.clone()));
            *active = resolved;
        }
        if previous.image_input != candidate.image_input {
            self.ctx.warn(Warning::ModelCapabilitiesChanged);
            self.ctx.warn(Warning::PrefixChanged);
            if !candidate.image_input.supported() {
                self.ctx.warn(Warning::ImageInputUnavailable);
            }
        }
        if model == self.ctx.config.model {
            self.forced_model = None;
        } else {
            self.forced_model = Some(model.to_string());
        }
        self.ctx.stores.compaction.clear_prompt_usage();
        let resolved = self.resolve_active();
        let label = resolved.label;
        self.ctx
            .io
            .display
            .render_info(&format!("Switched to {label} model."));
        // 控制操作没有 turn emitter，标题更新会落入空处；把快照随结果返回，
        // 由 CLI/TUI 适配层自行渲染（不在适配层重新解析模型别名）。
        let stats = crate::ui::title_snapshot(&self.ctx, self.belief.belief()).await;
        self.ctx.io.display.render_title_update(&label, &stats);
        Ok(crate::runtime::ModelSwitchOutcome { label, stats })
    }

    fn resolve_active(&self) -> crate::config::ResolvedModel {
        let requested = if let Some(forced) = self.forced_model.as_deref() {
            forced
        } else {
            &self.ctx.config.model
        };
        crate::config::model_resolver(&self.ctx.config).resolve(requested)
    }

    fn active_model_label(&self) -> String {
        self.resolve_active().label
    }
}

pub fn new_orchestrator(
    ctx: Arc<AgentSharedContext>,
) -> (OrchActor, mpsc::UnboundedSender<OrchCmd>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let actor = OrchActor::new(ctx, cmd_rx);
    (actor, cmd_tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::mock::MockLlmBackend;
    use crate::protocol::{Event, StopEvent, TextEvent};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn billing_turn_id_override_preserves_caller_billing_turn_and_scoped_internal_turn_emits_final()
    -> anyhow::Result<()> {
        let backend = Arc::new(MockLlmBackend::new(
            "flash",
            vec![
                vec![
                    Ok(Event::Text(TextEvent {
                        content: "child ok".into(),
                    })),
                    Ok(Event::Stop(StopEvent {
                        reason: "end_turn".into(),
                    })),
                ],
                vec![
                    Ok(Event::Text(TextEvent {
                        content: "scoped ok".into(),
                    })),
                    Ok(Event::Stop(StopEvent {
                        reason: "end_turn".into(),
                    })),
                ],
            ],
        ));
        let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
            "orch-billing-override",
            |_| {},
            backend,
        )
        .await?;
        let (mut actor, _tx) = new_orchestrator(ctx.clone());

        // 1. handle_user_input with billing_turn_id_override must NOT end the caller's active turn.
        let caller_turn_id = ctx.stores.usage.begin_turn();
        let mut req = crate::runtime::ext::InternalTurnRequest::new("goal_step", "step 1");
        req.billing_turn_id_override = Some(caller_turn_id.clone());
        let exec = InternalTurnExecution { request: req };
        let res = actor.handle_user_input("step 1".into(), Some(&exec)).await;
        assert_eq!(res.billing_turn_id, caller_turn_id);
        assert_eq!(
            ctx.stores.usage.current_billing_turn_id().as_deref(),
            Some(caller_turn_id.as_str()),
            "overridden billing turn must remain active for caller"
        );
        ctx.stores.usage.end_turn(&caller_turn_id);

        // 2. handle_scoped_internal_turn fires billing/settlement hooks, decay, TurnTracking, TurnFinal & flush.
        actor.belief.reset();
        actor.belief.observe(&[crate::guard::collector::Signal {
            kind: crate::guard::collector::SignalKind::ToolError,
            severity: 1.0,
            source_tool: "test".into(),
            exit_code: Some(1),
            matched_pattern: None,
            message: "fail".into(),
        }]);
        let lowered_belief = actor.belief.belief();
        let billing_started = Arc::new(AtomicBool::new(false));
        let before_final = Arc::new(AtomicBool::new(false));
        let bs_flag = billing_started.clone();
        let bf_flag = before_final.clone();
        let mut scoped = crate::runtime::ext::InternalTurnRequest::new("goal_review", "verify");
        scoped.policy.enable_belief = true;
        scoped.hooks.on_billing_started = Some(Arc::new(move |_| {
            bs_flag.store(true, Ordering::SeqCst);
            Ok(())
        }));
        scoped.hooks.on_before_final = Some(Arc::new(move |_| {
            let bf = bf_flag.clone();
            Box::pin(async move {
                bf.store(true, Ordering::SeqCst);
                Ok(())
            })
        }));

        let scoped_res = actor.handle_scoped_internal_turn(scoped).await?;
        assert!(billing_started.load(Ordering::SeqCst));
        assert!(before_final.load(Ordering::SeqCst));
        assert!(
            actor.belief.belief() > lowered_belief,
            "belief.decay must pull lowered belief back toward prior"
        );
        assert!(
            ctx.stores.usage.current_billing_turn_id().is_none(),
            "owned scoped internal turn must end its own billing turn"
        );

        let events_raw = std::fs::read_to_string(&ctx.paths.events_path)?;
        assert!(
            events_raw.contains("\"type\":\"turn_tracking\""),
            "{events_raw}"
        );
        assert!(
            events_raw.contains("\"type\":\"turn_final\""),
            "{events_raw}"
        );
        assert!(
            events_raw.contains(&scoped_res.billing_turn_id),
            "{events_raw}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn handle_model_command_rejects_latched_persistence_fault() -> anyhow::Result<()> {
        let ctx = crate::regression::test_context_for_agent("orch-model-fault").await?;
        let _ = ctx
            .stores
            .persistence_fault
            .raise(&ctx.paths.events_path, "latched fault");
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut actor = OrchActor::new(ctx.clone(), rx);
        let err = actor
            .handle_model_command("deepseek-v4-flash-vision-exp")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("persistence fault"),
            "model switch must fail closed when fault latched: {err:#}"
        );
        Ok(())
    }
}
