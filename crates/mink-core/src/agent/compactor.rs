use crate::agent::prefix::PrefixManager;
use crate::context::AgentSharedContext;
use crate::llm::client::{LlmModelTarget, LlmPurpose, LlmRequest};
use anyhow::Result;
use std::sync::Arc;

pub struct TurnCompactor {
    ctx: Arc<AgentSharedContext>,
    prefix: PrefixManager,
    /// Compactions committed for the current user input. There is no per-input
    /// attempt cap: a request that does not fit must keep folding while a
    /// legal cut exists, and the caller stops only when compaction can no
    /// longer reduce the projection.
    compactions_this_turn: usize,
    /// 应急 checkpoint 提交次数（同样属于本输入）：诊断中与摘要提交分开计数。
    emergency_commits_this_turn: usize,
}

/// 候选投影的 todo 状态（快照 + 读 provider + 展示额度）。压缩候选会折走最新
/// revision，因此同步需求必须按**压缩后的候选**判断，而不是压缩前历史。
pub(crate) fn todo_candidate_state<'a>(
    ctx: &'a AgentSharedContext,
    snapshot: &'a crate::session::todo::TodoSnapshot,
) -> Option<crate::session::compaction::TodoCandidateState<'a>> {
    let read_provider = ctx.todo_read_provider()?;
    Some(crate::session::compaction::TodoCandidateState {
        snapshot,
        read_provider,
        allowance_tokens: crate::session::compaction::derived_display_tokens(&ctx.config),
    })
}

