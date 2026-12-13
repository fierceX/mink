use super::*;

impl super::TurnExecutor {
    /// 从 thinking/text 中回收漏报的工具调用。
    pub(super) fn scavenge_calls(
        &mut self,
        thinking: &str,
        text: &str,
        mut calls: Vec<ToolCallEvent>,
    ) -> (Vec<ToolCallEvent>, bool) {
        if !self.ctx.llm_backend.supports_wrapped_tool_calls()
            || (thinking.is_empty() && text.is_empty())
        {
            return (calls, false);
        }
        let (scavenged, notes) = crate::repair::scavenge_combined(
            if thinking.is_empty() {
                None
            } else {
                Some(thinking)
            },
            if text.is_empty() { None } else { Some(text) },
            4,
        );
        self.local.scavenge_seq += 1;
        let mut recovered = false;
        for sc in &scavenged {
            let cid = format!("scavenged_{}_{}", self.local.scavenge_seq, calls.len());
            // A candidate whose arguments were declared but could not be parsed
            // (wrapper JSON damage or a `function.arguments` string) is already
            // known-bad: build the degraded candidate directly with the true
            // parse error instead of re-parsing a placeholder.
            if let Some(error) = &sc.parse_error {
                let degraded =
                    crate::sse::toolcall::degraded_tool_call(&sc.name, &cid, &sc.arguments, error);
                let duplicate = calls.iter().any(|c| {
                    c.name == degraded.name && c.storm_identity() == degraded.storm_identity()
                });
                if !duplicate {
                    self.ctx.log_event(crate::events::EventLog::Scavenge {
                        note: format!("recovered damaged tool call {}", sc.name),
                    });
                    calls.push(degraded);
                    recovered = true;
                }
                continue;
            }
            match build_tool_call_event(&sc.name, &cid, &sc.arguments) {
                Ok(call) => {
                    let duplicate = calls.iter().any(|c| {
                        c.name == call.name && c.storm_identity() == call.storm_identity()
                    });
                    if !duplicate {
                        self.ctx.log_event(crate::events::EventLog::Scavenge {
                            note: format!("recovered tool call {}", call.name),
                        });
                        calls.push(call);
                        recovered = true;
                    }
                }
                Err(error) => {
                    // A registered tool name with unusable arguments is a model
                    // format error, not noise: surface the degraded candidate so
                    // the round reports a ModelFormat tool result and feeds the
                    // format window. Plain JSON examples never reach this arm
                    // (scavenge only extracts tool-call shapes).
                    let degraded = crate::sse::toolcall::degraded_tool_call(
                        &sc.name,
                        &cid,
                        &sc.arguments,
                        &format!("{error:#}"),
                    );
                    let duplicate = calls.iter().any(|c| {
                        c.name == degraded.name && c.storm_identity() == degraded.storm_identity()
                    });
                    if !duplicate {
                        self.ctx.log_event(crate::events::EventLog::Scavenge {
                            note: format!("recovered unparsable tool call {}", degraded.name),
                        });
                        calls.push(degraded);
                        recovered = true;
                    }
                }
            }
        }
        for note in &notes {
            self.ctx
                .log_event(crate::events::EventLog::Scavenge { note: note.clone() });
        }
        (calls, recovered)
    }

    /// Formal announcement of accepted tool calls: display and the
    /// `tool_call` event are emitted only after the complete response has been
    /// judged, so a discarded candidate never surfaces as an executed call.
    pub(super) fn announce_tool_calls(&self, calls: &[ToolCallEvent]) {
        for call in calls {
            self.ctx.log_event(crate::events::EventLog::ToolCall {
                version: None,
                name: call.name.clone(),
                id: call.id.clone(),
                input: call.input_json.clone(),
            });
            let summary = build_tool_call_summary(&call.name, &call.fields);
            self.ctx
                .io
                .display
                .render_tool_call(&crate::ui::ToolCallDisplay {
                    tool_use_id: &call.id,
                    tool_name: &call.name,
                    summary: &summary,
                    input: Some(&call.input_json),
                });
        }
    }

