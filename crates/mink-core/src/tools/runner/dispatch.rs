//! Host-level [`ToolDispatcher`](crate::tools::extension::ToolDispatcher) routing,
//! timeout/cancellation supervision, and single-sided result finalization.

use super::format::{
    apply_tool_output_filters, compress_repeated_lines, format_tool_result_with_artifact,
    strip_bash_ansi,
};
use super::*;
use crate::tools::extension::{ToolDispatcher, ToolError, ToolExecutionContext, ToolOutput};
use std::time::Duration;

/// Built-in control-plane tools bound to the session state machine and
/// orchestrator. Hosts must never intercept these via [`ToolDispatcher`].
pub(crate) fn is_control_plane_tool(name: &str) -> bool {
    matches!(
        name,
        "TodoRead"
            | "TodoWrite"
            | "TodoAdvance"
            | "PlanDraft"
            | "PlanConfirm"
            | "PlanClear"
            | "SelectProjection"
            | "SubAgent"
    )
}

/// Whether `call` explicitly targets a cloud-resident session resource URI
/// (`artifact://`, `skill://`, `rule://`, `session://`, `image://`, custom
/// registered resource handlers, or unknown URL schemes that must fail closed
/// in the core runtime).
///
/// Note: `Grep` with an omitted `path` defaults to searching the workspace root
/// and is NOT treated as a cloud-resident resource call.
pub(super) fn is_cloud_resident_resource_call(ctx: &ToolContext, call: &ToolCallEvent) -> bool {
    if !matches!(call.name.as_str(), "Read" | "Grep") {
        return false;
    }
    let Some(raw_path) = call
        .input_json
        .get("path")
        .and_then(serde_json::Value::as_str)
    else {
        return false;
    };
    if raw_path.starts_with("image://") {
        return true;
    }
    if ctx.resource_router.can_handle(raw_path) || ctx.resource_router.is_url_like(raw_path) {
        return true;
    }
    if let Ok(selection) = crate::resources::selector::split_read_path_selection(raw_path)
        && (selection.path.starts_with("image://")
            || ctx.resource_router.can_handle(&selection.path)
            || ctx.resource_router.is_url_like(&selection.path))
    {
        return true;
    }
    false
}

/// Resolve the host [`ToolDispatcher`] that should execute `call`, if any.
pub(super) fn dispatcher_for_call(
    ctx: &ToolContext,
    call: &ToolCallEvent,
) -> Option<Arc<dyn ToolDispatcher>> {
    if is_control_plane_tool(&call.name) {
        return None;
    }
    if ctx
        .custom_tools
        .iter()
        .any(|tool| tool.definition.name == call.name)
    {
        return None;
    }
    if is_cloud_resident_resource_call(ctx, call) {
        return None;
    }
    ctx.tool_dispatcher
        .as_ref()
        .filter(|dispatcher| dispatcher.handles(&call.name))
        .cloned()
}

pub(super) fn resolve_dispatched_timeout(
    ctx: &ToolContext,
    call: &ToolCallEvent,
) -> std::result::Result<Duration, ToolError> {
    if call.name == "RunCode" {
        let max_secs = ctx.tool_config.ptc.max_timeout_secs;
        let default_secs = ctx.tool_config.ptc.timeout_secs.min(max_secs);
        return match call.input_json.get("timeout") {
            None | Some(serde_json::Value::Null) => Ok(Duration::from_secs(default_secs)),
            Some(value) => {
                let Some(secs) = value.as_u64() else {
                    return Err(ToolError::argument(
                        "invalid tool arguments: timeout must be a positive integer",
                    ));
                };
                if secs == 0 {
                    return Err(ToolError::argument(
                        "invalid tool arguments: timeout must be >= 1",
                    ));
                }
                if secs > max_secs {
                    return Err(ToolError::argument(format!(
                        "Error: timeout must not exceed {max_secs} seconds; got {secs}"
                    )));
                }
                Ok(Duration::from_secs(secs))
            }
        };
    }

    if matches!(call.name.as_str(), "Bash" | "Python" | "PythonSandbox") {
        let explicit = match call.input_json.get("timeout") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => {
                let Some(secs) = value.as_u64() else {
                    return Err(ToolError::argument(
                        "invalid tool arguments: timeout must be a positive integer",
                    ));
                };
                Some(secs)
            }
        };
        return crate::tools::process::resolve_tool_timeout(
            explicit,
            ctx.tool_config.tool_timeout_secs,
            ctx.tool_config.tool_timeout_max_secs,
        )
        .map_err(|error| ToolError::argument(error.to_string()));
    }

    crate::tools::process::resolve_tool_timeout(
        None,
        ctx.tool_config.tool_timeout_secs,
        ctx.tool_config.tool_timeout_max_secs,
    )
    .map_err(|error| ToolError::new(error.to_string()))
}

