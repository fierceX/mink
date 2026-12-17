use crate::agent::sub_executor::{
    SubAgentExecutor, SubAgentOrigin, SubAgentResult, SubAgentStatus, SubAgentStopReason,
};
use crate::agent::text::truncate_str;
use crate::cancel::CancellationToken;
use crate::config::ResolvedConfig as Config;
use crate::context::AgentSharedContext;
use crate::tools::metadata::{ToolFailureKind, ToolFailureSource, ToolStatus};
use crate::tools::runner::ToolExecution;
use futures::FutureExt;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

const SUB_AGENT_ABORT_GRACE_MS: u64 = 250;
/// Maximum concurrently running sub-agents per tool batch. Extras wait for a
/// permit instead of being rejected; the per-child timeout starts only after
/// admission.
const SUB_AGENT_BATCH_LIMIT: usize = 20;
const PHASE_SETUP: u8 = 0;
const PHASE_RUN: u8 = 1;

/// Everything one spawned sub-agent needs. The runner is injectable so tests
/// can exercise collection semantics without a real child runtime.
#[derive(Clone)]
pub(crate) struct SubAgentRunSpec {
    pub session_id: String,
    pub prompt: String,
    pub label: Option<String>,
    pub model: Option<String>,
    pub fork: bool,
    pub depth: u32,
    pub parent_turn_id: Option<String>,
    pub parent_tool_use_id: Option<String>,
    pub cancel: CancellationToken,
    pub phase: Arc<AtomicU8>,
    /// Unified deadline shared between coordinator and child executor once permit is acquired.
    pub deadline: Option<tokio::time::Instant>,
    /// Filled by the default runner after the child context exists; custom
    /// runners leave it empty and timeouts then report zero usage.
    pub child_stats: Arc<OnceLock<Arc<crate::session::stats::StatsTracker>>>,
}

pub(crate) type SubAgentRunner = Arc<
    dyn Fn(
            Arc<AgentSharedContext>,
            SubAgentRunSpec,
        ) -> Pin<Box<dyn Future<Output = SubAgentResult> + Send>>
        + Send
        + Sync,
>;

/// Why one batch stopped collecting before every launch reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchEnd {
    Interrupted,
    ChannelClosed,
    ProtocolError,
}

impl BatchEnd {
    /// Output string for still-pending entries (same vocabulary as before).
    fn as_str(self) -> &'static str {
        match self {
            Self::Interrupted => "cancelled",
            Self::ChannelClosed => "channel_closed",
            // Protocol faults are reported separately; pending entries are
            // marked as failures for the caller.
            Self::ProtocolError => "failed",
        }
    }
}

struct SubAgentLaunch {
    session_id: String,
    label: Option<String>,
    mode: String,
    depth: u32,
    parent_turn_id: Option<String>,
    parent_tool_use_id: Option<String>,
    started_at_ms: u64,
    cancel: CancellationToken,
    child_stats: Arc<OnceLock<Arc<crate::session::stats::StatsTracker>>>,
    handle: tokio::task::JoinHandle<()>,
}

/// Sole owner of not-yet-completed launches in one batch.
///
/// The map key is the result slot index (also the channel payload index), so
/// there is no second completion counter or completion-order set.
struct SubAgentBatch {
    pending: BTreeMap<usize, SubAgentLaunch>,
    finished_notify: Arc<tokio::sync::Notify>,
}

struct NotifyOnDrop(Arc<tokio::sync::Notify>);
impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

impl Drop for SubAgentBatch {
    fn drop(&mut self) {
        // The collector future may be dropped at any await: every remaining
        // task gets an explicit cancel + abort request instead of detaching.
        for (_, launch) in std::mem::take(&mut self.pending) {
            launch.cancel.cancel();
            launch.handle.abort();
        }
    }
}

pub struct SubAgentCoordinator {
    ctx: Arc<AgentSharedContext>,
}

impl SubAgentCoordinator {
    pub fn new(ctx: Arc<AgentSharedContext>) -> Self {
        Self { ctx }
    }

    pub async fn process(
        &self,
        results: Vec<ToolExecution>,
        sub_agent_config: &Config,
    ) -> Vec<ToolExecution> {
        self.process_with_runner(results, default_sub_agent_runner(sub_agent_config.clone()))
            .await
    }

