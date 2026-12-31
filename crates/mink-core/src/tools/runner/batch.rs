use super::format::{
    format_dispatched_result, format_nested_dispatched_result, format_tool_result_with_artifact,
};
use super::*;

impl ToolRunner {
    pub(crate) async fn execute_all(
        &self,
        calls: Vec<ToolCallEvent>,
    ) -> std::result::Result<Vec<ToolExecution>, FatalBatchError> {
        let mut results = Vec::new();
        let mut read_batch = Vec::new();
        // One budget per execute_all: sequential tools flush the read batch
        // mid-way, but the counters must NOT reset there or a Read→Bash→Read
        // group would slip two 10MiB images into the same request.
        let mut image_budget = ImageBatchBudget::default();
        // A latched session must not dispatch further tools: stop before the
        // next call and report every remaining call as explicitly not
        // executed so the tool_call/result protocol stays complete.
        let mut halted: Option<String> = None;
        let mut gate_interrupted = false;

        let mut calls_iter = calls.into_iter();
        while let Some(call) = calls_iter.next() {
            if halted.is_none()
                && let Err(error) = self.ctx.persistence_fault.check()
            {
                halted = Some(format!(
                    "not executed: session state persistence fault: {error:#}"
                ));
            }
            if let Some(reason) = &halted {
                for pending in std::mem::take(&mut read_batch) {
                    results.push(not_executed_tool_result(pending, reason));
                }
                results.push(not_executed_tool_result(call, reason));
                continue;
            }
            let metadata = self.metadata_for(&call.name);
            let custom_def = self.find_custom_tool(&call.name).map(|t| &t.definition);
            let tracks_effects = self
                .ctx
                .effect_journal
                .as_ref()
                .is_some_and(|journal| journal.tracks_durable_effects());
            let custom_sequential = custom_def.is_some_and(|def| {
                def.execution == crate::tools::extension::ToolExecutionMode::Sequential
                    || (tracks_effects && !def.side_effect_exempt)
            });
            if custom_sequential || requires_sequential_execution(metadata.as_ref()) {
                match self
                    .execute_read_batch(std::mem::take(&mut read_batch), &mut image_budget)
                    .await
                {
                    Ok(mut batch) => {
                        let batch_interrupted = batch
                            .iter()
                            .any(|r| r.status == crate::tools::metadata::ToolStatus::Interrupted);
                        results.append(&mut batch);
                        if batch_interrupted
                            && (self.ctx.cancel.is_cancelled() || self.ctx.interrupt.is_set())
                        {
                            gate_interrupted = true;
                            results.push(interrupted_tool_result(call));
                            for remaining in calls_iter {
                                results.push(interrupted_tool_result(remaining));
                            }
                            break;
                        }
                    }
                    Err(FatalBatchError { error, completed }) => {
                        results.extend(completed);
                        return Err(FatalBatchError {
                            error,
                            completed: results,
                        });
                    }
                }
                let call = match self.prepare_call(call) {
                    PreparedCall::Immediate(result) => {
                        results.push(result);
                        continue;
                    }
                    PreparedCall::Execute(call) => call,
                };
                match evaluate_tool_gates(&self.ctx, &call, metadata.as_ref(), false).await {
                    Ok(GateOutcome::Allow) => {}
                    Ok(GateOutcome::Blocked(blocked)) => {
                        results.push(*blocked);
                        continue;
                    }
                    Ok(GateOutcome::Interrupted) => {
                        gate_interrupted = true;
                        results.push(interrupted_tool_result(call));
                        for remaining in calls_iter {
                            results.push(interrupted_tool_result(remaining));
                        }
                        break;
                    }
                    Err(error) => {
                        results.push(not_executed_tool_result(
                            call,
                            &format!("not executed: {error:#}"),
                        ));
                        return Err(FatalBatchError {
                            error,
                            completed: results,
                        });
                    }
                }
                if tracks_effects
                    && records_durable_effect(metadata.as_ref(), custom_def)
                    && let Some(journal) = &self.ctx.effect_journal
                    && let Err(error) = journal.before_side_effect(&call.id, &call.name)
                {
                    results.push(not_executed_tool_result(
                        call,
                        &format!("not executed: {error:#}"),
                    ));
                    return Err(FatalBatchError {
                        error,
                        completed: results,
                    });
                }
                match self
                    .dispatch_sequential(call.clone(), &mut image_budget)
                    .await
                {
                    Ok((result, did_mutate)) => {
                        if did_mutate
                            && result.status == crate::tools::metadata::ToolStatus::Succeeded
                        {
                            self.storm
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .record_success_mutation();
                        }
                        let call_interrupted =
                            result.status == crate::tools::metadata::ToolStatus::Interrupted;
                        results.push(result);
                        if call_interrupted
                            && (self.ctx.cancel.is_cancelled() || self.ctx.interrupt.is_set())
                        {
                            gate_interrupted = true;
                            for pending in std::mem::take(&mut read_batch) {
                                results.push(interrupted_tool_result(pending));
                            }
                            for remaining in calls_iter {
                                results.push(interrupted_tool_result(remaining));
                            }
                            break;
                        }
                    }
                    Err(error) => {
                        results.push(unknown_tool_result(call, &error));
                        return Err(FatalBatchError {
                            error,
                            completed: results,
                        });
                    }
                }
            } else {
                read_batch.push(call);
            }
        }

        if !gate_interrupted {
            match self.execute_read_batch(read_batch, &mut image_budget).await {
                Ok(mut batch) => results.append(&mut batch),
                Err(FatalBatchError { error, completed }) => {
                    results.extend(completed);
                    return Err(FatalBatchError {
                        error,
                        completed: results,
                    });
                }
            }
        }
        let pending_effects: Vec<crate::events::EventLog> = results
            .iter_mut()
            .flat_map(|result| result.policy_effects.drain(..))
            .collect();
        for effect in pending_effects {
            if let Err(error) = self.ctx.emit_policy_effect(effect).await {
                return Err(FatalBatchError {
                    error,
                    completed: results,
                });
            }
        }
        Ok(results)
    }

    pub fn finalize_deferred_results(&self, results: &mut [ToolExecution]) {
        for result in results {
            if !result.needs_finalization {
                continue;
            }
            let (filtered_content, mut filtered_conv, _, _, _, policy_effects) =
                super::format::apply_tool_output_filters(
                    &self.ctx,
                    crate::tools::rim_hooks::ToolOutputFilterContext {
                        session_id: &self.ctx.session_id,
                        call_id: &result.tool_use_id,
                        tool_name: &result.tool_name,
                        is_sub_agent: self.ctx.is_sub_agent,
                        is_ptc_nested: false,
                        succeeded: result.succeeded(),
                    },
                    std::mem::take(&mut result.content),
                    std::mem::take(&mut result.conv_content),
                    None,
                );
            if !filtered_conv.is_empty()
                && filtered_conv.len() > self.ctx.tool_config.tool_result_max_bytes
            {
                filtered_conv =
                    format_tool_result(&filtered_conv, self.ctx.tool_config.tool_result_max_bytes);
            }
            result.conv_content = filtered_conv;
            for effect in &policy_effects {
                merge_policy_effect_metadata(&mut result.state_metadata, effect);
            }
            result.policy_effects.extend(policy_effects);
            let formatted = format_tool_result_with_artifact(
                &result.tool_name,
                &filtered_content,
                self.ctx.tool_config.tool_result_max_bytes,
                &self.ctx,
            );
            result.content = formatted.content;
            result.artifacts.extend(formatted.artifacts);
            result.needs_finalization = false;
        }
    }