pub(super) struct DispatchedRaw {
    pub(super) result: std::result::Result<ToolOutput, ToolError>,
    pub(super) metadata: ToolMetadata,
    pub(super) started_at_ms: u64,
    pub(super) duration_ms: u64,
    pub(super) interrupted: bool,
}

pub(super) async fn execute_dispatched_raw(
    ctx: &ToolContext,
    call: &ToolCallEvent,
    dispatcher: Arc<dyn ToolDispatcher>,
    unknown_effect_bail: bool,
) -> Result<DispatchedRaw> {
    let metadata = super::metadata_for_tool(ctx, tool_registry(), &call.name)
        .unwrap_or_else(|| ToolMetadata::new("unknown", ApprovalTier::Exec, ToolResultKind::Text));
    let started_at_ms = crate::session::event_log::now_epoch_ms();
    let timer = std::time::Instant::now();

    let timeout = match resolve_dispatched_timeout(ctx, call) {
        Ok(timeout) => timeout,
        Err(error) => {
            return Ok(DispatchedRaw {
                result: Err(error),
                metadata,
                started_at_ms,
                duration_ms: u64::try_from(timer.elapsed().as_millis()).unwrap_or(u64::MAX),
                interrupted: false,
            });
        }
    };

    let call_cancel = ctx.cancel.linked_child_token();
    let mut tool_ctx = ToolExecutionContext::new(ctx.cwd.clone(), ctx.interrupt.as_atomic())
        .with_call_id(call.id.clone())
        .with_cancel_token(call_cancel.clone())
        .with_timeout(timeout)
        .with_memo_epoch(ctx.memo_epoch.load(std::sync::atomic::Ordering::SeqCst));
    if call.name == "RunCode" {
        tool_ctx = tool_ctx.with_allowed_ptc_tools(crate::ptc::tool::effective_ptc_tool_names(ctx));
    }

    let execution = dispatcher.execute(&call.name, call.input_json.clone(), tool_ctx);
    tokio::pin!(execution);
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);

    enum SelectOutcome {
        Completed(std::result::Result<ToolOutput, ToolError>),
        Interrupted(String),
        TimedOut(String),
    }

    let selected = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => {
            call_cancel.cancel();
            SelectOutcome::Interrupted(format!("dispatched tool {} cancelled", call.name))
        }
        _ = ctx.interrupt.notified() => {
            call_cancel.cancel();
            SelectOutcome::Interrupted(format!("dispatched tool {} interrupted", call.name))
        }
        result = &mut execution => SelectOutcome::Completed(result),
        _ = &mut deadline => {
            call_cancel.cancel();
            SelectOutcome::TimedOut(format!(
                "dispatched tool {} timed out after {}s",
                call.name,
                timeout.as_secs()
            ))
        }
    };

    let duration_ms = u64::try_from(timer.elapsed().as_millis()).unwrap_or(u64::MAX);
    match selected {
        SelectOutcome::Completed(result) => Ok(DispatchedRaw {
            result,
            metadata,
            started_at_ms,
            duration_ms,
            interrupted: false,
        }),
        SelectOutcome::Interrupted(reason) => {
            if unknown_effect_bail
                && (metadata.mutating
                    || ctx
                        .effect_journal
                        .as_ref()
                        .is_some_and(|journal| journal.has_pending_effect(&call.id)))
            {
                anyhow::bail!("{reason}");
            }
            Ok(DispatchedRaw {
                result: Err(ToolError::new(reason)),
                metadata,
                started_at_ms,
                duration_ms,
                interrupted: true,
            })
        }
        SelectOutcome::TimedOut(reason) => {
            if unknown_effect_bail
                && (metadata.mutating
                    || ctx
                        .effect_journal
                        .as_ref()
                        .is_some_and(|journal| journal.has_pending_effect(&call.id)))
            {
                anyhow::bail!("{reason}");
            }
            Ok(DispatchedRaw {
                result: Err(ToolError::new(reason)),
                metadata,
                started_at_ms,
                duration_ms,
                interrupted: false,
            })
        }
    }
}

