use crate::config::ResolvedConfig as Config;
use crate::llm::client::{LlmBackend, LlmCacheProjection, LlmModelTarget, LlmPurpose, LlmRequest};
use crate::protocol::{ErrorEvent, Event, StopEvent, TextEvent, UsageEvent};
use crate::session::compaction_input;
use crate::session::event_log::EventLogWriter;
use crate::session::stats::StatsTracker;
use crate::session::store::ConversationStore;
use crate::session::usage::{UsageJournal, UsageKind};
use crate::ui::Display;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

mod emergency;
#[cfg(test)]
pub(super) use emergency::{EMERGENCY_REQUEST_BUDGET_BYTES, last_real_user_text};
use emergency::{emergency_blocks, sanitize_field};

mod cache;
mod summary;
mod types;

#[cfg(test)]
use cache::CacheProjectionSnapshot;
use cache::PromptUsageState;
pub(crate) use cache::prefix_fingerprint;
use cache::provider_projection_extends;
pub(crate) use summary::COMPACTION_INSTRUCTION;
#[allow(unused_imports)]
pub(crate) use types::{
    COMPACTION_MIN_TAIL_USER_MESSAGES, CompactionDeadlineExpired, CompactionInterrupted,
    CompactionState, EmergencyCheckpointContext, FrozenProjectionHeader, MainRequestShape,
    MsgRange, OmittedLabel, RUNTIME_INJECTED_MARKERS, SummaryUnavailable, TodoCandidateState,
    TurnStepId, candidate_todo_sync, estimate_candidate_tokens, is_compaction_deadline_expired,
    is_compaction_interrupted, is_summary_unavailable, shared_deadline_expired,
    summary_unavailable_reason,
};
use types::{
    PressureDecision, SummaryInputMeta, SummaryRequestInput, load_state, map_shared_deadline,
    unpaired_tool_exchange,
};

/// A low-frequency, byte-stable checkpoint rendered at the front of the
/// compacted active window.
#[derive(Debug, Clone)]
pub struct CompactionCheckpoint {
    pub content: String,
    pub metadata: Value,
}

/// Supplies an optional dynamic checkpoint mounted after `<compacted-summary>`
/// and active plan checkpoints when the history has been compacted.
pub trait CompactionCheckpointProvider: Send + Sync {
    fn render_checkpoint(&self, max_chars: usize) -> Result<Option<CompactionCheckpoint>>;
}

/// Only count the fixed prefix and rows that must survive every omission.
/// Folding every candidate is not a lower bound: a tombstone can cost more
/// than the short run it replaces. Attachment cost also depends on which
/// later assistant messages survive, so ignore those rows at preflight.
pub(crate) fn projection_token_floor(
    active_start: usize,
    raw_tail: &[Value],
    omittable: &[MsgRange],
    shape: MainRequestShape<'_>,
) -> Result<usize> {
    let end = active_start + raw_tail.len();
    let required = crate::session::projection::subtract_ranges(
        &[MsgRange::new(active_start, end)],
        omittable,
        active_start,
        end,
    );
    let rows: Vec<_> = required
        .iter()
        .flat_map(|r| &raw_tail[r.start - active_start..r.end - active_start])
        .filter(|msg| {
            !msg["content"]
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_attachment"))
        })
        .cloned()
        .collect();
    shape.estimate(&rows)
}

/// Each omission changes the cached prefix. A partially resolved proposal
/// must justify that cost on its surviving spans alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProjectionGate {
    Auto,
    Model,
    PartialModel,
}

impl ProjectionGate {
    pub(crate) fn for_proposal(trigger: &str, skipped_omit: bool) -> Self {
        match trigger {
            "auto_threshold" => Self::Auto,
            _ if skipped_omit => Self::PartialModel,
            _ => Self::Model,
        }
    }