    async fn execute_read_batch(
        &self,
        calls: Vec<ToolCallEvent>,
        budget: &mut ImageBatchBudget,
    ) -> std::result::Result<Vec<ToolExecution>, FatalBatchError> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        // Every call passes the policy gate (surface membership, StormBreaker,
        // approval/blocking) BEFORE any classification or file/VFS access:
        // a crafted image call must never execute when Read is not on the
        // model surface (v7 §7.3 / review fix #1). Slots preserve the original
        // call order so mixed batches return results in dispatch order.
        #[allow(clippy::large_enum_variant)]
        enum PreparedSlot {
            Immediate(ToolExecution),
            Text(ToolCallEvent),
            Dispatched {
                call: ToolCallEvent,
                dispatcher: Arc<dyn crate::tools::extension::ToolDispatcher>,
            },
            Image {
                call: ToolCallEvent,
                kind: crate::tools::file::ImageReadKind,
            },
            ClassifyError {
                call: ToolCallEvent,
                error: String,
            },
        }
        let mut slots: Vec<Option<PreparedSlot>> = Vec::with_capacity(calls.len());
        let mut read_classifies = Vec::new();
        let mut gate_interrupted = false;
        let mut calls_iter = calls.into_iter();
        while let Some(call) = calls_iter.next() {
            let idx = slots.len();
            match self.prepare_call(call) {
                PreparedCall::Immediate(result) => {
                    slots.push(Some(PreparedSlot::Immediate(result)));
                }
                PreparedCall::Execute(call) => {
                    let metadata = self.metadata_for(&call.name);
                    match evaluate_tool_gates(&self.ctx, &call, metadata.as_ref(), false).await {
                        Ok(GateOutcome::Allow) => {}
                        Ok(GateOutcome::Blocked(blocked)) => {
                            slots.push(Some(PreparedSlot::Immediate(*blocked)));
                            continue;
                        }
                        Ok(GateOutcome::Interrupted) => {
                            gate_interrupted = true;
                            slots
                                .push(Some(PreparedSlot::Immediate(interrupted_tool_result(call))));
                            for remaining in calls_iter {
                                slots.push(Some(PreparedSlot::Immediate(interrupted_tool_result(
                                    remaining,
                                ))));
                            }
                            break;
                        }
                        Err(error) => {
                            let mut completed: Vec<ToolExecution> = slots
                                .into_iter()
                                .flatten()
                                .filter_map(|slot| match slot {
                                    PreparedSlot::Immediate(exec) => Some(exec),
                                    _ => None,
                                })
                                .collect();
                            completed.push(not_executed_tool_result(
                                call,
                                &format!("not executed: {error:#}"),
                            ));
                            return Err(FatalBatchError { error, completed });
                        }
                    }
                    if let Some(dispatcher) = super::dispatch::dispatcher_for_call(&self.ctx, &call)
                    {
                        slots.push(Some(PreparedSlot::Dispatched { call, dispatcher }));
                    } else if call.name == "Read" {
                        slots.push(None);
                        let path = call
                            .input_json
                            .get("path")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        // Classification may touch the VFS (slow) — run concurrently
                        // on the blocking pool across all Read calls in the batch.
                        let ctx = self.ctx.clone();
                        let join = tokio::task::spawn_blocking(move || {
                            // Invalid path selection keeps the text-path error
                            // surface (e.g. serde unknown-field diagnostics).
                            let selection =
                                match crate::resources::selector::split_read_path_selection(&path) {
                                    Ok(selection) => selection,
                                    Err(_) => {
                                        return Ok(crate::tools::file::ImageReadKind::NotImage);
                                    }
                                };
                            crate::tools::file::classify_image_read(&ctx, &path, &selection)
                        });
                        read_classifies.push((idx, call, join));
                    } else {
                        slots.push(Some(PreparedSlot::Text(call)));
                    }
                }
            }
        }
        if gate_interrupted {
            for (idx, call, join) in read_classifies {
                join.abort();
                slots[idx] = Some(PreparedSlot::Immediate(interrupted_tool_result(call)));
            }
            let results = slots
                .into_iter()
                .map(|slot| match slot.expect("every call fills a slot") {
                    PreparedSlot::Immediate(exec) => exec,
                    PreparedSlot::Text(call) | PreparedSlot::Dispatched { call, .. } => {
                        interrupted_tool_result(call)
                    }
                    PreparedSlot::Image { call, .. } | PreparedSlot::ClassifyError { call, .. } => {
                        interrupted_tool_result(call)
                    }
                })
                .collect();
            return Ok(results);
        }
        let classify_futs = read_classifies
            .into_iter()
            .map(|(idx, call, join)| async move { (idx, call, join.await) });
        for (idx, call, classified) in futures::future::join_all(classify_futs).await {
            let slot = match classified {
                Ok(Ok(kind)) if !matches!(kind, crate::tools::file::ImageReadKind::NotImage) => {
                    PreparedSlot::Image { call, kind }
                }
                Ok(Ok(_)) => PreparedSlot::Text(call),
                // Classification failures must surface as failed
                // ToolExecutions, never a silent fallback to the
                // text path.
                Ok(Err(error)) => PreparedSlot::ClassifyError {
                    call,
                    error: format!("{error:#}"),
                },
                Err(error) => PreparedSlot::ClassifyError {
                    call,
                    error: format!("{error:#}"),
                },
            };
            slots[idx] = Some(slot);
        }
        let slots: Vec<PreparedSlot> = slots
            .into_iter()
            .map(|slot| slot.expect("every call fills a slot"))
            .collect();