    /// Phase 2: 持久化 assistant 消息 + 用量统计。
    pub(super) async fn persist_assistant(
        &self,
        text: &str,
        thinking: &str,
        calls: &[ToolCallEvent],
        usage: &Option<UsageEvent>,
        web: Option<&crate::llm::deepseek_web::DeepSeekWebResponse>,
    ) -> Result<()> {
        self.ctx
            .stores
            .store
            .add_assistant_with_web(text, thinking, calls, web)
            .await?;
        if let Some(web) = web {
            let public = web.public_block();
            for url in public["citations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|citation| citation["url"].as_str())
            {
                self.ctx
                    .io
                    .display
                    .render_info(&format!("[Web source] {url}"));
            }
        }
        if let Some(u) = usage {
            self.ctx.stores.stats.record_usage(u).await;
        }
        Ok(())
    }

    pub(super) async fn run_web_command(
        &mut self,
        name: &str,
        argument: &str,
        effects: &mut Vec<TurnEffect>,
    ) -> Result<TurnDecision> {
        let failure = |detail: String| TurnDecision::Failed {
            reason: TurnFailureReason::WebRetrievalFailed,
            detail,
        };
        if self.ctx.cancel.is_cancelled() || self.ctx.interrupt.is_set() {
            return Ok(TurnDecision::Interrupted);
        }
        if !self.ctx.tools.tool_config.web_client {
            return Ok(failure(
                "Web Search/Fetch is disabled. Check provider.web.client and web.retrieval credentials.".into(),
            ));
        }
        let (tool, field) = if name == "/web-search" {
            ("WebSearch", "query")
        } else {
            ("WebFetch", "url")
        };
        if !self.ctx.tools.tool_surface.has_any_reachable(tool) {
            return Ok(failure(format!(
                "{tool} is unavailable for this provider or host policy"
            )));
        }
        if argument.is_empty() {
            return Ok(failure(format!("Usage: {name} <{field}>")));
        }
        let id = crate::sse::toolcall::unique_call_id("web");
        let input = serde_json::json!({field: argument}).to_string();
        let calls = vec![build_tool_call_event(tool, &id, &input)?];
        let mut tool_context = crate::context::ToolContext::from_shared(&self.ctx);
        tool_context.human_web_command = true;
        self.tools = Arc::new(ToolRunner::new(Arc::new(tool_context)));
        self.ctx.stores.store.add_assistant("", "", &calls).await?;
        self.announce_tool_calls(&calls);
        let (_, results) = self.execute_tools_inner(calls, None, effects).await?;
        if self.ctx.cancel.is_cancelled() || self.ctx.interrupt.is_set() {
            return Ok(TurnDecision::Interrupted);
        }
        let result = results
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("missing web tool result"))?;
        if result.succeeded() {
            self.local.final_text = result.content;
            Ok(TurnDecision::Stop)
        } else {
            Ok(failure(result.content))
        }
    }