    pub(crate) fn rejection(self, before: usize, after: usize, preflight: bool) -> Option<String> {
        let minimum: u128 = match self {
            Self::Auto => 10,
            Self::Model => 30,
            Self::PartialModel => 50,
        };
        let saved = before.saturating_sub(after) as u128 * 100;
        if after < before && saved >= before as u128 * minimum {
            return None;
        }
        let kind = if preflight {
            "insufficient eligible token reduction"
        } else {
            "insufficient token reduction"
        };
        let partial = if self == Self::PartialModel {
            " for partial proposal"
        } else {
            ""
        };
        let advice = if self == Self::Auto {
            ""
        } else {
            "; do not retry SelectProjection until more completed work accumulates; continue the task"
        };
        // Round down so a near miss never displays as reaching the threshold.
        let tenths = saved * 10 / before.max(1) as u128;
        let bound = if preflight { "at most " } else { "" };
        Some(format!(
            "{kind} ({before} -> {after}, saved {bound}{}.{}%, minimum {minimum}%{partial}){advice}",
            tenths / 10,
            tenths % 10
        ))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ProjectionProposalResult {
    pub committed: bool,
    pub generation: u64,
    pub before_tokens: usize,
    pub after_tokens: usize,
    pub omitted_ranges: Vec<MsgRange>,
    pub detail: String,
}

/// Compute the character budget allocated to each compaction checkpoint
/// (`max_context_tokens / 8`, clamped to `[128, 8192]`, or `8192` when unlimited).
pub fn checkpoint_budget_chars(max_context_tokens: usize) -> usize {
    if max_context_tokens == 0 {
        8192
    } else {
        (max_context_tokens / 8).clamp(128, 8192)
    }
}

pub struct CompactionEngine {
    checkpoint_providers: Vec<Arc<dyn CompactionCheckpointProvider>>,
    budget_check: Option<Arc<dyn Fn() -> Result<()> + Send + Sync>>,
    store: Arc<ConversationStore>,
    summary_path: PathBuf,
    state_path: PathBuf,
    api_url: String,
    api_key: String,
    llm_backend: Arc<dyn LlmBackend>,
    config: Config,
    stats: Arc<StatsTracker>,
    usage: Arc<UsageJournal>,
    session_id: String,
    scope_path: Arc<str>,
    display: Arc<dyn Display>,
    cancel: crate::cancel::CancellationToken,
    interrupt: crate::cancel::InterruptSignal,
    state: RwLock<std::result::Result<CompactionState, String>>,
    compact_lock: tokio::sync::Mutex<()>,
    memo_epoch: Arc<AtomicU64>,
    projection_generation: AtomicU64,
    prompt_usage: Mutex<PromptUsageState>,
    projection_dirty: AtomicBool,
    event_log_writer: Option<EventLogWriter>,
    /// Optional live observers for the durable event vocabulary. Kept beside the
    /// writer so compaction events use the same outlet as the rest of the
    /// session instead of bypassing the sink.
    session_event_sinks: Arc<crate::tools::rim_hooks::SessionEventSinkRegistry>,
    /// Shared session publish-fault latch for context-state and projection
    /// writes.
    fault: crate::session::persistence::PersistenceFault,
    /// Messages skipped by startup boundary repair; carried into the next
    /// summarization input so they are not silently lost.
    startup_repair_loss: Mutex<Vec<Value>>,
    /// Session-scoped cooldown `(committed_len, post_tokens)` from the last
    /// threshold curator attempt, preventing per-round and cross-turn fork storms.
    threshold_curator_cooldown: Mutex<Option<(usize, usize)>>,
}

pub(crate) use crate::session::compaction_cut::*;

impl CompactionEngine {
    /// Authoritative active-plan presence for projection. The plan body lives in
    /// `plan.md`; the transcript copy is only a cache that may be folded.
    fn has_active_plan(&self) -> Result<bool> {
        let path = self.summary_path.with_file_name("plan.md");
        match crate::session::plan::read_plan_bytes(&path) {
            Ok(content) => Ok(crate::session::plan::plan_bytes_have_content(
                content.as_deref(),
            )),
            Err(error) => Err(anyhow::anyhow!(
                "cannot read active plan checkpoint {}: {error}",
                path.display()
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        store: Arc<ConversationStore>,
        summary_path: PathBuf,
        api_url: String,
        config: &Config,
        stats: Arc<StatsTracker>,
        usage: Arc<UsageJournal>,
        session_id: String,
        display: Arc<dyn Display>,
        cancel: crate::cancel::CancellationToken,
        interrupt: crate::cancel::InterruptSignal,
        llm_backend: Arc<dyn LlmBackend>,
        event_log_writer: Option<EventLogWriter>,
        session_event_sinks: Arc<crate::tools::rim_hooks::SessionEventSinkRegistry>,
    ) -> Result<Self> {
        let state_path = summary_path.with_file_name("context-state.json");
        let state = load_state(&state_path)?;
        let initial_generation = state.view_generation;
        let expected_projection = format!("{}\n", state.summary);
        let projection_matches = std::fs::read(&summary_path)
            .is_ok_and(|content| content == expected_projection.as_bytes());
        if !projection_matches {
            // Startup-only projection repair: a failure aborts construction
            // before the engine is usable, so no shared latch is involved.
            crate::session::atomic_file::atomic_replace(
                &summary_path,
                expected_projection.as_bytes(),
            )?;
        }
        Ok(Self {
            checkpoint_providers: Vec::new(),
            budget_check: None,
            store,
            summary_path,
            state_path,
            api_url,
            api_key: config.api_key.clone(),
            llm_backend,
            config: config.clone(),
            stats,
            usage,
            session_id,
            scope_path: Arc::from("primary"),
            display,
            cancel,
            interrupt,
            state: RwLock::new(Ok(state)),
            compact_lock: tokio::sync::Mutex::new(()),
            memo_epoch: Arc::new(AtomicU64::new(0)),
            projection_generation: AtomicU64::new(initial_generation),
            prompt_usage: Mutex::new(PromptUsageState::default()),
            projection_dirty: AtomicBool::new(false),
            event_log_writer,
            session_event_sinks,
            fault: Default::default(),
            startup_repair_loss: Mutex::new(Vec::new()),
            threshold_curator_cooldown: Mutex::new(None),
        })
    }

    /// Attach external compaction checkpoint providers (rendered in order after
    /// `<compacted-summary>` and `<active-plan-checkpoint>`).
    pub(crate) fn with_checkpoint_providers(
        mut self,
        providers: Vec<Arc<dyn CompactionCheckpointProvider>>,
    ) -> Self {
        self.checkpoint_providers = providers;
        self
    }

    /// Attach a budget check invoked before each compaction summary attempt.
    pub(crate) fn with_budget_check(
        mut self,
        check: Option<Arc<dyn Fn() -> Result<()> + Send + Sync>>,
    ) -> Self {
        self.budget_check = check;
        self
    }
    pub(crate) fn with_scope_path(mut self, scope_path: Arc<str>) -> Self {
        self.scope_path = scope_path;
        self
    }

    /// Attach the session-wide publish-fault latch.
    pub(crate) fn with_fault(
        mut self,
        fault: crate::session::persistence::PersistenceFault,
    ) -> Self {
        self.fault = fault;
        self
    }

    /// Shared epoch counter for read memos: any committed compaction invalidates
    /// all in-session read memos (the model's context no longer holds the
    /// previously read content, so "reuse" responses would be misleading).
    pub fn memo_epoch(&self) -> Arc<AtomicU64> {
        self.memo_epoch.clone()
    }

    #[allow(dead_code)]
    pub(crate) fn view_generation(&self) -> u64 {
        self.projection_generation.load(Ordering::SeqCst)
    }

    pub(crate) fn should_attempt_threshold_curator(
        &self,
        committed_len: usize,
        current_tokens: usize,
        max_context_tokens: usize,
    ) -> bool {
        let guard = self
            .threshold_curator_cooldown
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some((last_len, last_tokens)) = *guard else {
            return true;
        };
        if committed_len <= last_len {
            return false;
        }
        let min_delta = (max_context_tokens / 10).max(1);
        current_tokens >= last_tokens.saturating_add(min_delta)
    }

    pub(crate) fn record_threshold_curator_attempt(&self, committed_len: usize, tokens: usize) {
        *self
            .threshold_curator_cooldown
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((committed_len, tokens));
    }

    pub(crate) fn clear_threshold_curator_cooldown(&self) {
        *self
            .threshold_curator_cooldown
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) fn checkpoint_providers(&self) -> Vec<Arc<dyn CompactionCheckpointProvider>> {
        self.checkpoint_providers.clone()
    }

    pub fn current_summary(&self) -> Result<Option<String>> {
        let state = self.current_state()?;
        Ok((!state.summary.trim().is_empty()).then_some(state.summary))
    }

    pub async fn validate_startup(&self) -> Result<()> {
        let state = self.current_state()?;
        if state.active_start == 0 && state.omitted_ranges.is_empty() {
            return Ok(());
        }
        let active = self.store.lines_from(state.active_start).await?;
        let history_len = state.active_start.saturating_add(active.len());
        let mut repaired_start = state.active_start;
        if state.active_start > 0
            && !active.is_empty()
            && !active.first().is_some_and(is_safe_context_start)
        {
            // Older builds could persist a cut on a runtime-injected user message.
            // Repair by moving the boundary forward to the next safe start (or to
            // an empty active tail) instead of refusing to open the session.
            let repaired_relative = (0..active.len())
                .find(|&index| is_safe_context_start(&active[index]))
                .unwrap_or(active.len());
            repaired_start = state.active_start.saturating_add(repaired_relative);
            let skipped: Vec<Value> = active[..repaired_relative].to_vec();
            if !skipped.is_empty() {
                // Visibility first: the skipped range is recorded even when the
                // process dies before the next summarization.
                self.write_event(crate::events::EventLog::Compact {
                    version: Some(1),
                    trigger: crate::events::compaction_trigger::STARTUP_REPAIR.into(),
                    result: format!(
                        "skipped {} message(s) from index {} to {} (unsafe legacy boundary)",
                        skipped.len(),
                        state.active_start,
                        repaired_start
                    ),
                });
                *self
                    .startup_repair_loss
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = skipped;
            }
        }
        let rel_offset = repaired_start.saturating_sub(state.active_start);
        let repaired_tail = &active[rel_offset..];
        let mut cleaned_omitted = crate::session::projection::normalize_ranges(
            &state.omitted_ranges,
            repaired_start,
            history_len,
        );
        if !cleaned_omitted.is_empty()
            && crate::session::projection::validate_protocol_closure(
                repaired_tail,
                repaired_start,
                &cleaned_omitted,
            )
            .is_err()
        {
            let aligned = crate::session::projection::filter_unforgettable_and_align(
                repaired_tail,
                repaired_start,
                &cleaned_omitted,
                history_len,
                self.has_active_plan()?,
            );
            cleaned_omitted = if crate::session::projection::validate_protocol_closure(
                repaired_tail,
                repaired_start,
                &aligned,
            )
            .is_ok()
            {
                aligned
            } else {
                Vec::new()
            };
            self.write_event(crate::events::EventLog::Compact {
                version: Some(1),
                trigger: crate::events::compaction_trigger::STARTUP_REPAIR.into(),
                result: format!(
                    "repaired omitted_ranges protocol closure at active_start={} (remaining spans: {})",
                    repaired_start,
                    cleaned_omitted.len()
                ),
            });
        }
        let cleaned_labels = crate::session::projection::merge_omitted_labels(
            &state.omitted_labels,
            &[],
            &cleaned_omitted,
        );
        if repaired_start == state.active_start
            && cleaned_omitted == state.omitted_ranges
            && cleaned_labels == state.omitted_labels
        {
            return Ok(());
        }
        let next_gen = state.view_generation.saturating_add(1);
        let next_header = if state.frozen_header.is_some() && !cleaned_omitted.is_empty() {
            Some(
                self.build_frozen_header_for_tail(
                    next_gen,
                    repaired_start,
                    &state.summary,
                    repaired_tail,
                    &cleaned_omitted,
                    &cleaned_labels,
                    None,
                    None,
                )
                .await?,
            )
        } else {
            None
        };
        let next = CompactionState {
            active_start: repaired_start,
            summary: state.summary,
            omitted_ranges: cleaned_omitted,
            omitted_labels: cleaned_labels,
            view_generation: next_gen,
            frozen_header: next_header,
        };
        self.commit_state(next, false).await?;
        Ok(())
    }

    pub async fn read_summary(&self) -> Option<String> {
        self.current_summary()
            .ok()
            .flatten()
            .map(|summary| strip_dsml_tags(summary.trim()))
    }

    pub(crate) async fn build_conversation_index(
        &self,
        active_start: usize,
        raw_tail: &[Value],
    ) -> Result<crate::session::projection::ConversationIndex> {
        if active_start == 0
            || raw_tail
                .first()
                .is_none_or(crate::session::projection::has_stored_turn_step_id)
        {
            return Ok(
                crate::session::projection::ConversationIndex::build_with_base(
                    raw_tail,
                    active_start,
                ),
            );
        }
        let all = self.store.lines().await?;
        Ok(crate::session::projection::ConversationIndex::build(&all))
    }

    pub async fn active_messages(&self) -> Result<Vec<Value>> {
        let state = self.current_state()?;
        let raw_tail = self.store.lines_from(state.active_start).await?;
        let has_compacted = state.active_start > 0;
        let has_omitted = !state.omitted_ranges.is_empty();
        let mount_plan = crate::session::projection::should_mount_plan_checkpoint(
            &raw_tail,
            state.active_start,
            &state.omitted_ranges,
            self.has_active_plan()?,
        );
        let mount_providers = has_compacted || has_omitted;
        let checkpoints = self
            .checkpoint_prefix_for_view_async(
                &state.summary,
                has_compacted,
                mount_plan,
                mount_providers,
            )
            .await?;
        let index = self
            .build_conversation_index(state.active_start, &raw_tail)
            .await?;
        Ok(
            crate::session::projection::project_active_messages_with_labels(
                checkpoints,
                state.frozen_header.as_ref(),
                state.active_start,
                &raw_tail,
                &state.omitted_ranges,
                &state.omitted_labels,
                Some(&index),
            ),
        )
    }

    async fn checkpoint_prefix_for_view_async(
        &self,
        summary: &str,
        include_summary: bool,
        mount_plan: bool,
        mount_providers: bool,
    ) -> Result<Vec<Value>> {
        let mut checkpoints = Vec::new();
        if include_summary && !summary.trim().is_empty() {
            checkpoints.push(compacted_summary_message(summary));
        }
        if mount_plan
            && let Some(plan) = read_active_plan_checkpoint_async(
                &self.summary_path,
                derived_display_tokens(&self.config),
            )
            .await?
        {
            checkpoints.push(plan);
        }
        if mount_providers {
            self.append_provider_checkpoints(&mut checkpoints)?;
        }
        Ok(checkpoints)
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_frozen_header_for_tail(
        &self,
        generation: u64,
        active_start: usize,
        summary: &str,
        raw_tail: &[Value],
        omitted_ranges: &[MsgRange],
        omitted_labels: &[OmittedLabel],
        main_request: Option<MainRequestShape<'_>>,
        todo_state: Option<&TodoCandidateState<'_>>,
    ) -> Result<FrozenProjectionHeader> {
        let has_compacted = active_start > 0;
        let has_omitted = !omitted_ranges.is_empty();
        let mount_plan = crate::session::projection::should_mount_plan_checkpoint(
            raw_tail,
            active_start,
            omitted_ranges,
            self.has_active_plan()?,
        );
        let mount_providers = has_compacted || has_omitted;
        let checkpoints = self
            .checkpoint_prefix_for_view_async(summary, has_compacted, mount_plan, mount_providers)
            .await?;
        let index = self
            .build_conversation_index(active_start, raw_tail)
            .await?;
        let projected = crate::session::projection::project_active_messages_with_labels(
            checkpoints,
            None,
            active_start,
            raw_tail,
            omitted_ranges,
            omitted_labels,
            Some(&index),
        );
        let estimated_tokens = match main_request {
            Some(shape) => estimate_candidate_tokens(shape, &projected, todo_state)?,
            None => estimate_messages_tokens(&projected),
        };
        Ok(crate::session::projection::build_frozen_header_with_index(
            generation,
            active_start,
            projected.len().saturating_add(1),
            estimated_tokens,
            request_input_limit(&self.config),
            omitted_ranges,
            Some(&index),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn commit_projection_proposal(
        &self,
        gate: ProjectionGate,
        proposed_omit_ranges: &[MsgRange],
        proposed_restore_ranges: &[MsgRange],
        proposed_labels: &[OmittedLabel],
        protected_tail_start: usize,
        closure_check_end: usize,
        before_tokens: usize,
        main_request: MainRequestShape<'_>,
        todo_state: Option<&TodoCandidateState<'_>>,
        model: &str,
    ) -> Result<ProjectionProposalResult> {
        self.fault.check()?;
        let _guard = self.compact_lock.lock().await;
        let state = self.current_state()?;
        let raw_tail = self.store.lines_from(state.active_start).await?;
        let history_end = state.active_start.saturating_add(raw_tail.len());
        let existing_omitted = crate::session::projection::normalize_ranges(
            &state.omitted_ranges,
            state.active_start,
            history_end,
        );

        // Gate 1: apply explicit restore delta to existing omissions, filter
        // newly proposed omit ranges against unforgettable set / protected tail /
        // tool-pair alignment, and union them into the target omitted set.
        //
        // An automatic threshold pass may only shrink the view. Restoring folded
        // history is an explicit model decision, so it is dropped here rather
        // than riding along as a side effect of a shrink that happens to leave
        // enough headroom for it.
        let restore_ranges: &[MsgRange] = if gate == ProjectionGate::Auto {
            &[]
        } else {
            proposed_restore_ranges
        };
        let after_restore = crate::session::projection::subtract_ranges(
            &existing_omitted,
            restore_ranges,
            state.active_start,
            history_end,
        );
        let filtered_proposed = crate::session::projection::filter_unforgettable_and_align(
            &raw_tail,
            state.active_start,
            proposed_omit_ranges,
            protected_tail_start,
            self.has_active_plan()?,
        );
        let mut combined = after_restore;
        combined.extend_from_slice(&filtered_proposed);
        let aligned_omitted = crate::session::projection::normalize_ranges(
            &combined,
            state.active_start,
            history_end,
        );
        if aligned_omitted == existing_omitted {
            return Ok(ProjectionProposalResult {
                committed: false,
                generation: state.view_generation,
                before_tokens,
                after_tokens: before_tokens,
                omitted_ranges: state.omitted_ranges,
                detail: "no eligible messages to omit or restore after protection rules".into(),
            });
        }

        // Effective restore is decided on the *final* omitted set, not on the
        // intermediate restore delta: a proposal that restores `T1` and omits it
        // again in the same breath restores nothing, so it must not borrow the
        // restore exemption from Gate 3 and let a net-growing trim through.
        let has_effective_restore = !restore_ranges.is_empty()
            && !crate::session::projection::subtract_ranges(
                &existing_omitted,
                &aligned_omitted,
                state.active_start,
                history_end,
            )
            .is_empty();

        // Gate 2: protocol closure over completed history prefix.
        let closure_len = closure_check_end
            .saturating_sub(state.active_start)
            .min(raw_tail.len());
        if let Err(error) = crate::session::projection::validate_protocol_closure(
            &raw_tail[..closure_len],
            state.active_start,
            &aligned_omitted,
        ) {
            return Ok(ProjectionProposalResult {
                committed: false,
                generation: state.view_generation,
                before_tokens,
                after_tokens: before_tokens,
                omitted_ranges: state.omitted_ranges,
                detail: format!("protocol closure rejected: {error}"),
            });
        }

        let merged_labels = crate::session::projection::merge_omitted_labels(
            &state.omitted_labels,
            proposed_labels,
            &aligned_omitted,
        );

        // Gate 3: token gate with real-token frozen_header.
        // - `auto_threshold` always requires strict reduction (>= 10%).
        // - Explicit `model_tool` restores are allowed as long as the resulting
        //   projected request stays within `input_limit`.
        // - Omit-only proposals must meet the same benefit floor as preflight,
        //   raised for unresolved omissions.
        let next_gen = self
            .projection_generation
            .load(Ordering::SeqCst)
            .saturating_add(1);
        let (next_header, candidate, after_tokens) = self
            .project_and_estimate_candidate(
                &state,
                &raw_tail,
                &aligned_omitted,
                &merged_labels,
                next_gen,
                main_request,
                todo_state,
            )
            .await?;

        let input_limit = request_input_limit(&self.config);
        let rejection = if has_effective_restore {
            (after_tokens > input_limit).then(|| {
                format!("restored projection exceeds input limit ({after_tokens} > {input_limit})")
            })
        } else {
            gate.rejection(before_tokens, after_tokens, false)
        };
        if let Some(detail) = rejection {
            return Ok(ProjectionProposalResult {
                committed: false,
                generation: state.view_generation,
                before_tokens,
                after_tokens,
                omitted_ranges: state.omitted_ranges,
                detail,
            });
        }

        // Gate 4: OpenAI message validation + atomic state publish.
        self.validate_conversation_messages(&candidate, model)?;
        let next = CompactionState {
            active_start: state.active_start,
            summary: state.summary,
            omitted_ranges: aligned_omitted.clone(),
            omitted_labels: merged_labels,
            view_generation: next_gen,
            frozen_header: next_header,
        };
        self.commit_state(next, false).await?;
        Ok(ProjectionProposalResult {
            committed: true,
            generation: next_gen,
            before_tokens,
            after_tokens,
            omitted_ranges: aligned_omitted,
            detail: crate::events::projection_outcome::COMMITTED.into(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn project_and_estimate_candidate(
        &self,
        state: &CompactionState,
        raw_tail: &[Value],
        aligned_omitted: &[MsgRange],
        omitted_labels: &[OmittedLabel],
        next_gen: u64,
        main_request: MainRequestShape<'_>,
        todo_state: Option<&TodoCandidateState<'_>>,
    ) -> Result<(Option<FrozenProjectionHeader>, Vec<Value>, usize)> {
        let has_compacted = state.active_start > 0;
        let has_omitted = !aligned_omitted.is_empty();
        let mount_plan = crate::session::projection::should_mount_plan_checkpoint(
            raw_tail,
            state.active_start,
            aligned_omitted,
            self.has_active_plan()?,
        );
        let mount_providers = has_compacted || has_omitted;
        let checkpoints = self
            .checkpoint_prefix_for_view_async(
                &state.summary,
                has_compacted,
                mount_plan,
                mount_providers,
            )
            .await?;
        let index = self
            .build_conversation_index(state.active_start, raw_tail)
            .await?;

        let projected_no_header = crate::session::projection::project_active_messages_with_labels(
            checkpoints.clone(),
            None,
            state.active_start,
            raw_tail,
            aligned_omitted,
            omitted_labels,
            Some(&index),
        );
        let body_tokens =
            estimate_candidate_tokens(main_request, &projected_no_header, todo_state)?;
        if !has_omitted {
            return Ok((None, projected_no_header, body_tokens));
        }
        let input_limit = request_input_limit(&self.config);
        let visible_count = projected_no_header.len().saturating_add(1);

        let initial_header = crate::session::projection::build_frozen_header_with_index(
            next_gen,
            state.active_start,
            visible_count,
            body_tokens,
            input_limit,
            aligned_omitted,
            Some(&index),
        );
        let initial_candidate = crate::session::projection::project_active_messages_with_labels(
            checkpoints.clone(),
            Some(&initial_header),
            state.active_start,
            raw_tail,
            aligned_omitted,
            omitted_labels,
            Some(&index),
        );
        let initial_tokens =
            estimate_candidate_tokens(main_request, &initial_candidate, todo_state)?;
        let next_header = crate::session::projection::build_frozen_header_with_index(
            next_gen,
            state.active_start,
            visible_count,
            initial_tokens,
            input_limit,
            aligned_omitted,
            Some(&index),
        );
        let candidate = crate::session::projection::project_active_messages_with_labels(
            checkpoints,
            Some(&next_header),
            state.active_start,
            raw_tail,
            aligned_omitted,
            omitted_labels,
            Some(&index),
        );
        let after_tokens = estimate_candidate_tokens(main_request, &candidate, todo_state)?;
        Ok((Some(next_header), candidate, after_tokens))
    }

    fn append_provider_checkpoints(&self, checkpoints: &mut Vec<Value>) -> Result<()> {
        let max_chars = checkpoint_budget_chars(self.config.max_context_tokens);
        for provider in &self.checkpoint_providers {
            if let Some(cp) = provider.render_checkpoint(max_chars)? {
                let mut msg = json!({
                    "role": "user",
                    "content": cp.content,
                    "_mink": cp.metadata,
                });
                if let Some(obj) = msg["_mink"].as_object_mut() {
                    obj.entry("internal").or_insert(Value::Bool(true));
                }
                checkpoints.push(msg);
            }
        }
        Ok(())
    }

    /// 动态 checkpoint 前缀（摘要 + 权威 plan/extension 派生片段）。权威投影与候选验收必须共用
    /// 同一实现，否则候选预算与实际请求会漂移。
    ///
    /// `mount_plan` 由 [`crate::session::projection::should_mount_plan_checkpoint`]
    /// 决定：正文仍可见时不重复挂载。
    pub(super) fn checkpoint_prefix_for_view(
        &self,
        summary: &str,
        include_summary: bool,
        mount_plan: bool,
        mount_providers: bool,
    ) -> Result<Vec<Value>> {
        let mut checkpoints = Vec::new();
        if include_summary && !summary.trim().is_empty() {
            checkpoints.push(compacted_summary_message(summary));
        }
        if mount_plan
            && let Some(plan) = read_active_plan_checkpoint(
                &self.summary_path,
                derived_display_tokens(&self.config),
            )?
        {
            checkpoints.push(plan);
        }
        if mount_providers {
            self.append_provider_checkpoints(&mut checkpoints)?;
        }
        Ok(checkpoints)
    }

    /// 应急路径的取消/中断检查：runtime cancel 与用户 interrupt 都必须中断提交。
    fn check_emergency_cancelled(&self) -> Result<()> {
        if self.cancel.is_cancelled() || self.interrupt.is_set() {
            return Err(CompactionInterrupted::error());
        }
        Ok(())
    }

    /// 应急路径的共享期限检查：期限耗尽时不得发布新的有损 checkpoint。
    /// 取消优先于期限（调用方先调 [`Self::check_emergency_cancelled`]）。
    fn check_emergency_deadline(&self, deadline: Option<std::time::Instant>) -> Result<()> {
        if shared_deadline_expired(deadline) {
            return Err(CompactionDeadlineExpired::error());
        }
        Ok(())
    }

    /// 确定性应急 checkpoint：不调用任何 LLM，把可变历史折成有界摘录并提交。
    ///
    /// 只在正常压缩无法让请求装下时由上层调用。`Ok(true)` 表示已提交（调用方必须重新
    /// 投影与重估）；`Ok(false)` 表示连最小摘录都装不下（最小工作空间不可用），调用方
    /// 应以明确诊断 fail-closed。取消、持久化 fault 与正式历史损坏原样传播。
    #[cfg(test)]
    pub(crate) async fn commit_emergency_checkpoint(
        &self,
        reason: &str,
        ctx: &EmergencyCheckpointContext<'_>,
    ) -> Result<bool> {
        self.commit_emergency_checkpoint_with_ephemeral(reason, ctx, 0)
            .await
    }

    pub(crate) async fn commit_emergency_checkpoint_with_ephemeral(
        &self,
        reason: &str,
        ctx: &EmergencyCheckpointContext<'_>,
        ephemeral_overhead_tokens: usize,
    ) -> Result<bool> {
        self.fault.check()?;
        self.check_emergency_cancelled()?;
        self.check_emergency_deadline(ctx.deadline)?;
        let _guard = self.compact_lock.lock().await;
        // 等锁期间可能已经取消/中断或超过共享期限：拿到锁后必须复检。
        self.check_emergency_cancelled()?;
        self.check_emergency_deadline(ctx.deadline)?;
        let state = self.current_state()?;
        let active = self.store.lines_from(state.active_start).await?;
        // 折叠整段历史前必须确认没有未完成的工具交换：协议损坏不能被摘录掩盖。
        if let Some(problem) = unpaired_tool_exchange(&active) {
            return Err(anyhow::anyhow!(
                "refusing emergency checkpoint: the active history has an incomplete tool exchange ({problem})"
            ));
        }
        let repair_loss = self
            .startup_repair_loss
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let mut blocks = emergency_blocks(
            reason,
            &active,
            &state.summary,
            ctx.current_user_input,
            &ctx.artifact_refs,
            &repair_loss,
        );
        let input_limit = ctx
            .target_limit
            .unwrap_or_else(|| request_input_limit(&self.config));
        // Pre-read authoritative plan & extension checkpoints once outside the shrink
        // loop instead of re-reading `plan.md` from disk on every iteration.
        let static_tail_checkpoints = {
            let mut extra = Vec::new();
            if let Some(plan) = read_active_plan_checkpoint(
                &self.summary_path,
                derived_display_tokens(&self.config),
            )? {
                extra.push(plan);
            }
            self.append_provider_checkpoints(&mut extra)?;
            extra
        };
        loop {
            self.check_emergency_cancelled()?;
            self.check_emergency_deadline(ctx.deadline)?;
            let summary = blocks.render();
            // 候选与真实请求同一投影（含预演 TodoSync）；应急折叠后尾部为空。
            let mut candidate = Vec::with_capacity(1 + static_tail_checkpoints.len());
            if !summary.trim().is_empty() {
                candidate.push(compacted_summary_message(&summary));
            }
            candidate.extend(static_tail_checkpoints.iter().cloned());
            let tokens =
                estimate_candidate_tokens(ctx.main_request, &candidate, ctx.todo.as_ref())?
                    .saturating_add(ephemeral_overhead_tokens);
            if input_limit == usize::MAX || tokens <= input_limit {
                // 提交前最后一次取消/中断/期限复检：取消优先于提交。
                self.check_emergency_cancelled()?;
                self.check_emergency_deadline(ctx.deadline)?;
                // 折掉全部可变历史（尾部为空）；权威 history 只追加、不重写。
                let next = CompactionState {
                    active_start: state.active_start + active.len(),
                    summary: summary.clone(),
                    omitted_ranges: Vec::new(),
                    omitted_labels: Vec::new(),
                    view_generation: state.view_generation.saturating_add(1),
                    frozen_header: None,
                };
                self.commit_state(next, true).await?;
                let result = format!(
                    "compacted_at_trigger=emergency_kept=0_input_reduction={}_cut=all_mode=emergency_emergency_reason={}",
                    self.config.context_compact_input_reduction,
                    sanitize_field(reason, 96),
                );
                self.write_event(crate::events::EventLog::Compact {
                    version: Some(2),
                    trigger: crate::events::compaction_trigger::EMERGENCY.into(),
                    result,
                });
                self.display.render_info(
                    "Context emergency checkpoint committed (lossy excerpt; details may be omitted).",
                );
                return Ok(true);
            }
            if !blocks.shrink() {
                return Ok(false);
            }
        }
    }

    /// Legacy relaxed entry point (no main-request shape): test-only. Production
    /// callers must use [`Self::evaluate_and_compact_with_prefix`] so candidate
    /// acceptance and manual compaction share the real request budget.
    #[cfg(test)]
    pub async fn evaluate_and_compact(
        &self,
        trigger: &str,
        context_tokens: usize,
        target: LlmModelTarget<'_>,
    ) -> Result<(bool, String)> {
        self.evaluate_and_compact_with_prefix(
            trigger,
            context_tokens,
            target,
            None,
            None,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)] // 主请求形状与诊断序号都是必要输入
    pub(crate) async fn evaluate_and_compact_with_prefix(
        &self,
        trigger: &str,
        context_tokens: usize,
        target: LlmModelTarget<'_>,
        source_fingerprint: Option<&str>,
        current_projection: Option<&LlmCacheProjection>,
        compaction_ordinal: Option<usize>,
        main_request: Option<MainRequestShape<'_>>,
        todo_state: Option<TodoCandidateState<'_>>,
    ) -> Result<(bool, String)> {
        self.evaluate_and_compact_with_prefix_bounded(
            trigger,
            context_tokens,
            target,
            source_fingerprint,
            current_projection,
            compaction_ordinal,
            main_request,
            todo_state,
            None,
        )
        .await
    }

    /// [`Self::evaluate_and_compact_with_prefix`] 带 round 绝对期限：摘要请求取
    /// 「自身预算与剩余总期限的较小值」，同一逻辑请求内的 overflow 恢复不得延长总期限。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn evaluate_and_compact_with_prefix_bounded(
        &self,
        trigger: &str,
        context_tokens: usize,
        target: LlmModelTarget<'_>,
        source_fingerprint: Option<&str>,
        current_projection: Option<&LlmCacheProjection>,
        compaction_ordinal: Option<usize>,
        main_request: Option<MainRequestShape<'_>>,
        todo_state: Option<TodoCandidateState<'_>>,
        round_deadline: Option<std::time::Instant>,
    ) -> Result<(bool, String)> {
        self.evaluate_and_compact_with_prefix_ephemeral(
            trigger,
            context_tokens,
            target,
            source_fingerprint,
            current_projection,
            compaction_ordinal,
            main_request,
            todo_state,
            round_deadline,
            0,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn evaluate_and_compact_with_prefix_ephemeral(
        &self,
        trigger: &str,
        context_tokens: usize,
        target: LlmModelTarget<'_>,
        source_fingerprint: Option<&str>,
        current_projection: Option<&LlmCacheProjection>,
        compaction_ordinal: Option<usize>,
        main_request: Option<MainRequestShape<'_>>,
        todo_state: Option<TodoCandidateState<'_>>,
        round_deadline: Option<std::time::Instant>,
        ephemeral_overhead_tokens: usize,
    ) -> Result<(bool, String)> {
        // Latched session: refuse before any summary request or state write.
        self.fault.check()?;
        let _guard = self.compact_lock.lock().await;
        if self.config.max_context_tokens == 0 && matches!(trigger, "auto" | "preflight") {
            return Ok((false, "automatic compaction disabled".into()));
        }
        let pressure = self.pressure_decision(
            trigger,
            context_tokens,
            target.model,
            source_fingerprint,
            current_projection,
        );
        let threshold_tokens = compaction_trigger_tokens(&self.config);
        self.log_compaction_check(trigger, &pressure, context_tokens, threshold_tokens);
        if !is_forced_trigger(trigger) && pressure.effective_tokens < threshold_tokens {
            return Ok((false, "below threshold".into()));
        }

        let state = self.current_state()?;
        let active = self.store.lines_from(state.active_start).await?;
        if active.is_empty() {
            return Ok((false, "empty".into()));
        }

        let limit = request_input_limit(&self.config);
        let history_len = state.active_start.saturating_add(active.len());
        let tail_target = self.planned_tail_target(main_request)?;
        let mut cut = align_cut_outside_omitted(
            &active,
            state.active_start,
            &state.omitted_ranges,
            find_compaction_cut_point(&active, tail_target),
            true,
        );
        if cut > 0
            && !cut_preserves_closure(&active, state.active_start, &state.omitted_ranges, cut)
        {
            cut = 0;
        }
        // 预算可行性选择（仅在请求已经超出输入预算，或 provider 实际报 overflow 时启用）：
        // - 严格切点（含保留最近两条真实 user 的守卫）的候选连「固定前缀 + 派生展示 +
        //   预演 TodoSync + 最小摘要位」都放不下时，不再直接报 SummaryUnavailable/
        //   转应急，而是按安全边界退化为「折到最新安全边界之前」（`_cut=degraded`）。
        // - 未超预算时仍保护 user 守卫，交给候选验收报错。
        // - degraded 只能在安全边界真的更靠后时生效，不额外丢失逐字上下文。
        let mut degraded_cut = false;
        let over_budget = limit != usize::MAX && context_tokens > limit;
        if over_budget || trigger == "overflow" {
            let strict_fits = match main_request {
                Some(shape) if cut > 0 => {
                    // 复用真实候选前缀（含 active-plan checkpoint）、折叠视图与
                    // 摘要消息包装，再为最小可用摘要正文预留空间：否则「裸尾部」看似可行，
                    // 加上 Plan 包装后才发现超额，或未计入已省略区间而误判超额。
                    let placeholder_summary =
                        "x".repeat(MIN_PRACTICAL_SUMMARY_TOKENS.saturating_mul(3));
                    let strict_active_start = state.active_start.saturating_add(cut);
                    let strict_kept = &active[cut..];
                    let strict_omitted = crate::session::projection::normalize_ranges(
                        &state.omitted_ranges,
                        strict_active_start,
                        history_len,
                    );
                    let strict_labels = crate::session::projection::merge_omitted_labels(
                        &state.omitted_labels,
                        &[],
                        &strict_omitted,
                    );
                    let strict_index = self
                        .build_conversation_index(strict_active_start, strict_kept)
                        .await?;
                    let strict_header =
                        if state.frozen_header.is_some() && !strict_omitted.is_empty() {
                            Some(
                                self.build_frozen_header_for_tail(
                                    state.view_generation.saturating_add(1),
                                    strict_active_start,
                                    &placeholder_summary,
                                    strict_kept,
                                    &strict_omitted,
                                    &strict_labels,
                                    Some(shape),
                                    todo_state.as_ref(),
                                )
                                .await?,
                            )
                        } else {
                            None
                        };
                    let mount_plan = crate::session::projection::should_mount_plan_checkpoint(
                        strict_kept,
                        strict_active_start,
                        &strict_omitted,
                        self.has_active_plan()?,
                    );
                    let mut checkpoints =
                        self.checkpoint_prefix_for_view("", false, mount_plan, true)?;
                    checkpoints.push(compacted_summary_message(&placeholder_summary));
                    let candidate = crate::session::projection::project_active_messages_with_labels(
                        checkpoints,
                        strict_header.as_ref(),
                        strict_active_start,
                        strict_kept,
                        &strict_omitted,
                        &strict_labels,
                        Some(&strict_index),
                    );
                    let candidate_tokens =
                        estimate_candidate_tokens(shape, &candidate, todo_state.as_ref())?
                            .saturating_add(ephemeral_overhead_tokens);
                    candidate_tokens <= limit
                }
                _ => cut > 0,
            };
            if !strict_fits {
                let degraded = align_cut_outside_omitted(
                    &active,
                    state.active_start,
                    &state.omitted_ranges,
                    find_degraded_compaction_cut_point(&active),
                    false,
                );
                if degraded > cut
                    && cut_preserves_closure(
                        &active,
                        state.active_start,
                        &state.omitted_ranges,
                        degraded,
                    )
                {
                    cut = degraded;
                    degraded_cut = true;
                }
            }
        }
        if cut == 0 {
            return Ok((false, "no safe boundary".into()));
        }

        let kept = &active[cut..];
        let total_tokens = projected_body_tokens(
            &active,
            state.active_start,
            &state.omitted_ranges,
            &state.omitted_labels,
        );
        let kept_start = state.active_start.saturating_add(cut);
        let kept_tokens = projected_body_tokens(
            kept,
            kept_start,
            &state.omitted_ranges,
            &state.omitted_labels,
        );
        let saved_tokens = total_tokens.saturating_sub(kept_tokens);
        // 最小收益检查：auto 仍要求 ≥10%，避免小上下文的无意义压缩；
        // 强制触发（preflight / overflow）在请求已经超预算时只要真能省就压——
        // 否则「需要的削减量小于 10% 阈值」会变成无法恢复的必然失败。
        let savings_sufficient = if is_forced_trigger(trigger) {
            saved_tokens > 0
        } else {
            (saved_tokens as u128) * 10 >= total_tokens as u128
        };
        if total_tokens == 0 || !savings_sufficient {
            return Ok((false, "savings too small".into()));
        }

        let (summary, summary_meta) = self
            .run_summary_call(
                &active,
                cut,
                (!state.summary.is_empty()).then_some(state.summary.as_str()),
                state.active_start > 0,
                target,
                round_deadline,
            )
            .await
            .map_err(|error| map_shared_deadline(error, round_deadline))?;
        if self.interrupt.is_set() {
            return Err(CompactionInterrupted::error());
        }

        let new_active_start = state.active_start + cut;
        let next_omitted = crate::session::projection::normalize_ranges(
            &state.omitted_ranges,
            new_active_start,
            history_len,
        );
        let next_labels = crate::session::projection::merge_omitted_labels(
            &state.omitted_labels,
            &[],
            &next_omitted,
        );
        let next_index = self
            .build_conversation_index(new_active_start, kept)
            .await?;
        let next_gen = state.view_generation.saturating_add(1);
        let next_header = if state.frozen_header.is_some() && !next_omitted.is_empty() {
            Some(
                self.build_frozen_header_for_tail(
                    next_gen,
                    new_active_start,
                    &summary,
                    kept,
                    &next_omitted,
                    &next_labels,
                    main_request,
                    todo_state.as_ref(),
                )
                .await?,
            )
        } else {
            None
        };
        let mount_plan = crate::session::projection::should_mount_plan_checkpoint(
            kept,
            new_active_start,
            &next_omitted,
            self.has_active_plan()?,
        );
        let candidate = crate::session::projection::project_active_messages_with_labels(
            self.checkpoint_prefix_for_view(&summary, true, mount_plan, true)?,
            next_header.as_ref(),
            new_active_start,
            kept,
            &next_omitted,
            &next_labels,
            Some(&next_index),
        );

        // 候选发布前完整预算验收：与 active_messages() 共用同一投影（摘要 +
        // 动态 checkpoint + 冻结投影头 + 保留尾部与省略标记），否则候选预算与
        // 真实发送漂移。真实的请求形状由调用方给出。
        let mut net_after: Option<usize> = None;
        if let Some(shape) = main_request {
            // 候选会折走最新 todo revision：验收必须包含随之出现的 TodoSync，并与
            // 真实请求共用完整投影（图片单次消费等），否则提交后消息会再次超窗。
            let candidate_tokens =
                estimate_candidate_tokens(shape, &candidate, todo_state.as_ref())?
                    .saturating_add(ephemeral_overhead_tokens);
            net_after = Some(candidate_tokens);
            let input_limit = request_input_limit(&self.config);
            if input_limit != usize::MAX && candidate_tokens > input_limit {
                return Err(SummaryUnavailable::error(format!(
                    "compaction candidate remains over the request input budget: {candidate_tokens} > {input_limit} tokens"
                )));
            }
        }
        // 净收益门控：不得发布比原请求更大的候选（auto 要求 ≥10% 净下降）。
        if let Some(after) = net_after
            && !net_benefit_sufficient(trigger, context_tokens, after)
        {
            return Ok((
                false,
                format!("summary has no net benefit: {context_tokens} -> {after} tokens"),
            ));
        }

        self.validate_conversation_messages(&candidate, target.model)?;
        // 发布前共享期限复检：摘要生成可能跨过 round 期限，超时后不得再提交。
        if shared_deadline_expired(round_deadline) {
            return Err(CompactionDeadlineExpired::error());
        }
        let next = CompactionState {
            active_start: new_active_start,
            summary: summary.clone(),
            omitted_ranges: next_omitted,
            omitted_labels: next_labels,
            view_generation: next_gen,
            frozen_header: next_header,
        };
        self.commit_state(next, true).await?;
        let result = format!(
            "compacted_at_trigger={trigger}_kept={}_input_reduction={}_input_mode={}_aligned_messages={}_aligned_estimated_tokens={}_reduced_suffix_messages={}_fallback_reason={}{}{}",
            kept.len(),
            self.config.context_compact_input_reduction,
            summary_meta.input_mode,
            summary_meta.aligned_messages,
            summary_meta.aligned_estimated_tokens,
            summary_meta.reduced_suffix_messages,
            summary_meta.fallback_reason.as_deref().unwrap_or("none"),
            compaction_ordinal
                .map(|ordinal| format!("_compactions_this_turn={ordinal}"))
                .unwrap_or_default(),
            if degraded_cut { "_cut=degraded" } else { "" },
        );
        let result = format!("{result}_mode=summary");
        self.write_event(crate::events::EventLog::Compact {
            version: Some(2),
            trigger: trigger.to_string(),
            result: result.clone(),
        });
        Ok((true, result))
    }

    /// 热尾部软目标：`min(配置 tail, 可用空间)`。可用空间从主请求输入预算中扣除
    /// 固定前缀、派生展示预留与目标摘要空间；没有主请求形状或无界窗口时用配置值。
    fn planned_tail_target(&self, main_request: Option<MainRequestShape<'_>>) -> Result<usize> {
        let configured = self.config.context_compact_tail_tokens.max(1);
        let Some(shape) = main_request else {
            return Ok(configured);
        };
        let limit = request_input_limit(&self.config);
        if limit == usize::MAX {
            return Ok(configured);
        }
        let fixed = shape.estimate(&[])?;
        let derived = derived_display_tokens(&self.config);
        let summary_space =
            usize::try_from(compaction_max_output_tokens(&self.config)).unwrap_or(0);
        let available = limit
            .saturating_sub(fixed)
            .saturating_sub(derived)
            .saturating_sub(summary_space);
        Ok(configured.min(available))
    }

    fn pressure_decision(
        &self,
        trigger: &str,
        local_tokens: usize,
        model: &str,
        source_fingerprint: Option<&str>,
        current_projection: Option<&LlmCacheProjection>,
    ) -> PressureDecision {
        if trigger == "preflight" {
            return PressureDecision {
                source: "local_preflight",
                effective_tokens: local_tokens,
                provider_baseline_tokens: None,
            };
        }
        if trigger != "auto" {
            return PressureDecision {
                source: "local_fallback",
                effective_tokens: local_tokens,
                provider_baseline_tokens: None,
            };
        }
        let state = self
            .prompt_usage
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let generation = self.projection_generation.load(Ordering::SeqCst);
        let Some(baseline) = state.baseline.as_ref().filter(|baseline| {
            baseline.request.model == model
                && source_fingerprint
                    .is_some_and(|fingerprint| fingerprint == baseline.request.source_fingerprint)
                && baseline.request.projection_generation == generation
                && self.llm_backend.prompt_usage_calibration_safe()
                && baseline.request.projection.as_ref().is_none_or(|previous| {
                    current_projection
                        .is_some_and(|current| provider_projection_extends(previous, current))
                })
        }) else {
            return PressureDecision {
                source: "local_fallback",
                effective_tokens: local_tokens,
                provider_baseline_tokens: None,
            };
        };
        let calibrated = (baseline.provider_prompt_tokens as i128) + (local_tokens as i128)
            - (baseline.request.local_tokens as i128);
        PressureDecision {
            source: "provider_calibrated",
            effective_tokens: usize::try_from(calibrated.max(0)).unwrap_or(usize::MAX),
            provider_baseline_tokens: Some(baseline.provider_prompt_tokens),
        }
    }

    async fn commit_state(
        &self,
        mut state: CompactionState,
        clear_repair_loss: bool,
    ) -> Result<()> {
        let current_gen = self.projection_generation.load(Ordering::SeqCst);
        if state.view_generation <= current_gen {
            state.view_generation = current_gen.saturating_add(1);
        }
        let data = serde_json::to_vec_pretty(&state)?;
        let state_path = self.state_path.clone();
        let fault = self.fault.clone();
        tokio::task::spawn_blocking(move || {
            crate::session::persistence::publish_state(&state_path, &data, &fault)
        })
        .await??;
        let advanced_active_start = {
            let mut guard = self
                .state
                .write()
                .map_err(|_| anyhow::anyhow!("context state lock poisoned"))?;
            let prev_start = guard.as_ref().map(|s| s.active_start).unwrap_or(0);
            let advanced = state.active_start > prev_start;
            *guard = Ok(state.clone());
            advanced
        };
        if advanced_active_start {
            self.clear_threshold_curator_cooldown();
        }
        // The authoritative `context-state.json` is now durably committed with
        // the summary that consumed `startup_repair_loss`; clear it here so a
        // failure writing the derived `summary.md` cannot re-inject the same
        // loss on the next compaction. Startup repair commits pass `false`
        // because they only record the loss for the next summarization.
        if clear_repair_loss {
            *self
                .startup_repair_loss
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Vec::new();
        }
        self.store.prune_cache_before(state.active_start).await;
        let summary_path = self.summary_path.clone();
        let summary = format!("{}\n", state.summary);
        let fault = self.fault.clone();
        let projection = tokio::task::spawn_blocking(move || {
            crate::session::persistence::publish_state(&summary_path, summary.as_bytes(), &fault)
        })
        .await;
        // The authoritative context-state is committed, but a failed derived
        // projection must surface as an error instead of silently returning
        // success: the dirty flag only marks it for a later retry.
        let projection_result = match projection {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(join_error) => Err(anyhow::anyhow!(
                "summary projection write task failed: {join_error}"
            )),
        };
        self.projection_dirty
            .store(projection_result.is_err(), Ordering::SeqCst);
        self.memo_epoch.fetch_add(1, Ordering::SeqCst);
        self.projection_generation
            .store(state.view_generation, Ordering::SeqCst);
        projection_result
    }

    pub async fn flush_projection(&self) -> Result<()> {
        if !self.projection_dirty.load(Ordering::SeqCst) {
            return Ok(());
        }
        let state = self.current_state()?;
        let summary_path = self.summary_path.clone();
        let summary = format!("{}\n", state.summary);
        let fault = self.fault.clone();
        tokio::task::spawn_blocking(move || {
            crate::session::persistence::publish_state(&summary_path, summary.as_bytes(), &fault)
        })
        .await??;
        self.projection_dirty.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub(crate) fn current_state(&self) -> Result<CompactionState> {
        self.state
            .read()
            .map_err(|_| anyhow::anyhow!("context state lock poisoned"))?
            .clone()
            .map_err(anyhow::Error::msg)
    }

    fn validate_conversation_messages(&self, messages: &[Value], model: &str) -> Result<()> {
        let _ = crate::llm::transport::build_openai_body(
            model,
            messages,
            &[],
            "",
            effective_max_tokens(&self.config),
        )?;
        Ok(())
    }

    fn log_compaction_check(
        &self,
        trigger: &str,
        pressure: &PressureDecision,
        local_tokens: usize,
        threshold_tokens: usize,
    ) {
        self.write_event(crate::events::EventLog::CompactionCheck {
            trigger: trigger.to_string(),
            pressure_source: pressure.source.to_string(),
            local_tokens,
            provider_baseline_tokens: pressure.provider_baseline_tokens,
            calibrated_tokens: (pressure.source == "provider_calibrated")
                .then_some(pressure.effective_tokens),
            threshold_tokens,
            projection_generation: self.projection_generation.load(Ordering::SeqCst),
        });
    }

    pub(crate) fn write_event(&self, event: crate::events::EventLog) {
        // Observability is independent of disk logging: a host that runs with
        // `log_events=false` still receives compaction diagnostics through the
        // sink. The writer remains the optional durable outlet.
        self.session_event_sinks
            .notify(self.session_id.as_str(), &self.scope_path, &event);
        if !self.config.log_events {
            return;
        }
        let Some(writer) = &self.event_log_writer else {
            return;
        };
        let Ok(value) = serde_json::to_value(&event) else {
            return;
        };
        let Ok(line) = crate::session::event_log::serialize_with_ts_ms(&value) else {
            return;
        };
        writer.send_best_effort(line);
    }

    fn log_compact_event(&self, usage: &UsageEvent) {
        self.write_event(crate::events::EventLog::usage(usage, "compact"));
    }
}

fn align_cut_outside_omitted(
    active: &[Value],
    active_start: usize,
    omitted: &[MsgRange],
    cut: usize,
    require_min_tail_users: bool,
) -> usize {
    if cut == 0 || omitted.is_empty() || active.len() < 2 {
        return cut;
    }
    let history_end = active_start.saturating_add(active.len());
    let normalized =
        crate::session::projection::normalize_ranges(omitted, active_start, history_end);
    let abs_cut = active_start.saturating_add(cut);
    let Some(straddled) = normalized
        .iter()
        .find(|range| range.start < abs_cut && abs_cut < range.end)
    else {
        return cut;
    };
    let strictly_inside = |rel: usize| {
        let abs = active_start.saturating_add(rel);
        normalized
            .iter()
            .any(|range| range.start < abs && abs < range.end)
    };
    let left_limit = straddled.start.saturating_sub(active_start);
    if let Some(earlier) = (1..=left_limit).rev().find(|&idx| {
        is_safe_context_start(&active[idx])
            && !strictly_inside(idx)
            && cut_preserves_closure(active, active_start, omitted, idx)
    }) {
        return earlier;
    }
    let total_users = active.iter().filter(|m| is_real_user_message(m)).count();
    let right_start = straddled.end.saturating_sub(active_start);
    if let Some(later) = (right_start..active.len()).find(|&idx| {
        if !is_safe_context_start(&active[idx])
            || strictly_inside(idx)
            || !cut_preserves_closure(active, active_start, omitted, idx)
        {
            return false;
        }
        if !require_min_tail_users || total_users < COMPACTION_MIN_TAIL_USER_MESSAGES {
            return true;
        }
        active[idx..]
            .iter()
            .filter(|m| is_real_user_message(m))
            .count()
            >= COMPACTION_MIN_TAIL_USER_MESSAGES
    }) {
        return later;
    }
    0
}

fn cut_preserves_closure(
    active: &[Value],
    active_start: usize,
    omitted: &[MsgRange],
    cut: usize,
) -> bool {
    if cut == 0 {
        return true;
    }
    let mut combined = omitted.to_vec();
    combined.push(MsgRange::new(
        active_start,
        active_start.saturating_add(cut),
    ));
    crate::session::projection::validate_protocol_closure(active, active_start, &combined).is_ok()
}

fn projected_body_tokens(
    messages: &[Value],
    start_idx: usize,
    omitted: &[MsgRange],
    omitted_labels: &[OmittedLabel],
) -> usize {
    if omitted.is_empty() {
        return estimate_messages_tokens(messages);
    }
    let index = crate::session::projection::ConversationIndex::build_with_base(messages, start_idx);
    let projected = crate::session::projection::project_active_messages_with_labels(
        Vec::new(),
        None,
        start_idx,
        messages,
        omitted,
        omitted_labels,
        Some(&index),
    );
    estimate_messages_tokens(&projected)
}

#[cfg(test)]
#[path = "../compaction_tests.rs"]
mod tests;