    pub(crate) async fn process_with_runner(
        &self,
        results: Vec<ToolExecution>,
        runner: SubAgentRunner,
    ) -> Vec<ToolExecution> {
        let mut processed_results = Vec::new();
        let (sub_result_tx, sub_result_rx) =
            tokio::sync::mpsc::unbounded_channel::<(usize, SubAgentResult)>();
        let mut batch = SubAgentBatch {
            pending: BTreeMap::new(),
            finished_notify: Arc::new(tokio::sync::Notify::new()),
        };
        let sub_semaphore = Arc::new(tokio::sync::Semaphore::new(SUB_AGENT_BATCH_LIMIT));

        for mut result in results {
            if let Some(request) = result.take_sub_agent_request() {
                let depth = self.ctx.delegation.sub_agent_depth.saturating_add(1);
                let max_depth = self.ctx.tools.tool_config.sub_agent_max_depth;
                if depth > max_depth {
                    fail_request(
                        &mut result,
                        ToolStatus::Failed(ToolFailureKind::SafetyBlocked),
                        format!(
                            "Error: sub-agent depth {depth} exceeds sub_agent_max_depth {max_depth}."
                        ),
                    );
                    processed_results.push(result);
                    continue;
                }
                let model = match resolve_delegation_model(&self.ctx, request.model.as_deref()) {
                    Ok(model) => model,
                    Err(error) => {
                        fail_request(
                            &mut result,
                            ToolStatus::Failed(ToolFailureKind::ArgumentInvalid),
                            format!("Error: {error}"),
                        );
                        result.failure_source = Some(ToolFailureSource::ModelFormat);
                        processed_results.push(result);
                        continue;
                    }
                };
                let session_id = format!("sub_{}", crate::session::paths::chrono_session_id());
                let fork = request.fork;
                let prompt = request.prompt;
                let label = crate::session::subagent_catalog::sanitize_label(
                    request
                        .label
                        .as_deref()
                        .unwrap_or_else(|| prompt.lines().next().unwrap_or_default()),
                    &session_id,
                );
                let mode = if fork { "fork" } else { "fresh" }.to_string();
                let parent_turn_id = Some(
                    self.ctx
                        .usage_scope(crate::session::usage::UsageKind::SubAgent)
                        .billing_turn_id,
                );
                let parent_tool_use_id = Some(result.tool_use_id.clone());

                self.ctx.io.display.render_sub_agent_status_meta(
                    &session_id,
                    crate::events::subagent_status::LAUNCHED,
                    Some(&label),
                    None,
                    0,
                    0,
                );
                self.log_sub_agent_event(
                    &session_id,
                    crate::events::subagent_status::LAUNCHED,
                    Some("queued"),
                    Some(label.clone()),
                    Some(mode.clone()),
                    Some(depth),
                    None,
                    None,
                    None,
                    None,
                    parent_turn_id.clone(),
                    parent_tool_use_id.clone(),
                );

                let sub_idx = processed_results.len();
                processed_results.push(result);

                let tx = sub_result_tx.clone();
                let ctx = self.ctx.clone();
                let sid = session_id.clone();
                let cancel = self.ctx.cancel.linked_child_token();
                let sub_semaphore = sub_semaphore.clone();
                let runner = runner.clone();
                let launch_cancel = cancel.clone();
                let launch_session_id = session_id.clone();
                let phase = Arc::new(AtomicU8::new(PHASE_SETUP));
                let child_stats = Arc::new(OnceLock::new());
                let launch_child_stats = child_stats.clone();
                let timeout_secs = self.ctx.tools.tool_config.sub_agent_timeout_secs.max(1) as u64;
                let display = self.ctx.io.display.clone();
                let mut spec = SubAgentRunSpec {
                    session_id: session_id.clone(),
                    prompt,
                    label: Some(label.clone()),
                    model,
                    fork,
                    depth,
                    parent_turn_id: parent_turn_id.clone(),
                    parent_tool_use_id: parent_tool_use_id.clone(),
                    cancel,
                    phase: phase.clone(),
                    deadline: None,
                    child_stats: child_stats.clone(),
                };
                let launch_parent_turn_id = parent_turn_id.clone();
                let launch_parent_tool_use_id = parent_tool_use_id.clone();
                let event_label = label.clone();
                let event_mode = mode.clone();
                let event_ctx = self.ctx.clone();
                let finished_notify = batch.finished_notify.clone();
                let handle = tokio::spawn(async move {
                    let _notify_guard = NotifyOnDrop(finished_notify);
                    // Single send point: either the permit path failed with an
                    // already-classified result, or the runner produced one.
                    let sa = match acquire_sub_agent_permit(sub_semaphore, &spec.cancel).await {
                        Ok(permit) => {
                            let started = Instant::now();
                            let deadline =
                                tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
                            spec.deadline = Some(deadline);
                            display.render_sub_agent_status_meta(
                                &sid,
                                "running",
                                Some(event_label.as_str()),
                                None,
                                0,
                                0,
                            );
                            event_ctx.log_event(crate::events::EventLog::SubAgent {
                                version: Some(2),
                                session_id: sid.clone(),
                                status: "running".into(),
                                input_tokens: None,
                                output_tokens: None,
                                label: Some(event_label),
                                mode: Some(event_mode),
                                parent_session_id: Some(event_ctx.config.session_id.clone()),
                                depth: Some(spec.depth),
                                stop_reason: None,
                                duration_ms: None,
                                phase: Some("run".into()),
                                parent_turn_id: spec.parent_turn_id.clone(),
                                parent_tool_use_id: spec.parent_tool_use_id.clone(),
                            });
                            let stats_slot = child_stats;
                            let cancel = spec.cancel.clone();
                            let phase = spec.phase.clone();
                            let mut run = Box::pin(run_sub_agent_runner(runner, ctx, spec));
                            let outcome = tokio::select! {
                                result = &mut run => Some(result),
                                _ = tokio::time::sleep_until(deadline) => None,
                            };
                            let mut timeout_elapsed = None;
                            let mut sa = match outcome {
                                Some(sa) => sa,
                                None => {
                                    // Record the deadline before the cancellation
                                    // grace so timeout elapsed excludes cleanup.
                                    timeout_elapsed = Some(started.elapsed());
                                    // Cancel the child before giving its setup a
                                    // short grace to observe cancellation and run
                                    // its cleanup guard.
                                    cancel.cancel();
                                    let phase_str = if phase.load(Ordering::SeqCst) == PHASE_RUN {
                                        "run"
                                    } else {
                                        "setup"
                                    };
                                    match tokio::time::timeout(Duration::from_millis(250), &mut run)
                                        .await
                                    {
                                        Ok(mut sa) => {
                                            sa.status = SubAgentStatus::TimedOut;
                                            sa.stop_reason = SubAgentStopReason::Timeout;
                                            let timeout_diag = format!(
                                                "sub_agent_timeout phase={phase_str} after {timeout_secs}s"
                                            );
                                            sa.diagnostic = Some(match sa.diagnostic.take() {
                                                Some(prev)
                                                    if !prev.trim().is_empty()
                                                        && !prev.contains(
                                                            "sub_agent_timeout phase=",
                                                        ) =>
                                                {
                                                    format!("{timeout_diag}; {prev}")
                                                }
                                                Some(prev) if !prev.trim().is_empty() => prev,
                                                _ => timeout_diag,
                                            });
                                            sa
                                        }
                                        Err(_) => {
                                            let usage_known = stats_slot.get().is_some();
                                            let usage = match stats_slot.get() {
                                                Some(tracker) => tracker.snapshot().await,
                                                None => crate::session::stats::Stats::default(),
                                            };
                                            SubAgentResult {
                                                status: SubAgentStatus::TimedOut,
                                                stop_reason: SubAgentStopReason::Timeout,
                                                thinking: String::new(),
                                                text: String::new(),
                                                diagnostic: Some(format!(
                                                    "sub_agent_timeout phase={phase_str} after {timeout_secs}s"
                                                )),
                                                usage,
                                                elapsed_ms: u64::try_from(
                                                    started.elapsed().as_millis(),
                                                )
                                                .unwrap_or(u64::MAX),
                                                usage_known,
                                                elapsed_known: true,
                                            }
                                        }
                                    }
                                }
                            };
                            // One clock for every outcome: permit acquisition is the
                            // start, so setup+run are included and queue time is not.
                            // Timeouts keep the deadline measurement (grace excluded).
                            if let Some(elapsed) = timeout_elapsed {
                                sa.elapsed_ms =
                                    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
                            } else {
                                sa.elapsed_ms = u64::try_from(started.elapsed().as_millis())
                                    .unwrap_or(u64::MAX);
                            }
                            sa.elapsed_known = true;
                            drop(permit);
                            sa
                        }
                        Err(cancelled) => *cancelled,
                    };
                    let _ = tx.send((sub_idx, sa));
                });
                let launch_started_at_ms = crate::session::event_log::now_epoch_ms();
                batch.pending.insert(
                    sub_idx,
                    SubAgentLaunch {
                        session_id: launch_session_id,
                        label: Some(label),
                        mode,
                        depth,
                        parent_turn_id: launch_parent_turn_id,
                        parent_tool_use_id: launch_parent_tool_use_id,
                        started_at_ms: launch_started_at_ms,
                        cancel: launch_cancel,
                        child_stats: launch_child_stats,
                        handle,
                    },
                );
            } else {
                processed_results.push(result);
            }
        }

        // Drop the original sender so `recv()` can observe a closed channel
        // once every task sender has gone away.
        drop(sub_result_tx);

        let launched_any = !batch.pending.is_empty();
        let results = self
            .collect_results(processed_results, sub_result_rx, batch)
            .await;
        if launched_any {
            self.ctx
                .tools
                .memo_mutation
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        results
    }

    async fn collect_results(
        &self,
        mut processed_results: Vec<ToolExecution>,
        mut sub_result_rx: tokio::sync::mpsc::UnboundedReceiver<(usize, SubAgentResult)>,
        mut batch: SubAgentBatch,
    ) -> Vec<ToolExecution> {
        let mut end: Option<BatchEnd> = None;

        while !batch.pending.is_empty() {
            if self.ctx.cancel.is_cancelled() || self.ctx.interrupt.is_set() {
                self.ctx
                    .io
                    .display
                    .render_info("Sub-agent collection cancelled.");
                end = Some(BatchEnd::Interrupted);
                break;
            }
            tokio::select! {
                _ = self.ctx.cancel.cancelled() => {
                    self.ctx.io.display.render_info("Sub-agent collection cancelled.");
                    end = Some(BatchEnd::Interrupted);
                    break;
                }
                _ = self.ctx.interrupt.notified() => {
                    self.ctx.io.display.render_info("Sub-agent collection cancelled.");
                    end = Some(BatchEnd::Interrupted);
                    break;
                }
                received = sub_result_rx.recv() => {
                    match received {
                        Some((idx, sa)) => {
                            let Some(launch) = batch.pending.remove(&idx) else {
                                // Unknown or repeated index is an internal
                                // protocol fault, never a silent skip.
                                self.ctx.io.display.render_error(&format!(
                                    "Sub-agent collection protocol error: unknown result slot {idx}."
                                ));
                                end = Some(BatchEnd::ProtocolError);
                                break;
                            };
                            launch.cancel.cancel();
                            let Some(pr) = processed_results.get_mut(idx) else {
                                self.ctx.io.display.render_error(&format!(
                                    "Sub-agent collection protocol error: result slot {idx} out of range."
                                ));
                                end = Some(BatchEnd::ProtocolError);
                                break;
                            };
                            let session_id = launch.session_id;
                            pr.status = sa.status.to_tool_status();
                            pr.started_at_ms = Some(launch.started_at_ms);
                            pr.duration_ms = Some(
                                crate::session::event_log::now_epoch_ms()
                                    .saturating_sub(launch.started_at_ms),
                            );
                            let mut content = format!(
                                "[sub-agent {}] {} (in={}, out={})",
                                session_id,
                                sa.status.as_str(),
                                sa.usage.total_input_tokens,
                                sa.usage.total_output_tokens,
                            );
                            if !sa.text.is_empty() {
                                content.push('\n');
                                content.push_str(&sa.text);
                            }
                            if let Some(detail) = &sa.diagnostic {
                                content.push_str("\n\ndiagnostic: ");
                                content.push_str(detail);
                            }
                            pr.content = content;
                            pr.conv_content = String::new();
                            pr.state_metadata = Some(serde_json::json!({
                                "sub_agent": sub_agent_metadata_value(
                                    &session_id,
                                    launch.label.as_deref(),
                                    &launch.mode,
                                    launch.depth,
                                    sa.status.as_str(),
                                    sa.stop_reason.as_str(),
                                    &sa.usage,
                                    sa.elapsed_ms,
                                    sa.usage_known,
                                    sa.elapsed_known,
                                )
                            }));
                            let preview = if sa.thinking.is_empty() {
                                truncate_str(&sa.text, 60)
                            } else {
                                truncate_str(&sa.thinking, 60)
                            };
                            if !matches!(sa.status, SubAgentStatus::Succeeded) {
                                self.ctx.io.display.render_error(&format!(
                                    "[sub-agent {}] failed: {}",
                                    session_id, preview
                                ));
                            }
                            self.ctx.io.display.render_sub_agent_status_meta(
                                &session_id,
                                sa.status.as_str(),
                                launch.label.as_deref(),
                                Some(sa.stop_reason.as_str()),
                                sa.usage.total_input_tokens,
                                sa.usage.total_output_tokens,
                            );
                            self.log_sub_agent_event(
                                &session_id,
                                sa.status.as_str(),
                                None,
                                launch.label,
                                Some(launch.mode),
                                Some(launch.depth),
                                Some(sa.stop_reason.as_str()),
                                Some(sa.elapsed_ms),
                                Some(sa.usage.total_input_tokens),
                                Some(sa.usage.total_output_tokens),
                                launch.parent_turn_id,
                                launch.parent_tool_use_id,
                            );
                            self.ctx
                                .stores.stats
                                .record_sub_agent(
                                    sa.usage.agent_request_count,
                                    sa.usage.total_input_tokens,
                                    sa.usage.total_output_tokens,
                                    sa.usage.total_cache_read_tokens,
                                    sa.usage.total_cache_creation_tokens,
                                )
                                .await;
                        }
                        None => {
                            end = Some(BatchEnd::ChannelClosed);
                            break;
                        }
                    }
                }
            }
        }

        if let Some(end) = end {
            self.mark_pending_incomplete(&mut processed_results, &batch, end)
                .await;
            self.drain_pending(&mut batch).await;
        }

        processed_results
    }

    /// Record one catalog event with the additive v2 fields.
    #[allow(clippy::too_many_arguments)]
    fn log_sub_agent_event(
        &self,
        session_id: &str,
        status: &str,
        phase: Option<&str>,
        label: Option<String>,
        mode: Option<String>,
        depth: Option<u32>,
        stop_reason: Option<&str>,
        duration_ms: Option<u64>,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        parent_turn_id: Option<String>,
        parent_tool_use_id: Option<String>,
    ) {
        self.ctx.log_event(crate::events::EventLog::SubAgent {
            version: Some(2),
            session_id: session_id.to_string(),
            status: status.to_string(),
            input_tokens,
            output_tokens,
            label,
            mode,
            parent_session_id: Some(self.ctx.config.session_id.clone()),
            depth,
            stop_reason: stop_reason.map(str::to_string),
            duration_ms,
            phase: phase.map(str::to_string),
            parent_turn_id,
            parent_tool_use_id,
        });
    }

    /// Mark entries that never reported with the batch-end vocabulary.
    async fn mark_pending_incomplete(
        &self,
        processed_results: &mut [ToolExecution],
        batch: &SubAgentBatch,
        end: BatchEnd,
    ) {
        let reason = end.as_str();
        for (idx, launch) in &batch.pending {
            launch.cancel.cancel();
            let usage_known = launch.child_stats.get().is_some();
            let usage = match launch.child_stats.get() {
                Some(tracker) => tracker.snapshot().await,
                None => crate::session::stats::Stats::default(),
            };
            self.ctx.io.display.render_sub_agent_status_meta(
                &launch.session_id,
                reason,
                launch.label.as_deref(),
                Some(if end == BatchEnd::Interrupted {
                    "aborted"
                } else {
                    "error"
                }),
                usage.total_input_tokens,
                usage.total_output_tokens,
            );
            self.log_sub_agent_event(
                &launch.session_id,
                reason,
                None,
                launch.label.clone(),
                Some(launch.mode.clone()),
                Some(launch.depth),
                Some(if end == BatchEnd::Interrupted {
                    "aborted"
                } else {
                    "error"
                }),
                None,
                usage_known.then_some(usage.total_input_tokens),
                usage_known.then_some(usage.total_output_tokens),
                launch.parent_turn_id.clone(),
                launch.parent_tool_use_id.clone(),
            );
            if usage_known {
                self.ctx
                    .stores
                    .stats
                    .record_sub_agent(
                        usage.agent_request_count,
                        usage.total_input_tokens,
                        usage.total_output_tokens,
                        usage.total_cache_read_tokens,
                        usage.total_cache_creation_tokens,
                    )
                    .await;
            }
            if let Some(pr) = processed_results.get_mut(*idx) {
                pr.started_at_ms = Some(launch.started_at_ms);
                pr.duration_ms = Some(
                    crate::session::event_log::now_epoch_ms().saturating_sub(launch.started_at_ms),
                );
                pr.status = match end {
                    BatchEnd::Interrupted => ToolStatus::Interrupted,
                    BatchEnd::ChannelClosed | BatchEnd::ProtocolError => {
                        ToolStatus::Failed(ToolFailureKind::Unknown)
                    }
                };
                if pr.content.is_empty() {
                    pr.content = match end {
                        BatchEnd::Interrupted => {
                            "Sub-agent cancelled before completion.".to_string()
                        }
                        BatchEnd::ChannelClosed => "Sub-agent did not complete.".to_string(),
                        BatchEnd::ProtocolError => {
                            "Sub-agent result protocol error; task aborted.".to_string()
                        }
                    };
                }
                let stop_reason = if end == BatchEnd::Interrupted {
                    SubAgentStopReason::Aborted
                } else {
                    SubAgentStopReason::Error
                };
                pr.state_metadata = Some(serde_json::json!({
                    "sub_agent": sub_agent_metadata_value(
                        &launch.session_id,
                        launch.label.as_deref(),
                        &launch.mode,
                        launch.depth,
                        reason,
                        stop_reason.as_str(),
                        &usage,
                        0,
                        usage_known,
                        false,
                    )
                }));
            }
        }
    }

    /// Cancel/abort remaining tasks after a short cooperative grace.
    ///
    /// Handles stay in `batch.pending` during the grace period so dropping
    /// this future still transfers ownership to `SubAgentBatch::drop`.
    async fn drain_pending(&self, batch: &mut SubAgentBatch) {
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(SUB_AGENT_ABORT_GRACE_MS);
        loop {
            let notified = batch.finished_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            batch
                .pending
                .retain(|_, launch| !launch.handle.is_finished());
            if batch.pending.is_empty() {
                break;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                batch
                    .pending
                    .retain(|_, launch| !launch.handle.is_finished());
                break;
            }
        }
        // Abort requests are synchronous and no-await: a task that refuses to
        // yield (CPU loop or running spawn_blocking) is not forcibly stopped.
        for (_, launch) in std::mem::take(&mut batch.pending) {
            if !launch.handle.is_finished() {
                launch.handle.abort();
            }
        }
    }
}

async fn acquire_sub_agent_permit(
    sub_semaphore: Arc<tokio::sync::Semaphore>,
    cancel: &CancellationToken,
    // The failure is already classified; boxing keeps the Err variant cheap
    // (clippy::result_large_err) without adding a second result type.
) -> Result<tokio::sync::OwnedSemaphorePermit, Box<SubAgentResult>> {
    tokio::select! {
        permit = sub_semaphore.acquire_owned() => match permit {
            Ok(permit) => Ok(permit),
            Err(_) => Err(Box::new(SubAgentResult::terminal_unmeasured(
                SubAgentStatus::Failed,
                SubAgentStopReason::Error,
                Some("sub_agent_error: semaphore closed".into()),
            ))),
        },
        _ = cancel.cancelled() => Err(Box::new(SubAgentResult::terminal_unmeasured(
            SubAgentStatus::Interrupted,
            SubAgentStopReason::Aborted,
            Some("sub_agent_interrupted before execution".into()),
        ))),
    }
}

async fn run_sub_agent_runner(
    runner: SubAgentRunner,
    ctx: Arc<AgentSharedContext>,
    spec: SubAgentRunSpec,
) -> SubAgentResult {
    let future = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runner(ctx, spec)))
    {
        Ok(future) => future,
        Err(panic_info) => {
            return SubAgentResult::terminal_unmeasured(
                SubAgentStatus::Failed,
                SubAgentStopReason::Error,
                Some(format!(
                    "sub_agent_error: task panicked: {}",
                    panic_message(panic_info)
                )),
            );
        }
    };
    match std::panic::AssertUnwindSafe(future).catch_unwind().await {
        Ok(sa) => sa,
        Err(panic_info) => SubAgentResult::terminal_unmeasured(
            SubAgentStatus::Failed,
            SubAgentStopReason::Error,
            Some(format!(
                "sub_agent_error: task panicked: {}",
                panic_message(panic_info)
            )),
        ),
    }
}