    /// 执行一轮中的所有工具调用（Phase 3）。
    /// 处理 Plan 状态转换、子代理生成与收集、结果定稿、信号采集和持久化。
    /// 返回本批是否包含模型格式失败（参数解码失败）——同一 round 的多个
    /// 格式错只计一次。
    pub(super) async fn execute_tools_inner(
        &mut self,
        calls: Vec<ToolCallEvent>,
        mut belief: Option<&mut crate::agent::belief::BeliefTracker>,
        effects: &mut Vec<TurnEffect>,
    ) -> Result<(bool, Vec<crate::tools::runner::ToolExecution>)> {
        self.local.tool_call_count += calls.len() as u32;
        let order = self.local.signal_recovery_guard.then(|| {
            calls
                .iter()
                .enumerate()
                .map(|(index, call)| (call.id.clone(), index))
                .collect::<std::collections::HashMap<_, _>>()
        });
        let (calls_to_execute, mut guarded_results) = self.apply_signal_recovery_guard(calls);
        let executed = if calls_to_execute.is_empty() {
            Ok(Vec::new())
        } else {
            self.tools.execute_all(calls_to_execute.clone()).await
        };
        // A fatal infrastructure error keeps every real result produced so
        // far; only calls that never ran are recorded as explicitly not
        // executed (tool_call/result protocol stays complete). The error is
        // re-raised after persistence so the turn still stops.
        let (mut executed_results, mut fatal) = match executed {
            Ok(results) => (results, None),
            Err(crate::tools::runner::FatalBatchError { error, completed }) => {
                (completed, Some(error))
            }
        };
        if let Some(error) = &fatal {
            let mut by_id: std::collections::HashMap<_, _> = executed_results
                .into_iter()
                .map(|result| (result.tool_use_id.clone(), result))
                .collect();
            executed_results = calls_to_execute
                .into_iter()
                .map(|call| {
                    by_id.remove(&call.id).unwrap_or_else(|| {
                        crate::tools::runner::failed_tool_result(
                            call.id,
                            call.name,
                            call.fields,
                            format!("not executed: {error:#}"),
                        )
                    })
                })
                .collect();
        }
        guarded_results.append(&mut executed_results);
        if let Some(order) = order {
            guarded_results.sort_by_key(|result| {
                order
                    .get(&result.tool_use_id)
                    .copied()
                    .unwrap_or(usize::MAX)
            });
        }
        let results = guarded_results;

        // Plan hand-off happens in place on the executed results: the tool
        // already bound its journal; Confirm/Clear record the transition and
        // keep their original effects text. No intermediate Vec/handler layer.
        let mut plan_transitions = Vec::new();
        let mut results = results;
        for result in &mut results {
            let Some(command) = result.plan_command.take() else {
                continue;
            };
            match command {
                crate::tools::plan::PlanCommand::SetDraft => {}
                crate::tools::plan::PlanCommand::Confirm => {
                    effects.push("Plan confirmed.");
                    plan_transitions.push((result.tool_use_id.clone(), command));
                }
                crate::tools::plan::PlanCommand::Clear => {
                    effects.push("Plan cleared.");
                    plan_transitions.push((result.tool_use_id.clone(), command));
                }
            }
        }

        let mut processed_results = self
            .sub_agents
            .process(results, &self.sub_agent_config)
            .await;
        if processed_results
            .iter()
            .any(|result| result.context_view_command.is_some())
            && let Err(error) = self
                .resolve_context_view_commands(&mut processed_results)
                .await
            && fatal.is_none()
        {
            fatal = Some(error);
        }
        self.tools.finalize_deferred_results(&mut processed_results);
        for result in &mut processed_results {
            for effect in result.policy_effects.drain(..) {
                if let Err(error) = self.ctx.log_critical_event(effect).await
                    && fatal.is_none()
                {
                    fatal = Some(error);
                }
            }
            let model_label = self.model_label().to_string();
            self.signal_processor
                .process(result, belief.as_deref_mut(), &self.ctx, &model_label)
                .await;
        }

        if let Some(journal) = self.tools.effect_journal()
            && journal.tracks_durable_effects()
        {
            let message =
                crate::session::store::ConversationStore::tool_results_message(&processed_results);
            self.ctx
                .stores
                .store
                .append_runtime_message_durable(message)
                .await?;
            let known_ids = processed_results
                .iter()
                .filter(|r| crate::tools::metadata::effect_outcome_known(r.state_metadata.as_ref()))
                .map(|r| r.tool_use_id.clone())
                .collect::<Vec<_>>();
            journal.after_known_effects(&known_ids)?;
        } else {
            self.ctx
                .stores
                .store
                .add_tool_results(&processed_results)
                .await?;
        }
        for (tool_use_id, command) in plan_transitions {
            self.tools
                .finish_plan_transition(&tool_use_id, command)
                .await?;
        }
        // A state store may have hit an unrecoverable publish fault while
        // executing these tools: the session must stop instead of letting
        // the model continue from a possibly divergent in-memory view.
        self.ctx.stores.persistence_fault.check()?;
        self.observe_todo_progress(&processed_results);
        self.maybe_append_todo_progress_reminder().await?;

        for r in &processed_results {
            let preview = if r.tool_name == "Edit"
                || crate::tools::web::command(&self.local.current_user_input).is_some()
            {
                r.content.clone()
            } else if r.tool_name == "Read" || r.tool_name == "Write" {
                first_line(&r.content).to_string() + "\n"
            } else {
                truncate_str(&r.content, 200) + "\n"
            };
            self.ctx.log_event(crate::events::EventLog::ToolResult {
                version: Some(2),
                tool_use_id: r.tool_use_id.clone(),
                name: r.tool_name.clone(),
                content: r.content.clone(),
                status: r.status,
                exit_code: r.exit_code,
                result_kind: r.result_kind,
                presentation: r.presentation.clone(),
                artifacts: r.artifacts.clone(),
                started_at_ms: r.started_at_ms,
                duration_ms: r.duration_ms,
            });
            self.ctx
                .io
                .display
                .render_tool_result(&crate::ui::PresentedToolResultDisplay {
                    base: ToolResultDisplay {
                        tool_name: &r.tool_name,
                        content_preview: &preview,
                        content: &r.content,
                        tool_use_id: Some(&r.tool_use_id),
                        exit_code: r.exit_code,
                    },
                    status: r.status,
                    result_kind: r.result_kind,
                    presentation: r.presentation.as_ref(),
                    artifacts: &r.artifacts,
                });
        }
        if let Some(error) = fatal {
            return Err(error);
        }
        // Model-output format failures in this batch (bad argument decoding)
        // count once for the round; real execution failures follow their own
        // signal path.
        let had_format_error = processed_results.iter().any(|result| {
            result.failure_source == Some(crate::tools::metadata::ToolFailureSource::ModelFormat)
        });
        if had_format_error {
            // Separate diagnostic counter: format provenance never feeds the
            // tool-failure signal path.
            self.ctx.log_event(crate::events::EventLog::LlmRecovery {
                round: Some(self.local.round),
                attempt: 0,
                category: "tool_format".into(),
                retries: 0,
                window_errors: self.format_error_count() as usize,
                terminal: None,
            });
        }
        Ok((had_format_error, processed_results))
    }