/// Single-sided cloud finalization for a [`ToolDispatcher`] result.
///
/// Deliberately skips local-disk `file_tool_result_summary_sync`,
/// `json_validity_note`, `ReadMemo::record`, and duplicate header composition,
/// while preserving ANSI cleaning, `ToolOutputFilter`, artifact spill,
/// v7 §4 image validation & `ImageBatchBudget`, mutation epoch bump, and
/// `edited_paths`.
///
/// Returns `(ToolExecution, did_mutate)`.
pub(super) async fn finalize_dispatched_execution(
    ctx: &ToolContext,
    call: ToolCallEvent,
    raw: DispatchedRaw,
    image_budget: Option<&mut ImageBatchBudget>,
) -> (ToolExecution, bool) {
    let mut local_budget = ImageBatchBudget::default();
    let budget = image_budget.unwrap_or(&mut local_budget);

    let output = match raw.result {
        Ok(output) => output,
        Err(error) => {
            let detail = error.to_string();
            let argument = error.is_argument();
            let status = if raw.interrupted {
                ToolStatus::Interrupted
            } else if argument {
                ToolStatus::Failed(ToolFailureKind::ArgumentInvalid)
            } else {
                super::batch::failed_status(&detail, None, None)
            };
            let content = format!("Error: tool execution failed: {detail}");
            let (filtered_content, _, _, _, _, policy_effects) = apply_tool_output_filters(
                ctx,
                crate::tools::rim_hooks::ToolOutputFilterContext {
                    session_id: &ctx.session_id,
                    call_id: &call.id,
                    tool_name: &call.name,
                    is_sub_agent: ctx.is_sub_agent,
                    is_ptc_nested: false,
                    succeeded: false,
                },
                content,
                String::new(),
                None,
            );
            let mut state_metadata = None;
            for effect in &policy_effects {
                merge_policy_effect_metadata(&mut state_metadata, effect);
            }
            let status = if policy_effects.iter().any(|effect| {
                matches!(
                    effect,
                    crate::events::EventLog::PolicyEffect { action, .. } if action == "error_fail_closed"
                )
            }) {
                ToolStatus::Blocked(ToolBlocker::Policy)
            } else {
                status
            };
            let formatted = format_tool_result_with_artifact(
                &call.name,
                &filtered_content,
                ctx.tool_config.tool_result_max_bytes,
                ctx,
            );
            let exec = ToolExecution {
                tool_use_id: call.id,
                tool_name: call.name,
                tool_args: call.fields,
                content: formatted.content,
                conv_content: String::new(),
                spawns_sub_agent: false,
                sub_agent_prompt: None,
                sub_agent_fork: false,
                sub_agent_label: None,
                sub_agent_model: None,
                exit_code: None,
                status,
                result_kind: raw.metadata.result_kind,
                presentation: None,
                artifacts: formatted.artifacts,
                signals: Vec::new(),
                failure_source: argument.then_some(ToolFailureSource::ModelFormat),
                plan_command: None,
                context_view_command: None,
                needs_finalization: false,
                state_metadata,
                image_attachment: None,
                extra_image_attachments: Vec::new(),
                todo_advanced: false,
                edited_paths: Vec::new(),
                policy_effects,
                started_at_ms: Some(raw.started_at_ms),
                duration_ms: Some(raw.duration_ms),
            };
            return (exec, false);
        }
    };

    let mut status = if output.success {
        ToolStatus::Succeeded
    } else {
        super::batch::failed_status(&output.content, output.exit_code, output.termination)
    };
    let is_bash = call.name == "Bash";
    let mut content = if is_bash {
        strip_bash_ansi(&output.content)
    } else {
        output.content
    };
    let mut conv_content = output.conversation_content.unwrap_or_default();

    let mut pending_attachments = Vec::new();
    let mut pending_images = 0usize;
    let mut pending_bytes = 0u64;
    let mut image_budget_notes = Vec::new();

    if status.is_success() && !output.images.is_empty() {
        let Some(limits) = crate::tools::file::image_limits(ctx) else {
            let mut exec = failed_tool_result(
                call.id,
                call.name,
                call.fields,
                "Error: image reading is not enabled in this session".to_string(),
            );
            exec.result_kind = raw.metadata.result_kind;
            exec.started_at_ms = Some(raw.started_at_ms);
            exec.duration_ms = Some(raw.duration_ms);
            return (exec, false);
        };

        for img in output.images {
            let display_path = img
                .display_path
                .unwrap_or_else(|| call.fields.get("path").cloned().unwrap_or_default());
            let prepared = match crate::tools::file::validate_image_bytes_against_limits(
                img.bytes,
                &limits,
                display_path.clone(),
                img.name,
                None,
            ) {
                Ok(prepared) => prepared,
                Err(error) => {
                    let mut exec =
                        failed_tool_result(call.id, call.name, call.fields, format!("{error:#}"));
                    exec.result_kind = raw.metadata.result_kind;
                    exec.started_at_ms = Some(raw.started_at_ms);
                    exec.duration_ms = Some(raw.duration_ms);
                    return (exec, false);
                }
            };
            let bytes = prepared.bytes.len() as u64;
            let next_images = budget.used_images.saturating_add(pending_images);
            let next_bytes = budget
                .used_bytes
                .saturating_add(pending_bytes)
                .saturating_add(bytes);
            if next_images >= limits.max_images_per_request
                || next_bytes > limits.max_image_bytes_per_request
            {
                if call.name == "Read" {
                    let mut exec = failed_tool_result(
                        call.id,
                        call.name,
                        call.fields,
                        format!(
                            "Error: image attachment batch limit exceeded: usage {}/{} images and {}/{} bytes; use fewer Read calls in this batch",
                            next_images,
                            limits.max_images_per_request,
                            budget.used_bytes.saturating_add(pending_bytes),
                            limits.max_image_bytes_per_request
                        ),
                    );
                    exec.result_kind = raw.metadata.result_kind;
                    exec.started_at_ms = Some(raw.started_at_ms);
                    exec.duration_ms = Some(raw.duration_ms);
                    return (exec, false);
                }
                image_budget_notes.push(format!(
                    "Image {} omitted: image attachment batch limit exceeded (usage {}/{} images, {}/{} bytes).",
                    if prepared.display_path.is_empty() {
                        prepared.name.as_str()
                    } else {
                        prepared.display_path.as_str()
                    },
                    next_images,
                    limits.max_images_per_request,
                    budget.used_bytes.saturating_add(pending_bytes),
                    limits.max_image_bytes_per_request
                ));
                continue;
            }
            let cache = ctx.image_cache.clone();
            let raw_bytes = prepared.bytes.clone();
            let image_id = match tokio::task::spawn_blocking(move || cache.commit(&raw_bytes)).await
            {
                Ok(Ok(id)) => id,
                Ok(Err(error)) => {
                    let mut exec = failed_tool_result(
                        call.id,
                        call.name,
                        call.fields,
                        format!("Error: failed to persist image: {error:#}"),
                    );
                    exec.result_kind = raw.metadata.result_kind;
                    exec.started_at_ms = Some(raw.started_at_ms);
                    exec.duration_ms = Some(raw.duration_ms);
                    return (exec, false);
                }
                Err(error) => {
                    let mut exec = failed_tool_result(
                        call.id,
                        call.name,
                        call.fields,
                        format!("Error: failed to persist image: {error:#}"),
                    );
                    exec.result_kind = raw.metadata.result_kind;
                    exec.started_at_ms = Some(raw.started_at_ms);
                    exec.duration_ms = Some(raw.duration_ms);
                    return (exec, false);
                }
            };
            let attachment = crate::tools::image::ImageAttachment {
                image_id,
                format: prepared.info.format,
                width: prepared.info.width,
                height: prepared.info.height,
                bytes,
                name: prepared.name,
            };
            if call.name == "Read" && content.trim().is_empty() {
                content = attachment.summary(&prepared.display_path);
            }
            pending_images = pending_images.saturating_add(1);
            pending_bytes = pending_bytes.saturating_add(bytes);
            pending_attachments.push(attachment);
        }
    }

    if !image_budget_notes.is_empty() {
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(&image_budget_notes.join("\n"));
    }

    let (filtered_content, filtered_conv, _, _, conv_mutated, policy_effects) =
        apply_tool_output_filters(
            ctx,
            crate::tools::rim_hooks::ToolOutputFilterContext {
                session_id: &ctx.session_id,
                call_id: &call.id,
                tool_name: &call.name,
                is_sub_agent: ctx.is_sub_agent,
                is_ptc_nested: false,
                succeeded: status.is_success(),
            },
            content,
            conv_content,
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
        status = ToolStatus::Blocked(ToolBlocker::Policy);
        pending_attachments.clear();
    } else if !pending_attachments.is_empty() {
        budget.used_images = budget.used_images.saturating_add(pending_images);
        budget.used_bytes = budget.used_bytes.saturating_add(pending_bytes);
        let mut turn_ids = ctx
            .this_turn_image_ids
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for attachment in &pending_attachments {
            turn_ids.insert(attachment.image_id.clone());
        }
    }

    let formatted = format_tool_result_with_artifact(
        &call.name,
        &filtered_content,
        ctx.tool_config.tool_result_max_bytes,
        ctx,
    );
    let final_output = if is_bash {
        compress_repeated_lines(&formatted.content)
    } else {
        formatted.content
    };
    conv_content = filtered_conv;
    if call.name == "Edit" && !conv_mutated {
        conv_content = final_output.clone();
    } else if !conv_content.is_empty() && conv_content.len() > ctx.tool_config.tool_result_max_bytes
    {
        conv_content = format_tool_result(&conv_content, ctx.tool_config.tool_result_max_bytes);
    }

    let did_mutate = raw.metadata.mutating && !output.no_mutation && status.is_success();
    if did_mutate {
        ctx.bump_mutation();
    }
    let edited_paths = if status.is_success() && !output.no_mutation {
        output.edited_paths
    } else {
        Vec::new()
    };
    let mut images_iter = pending_attachments.into_iter();
    let image_attachment = images_iter.next();
    let extra_image_attachments: Vec<_> = images_iter.collect();

    let exec = ToolExecution {
        tool_use_id: call.id,
        tool_name: call.name,
        tool_args: call.fields,
        content: final_output,
        conv_content,
        spawns_sub_agent: false,
        sub_agent_prompt: None,
        sub_agent_fork: false,
        sub_agent_label: None,
        sub_agent_model: None,
        exit_code: output.exit_code,
        status,
        result_kind: raw.metadata.result_kind,
        presentation: None,
        artifacts: formatted.artifacts,
        signals: Vec::new(),
        failure_source: None,
        plan_command: None,
        context_view_command: None,
        needs_finalization: false,
        state_metadata,
        image_attachment,
        extra_image_attachments,
        todo_advanced: false,
        edited_paths,
        policy_effects,
        started_at_ms: Some(raw.started_at_ms),
        duration_ms: Some(raw.duration_ms),
    };
    (exec, did_mutate)
}