        // Phase one, text & host-dispatched families: concurrent dispatch
        // (policy gate already passed above, so no second prepare_call).
        // Host-dispatched slots defer image validation & ImageBatchBudget
        // admission to the ordered assembly loop below.
        enum ConcurrentResult {
            Execution(Box<ToolExecution>),
            Dispatched(super::dispatch::DispatchedRaw),
        }
        let mut concurrent_handles = Vec::new();
        for slot in &slots {
            match slot {
                PreparedSlot::Text(call) => {
                    if let Some(tool) = self.find_custom_tool(&call.name).cloned() {
                        let ctx = self.ctx.clone();
                        let call = call.clone();
                        let storm = self.storm.clone();
                        concurrent_handles.push(tokio::spawn(async move {
                            let result = execute_custom(&ctx, &call, tool).await?;
                            mark_format_confirmed(
                                &storm,
                                &call.name,
                                &call.storm_identity(),
                                &result,
                            );
                            Ok::<_, anyhow::Error>(ConcurrentResult::Execution(Box::new(result)))
                        }));
                    } else {
                        let ctx = self.ctx.clone();
                        let tool_name = call.name.clone();
                        let call = call.clone();
                        let name = call.name.clone();
                        let identity = call.storm_identity();
                        let storm = self.storm.clone();
                        concurrent_handles.push(tokio::spawn(async move {
                            let result = tokio::task::spawn_blocking(move || {
                                let tool = tool_registry()
                                    .iter()
                                    .find(|t| t.metadata().name == tool_name);
                                Self::execute_one_sync(&ctx, &call, tool.map(|t| t.as_ref()))
                            })
                            .await??;
                            mark_format_confirmed(&storm, &name, &identity, &result);
                            Ok::<_, anyhow::Error>(ConcurrentResult::Execution(Box::new(result)))
                        }));
                    }
                }
                PreparedSlot::Dispatched { call, dispatcher } => {
                    let ctx = self.ctx.clone();
                    let call = call.clone();
                    let dispatcher = dispatcher.clone();
                    concurrent_handles.push(tokio::spawn(async move {
                        let raw =
                            super::dispatch::execute_dispatched_raw(&ctx, &call, dispatcher, true)
                                .await?;
                        Ok::<_, anyhow::Error>(ConcurrentResult::Dispatched(raw))
                    }));
                }
                _ => {}
            }
        }
        // Join each dispatched slot, including siblings that finished before
        // the failure was observed. An aborted handle proves no outcome.
        let mut concurrent_results = Vec::with_capacity(concurrent_handles.len());
        let mut handles = concurrent_handles.into_iter();
        let mut fatal = None;
        for slot in &slots {
            let call = match slot {
                PreparedSlot::Text(call) | PreparedSlot::Dispatched { call, .. } => call,
                _ => continue,
            };
            let handle = handles.next().expect("one handle per concurrent slot");
            match handle
                .await
                .map_err(|e| anyhow::anyhow!("tool task join failed: {e}"))
                .and_then(|r| r)
            {
                Ok(result) => concurrent_results.push(result),
                Err(error) => {
                    concurrent_results.push(ConcurrentResult::Execution(Box::new(
                        unknown_tool_result(call.clone(), &error),
                    )));
                    if fatal.is_none() {
                        fatal = Some(error);
                        for pending in handles.as_slice() {
                            pending.abort();
                        }
                    }
                }
            }
        }