/// 折叠历史里真实出现、且仍存在于 artifact 索引中的引用（上限 8 条）。
/// 只列出可验证的 id：不创建虚构 URL，也不猜测被删除的 artifact。
async fn existing_artifact_refs(
    ctx: &AgentSharedContext,
    messages: &[serde_json::Value],
) -> Vec<String> {
    const MAX_REFS: usize = 8;
    let mut candidates: Vec<String> = Vec::new();
    for message in messages {
        let text = serde_json::to_string(message).unwrap_or_default();
        let mut rest = text.as_str();
        while let Some(index) = rest.find("artifact://") {
            rest = &rest[index + "artifact://".len()..];
            let id: String = rest
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
                .collect();
            if id.is_empty() {
                continue;
            }
            if !candidates.contains(&id) {
                candidates.push(id);
            }
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    let artifacts = ctx.stores.artifacts.clone();
    tokio::task::spawn_blocking(move || {
        let indexed = artifacts.indexed_ids().unwrap_or_default();
        candidates
            .into_iter()
            .filter(|id| indexed.contains(id))
            .take(MAX_REFS)
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// 应急 checkpoint 的共用入口（turn 与 manual 两个入口共用同一实现）：
/// 不调用 LLM，提交确定性有损摘录。返回是否提交。
pub(crate) async fn commit_emergency_checkpoint(
    ctx: &AgentSharedContext,
    reason: &str,
    main_request: crate::session::compaction::MainRequestShape<'_>,
    current_user_input: Option<&str>,
    target_limit: Option<usize>,
    deadline: Option<std::time::Instant>,
    messages: &[serde_json::Value],
) -> Result<bool> {
    commit_emergency_checkpoint_with_ephemeral(
        ctx,
        reason,
        main_request,
        current_user_input,
        target_limit,
        deadline,
        messages,
        0,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn commit_emergency_checkpoint_with_ephemeral(
    ctx: &AgentSharedContext,
    reason: &str,
    main_request: crate::session::compaction::MainRequestShape<'_>,
    current_user_input: Option<&str>,
    target_limit: Option<usize>,
    deadline: Option<std::time::Instant>,
    messages: &[serde_json::Value],
    ephemeral_overhead_tokens: usize,
) -> Result<bool> {
    let snapshot = ctx.stores.todo_store.snapshot();
    let context = crate::session::compaction::EmergencyCheckpointContext {
        main_request,
        target_limit,
        current_user_input,
        todo: todo_candidate_state(ctx, &snapshot),
        artifact_refs: existing_artifact_refs(ctx, messages).await,
        deadline,
    };
    ctx.stores
        .compaction
        .commit_emergency_checkpoint_with_ephemeral(reason, &context, ephemeral_overhead_tokens)
        .await
}

impl TurnCompactor {
    pub fn new(ctx: Arc<AgentSharedContext>, prefix: PrefixManager) -> Self {
        Self {
            ctx,
            prefix,
            compactions_this_turn: 0,
            emergency_commits_this_turn: 0,
        }
    }

    pub fn reset(&mut self) {
        self.compactions_this_turn = 0;
        self.emergency_commits_this_turn = 0;
    }

    pub fn should_attempt_threshold_curator(
        &self,
        committed_len: usize,
        current_tokens: usize,
        max_context_tokens: usize,
    ) -> bool {
        self.ctx.stores.compaction.should_attempt_threshold_curator(
            committed_len,
            current_tokens,
            max_context_tokens,
        )
    }

    pub fn record_curator_attempt(&mut self, committed_len: usize, tokens: usize) {
        self.ctx
            .stores
            .compaction
            .record_threshold_curator_attempt(committed_len, tokens);
    }

    pub(crate) fn clear_curator_attempt(&mut self) {
        self.ctx
            .stores
            .compaction
            .clear_threshold_curator_cooldown();
    }

    pub fn compactions_this_turn(&self) -> usize {
        self.compactions_this_turn
    }

    /// 应急 checkpoint 也是本输入的占位提交：单独计数，避免「committed N 次」漏计。
    pub fn note_emergency_commit(&mut self) {
        self.emergency_commits_this_turn += 1;
    }

    pub fn emergency_commits_this_turn(&self) -> usize {
        self.emergency_commits_this_turn
    }

    /// [`Self::maybe_compact_bounded`] 带 round 绝对期限：本次压缩（含摘要请求）与主请求
    /// 共享同一总期限，overflow 后的重复压缩不得延长它。
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub async fn maybe_compact_bounded(
        &mut self,
        trigger: &str,
        messages: &mut Vec<serde_json::Value>,
        system_prompt: &mut String,
        tools_json: &mut Vec<serde_json::Value>,
        projection: &crate::llm::request::RequestProjection,
        target: LlmModelTarget<'_>,
        round_deadline: Option<std::time::Instant>,
    ) -> Result<(bool, String)> {
        self.maybe_compact_with_ephemeral(
            trigger,
            messages,
            system_prompt,
            tools_json,
            projection,
            target,
            round_deadline,
            0,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn maybe_compact_with_ephemeral(
        &mut self,
        trigger: &str,
        messages: &mut Vec<serde_json::Value>,
        system_prompt: &mut String,
        tools_json: &mut Vec<serde_json::Value>,
        projection: &crate::llm::request::RequestProjection,
        target: LlmModelTarget<'_>,
        round_deadline: Option<std::time::Instant>,
        ephemeral_overhead_tokens: usize,
    ) -> Result<(bool, String)> {
        // The round projection already applied the single-consumption image
        // projection and converted the request once. No re-projection and no
        // second estimate happen on the below-threshold path.
        let local_tokens = projection.estimated_tokens;
        let source_fingerprint = projection.fingerprint.clone();
        let current_projection = if self.ctx.llm_backend.supports_cache_projection() {
            let projection_request = LlmRequest {
                purpose: LlmPurpose::Agent,
                model: target.model.to_string(),
                model_alias: target.alias.map(str::to_string),
                api_url: self.ctx.paths.api_url.clone(),
                api_key: self.ctx.api_key().to_string(),
                system_prompt: projection.system_prompt.clone(),
                messages: projection.runtime_projected.clone(),
                tools: projection.runtime_tools.clone(),
                max_tokens: crate::session::compaction::effective_max_tokens(&self.ctx.config),
                cancel: self.ctx.cancel.clone(),
                verbose: self.ctx.verbose(),
                display: self.ctx.io.display.clone(),
            };
            self.ctx
                .llm_backend
                .cache_projection(&projection_request, projection_request.messages.len())
        } else {
            None
        };
        let (did_compact, detail) = self
            .ctx
            .stores
            .compaction
            .evaluate_and_compact_with_prefix_ephemeral(
                trigger,
                local_tokens,
                target,
                Some(&source_fingerprint),
                current_projection.as_ref(),
                Some(self.compactions_this_turn + 1),
                // 主请求的真实形状：候选验收与真实发送使用同一套 system/tools。
                Some(crate::session::compaction::MainRequestShape {
                    system_prompt: &projection.system_prompt,
                    tools: &projection.runtime_tools,
                    openai_tools: Some(&projection.openai_tools),
                }),
                todo_candidate_state(&self.ctx, &self.ctx.stores.todo_store.snapshot()),
                round_deadline,
                ephemeral_overhead_tokens,
            )
            .await?;
        if did_compact {
            self.compactions_this_turn += 1;
            (*system_prompt, *tools_json) = self.prefix.ensure().await?;
            *messages = self.ctx.stores.compaction.active_messages().await?;
            return Ok((true, detail));
        }
        Ok((false, detail))
    }
}

#[cfg(test)]
#[path = "compactor_tests.rs"]
mod tests;