    fn observe_todo_progress(&mut self, results: &[crate::tools::runner::ToolExecution]) {
        for result in results {
            if !result.succeeded() {
                continue;
            }
            if result.tool_name == "TodoAdvance"
                || (result.tool_name == "RunCode" && result.todo_advanced)
            {
                self.local.successful_work_calls_since_todo_advance = 0;
                continue;
            }
            if matches!(
                result.tool_name.as_str(),
                "Bash"
                    | "Python"
                    | "PythonSandbox"
                    | "RunCode"
                    | "Write"
                    | "Edit"
                    | "TodoWrite"
                    | "SubAgent"
            ) {
                self.local.successful_work_calls_since_todo_advance = self
                    .local
                    .successful_work_calls_since_todo_advance
                    .saturating_add(1);
            }
        }
    }

    pub(super) async fn maybe_append_todo_progress_reminder(&mut self) -> Result<()> {
        if self.local.todo_progress_reminder_sent
            || self.local.successful_work_calls_since_todo_advance < 8
            || !self
                .ctx
                .stores
                .todo_store
                .snapshot()
                .items
                .iter()
                .any(|item| item.status == crate::session::todo::TodoStatus::InProgress)
        {
            return Ok(());
        }
        let Some(provider) = self.ctx.todo_advance_provider() else {
            return Ok(());
        };
        if !self.tools.allows_tool(provider) {
            return Ok(());
        }
        self.ctx
            .stores.store
            .add_runtime_user(&format!(
                "<todo-progress-reminder>Active todo work has continued across several successful operations without a progress transition. Reassess the active batch and call {provider} if any item should be completed, paused, or otherwise advanced.</todo-progress-reminder>"
            ))
            .await?;
        self.local.todo_progress_reminder_sent = true;
        Ok(())
    }