        // Image family and host-dispatched finalization run strictly in call
        // order: prepare one image at a time (bounded memory — never hold
        // every image's bytes at once), then admit it against the per-`execute_all`
        // image budget shared across flushes (sequential tools do not reset it).
        let mut concurrent_iter = concurrent_results.into_iter();
        let mut results = Vec::with_capacity(slots.len());
        for slot in slots {
            match slot {
                PreparedSlot::Immediate(result) => results.push(result),
                PreparedSlot::Text(_) => match concurrent_iter.next().expect("text slot") {
                    ConcurrentResult::Execution(exec) => results.push(*exec),
                    ConcurrentResult::Dispatched(_) => unreachable!("text slot returned execution"),
                },
                PreparedSlot::Dispatched { call, .. } => {
                    match concurrent_iter.next().expect("dispatched slot") {
                        ConcurrentResult::Execution(exec) => results.push(*exec),
                        ConcurrentResult::Dispatched(raw) => {
                            let name = call.name.clone();
                            let identity = call.storm_identity();
                            let (exec, _) = super::dispatch::finalize_dispatched_execution(
                                &self.ctx,
                                call,
                                raw,
                                Some(budget),
                            )
                            .await;
                            mark_format_confirmed(&self.storm, &name, &identity, &exec);
                            results.push(exec);
                        }
                    }
                }
                PreparedSlot::Image { call, kind } => {
                    if let Some(error) = &fatal {
                        results.push(not_executed_tool_result(
                            call,
                            &format!("not executed: {error:#}"),
                        ));
                        continue;
                    }
                    let img_started_ms = crate::session::event_log::now_epoch_ms();
                    let img_timer = std::time::Instant::now();
                    let ctx = self.ctx.clone();
                    let mut exec = match kind {
                        crate::tools::file::ImageReadKind::VfsCandidate {
                            display_path,
                            has_selector,
                        } => {
                            // Read the VFS image on demand (one at a time,
                            // bounded memory). NotImage falls back to the
                            // ordinary text read for this call (selector
                            // honored).
                            let ctx_for_prepare = ctx.clone();
                            let outcome = match tokio::task::spawn_blocking(move || {
                                crate::tools::file::prepare_vfs_candidate(
                                    &ctx_for_prepare,
                                    display_path,
                                    has_selector,
                                )
                            })
                            .await
                            {
                                Ok(result) => result,
                                Err(error) => {
                                    Err(anyhow::anyhow!("image prepare task failed: {error}"))
                                }
                            };
                            match outcome {
                                Ok(crate::tools::file::VfsImageOutcome::Image(prepared)) => {
                                    self.commit_image_result(call, Ok(prepared), budget).await
                                }
                                Ok(crate::tools::file::VfsImageOutcome::NotImage) => {
                                    self.execute_text_fallback(call).await
                                }
                                Err(error) => failed_tool_result(
                                    call.id,
                                    call.name,
                                    call.fields,
                                    format!("{error:#}"),
                                ),
                            }
                        }
                        _ => {
                            let prepared = match tokio::task::spawn_blocking(move || {
                                crate::tools::file::prepare_image_read(&ctx, kind)
                            })
                            .await
                            {
                                Ok(result) => result,
                                Err(error) => {
                                    Err(anyhow::anyhow!("image prepare task failed: {error}"))
                                }
                            };
                            self.commit_image_result(call, prepared, budget).await
                        }
                    };
                    if exec.started_at_ms.is_none() {
                        exec.started_at_ms = Some(img_started_ms);
                        exec.duration_ms = Some(
                            u64::try_from(img_timer.elapsed().as_millis()).unwrap_or(u64::MAX),
                        );
                    }
                    results.push(exec);
                }
                PreparedSlot::ClassifyError { call, error } => {
                    results.push(failed_tool_result(call.id, call.name, call.fields, error))
                }
            }
        }
        if let Some(error) = fatal {
            return Err(FatalBatchError {
                error,
                completed: results,
            });
        }
        Ok(results)
    }

    /// Reserve quota in call order and publish the prepared image object.
    /// Quota failures and commit failures are ordinary failed
    /// ToolExecutions; a failed commit never consumes the reservation. The
    /// fsync-heavy cache commit runs on the blocking pool.
    async fn commit_image_result(
        &self,
        call: ToolCallEvent,
        prepared: anyhow::Result<crate::tools::file::PreparedImage>,
        batch: &mut ImageBatchBudget,
    ) -> ToolExecution {
        let prepare_error = |error: anyhow::Error| {
            failed_tool_result(
                call.id.clone(),
                call.name.clone(),
                call.fields.clone(),
                format!("{error:#}"),
            )
        };
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return prepare_error(error),
        };
        let observer_capture = if let Some(observer) = &self.ctx.tool_observer {
            let evidence_context = match self.ctx.read_evidence_context() {
                Ok(context) => context,
                Err(error) => return prepare_error(error),
            };
            match observer.observe_read(&call.name, &call.id, &call.input_json, &evidence_context) {
                Ok(capture) => capture,
                Err(error) => return prepare_error(error),
            }
        } else {
            None
        };
        if let Some(observation) = observer_capture.as_deref()
            && let Err(error) = observation.verify_bytes(&prepared.bytes)
        {
            return prepare_error(error);
        }
        let bytes = prepared.bytes.len() as u64;
        // Per-`execute_all` admission (v7 §7.3): the budget starts at zero
        // for every `execute_all` call (shared across sequential-tool
        // flushes), so history never locks out new reads. A rejected read
        // returns an ordinary failed ToolExecution and is never published —
        // no promise of a later attach that materialization could not keep.
        if let Some(limits) = crate::tools::file::image_limits(&self.ctx)
            && (batch.used_images >= limits.max_images_per_request
                || batch.used_bytes.saturating_add(bytes) > limits.max_image_bytes_per_request)
        {
            return prepare_error(anyhow::anyhow!(
                "Error: image attachment batch limit exceeded: usage {}/{} images and {}/{} bytes; use fewer Read calls in this batch",
                batch.used_images,
                limits.max_images_per_request,
                batch.used_bytes,
                limits.max_image_bytes_per_request
            ));
        }
        // Phase B: commit on the blocking pool (no guard held across await).
        let image_id = match &prepared.existing_id {
            Some(id) => id.clone(),
            None => {
                let cache = self.ctx.image_cache.clone();
                let bytes = prepared.bytes.clone();
                match tokio::task::spawn_blocking(move || cache.commit(&bytes)).await {
                    Ok(Ok(id)) => id,
                    Ok(Err(error)) => {
                        return prepare_error(anyhow::anyhow!(
                            "Error: failed to persist image: {error:#}"
                        ));
                    }
                    Err(error) => {
                        return prepare_error(anyhow::anyhow!(
                            "Error: failed to persist image: {error:#}"
                        ));
                    }
                }
            }
        };
        if let Some(observation) = observer_capture
            && let Err(error) = observation.on_succeeded()
        {
            return prepare_error(error);
        }
        let attachment = crate::tools::image::ImageAttachment {
            image_id: image_id.clone(),
            format: prepared.info.format,
            width: prepared.info.width,
            height: prepared.info.height,
            bytes,
            name: prepared.name,
        };
        let raw_content = attachment.summary(&prepared.display_path);
        let (filtered_content, filtered_conv, _, _, _, policy_effects) =
            super::format::apply_tool_output_filters(
                &self.ctx,
                crate::tools::rim_hooks::ToolOutputFilterContext {
                    session_id: &self.ctx.session_id,
                    call_id: &call.id,
                    tool_name: &call.name,
                    is_sub_agent: self.ctx.is_sub_agent,
                    is_ptc_nested: false,
                    succeeded: true,
                },
                raw_content.clone(),
                raw_content,
                None,
            );
        let blocked_by_filter = policy_effects.iter().any(|effect| {
            matches!(
                effect,
                crate::events::EventLog::PolicyEffect { action, .. } if action == "error_fail_closed"
            )
        });
        let mut state_metadata = None;
        for effect in &policy_effects {
            merge_policy_effect_metadata(&mut state_metadata, effect);
        }
        if blocked_by_filter {
            return ToolExecution {
                tool_use_id: call.id,
                tool_name: call.name,
                tool_args: call.fields,
                content: filtered_content,
                conv_content: filtered_conv,
                spawns_sub_agent: false,
                sub_agent_prompt: None,
                sub_agent_fork: false,
                sub_agent_label: None,
                sub_agent_model: None,
                exit_code: None,
                status: crate::tools::metadata::ToolStatus::Blocked(
                    crate::tools::metadata::ToolBlocker::Policy,
                ),
                result_kind: crate::tools::metadata::ToolResultKind::FileRead,
                presentation: None,
                artifacts: Vec::new(),
                signals: Vec::new(),
                failure_source: None,
                plan_command: None,
                context_view_command: None,
                needs_finalization: false,
                state_metadata,
                image_attachment: None,
                extra_image_attachments: Vec::new(),
                todo_advanced: false,
                edited_paths: Vec::new(),
                policy_effects,
                started_at_ms: None,
                duration_ms: None,
            };
        }
        // Commit & filter succeeded — consume the batch budget and record id.
        batch.used_images = batch.used_images.saturating_add(1);
        batch.used_bytes = batch.used_bytes.saturating_add(bytes);
        self.ctx
            .this_turn_image_ids
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(image_id);
        ToolExecution {
            tool_use_id: call.id,
            tool_name: call.name,
            tool_args: call.fields,
            content: filtered_content,
            conv_content: filtered_conv,
            spawns_sub_agent: false,
            sub_agent_prompt: None,
            sub_agent_fork: false,
            sub_agent_label: None,
            sub_agent_model: None,
            exit_code: None,
            status: crate::tools::metadata::ToolStatus::Succeeded,
            result_kind: crate::tools::metadata::ToolResultKind::FileRead,
            presentation: None,
            artifacts: Vec::new(),
            signals: Vec::new(),
            failure_source: None,
            plan_command: None,
            context_view_command: None,
            needs_finalization: false,
            state_metadata,
            image_attachment: Some(attachment),
            extra_image_attachments: Vec::new(),
            todo_advanced: false,
            edited_paths: Vec::new(),
            policy_effects,
            started_at_ms: None,
            duration_ms: None,
        }
    }

    /// Execute an internal verification call (e.g. a scoped external checker running
    /// `Bash`) as long as the tool is reachable via either wire or PTC SDK.
    pub(crate) async fn execute_verifier_call(&self, call: ToolCallEvent) -> Result<ToolExecution> {
        anyhow::ensure!(
            self.ctx.tool_surface.has_any_reachable(&call.name),
            "checker tool '{}' is unavailable in resolved surface",
            call.name
        );
        if let Some(mask) = &self.ctx.tool_mask {
            if !self.allows_tool(&call.name) {
                return Ok(blocked_tool_result(
                    call.id,
                    call.name,
                    call.fields,
                    mask.block_reason.clone(),
                    ToolBlocker::ToolSurface,
                ));
            }
            if mask.block_custom_resource_schemes
                && call.name == "Read"
                && call.input_json["path"].as_str().is_some_and(|p| {
                    p.contains("://")
                        && !["artifact://", "skill://", "rule://", "session://"]
                            .iter()
                            .any(|scheme| p.starts_with(scheme))
                })
            {
                return Ok(blocked_tool_result(
                    call.id,
                    call.name,
                    call.fields,
                    "checker cannot invoke custom resource handlers".into(),
                    ToolBlocker::ToolSurface,
                ));
            }
        }
        if let Some(observer) = &self.ctx.tool_observer
            && let Err(error) = observer.before_prepare_execute(&call.name)
        {
            return Ok(failed_tool_result(
                call.id,
                call.name,
                call.fields,
                format!("{error:#}"),
            ));
        }
        let metadata = self.metadata_for(&call.name);
        match evaluate_tool_gates(&self.ctx, &call, metadata.as_ref(), false).await? {
            GateOutcome::Allow => {}
            GateOutcome::Blocked(blocked) => return Ok(*blocked),
            GateOutcome::Interrupted => return Ok(interrupted_tool_result(call)),
        }
        let mut exec = if let Some(dispatcher) =
            super::dispatch::dispatcher_for_call(&self.ctx, &call)
        {
            let raw =
                super::dispatch::execute_dispatched_raw(&self.ctx, &call, dispatcher, true).await?;
            let (exec, _) =
                super::dispatch::finalize_dispatched_execution(&self.ctx, call, raw, None).await;
            exec
        } else if let Some(tool) = self.find_custom_tool(&call.name).cloned() {
            execute_custom(&self.ctx, &call, tool).await?
        } else {
            let ctx = self.ctx.clone();
            let tool_name = call.name.clone();
            tokio::task::spawn_blocking(move || {
                let tool = tool_registry()
                    .iter()
                    .find(|t| t.metadata().name == tool_name);
                Self::execute_one_sync(&ctx, &call, tool.map(|t| t.as_ref()))
            })
            .await??
        };
        for effect in exec.policy_effects.drain(..) {
            self.ctx.emit_policy_effect(effect).await?;
        }
        Ok(exec)
    }

    async fn dispatch_sequential(
        &self,
        call: ToolCallEvent,
        image_budget: &mut ImageBatchBudget,
    ) -> Result<(ToolExecution, bool)> {
        if let Some(dispatcher) = super::dispatch::dispatcher_for_call(&self.ctx, &call) {
            let raw = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
                super::dispatch::execute_dispatched_raw(&self.ctx, &call, dispatcher, true),
            ))
            .await
            .map_err(|_| anyhow::anyhow!("dispatched sequential tool task panicked"))??;
            let name = call.name.clone();
            let identity = call.storm_identity();
            let (exec, did_mutate) = super::dispatch::finalize_dispatched_execution(
                &self.ctx,
                call,
                raw,
                Some(image_budget),
            )
            .await;
            mark_format_confirmed(&self.storm, &name, &identity, &exec);
            return Ok((exec, did_mutate));
        }
        if call.name == "RunCode" {
            let budget_window = match crate::tools::file::image_limits(&self.ctx) {
                Some(limits) => crate::ptc::tool::PtcImageBudgetWindow {
                    remaining_slots: limits
                        .max_images_per_request
                        .saturating_sub(image_budget.used_images),
                    remaining_bytes: limits
                        .max_image_bytes_per_request
                        .saturating_sub(image_budget.used_bytes),
                    max_images: limits.max_images_per_request,
                    max_bytes: limits.max_image_bytes_per_request,
                    used_images: image_budget.used_images,
                    used_bytes: image_budget.used_bytes,
                },
                None => crate::ptc::tool::PtcImageBudgetWindow {
                    remaining_slots: 0,
                    remaining_bytes: 0,
                    max_images: 0,
                    max_bytes: 0,
                    used_images: 0,
                    used_bytes: 0,
                },
            };
            let started_ms = crate::session::event_log::now_epoch_ms();
            let timer = std::time::Instant::now();
            let (mut exec, added_images, added_bytes) =
                crate::ptc::tool::execute_run_code(&self.ctx, call.clone(), budget_window).await;
            exec.started_at_ms = Some(started_ms);
            exec.duration_ms = Some(u64::try_from(timer.elapsed().as_millis()).unwrap_or(u64::MAX));
            image_budget.used_images = image_budget.used_images.saturating_add(added_images);
            image_budget.used_bytes = image_budget.used_bytes.saturating_add(added_bytes);
            mark_format_confirmed(&self.storm, &call.name, &call.storm_identity(), &exec);
            return Ok((exec, true));
        }
        if let Some(tool) = self.find_custom_tool(&call.name).cloned() {
            let is_mutating = !tool.definition.side_effect_exempt;
            let result = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
                execute_custom(&self.ctx, &call, tool),
            ))
            .await
            .map_err(|_| anyhow::anyhow!("sequential tool task panicked"))??;
            mark_format_confirmed(&self.storm, &call.name, &call.storm_identity(), &result);
            return Ok((result, is_mutating));
        }
        let is_mutating = self.metadata_for(&call.name).is_some_and(|m| m.mutating);
        let ctx = self.ctx.clone();
        let tool_name = call.name.clone();
        let name = call.name.clone();
        let identity = call.storm_identity();
        let storm = self.storm.clone();
        let result = tokio::task::spawn_blocking(move || {
            let tool = tool_registry()
                .iter()
                .find(|t| t.metadata().name == tool_name);
            Self::execute_one_sync(&ctx, &call, tool.map(|t| t.as_ref()))
        })
        .await??;
        mark_format_confirmed(&storm, &name, &identity, &result);
        Ok((result, is_mutating))
    }

    fn execute_one_sync(
        ctx: &ToolContext,
        call: &ToolCallEvent,
        tool_fn: Option<&dyn ToolExec>,
    ) -> Result<ToolExecution> {
        let observer = ctx.tool_observer.as_ref();
        let captured = if let Some(observer) = observer {
            observer.observe_read(
                &call.name,
                &call.id,
                &call.input_json,
                &ctx.read_evidence_context()?,
            )?
        } else {
            None
        };
        let started_ms = crate::session::event_log::now_epoch_ms();
        let timer = std::time::Instant::now();
        let raw = dispatch_tool(ctx, call, tool_fn);
        let elapsed_ms = u64::try_from(timer.elapsed().as_millis()).unwrap_or(u64::MAX);
        if raw.status == ToolStatus::Succeeded
            && let Some(observation) = captured
        {
            observation.on_succeeded()?;
        }
        let mut result = format_dispatched_result(ctx, call, raw);
        result.started_at_ms = Some(started_ms);
        result.duration_ms = Some(elapsed_ms);
        ctx.plan_store.bind_transition(&mut result)?;
        Ok(result)
    }

    pub(crate) async fn recover_plan_transactions(&self) -> Result<()> {
        self.ctx.plan_store.recover_pending(&self.ctx.store).await
    }

    pub(crate) async fn finish_plan_transition(
        &self,
        tool_use_id: &str,
        command: PlanCommand,
    ) -> Result<()> {
        self.ctx
            .plan_store
            .finish_transition(&self.ctx.store, tool_use_id, command)
            .await
    }

    /// VFS `NotImage` fallback: run the ordinary text Read for this call
    /// (classification deferred the decision; the backend reported no
    /// image).
    async fn execute_text_fallback(&self, call: ToolCallEvent) -> ToolExecution {
        let ctx = self.ctx.clone();
        // Static registry reference: safe to move into the blocking task.
        let tool_fn = tool_registry()
            .iter()
            .find(|t| t.metadata().name == call.name)
            .map(|t| t.as_ref());
        let call_for_task = call.clone();
        let name = call.name.clone();
        let identity = call.storm_identity();
        let result = match tokio::task::spawn_blocking(move || {
            Self::execute_one_sync(&ctx, &call_for_task, tool_fn)
        })
        .await
        {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                failed_tool_result(call.id, call.name, call.fields, format!("{error:#}"))
            }
            Err(error) => failed_tool_result(
                call.id.clone(),
                call.name.clone(),
                call.fields.clone(),
                format!("text fallback task failed: {error}"),
            ),
        };
        mark_format_confirmed(&self.storm, &name, &identity, &result);
        result
    }

    /// Whether a candidate call was already confirmed as a pure model-format
    /// decode failure (used to let the recovery guard keep waiting for a real
    /// call instead of rewriting a known format problem).
    pub(crate) fn is_format_confirmed(&self, call: &ToolCallEvent) -> bool {
        if call.parse_error.is_some() {
            return true;
        }
        let Some(metadata) = self.metadata_for(&call.name) else {
            return false;
        };
        self.storm
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_format_confirmed(&call.name, &call.storm_identity(), metadata.mutating)
    }
}