fn default_sub_agent_runner(config: Config) -> SubAgentRunner {
    Arc::new(move |ctx, spec| {
        let config = config.clone();
        Box::pin(async move {
            let cancel = spec.cancel.clone();
            match SubAgentExecutor::new_child_with_provenance(
                ctx,
                spec.session_id.clone(),
                spec.fork,
                config,
                spec.cancel.clone(),
                spec.label.clone(),
                spec.model.clone(),
                SubAgentOrigin::SubAgent,
                spec.parent_turn_id.clone(),
                spec.parent_tool_use_id.clone(),
            )
            .await
            {
                Ok(executor) => {
                    let _ = spec
                        .child_stats
                        .set(executor.context().stores.stats.clone());
                    spec.phase.store(PHASE_RUN, Ordering::SeqCst);
                    executor
                        .execute_with_deadline(spec.prompt, spec.deadline)
                        .await
                }
                Err(_error) if cancel.is_cancelled() => SubAgentResult::terminal(
                    SubAgentStatus::Interrupted,
                    SubAgentStopReason::Aborted,
                    String::new(),
                    Some("sub_agent_interrupted during setup".into()),
                ),
                Err(error) => SubAgentResult::terminal(
                    SubAgentStatus::Failed,
                    SubAgentStopReason::Error,
                    String::new(),
                    Some(format!("sub_agent_setup_error: {error:#}")),
                ),
            }
        })
    })
}

