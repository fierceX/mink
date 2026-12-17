//! 会话初始化辅助函数。
//! 被 main.rs 和 sub_executor.rs 共用，消除重复代码。

use crate::session::artifacts::ArtifactManager;
use crate::session::paths::ensure_dir;
use crate::session::stats::StatsTracker;
use crate::session::store::ConversationStore;
use std::sync::Arc;

pub async fn init_session_base_at(
    paths: &crate::session::paths::Paths,
    fault: crate::session::persistence::PersistenceFault,
) -> anyhow::Result<(
    Arc<ConversationStore>,
    Arc<StatsTracker>,
    Arc<ArtifactManager>,
)> {
    let writes = fault.writes.clone();
    let dir = paths.session_dir.clone();
    tokio::task::spawn_blocking(move || super::format::preflight(&dir)).await??;
    ensure_dir(&paths.session_dir).await?;
    ensure_dir(&paths.artifacts).await?;

    for f in [&paths.events, &paths.summary] {
        tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(f)
            .await?;
    }

    let store = Arc::new(
        ConversationStore::new(paths.conversation.clone())
            .with_writes(writes.clone())
            .with_fault(fault.clone()),
    );
    store.ensure().await?;
    let pending_calls = store.prepare_recovery().await?;
    // Boot-phase recovery instance only: it exists before the session context
    // (and its lifetime PlanStore) is built, performs journal recovery, and is
    // then dropped. It is not a second session-lifetime authority.
    crate::session::plan::PlanStore::new(paths.plan.clone(), paths.plan_draft.clone())
        .with_fault(fault)
        .recover_pending(&store)
        .await?;
    if pending_calls {
        // A bound Plan transaction may already have committed some results.
        store.repair_dangling_tool_uses().await?;
    }

    let stats = StatsTracker::load(&paths.stats).await?;
    let artifacts =
        Arc::new(ArtifactManager::new(paths.artifacts.clone()).with_writes(writes.clone()));
    artifacts.ensure()?;
    if !paths.stats.exists()
        || tokio::fs::metadata(&paths.stats)
            .await
            .map_or(0, |m| m.len())
            == 0
    {
        let initial = r#"{"current_turn_count":0,"agent_request_count":0,"compact_request_count":0,"sub_agent_request_count":0,"total_input_tokens":0,"total_output_tokens":0,"total_cache_read_tokens":0,"total_cache_creation_tokens":0,"current_context_tokens":0,"last_updated":""}"#;
        let stats_path = paths.stats.clone();
        let lease = writes.settlement()?;
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            // Startup bootstrap: a failure aborts construction, so the
            // non-latching `atomic_replace` contract is sufficient here.
            crate::session::atomic_file::atomic_replace(
                &stats_path,
                format!("{initial}\n").as_bytes(),
            )
        })
        .await??;
    }

    Ok((store, stats, artifacts))
}