async fn execute_custom_raw(
    ctx: &ToolContext,
    call: &ToolCallEvent,
    tool: crate::tools::extension::RegisteredCustomTool,
    unknown_effect_bail: bool,
) -> Result<(ToolExecOutput, bool, bool)> {
    let definition = &tool.definition;
    let started = std::time::Instant::now();
    let timeout = crate::tools::process::resolve_tool_timeout(
        None,
        ctx.tool_config.tool_timeout_secs,
        ctx.tool_config.tool_timeout_max_secs,
    )?;
    let timeout_secs = timeout.as_secs();
    let call_cancel = ctx.cancel.linked_child_token();
    let tool_ctx = crate::tools::extension::ToolExecutionContext::new(
        ctx.cwd.clone(),
        ctx.interrupt.as_atomic(),
    )
    .with_call_id(call.id.clone())
    .with_cancel_token(call_cancel.clone())
    .with_timeout(timeout)
    .with_memo_epoch(ctx.memo_epoch.load(std::sync::atomic::Ordering::SeqCst));
    let execution = tool.executor.execute(call.input_json.clone(), tool_ctx);
    tokio::pin!(execution);
    let deadline = tokio::time::sleep(std::time::Duration::from_secs(timeout_secs));
    tokio::pin!(deadline);
    let result = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => {
            call_cancel.cancel();
            Err(format!("custom tool {} cancelled", definition.name))
        }
        _ = ctx.interrupt.notified() => {
            call_cancel.cancel();
            Err(format!("custom tool {} interrupted", definition.name))
        }
        result = &mut execution => Ok(result),
        _ = &mut deadline => {
            call_cancel.cancel();
            Err(format!("custom tool {} timed out after {timeout_secs}s", definition.name))
        }
    };
    let result = match result {
        Ok(returned) => returned,
        Err(reason) => {
            // Tracked extensions are journaled before dispatch, including those
            // declared read-only. An abandoned future cannot confirm its effect.
            if unknown_effect_bail
                && (definition.mutating
                    || ctx
                        .effect_journal
                        .as_ref()
                        .is_some_and(|journal| journal.has_pending_effect(&call.id)))
            {
                anyhow::bail!("{reason}");
            }
            Err(crate::tools::extension::ToolError::new(reason))
        }
    };
    let raw = match result {
        Ok(output) => {
            let status = if output.success {
                ToolStatus::Succeeded
            } else {
                failed_status(&output.content, output.exit_code, None)
            };
            ToolExecOutput {
                content: output.content,
                is_bash: false,
                conv_content: output.conversation_content.unwrap_or_default(),
                exit_code: output.exit_code,
                wall_ms: Some(started.elapsed().as_millis()),
                no_mutation: false,
                memo_candidate: None,
                spawns_sub_agent: false,
                status,
                diagnostics: Vec::new(),
                plan_command: None,
                context_view_command: None,
                state_metadata: None,
                result_kind: definition.result_kind,
                presentation: None,
                structured_value: output.structured_value,
                failure_source: None,
                file_summary_metrics: None,
            }
        }
        Err(error) => {
            let detail = error.to_string();
            let argument = error.is_argument();
            let mut failed = ToolExecOutput::failed(
                format!("Error: tool execution failed: {detail}"),
                if argument {
                    ToolStatus::Failed(ToolFailureKind::ArgumentInvalid)
                } else {
                    failed_status(&detail, None, None)
                },
                definition.result_kind,
                Some(started.elapsed().as_millis()),
            );
            if argument {
                failed.failure_source = Some(ToolFailureSource::ModelFormat);
            }
            failed
        }
    };
    let succeeded = raw.status.is_success();
    Ok((raw, definition.mutating, succeeded))
}