/// Reject an invalid child model route before creating a child session.
fn resolve_delegation_model(
    ctx: &AgentSharedContext,
    requested: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(raw) = requested.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    let resolver = crate::config::model_resolver(&ctx.config);
    let current = ctx
        .active_model
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .actual
        .clone();
    if resolver.aliases().contains_key(raw) || raw == current {
        return Ok(Some(raw.to_string()));
    }
    let allowed = resolver
        .aliases()
        .keys()
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "sub_agent_model_not_allowed: '{raw}' is neither a configured model alias nor the current model; allowed aliases: {allowed}"
    ))
}

#[allow(clippy::too_many_arguments)]
fn sub_agent_metadata_value(
    session_id: &str,
    label: Option<&str>,
    mode: &str,
    depth: u32,
    status: &str,
    stop_reason: &str,
    usage: &crate::session::stats::Stats,
    elapsed_ms: u64,
    usage_known: bool,
    elapsed_known: bool,
) -> serde_json::Value {
    let mut value = serde_json::json!({
        "session_id": session_id,
        "label": label,
        "mode": mode,
        "depth": depth,
        "status": status,
        "stop_reason": stop_reason,
        "input_tokens": usage.total_input_tokens,
        "output_tokens": usage.total_output_tokens,
        "elapsed_ms": elapsed_ms,
    });
    if !usage_known {
        value["usage_known"] = serde_json::Value::Bool(false);
    }
    if !elapsed_known {
        value["elapsed_known"] = serde_json::Value::Bool(false);
    }
    value
}

fn fail_request(result: &mut ToolExecution, status: ToolStatus, content: String) {
    result.status = status;
    result.content = content;
    result.spawns_sub_agent = false;
    result.needs_finalization = false;
}

fn panic_message(panic_info: Box<dyn std::any::Any + Send + 'static>) -> String {
    if let Some(s) = panic_info.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = panic_info.downcast_ref::<String>() {
        s.clone()
    } else {
        "sub-agent thread panicked".to_string()
    }
}