    async fn resolve_context_view_commands(
        &mut self,
        processed_results: &mut [crate::tools::runner::ToolExecution],
    ) -> Result<()> {
        let inflight_blocks: Vec<serde_json::Value> = processed_results
            .iter()
            .map(|r| {
                let content = if r.context_view_command.is_some() {
                    "Launching projection curator."
                } else if !r.conv_content.is_empty() {
                    r.conv_content.as_str()
                } else {
                    r.content.as_str()
                };
                serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": r.tool_use_id,
                    "content": content,
                })
            })
            .collect();
        let inflight_tool_results = serde_json::json!({"role": "user", "content": inflight_blocks});

        // A projection launched next to other tool calls interrupts the batch's
        // own reasoning flow and keeps half-finished exchanges in the view; the
        // model is asked to call it on its own instead (never an error).
        let batch_has_other_tools = processed_results
            .iter()
            .any(|result| result.tool_name != "SelectProjection");

        let mut handled_one_in_batch = false;
        for result in processed_results.iter_mut() {
            let Some(command) = result.context_view_command.take() else {
                continue;
            };
            let crate::tools::context_view::ContextViewCommand::SelectProjection { reason, focus } =
                command;
            if batch_has_other_tools {
                result.content =
                    "Projection skipped: call SelectProjection on its own, after this batch finishes."
                        .to_string();
                continue;
            }
            if handled_one_in_batch {
                result.content =
                    "Projection skipped: at most one SelectProjection per tool batch.".to_string();
                continue;
            }
            handled_one_in_batch = true;

            let (system_prompt, tools_json) = match self.ensure_prefix().await {
                Ok(prefix) => prefix,
                Err(error) if error.downcast_ref::<super::TurnInterrupted>().is_some() => {
                    result.status = crate::tools::metadata::ToolStatus::Interrupted;
                    result.content = "Projection interrupted.".to_string();
                    continue;
                }
                Err(error) => {
                    result.status = crate::tools::metadata::ToolStatus::Failed(
                        crate::tools::metadata::ToolFailureKind::Unknown,
                    );
                    result.content = format!("Projection failed: {error:#}");
                    return Err(error);
                }
            };
            let current_active = match self.ctx.stores.compaction.active_messages().await {
                Ok(active) => active,
                Err(error) => {
                    result.status = crate::tools::metadata::ToolStatus::Failed(
                        crate::tools::metadata::ToolFailureKind::Unknown,
                    );
                    result.content = format!("Projection failed: {error:#}");
                    return Err(error);
                }
            };
            let todo_snapshot = self.ctx.stores.todo_store.snapshot();
            let todo_state =
                crate::agent::compactor::todo_candidate_state(&self.ctx, &todo_snapshot);
            let shape = crate::session::compaction::MainRequestShape {
                system_prompt: &system_prompt,
                tools: &tools_json,
                openai_tools: None,
            };
            let before_tokens = match crate::session::compaction::estimate_candidate_tokens(
                shape,
                &current_active,
                todo_state.as_ref(),
            ) {
                Ok(tokens) => tokens,
                Err(error) => {
                    result.status = crate::tools::metadata::ToolStatus::Failed(
                        crate::tools::metadata::ToolFailureKind::Unknown,
                    );
                    result.content = format!("Projection failed: {error:#}");
                    return Err(error);
                }
            };
            // Only a committed projection moves the ledger, so an `unchanged`
            // outcome or a skipped call never locks the next reasonable call.
            let window = crate::session::compaction::request_input_limit(&self.ctx.config);
            if let Some(skip) = self.local.view_reselection.skip(before_tokens, window) {
                result.content = match skip {
                    super::ViewReselectionSkip::HardCap { cap, .. } => {
                        format!("Projection skipped: reached per-turn reselection limit ({cap}).")
                    }
                    super::ViewReselectionSkip::Cooldown { grown, need } => format!(
                        "Projection skipped: the view grew {grown} tokens since the last committed projection; it must grow at least {need} ({}% of the input limit) before the next one.",
                        super::VIEW_RESELECTION_COOLDOWN_PCT
                    ),
                };
                continue;
            }
            let state = match self.ctx.stores.compaction.current_state() {
                Ok(state) => state,
                Err(error) => {
                    result.status = crate::tools::metadata::ToolStatus::Failed(
                        crate::tools::metadata::ToolFailureKind::Unknown,
                    );
                    result.content = format!("Projection failed: {error:#}");
                    return Err(error);
                }
            };
            let raw_tail = match self.ctx.stores.store.lines_from(state.active_start).await {
                Ok(tail) => tail,
                Err(error) => {
                    result.status = crate::tools::metadata::ToolStatus::Failed(
                        crate::tools::metadata::ToolFailureKind::Unknown,
                    );
                    result.content = format!("Projection failed: {error:#}");
                    return Err(error);
                }
            };
            let current_assistant_msg_index = state
                .active_start
                .saturating_add(raw_tail.len())
                .saturating_sub(1);
            // A wrap-up projection must not fold the evidence the next step
            // still has to cite: keep the active turn's newest tool results.
            let protected_tail_start = crate::session::projection::evidence_tail_start(
                &raw_tail,
                state.active_start,
                current_assistant_msg_index,
                &state.omitted_ranges,
            );
            let post_batch_committed_len = match self.ctx.stores.store.committed_len().await {
                Ok(len) => len.saturating_add(1),
                Err(error) => {
                    result.status = crate::tools::metadata::ToolStatus::Failed(
                        crate::tools::metadata::ToolFailureKind::Unknown,
                    );
                    result.content = format!("Projection failed: {error:#}");
                    return Err(error);
                }
            };
            let parent_prefix = Arc::new((system_prompt.clone(), tools_json.clone()));
            let started_at = Instant::now();

            let curator_budget = self
                .scope
                .budget_check
                .clone()
                .or_else(|| self.ctx.stores.budget_check.clone());
            let curator_outcome = crate::agent::curator::run_fork_projection_curator(
                &self.ctx,
                "model_tool",
                &reason,
                focus.as_deref(),
                parent_prefix,
                Some(inflight_tool_results.clone()),
                protected_tail_start,
                current_assistant_msg_index,
                before_tokens,
                shape,
                todo_state.as_ref(),
                &self.model_name,
                None,
                curator_budget,
            )
            .await;
            result.duration_ms =
                Some(u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX));

            match curator_outcome {
                Ok(crate::agent::curator::CuratorOutcome::Updated(res)) => {
                    self.local
                        .view_reselection
                        .record_committed(res.after_tokens);
                    self.compactor
                        .record_curator_attempt(post_batch_committed_len, res.after_tokens);
                    result.content = format!(
                        "Projection updated (gen={}, est. {} -> {} tokens, omitted {}).",
                        res.generation,
                        res.before_tokens,
                        res.after_tokens,
                        crate::agent::curator::format_omitted_spans(&res.omitted_ranges)
                    );
                }
                Ok(crate::agent::curator::CuratorOutcome::Unchanged { reason }) => {
                    self.compactor
                        .record_curator_attempt(post_batch_committed_len, before_tokens);
                    result.content = format!("Projection unchanged: {reason}");
                }
                Err(error) if crate::session::compaction::is_compaction_interrupted(&error) => {
                    result.status = crate::tools::metadata::ToolStatus::Interrupted;
                    result.content = "Projection interrupted.".to_string();
                }
                Err(error) => {
                    if let Err(fault) = self.ctx.stores.persistence_fault.check() {
                        result.status = crate::tools::metadata::ToolStatus::Failed(
                            crate::tools::metadata::ToolFailureKind::Unknown,
                        );
                        result.content = format!("Projection failed: {fault:#}");
                        return Err(fault);
                    }
                    self.compactor
                        .record_curator_attempt(post_batch_committed_len, before_tokens);
                    result.content = format!("Projection unchanged: {error}");
                }
            }
        }
        Ok(())
    }
}