async fn execute_custom(
    ctx: &ToolContext,
    call: &ToolCallEvent,
    tool: crate::tools::extension::RegisteredCustomTool,
) -> Result<ToolExecution> {
    let started_ms = crate::session::event_log::now_epoch_ms();
    let timer = std::time::Instant::now();
    let (raw, mutating, succeeded) = execute_custom_raw(ctx, call, tool, true).await?;
    let elapsed_ms = u64::try_from(timer.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut formatted = format_dispatched_result(ctx, call, raw);
    formatted.started_at_ms = Some(started_ms);
    formatted.duration_ms = Some(elapsed_ms);
    if mutating && succeeded {
        ctx.bump_mutation();
    }
    Ok(formatted)
}

/// Nested programmatic dispatch for `PtcDispatchBridge`. Preserves snapshots,
/// read memos, image cache storage, and JSON validity notes, while deferring
/// `ImageBatchBudget` admission and outer artifact spill to `RunCode`.
pub(crate) async fn execute_nested_tool_call(
    ctx: &Arc<ToolContext>,
    call: ToolCallEvent,
) -> Result<NestedToolOutcome> {
    anyhow::ensure!(
        call.name != "RunCode" && ctx.tool_surface.has_programmatic(&call.name),
        "tool '{}' is not callable inside RunCode",
        call.name
    );
    ctx.persistence_fault.check()?;
    let metadata = super::metadata_for_tool(ctx, tool_registry(), &call.name);
    match evaluate_tool_gates(ctx, &call, metadata.as_ref(), true).await? {
        GateOutcome::Allow => {}
        GateOutcome::Blocked(exec) => {
            return Ok(NestedToolOutcome {
                rendered_text: exec.content,
                structured_value: None,
                status: exec.status,
                exit_code: None,
                result_kind: exec.result_kind,
                unknown_effect: false,
                todo_advanced: false,
                edited_paths: Vec::new(),
                image: None,
                policy_effects: Vec::new(),
            });
        }
        GateOutcome::Interrupted => {
            return Ok(NestedToolOutcome {
                rendered_text: "Error: tool execution interrupted".to_string(),
                structured_value: None,
                status: ToolStatus::Interrupted,
                exit_code: None,
                result_kind: metadata
                    .as_ref()
                    .map_or(ToolResultKind::Text, |m| m.result_kind),
                unknown_effect: false,
                todo_advanced: false,
                edited_paths: Vec::new(),
                image: None,
                policy_effects: Vec::new(),
            });
        }
    }

    if let Some(observer) = &ctx.tool_observer
        && let Err(error) = observer.before_prepare_execute(&call.name)
    {
        return Ok(NestedToolOutcome {
            rendered_text: format!("{error:#}"),
            structured_value: None,
            status: ToolStatus::Failed(ToolFailureKind::Unknown),
            exit_code: None,
            result_kind: metadata
                .as_ref()
                .map_or(ToolResultKind::Text, |m| m.result_kind),
            unknown_effect: false,
            todo_advanced: false,
            edited_paths: Vec::new(),
            image: None,
            policy_effects: Vec::new(),
        });
    }

    if let Some(dispatcher) = super::dispatch::dispatcher_for_call(ctx, &call) {
        let raw = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
            super::dispatch::execute_dispatched_raw(ctx, &call, dispatcher, false),
        ))
        .await
        .map_err(|_| anyhow::anyhow!("nested dispatched tool task panicked"))??;
        return super::dispatch::finalize_nested_dispatched(ctx, &call, raw).await;
    }

    if call.name == "Read" {
        let path_str = call
            .input_json
            .get("path")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let ctx_cls = ctx.clone();
        let classified = tokio::task::spawn_blocking(move || {
            let selection = match crate::resources::selector::split_read_path_selection(&path_str) {
                Ok(selection) => selection,
                Err(_) => return Ok(crate::tools::file::ImageReadKind::NotImage),
            };
            crate::tools::file::classify_image_read(&ctx_cls, &path_str, &selection)
        })
        .await??;

        if !matches!(classified, crate::tools::file::ImageReadKind::NotImage) {
            let prepared = match classified {
                crate::tools::file::ImageReadKind::VfsCandidate {
                    display_path,
                    has_selector,
                } => {
                    let ctx_prep = ctx.clone();
                    match tokio::task::spawn_blocking(move || {
                        crate::tools::file::prepare_vfs_candidate(
                            &ctx_prep,
                            display_path,
                            has_selector,
                        )
                    })
                    .await??
                    {
                        crate::tools::file::VfsImageOutcome::Image(prepared) => Some(prepared),
                        crate::tools::file::VfsImageOutcome::NotImage => None,
                    }
                }
                other => {
                    let ctx_prep = ctx.clone();
                    let prepared = tokio::task::spawn_blocking(move || {
                        crate::tools::file::prepare_image_read(&ctx_prep, other)
                    })
                    .await??;
                    Some(prepared)
                }
            };
            if let Some(prepared) = prepared {
                let observer_capture = if let Some(observer) = &ctx.tool_observer {
                    let evidence_context = ctx.read_evidence_context()?;
                    observer.observe_read(
                        &call.name,
                        &call.id,
                        &call.input_json,
                        &evidence_context,
                    )?
                } else {
                    None
                };
                if let Some(observation) = observer_capture.as_deref() {
                    observation.verify_bytes(&prepared.bytes)?;
                }
                let bytes = prepared.bytes.len() as u64;
                let image_id = match &prepared.existing_id {
                    Some(id) => id.clone(),
                    None => {
                        let cache = ctx.image_cache.clone();
                        let raw_bytes = prepared.bytes.clone();
                        tokio::task::spawn_blocking(move || cache.commit(&raw_bytes)).await??
                    }
                };
                if let Some(observation) = observer_capture {
                    observation.on_succeeded()?;
                }
                let attachment = crate::tools::image::ImageAttachment {
                    image_id,
                    format: prepared.info.format,
                    width: prepared.info.width,
                    height: prepared.info.height,
                    bytes,
                    name: prepared.name,
                };
                let summary = attachment.summary(&prepared.display_path);
                let (filtered_text, _, _, _, _, policy_effects) =
                    super::format::apply_tool_output_filters(
                        ctx,
                        crate::tools::rim_hooks::ToolOutputFilterContext {
                            session_id: &ctx.session_id,
                            call_id: &call.id,
                            tool_name: &call.name,
                            is_sub_agent: ctx.is_sub_agent,
                            is_ptc_nested: true,
                            succeeded: true,
                        },
                        summary,
                        String::new(),
                        None,
                    );
                let blocked_by_filter = policy_effects.iter().any(|effect| {
                    matches!(
                        effect,
                        crate::events::EventLog::PolicyEffect { action, .. } if action == "error_fail_closed"
                    )
                });
                for effect in &policy_effects {
                    ctx.emit_policy_effect(effect.clone()).await?;
                }
                if blocked_by_filter {
                    return Ok(NestedToolOutcome {
                        rendered_text: filtered_text,
                        structured_value: None,
                        status: ToolStatus::Blocked(ToolBlocker::Policy),
                        exit_code: None,
                        result_kind: ToolResultKind::FileRead,
                        unknown_effect: false,
                        todo_advanced: false,
                        edited_paths: Vec::new(),
                        image: None,
                        policy_effects: Vec::new(),
                    });
                }
                return Ok(NestedToolOutcome {
                    rendered_text: filtered_text,
                    structured_value: None,
                    status: ToolStatus::Succeeded,
                    exit_code: None,
                    result_kind: ToolResultKind::FileRead,
                    unknown_effect: false,
                    todo_advanced: false,
                    edited_paths: Vec::new(),
                    image: Some((attachment, prepared.display_path)),
                    policy_effects: Vec::new(),
                });
            }
        }
    }

    if let Some(tool) = ctx
        .custom_tools
        .iter()
        .find(|t| t.definition.name == call.name)
        .cloned()
    {
        let (raw, mutating, succeeded) = futures::FutureExt::catch_unwind(
            std::panic::AssertUnwindSafe(execute_custom_raw(ctx, &call, tool, false)),
        )
        .await
        .map_err(|_| anyhow::anyhow!("nested custom tool task panicked"))??;
        if mutating && succeeded {
            ctx.bump_mutation();
        }
        let mut outcome = format_nested_dispatched_result(ctx, &call, raw, mutating);
        for effect in outcome.policy_effects.drain(..) {
            ctx.emit_policy_effect(effect).await?;
        }
        return Ok(outcome);
    }

    let ctx_sync = ctx.clone();
    let mut outcome = tokio::task::spawn_blocking(move || {
        let captured = if let Some(observer) = ctx_sync.tool_observer.as_ref() {
            observer.observe_read(
                &call.name,
                &call.id,
                &call.input_json,
                &ctx_sync.read_evidence_context()?,
            )?
        } else {
            None
        };
        let tool_fn = tool_registry()
            .iter()
            .find(|t| t.metadata().name == call.name)
            .map(|t| t.as_ref());
        let is_mutating = tool_fn.is_some_and(|t| t.metadata().mutating);
        let raw = dispatch_tool(&ctx_sync, &call, tool_fn);
        if raw.status == ToolStatus::Succeeded
            && let Some(observation) = captured
        {
            observation.on_succeeded()?;
        }
        Ok::<_, anyhow::Error>(format_nested_dispatched_result(
            &ctx_sync,
            &call,
            raw,
            is_mutating,
        ))
    })
    .await??;
    for effect in outcome.policy_effects.drain(..) {
        ctx.emit_policy_effect(effect).await?;
    }
    Ok(outcome)
}