pub(super) async fn finalize_nested_dispatched(
    ctx: &Arc<ToolContext>,
    call: &ToolCallEvent,
    raw: DispatchedRaw,
) -> Result<NestedToolOutcome> {
    let is_mutating = raw.metadata.mutating;
    match raw.result {
        Err(error) => {
            let detail = error.to_string();
            let argument = error.is_argument();
            let mut status = if raw.interrupted {
                ToolStatus::Interrupted
            } else if argument {
                ToolStatus::Failed(ToolFailureKind::ArgumentInvalid)
            } else {
                super::batch::failed_status(&detail, None, None)
            };
            let content = format!("Error: tool execution failed: {detail}");
            let (filtered_text, _, _, _, _, policy_effects) = apply_tool_output_filters(
                ctx,
                crate::tools::rim_hooks::ToolOutputFilterContext {
                    session_id: &ctx.session_id,
                    call_id: &call.id,
                    tool_name: &call.name,
                    is_sub_agent: ctx.is_sub_agent,
                    is_ptc_nested: true,
                    succeeded: false,
                },
                content,
                String::new(),
                None,
            );
            if policy_effects.iter().any(|effect| {
                matches!(
                    effect,
                    crate::events::EventLog::PolicyEffect { action, .. } if action == "error_fail_closed"
                )
            }) {
                status = ToolStatus::Blocked(ToolBlocker::Policy);
            }
            for effect in &policy_effects {
                ctx.emit_policy_effect(effect.clone()).await?;
            }
            let unknown_effect = is_mutating
                && matches!(
                    status,
                    ToolStatus::Interrupted
                        | ToolStatus::Failed(
                            ToolFailureKind::Timeout
                                | ToolFailureKind::Aborted
                                | ToolFailureKind::Unknown
                        )
                );
            Ok(NestedToolOutcome {
                rendered_text: filtered_text,
                structured_value: None,
                status,
                exit_code: None,
                result_kind: raw.metadata.result_kind,
                unknown_effect,
                todo_advanced: false,
                edited_paths: Vec::new(),
                image: None,
                policy_effects: Vec::new(),
            })
        }
        Ok(output) => {
            let mut status = if output.success {
                ToolStatus::Succeeded
            } else {
                super::batch::failed_status(&output.content, output.exit_code, output.termination)
            };
            let is_bash = call.name == "Bash";
            let mut content = if is_bash {
                strip_bash_ansi(&output.content)
            } else {
                output.content
            };

            let mut nested_image = None;
            if status.is_success()
                && let Some(img) = output.images.into_iter().next()
            {
                let display_path = img
                    .display_path
                    .unwrap_or_else(|| call.fields.get("path").cloned().unwrap_or_default());
                match crate::tools::file::validate_image_bytes(
                    ctx,
                    img.bytes,
                    display_path.clone(),
                    img.name,
                ) {
                    Ok(prepared) => {
                        let bytes = prepared.bytes.len() as u64;
                        let cache = ctx.image_cache.clone();
                        let raw_bytes = prepared.bytes.clone();
                        let image_id =
                            tokio::task::spawn_blocking(move || cache.commit(&raw_bytes)).await??;
                        let attachment = crate::tools::image::ImageAttachment {
                            image_id,
                            format: prepared.info.format,
                            width: prepared.info.width,
                            height: prepared.info.height,
                            bytes,
                            name: prepared.name,
                        };
                        if content.trim().is_empty() {
                            content = attachment.summary(&prepared.display_path);
                        }
                        nested_image = Some((attachment, prepared.display_path));
                    }
                    Err(error) => {
                        status = ToolStatus::Failed(ToolFailureKind::Unknown);
                        content = format!("{error:#}");
                    }
                }
            }

            let (filtered_text, _, structured_value, _, _, policy_effects) =
                apply_tool_output_filters(
                    ctx,
                    crate::tools::rim_hooks::ToolOutputFilterContext {
                        session_id: &ctx.session_id,
                        call_id: &call.id,
                        tool_name: &call.name,
                        is_sub_agent: ctx.is_sub_agent,
                        is_ptc_nested: true,
                        succeeded: status.is_success(),
                    },
                    content,
                    String::new(),
                    output.structured_value,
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
                status = ToolStatus::Blocked(ToolBlocker::Policy);
                nested_image = None;
            }
            let rendered_text = if is_bash {
                compress_repeated_lines(&filtered_text)
            } else {
                filtered_text
            };
            if is_mutating && !output.no_mutation && status.is_success() {
                ctx.bump_mutation();
            }
            let unknown_effect = is_mutating
                && matches!(
                    status,
                    ToolStatus::Interrupted
                        | ToolStatus::Failed(
                            ToolFailureKind::Timeout
                                | ToolFailureKind::Aborted
                                | ToolFailureKind::Unknown
                        )
                );
            let edited_paths = if status.is_success() && !output.no_mutation {
                if !output.edited_paths.is_empty() {
                    output.edited_paths
                } else {
                    crate::tools::runner::extract_edited_paths(&call.name, &call.fields)
                }
            } else {
                Vec::new()
            };
            Ok(NestedToolOutcome {
                rendered_text,
                structured_value,
                status,
                exit_code: output.exit_code,
                result_kind: raw.metadata.result_kind,
                unknown_effect,
                todo_advanced: false,
                edited_paths,
                image: nested_image,
                policy_effects: Vec::new(),
            })
        }
    }
}