pub(super) fn failed_status(
    content: &str,
    exit_code: Option<i32>,
    termination: Option<crate::tools::process::ProcessTermination>,
) -> ToolStatus {
    use crate::tools::process::ProcessTermination;
    // Structured supervision facts win over output text: a command that
    // merely printed the word "timeout" (or exited 130 on purpose) must not
    // be reclassified by keyword sniffing.
    if let Some(termination) = termination {
        match termination {
            ProcessTermination::Interrupted => return ToolStatus::Interrupted,
            ProcessTermination::TimedOut => {
                return ToolStatus::Failed(ToolFailureKind::Timeout);
            }
            ProcessTermination::Signaled(_) => {
                return ToolStatus::Failed(ToolFailureKind::ProcessFailed);
            }
            ProcessTermination::Exited(0) => {}
            ProcessTermination::Exited(_) => {
                return ToolStatus::Failed(ToolFailureKind::ProcessFailed);
            }
        }
    }
    let kind = crate::tools::metadata::classify_failure_kind(content, exit_code);
    if kind == ToolFailureKind::Aborted && content.to_lowercase().contains("interrupt") {
        ToolStatus::Interrupted
    } else {
        ToolStatus::Failed(kind)
    }
}

fn dispatch_tool(
    ctx: &ToolContext,
    call: &ToolCallEvent,
    tool_fn: Option<&dyn ToolExec>,
) -> ToolExecOutput {
    if let Some(t) = tool_fn {
        let metadata = t.metadata();
        let started = std::time::Instant::now();
        match t.execute(&call.input_json, ctx) {
            Ok(outcome) => {
                let status = if outcome.success {
                    ToolStatus::Succeeded
                } else {
                    failed_status(&outcome.content, outcome.exit_code, outcome.termination)
                };
                ToolExecOutput {
                    content: outcome.content,
                    is_bash: outcome.is_bash,
                    conv_content: outcome.conversation_content,
                    exit_code: outcome.exit_code,
                    wall_ms: Some(started.elapsed().as_millis()),
                    no_mutation: outcome.no_mutation,
                    memo_candidate: outcome.memo_candidate,
                    spawns_sub_agent: metadata.spawns_sub_agent,
                    status,
                    diagnostics: outcome.diagnostics,
                    plan_command: outcome.plan_command,
                    context_view_command: outcome.context_view_command,
                    state_metadata: outcome.state_metadata,
                    result_kind: metadata.result_kind,
                    presentation: outcome.presentation,
                    structured_value: outcome.structured_value,
                    failure_source: None,
                    file_summary_metrics: outcome.file_summary_metrics,
                }
            }
            Err(e) => {
                let detail = e.to_string();
                // Argument decoding failures are model-format provenance: the
                // shared decode helper or an explicit `ToolError::argument`
                // guarantees no side effect happened before the error.
                let argument_error = crate::tools::args::is_argument_error(&e)
                    || e.downcast_ref::<crate::tools::extension::ToolError>()
                        .is_some_and(crate::tools::extension::ToolError::is_argument);
                let status = if argument_error {
                    ToolStatus::Failed(ToolFailureKind::ArgumentInvalid)
                } else {
                    failed_status(&detail, None, None)
                };
                // A failed execute must never mark the call as spawning a
                // sub-agent: the coordinator would launch a child with raw
                // fields even though the executor rejected the input.
                let mut failed = ToolExecOutput::failed(
                    format!("Error: tool execution failed: {detail}"),
                    status,
                    metadata.result_kind,
                    None,
                );
                if argument_error {
                    failed.failure_source = Some(ToolFailureSource::ModelFormat);
                }
                failed
            }
        }
    } else {
        ToolExecOutput::failed(
            format!("Error: tool execution failed: unknown tool: {}", call.name),
            ToolStatus::Failed(ToolFailureKind::Unknown),
            ToolResultKind::Text,
            None,
        )
    }
}

pub(super) fn hashline_target_paths(input: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in input.lines() {
        let trimmed = line.trim_start();
        if let Some(path) = crate::tools::hashline::section_header_path(line) {
            paths.push(path);
        } else if trimmed.starts_with("MV") && trimmed[2..].starts_with(char::is_whitespace) {
            // A moved file lands at the destination: validate the target so
            // `MV source.json -> destination.json` is still covered.
            let destination = trimmed[2..].trim();
            let destination = destination
                .strip_prefix(['\'', '"'])
                .and_then(|rest| rest.strip_suffix(['\'', '"']))
                .unwrap_or(destination);
            if !destination.is_empty() {
                paths.push(destination.to_string());
            }
        }
    }
    paths
}

/// Parse check for one JSON-ish file. `.jsonl` is validated line by line
/// (each line is an independent JSON value); `.json` is validated as a whole.
/// Returns Ok(()) or Err(line_number).
fn json_parse_check(path: &Path, content: &str) -> std::result::Result<(), usize> {
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".jsonl"))
    {
        for (index, line) in content.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if serde_json::from_str::<serde_json::Value>(line).is_err() {
                return Err(index + 1);
            }
        }
        Ok(())
    } else {
        match serde_json::from_str::<serde_json::Value>(content) {
            Ok(_) => Ok(()),
            Err(error) => Err(error.line()),
        }
    }
}

/// For a successful Edit/Write on `.json`/`.jsonl` targets, verify every
/// touched file parses and return short note lines (or None when not
/// applicable). Edit inputs may contain several `[path#TAG]` sections and MV
/// destinations; each JSON target is checked. The note is capped so a large
/// batch cannot push the result past the configured limit.
pub(super) fn json_validity_note(ctx: &ToolContext, call: &ToolCallEvent) -> Option<String> {
    let paths: Vec<String> = if let Some(path) = call.fields.get("path") {
        vec![path.clone()]
    } else {
        call.fields
            .get("input")
            .map(|input| hashline_target_paths(input.as_str()))
            .unwrap_or_default()
    };
    let mut notes = Vec::new();
    for path_str in paths {
        if !(path_str.ends_with(".json") || path_str.ends_with(".jsonl")) {
            continue;
        }
        let path = resolve_summary_path(&ctx.cwd, &path_str);
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        match json_parse_check(&path, &content) {
            Ok(()) => notes.push(format!("JSON parse: ok ({path_str})")),
            Err(line) => notes.push(format!("JSON parse failed at line {line} ({path_str})")),
        }
    }
    if notes.is_empty() {
        return None;
    }
    let joined = notes.join("\n");
    // Keep the note within the result budget: many-file batches collapse to
    // one summary line instead of pushing the output past the limit.
    let note = if joined.len() <= ctx.tool_config.tool_result_max_bytes / 4 {
        format!("\n{joined}")
    } else {
        let ok_count = notes
            .iter()
            .filter(|n| n.starts_with("JSON parse: ok"))
            .count();
        let failed_count = notes.len() - ok_count;
        format!("\nJSON parse: {ok_count} ok, {failed_count} failed")
    };
    Some(note)
}

pub(super) fn resolve_summary_path(cwd: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}
