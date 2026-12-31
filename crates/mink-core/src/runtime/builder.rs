use crate::agent::orchestrator::new_orchestrator;
use crate::cancel::{CancellationToken, InterruptSignal};
use crate::config::api_url;
use crate::llm::client::OpenAiCompatibleBackend;
use crate::runtime::config::{AgentRuntimeConfig, SessionInfo, SessionPolicy};
use crate::runtime::context_build::{AgentContextBuild, build_agent_context};
use crate::runtime::events::{EventDispatcher, EventDisplay};
use crate::runtime::handle::AgentRuntime;
use crate::session::metadata::{SessionSeed, sanitize_alias};
use crate::session::paths;
use anyhow::{Result, bail};
use std::sync::Arc;

struct StartupRollback {
    lifecycle: Option<Arc<crate::tools::rim_hooks::RuntimeLifecycle>>,
    unpublished_dir: Option<std::path::PathBuf>,
    writes: Option<crate::session::lease::SessionWrites>,
    event_log: Option<crate::session::event_log::EventLogWriter>,
    ephemeral_dir: Option<crate::runtime::ephemeral::ManagedTempDir>,
}

impl Drop for StartupRollback {
    fn drop(&mut self) {
        // Cancellation can race a blocking metadata publish. Leave the marked
        // reservation in place and let the writer settle under its own lease.
        if let Some(lifecycle) = self.lifecycle.take() {
            if let Some(writes) = self.writes.take() {
                writes.begin_close();
                writes.release();
            }
            if let Some(writer) = self.event_log.take() {
                writer.shutdown();
            }
            lifecycle.dispose();
        }
        drop(self.ephemeral_dir.take());
    }
}

pub(crate) async fn build_runtime(config: AgentRuntimeConfig) -> Result<AgentRuntime> {
    build_with_restart(config, None).await
}
pub(super) async fn build_with_restart(
    mut config: AgentRuntimeConfig,
    restart: Option<&super::SessionRestart>,
) -> Result<AgentRuntime> {
    let lifecycle = Arc::new(crate::tools::rim_hooks::RuntimeLifecycle::new());
    for (label, cb) in std::mem::take(&mut config.on_closing) {
        lifecycle.register_on_closing(label, cb);
    }
    for (label, teardown) in std::mem::take(&mut config.teardowns) {
        lifecycle.register_teardown(label, teardown);
    }
    let mut rollback = StartupRollback {
        lifecycle: Some(lifecycle.clone()),
        unpublished_dir: None,
        writes: None,
        event_log: None,
        ephemeral_dir: None,
    };
    match build_runtime_inner(config, lifecycle, restart, &mut rollback).await {
        Ok(runtime) => {
            rollback.lifecycle = None;
            Ok(runtime)
        }
        Err(error) => {
            let unpublished = rollback.unpublished_dir.take();
            drop(rollback);
            if let Some(dir) = unpublished
                && !dir.join("session.json").exists()
            {
                let _ = std::fs::remove_dir_all(&dir);
            }
            Err(error)
        }
    }
}

async fn build_runtime_inner(
    config: AgentRuntimeConfig,
    lifecycle: Arc<crate::tools::rim_hooks::RuntimeLifecycle>,
    restart: Option<&super::SessionRestart>,
    rollback: &mut StartupRollback,
) -> Result<AgentRuntime> {
    let AgentRuntimeConfig {
        mut config,
        home,
        cwd,
        session,
        session_layout,
        first_prompt,
        event_sink,
        session_event_sinks,
        sub_stream_tx,
        read_only_fs,
        resource_handlers,
        skill_providers,
        runtime_skills,
        skill_discovery_policy,
        llm_backend,
        resource_session_id,
        custom_tools,
        turn_policies,
        checkpoint_providers,
        prefix_source,
        post_init_hooks,
        tool_execution_gates,
        tool_output_filters,
        model_request_hooks,
        fork_excluded_entries,
        on_closing: _,
        teardowns: _,
        ptc_runtime,
        shell_backend,
        python_backend,
        tool_dispatcher,
        local_workspace_discovery,
    } = config;

    let has_external_ptc = ptc_runtime.is_some()
        || tool_dispatcher
            .as_ref()
            .is_some_and(|dispatcher| dispatcher.handles("RunCode"));
    crate::config::validate_runtime_config_with_options(&config, has_external_ptc)?;
    let custom_tools = custom_tools.into_snapshot();
    crate::runtime::config::validate_surface(&config, read_only_fs.is_some(), &custom_tools)?;

    let cancel = CancellationToken::new();
    let event_dispatcher = event_sink.map(EventDispatcher::new);
    let event_display = Arc::new(EventDisplay::new(event_dispatcher));
    let display: Arc<dyn crate::ui::Display> = event_display.clone();
    let interrupt = InterruptSignal::new();

    if restart.is_some() && !matches!(session, SessionPolicy::Resume(_)) {
        bail!("restart requires Resume")
    }
    let (home, environment_home, session_layout, sid, session_ref, session_alias, resolved_paths) =
        if matches!(session, SessionPolicy::Ephemeral) {
            let ephemeral =
                crate::runtime::ephemeral::ManagedTempDir::new("mink-ephemeral-session")?;
            let ephemeral_home = ephemeral.path().to_path_buf();
            rollback.ephemeral_dir = Some(ephemeral);
            let env_home = (!home.as_os_str().is_empty()).then_some(home);
            let sid = paths::chrono_session_id();
            let resolved = paths::paths_for_layout(
                &ephemeral_home,
                &cwd,
                &sid,
                paths::SessionLayout::Isolated,
            );
            (
                ephemeral_home,
                env_home,
                paths::SessionLayout::Isolated,
                sid.clone(),
                sid,
                None,
                resolved,
            )
        } else {
            let (sid, session_ref, session_alias, resolved_paths) =
                resolve_session(&home, &cwd, session, session_layout).await?;
            (
                home,
                None,
                session_layout,
                sid,
                session_ref,
                session_alias,
                resolved_paths,
            )
        };
    let dir = &resolved_paths.session_dir;
    let dir_existed = dir.try_exists()?;
    let initializing =
        !dir_existed && session_layout != paths::SessionLayout::Isolated && restart.is_none();
    if initializing {
        // Reserve the final name exclusively. A racing creator must never mark
        // an existing (possibly damaged) session as safe to skip.
        crate::session::metadata::reserve_session_directory(dir)?;
        rollback.unpublished_dir = Some(dir.clone());
    }
    let lease = match restart {
        Some(token) => token.claim(&sid, &resolved_paths.session_dir)?,
        None => Arc::new(crate::session::lease::SessionLease::acquire_directory(
            &resolved_paths.session_dir,
        )?),
    };
    if resolved_paths.metadata.try_exists()? {
        crate::session::format::require_current(dir)?;
    }
    let saved = crate::session::metadata::read_metadata(&resolved_paths.metadata)
        .await?
        .and_then(|m| m.provider_selection);
    if let Some(selection) = &saved {
        if selection.version != 1 {
            bail!("unsupported provider selection version")
        }
        if selection.revision == 0 || mink_config::ProviderId::new(&selection.provider).is_err() {
            bail!("invalid session.json provider selection")
        }
        if !config.explicit_provider
            && config.provider_name.as_deref() != Some(selection.provider.as_str())
        {
            bail!("saved provider unavailable or selection changed, explicitly select a provider")
        }
    }
    if dir_existed
        && !resolved_paths.metadata.exists()
        && (session_layout != paths::SessionLayout::Isolated
            || crate::session::metadata::session_dir_has_data(&resolved_paths.session_dir).await?)
    {
        bail!(
            "session metadata missing for existing session {}",
            resolved_paths.metadata.display()
        );
    }
    config.session_id = sid.clone();

    let api_url_str = api_url(&config);
    let llm_backend =
        llm_backend.unwrap_or_else(|| Arc::new(OpenAiCompatibleBackend::from_config(&config)));
    let resource_session_id = resource_session_id.unwrap_or_else(|| sid.clone());
    let session_event_sinks = Arc::new(crate::tools::rim_hooks::SessionEventSinkRegistry::new(
        session_event_sinks,
    ));
    let tool_hooks = Arc::new(crate::tools::rim_hooks::ToolHookRegistry::new(
        tool_execution_gates,
        tool_output_filters,
        model_request_hooks,
    ));
    let built = build_agent_context(AgentContextBuild {
        role_override: None,
        session_lease: Some(lease.clone()),
        config: config.clone(),
        home: home.clone(),
        environment_home,
        cwd: cwd.clone(),
        session_id: sid.clone(),
        scope_path: Arc::from("primary"),
        session_layout,
        resolved_paths: Some(resolved_paths),
        api_url: api_url_str.clone(),
        display: display.clone(),
        session_event_sinks,
        sub_stream_tx,
        cancel: cancel.clone(),
        interrupt: interrupt.clone(),
        is_sub_agent: false,
        sub_agent_depth: 0,
        root_session_id: None,
        usage_journal: None,
        read_only_fs,
        resource_session_id,
        resource_handlers,
        skill_providers,
        runtime_skills,
        skill_discovery_policy,
        llm_backend,
        resource_router: None,
        capability_snapshot: None,
        custom_tools,
        turn_policies,
        checkpoint_providers,
        prefix_source,
        ptc_runtime,
        shell_backend,
        python_backend,
        tool_dispatcher,
        local_workspace_discovery,
        billing_turn_id_override: None,
        default_tool_mask: None,
        default_effect_journal: None,
        default_tool_observer: None,
        tool_hooks,
        fork_excluded_entries,
        lifecycle,
        budget_check: None,
    })
    .await?;
    rollback.writes = Some(built.ctx.stores.writes.clone());
    rollback.event_log = built.ctx.io.event_log_writer.clone();
    let ctx = built.ctx;
    let spaths = built.paths;
    let new_session = built.is_new;

    if !post_init_hooks.is_empty() {
        let system_prompt = ctx.build_system_prompt()?;
        let tools_json = ctx.tools.tool_surface.schemas();
        let workflows = crate::prompt::workflows::PromptWorkflowResolver::builtin()
            .resolve(&ctx.tools.tool_capabilities)?;
        let workflow_ids: Vec<String> = workflows
            .ordered()
            .iter()
            .map(|spec| spec.id.to_string())
            .collect();
        let workflow_fingerprint = workflows.fingerprint().to_string();
        let dependency_fingerprint = ctx.tools.capability_snapshot.dependency_fingerprint.clone();
        let tool_surface_fingerprint = ctx.tools.tool_surface.fingerprint().to_string();
        let tool_capabilities_fingerprint = ctx.tools.tool_capabilities.fingerprint().to_string();
        let log_ctx = ctx.clone();
        let log_event = |value: serde_json::Value| -> anyhow::Result<()> {
            log_ctx.log_raw_event(value);
            Ok(())
        };
        let view = crate::runtime::PostInitContext {
            paths: &spaths,
            cwd: &cwd,
            system_prompt: &system_prompt,
            tools: &tools_json,
            capabilities: &ctx.tools.capability_snapshot,
            workflow_ids: &workflow_ids,
            workflow_fingerprint: &workflow_fingerprint,
            tool_surface_fingerprint: &tool_surface_fingerprint,
            tool_capabilities_fingerprint: &tool_capabilities_fingerprint,
            dependency_fingerprint: &dependency_fingerprint,
            log_event: &log_event,
        };
        for hook in &post_init_hooks {
            hook.run(&view)?;
        }
        ctx.flush_event_log().await?;
    }

    if saved
        .as_ref()
        .is_some_and(|s| ctx.config.provider_name.as_deref() != Some(&s.provider))
    {
        ctx.warn(super::RuntimeWarningCode::ProviderChanged);
    }
    ctx.stores.compaction.validate_startup().await?;

    crate::session::metadata::ensure_owned_metadata(
        &spaths,
        &cwd,
        SessionSeed {
            alias: session_alias,
            title: first_prompt
                .as_deref()
                .and_then(crate::session::metadata::title_from_prompt),
            first_prompt,
            ..Default::default()
        },
        lease.clone(),
    )
    .await?;

    if initializing {
        std::fs::remove_file(
            spaths
                .session_dir
                .join(crate::session::metadata::INITIALIZING),
        )?;
        rollback.unpublished_dir = None;
    }
    let commit_display = event_display.clone();
    ctx.stores
        .store
        .observe_commits(Arc::new(move |conversation_seq, mut message| {
            crate::llm::deepseek_web::remove_replay_fields(&mut message);
            commit_display.emit(crate::runtime::AgentEventKind::ConversationCommitted {
                conversation_seq,
                message,
            });
        }))
        .await?;
    if new_session {
        ctx.log_event(crate::events::EventLog::SessionStart {
            session_id: sid.clone(),
        });
    }
    if let Err(error) = ctx.flush_event_log().await {
        ctx.io
            .display
            .render_error(&format!("Event log flush failed: {error}"));
    }

    let (orchestrator, cmd_tx) = new_orchestrator(ctx.clone());
    let orch_display = display.clone();
    let orch_handle = tokio::spawn(async move {
        let result = orchestrator.run().await;
        if let Err(e) = &result {
            orch_display.render_error(&format!("Orchestrator: {e}"));
        }
        result
    });

    let session_info = SessionInfo::new(sid, session_ref, new_session, home, cwd, &spaths);
    let external_control = Arc::new(crate::runtime::internal_turn::ExternalControlState::new());
    let handle = crate::runtime::AgentRuntimeHandle {
        input_inbox: ctx.stores.input_inbox.clone(),
        ctx: ctx.clone(),
        external_control,
        cmd_tx,
        session: session_info,
        event_display: event_display.clone(),
        turn_gate: crate::runtime::handle::new_turn_gate(ctx.interrupt.clone()),
        turn_counter: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    Ok(AgentRuntime {
        _lease: Some(lease),
        ctx,
        orch_handle: Some(orch_handle),
        event_display,
        handle,
        shutdown_called: false,
        ephemeral_dir: rollback.ephemeral_dir.take(),
    })
}

pub(super) async fn resolve_session(
    home: &std::path::Path,
    cwd: &std::path::Path,
    policy: SessionPolicy,
    layout: paths::SessionLayout,
) -> Result<(String, String, Option<String>, paths::Paths)> {
    match policy {
        SessionPolicy::New => {
            let sid = paths::chrono_session_id();
            let resolved = paths::paths_for_layout(home, cwd, &sid, layout);
            Ok((sid.clone(), sid, None, resolved))
        }
        SessionPolicy::ContinueLatest => {
            let records =
                crate::session::metadata::list_sessions_with_layout(home, cwd, layout).await?;
            if let Some(record) = records.into_iter().max_by_key(|record| record.modified) {
                let sid = record.id;
                let resolved = paths::Paths::from_session_dir(&sid, record.path);
                Ok((sid.clone(), sid, None, resolved))
            } else {
                let sid = paths::chrono_session_id();
                let resolved = paths::paths_for_layout(home, cwd, &sid, layout);
                Ok((sid.clone(), sid, None, resolved))
            }
        }
        SessionPolicy::Resume(reference) => {
            let trimmed = reference.trim();
            if trimmed.is_empty() {
                bail!("invalid empty session reference");
            }
            if let Some(record) = crate::session::metadata::resolve_session_record_with_layout(
                home, cwd, trimmed, layout,
            )
            .await?
            {
                let resolved = record.id;
                let selected = paths::Paths::from_session_dir(&resolved, record.path);
                Ok((resolved, trimmed.to_string(), None, selected))
            } else {
                bail!("session not found: {trimmed}");
            }
        }
        SessionPolicy::UseOrCreate(reference) => {
            let trimmed = reference.trim();
            if trimmed.is_empty() {
                let sid = paths::chrono_session_id();
                let resolved = paths::paths_for_layout(home, cwd, &sid, layout);
                return Ok((sid.clone(), sid, None, resolved));
            }
            if let Some(record) = crate::session::metadata::resolve_session_record_with_layout(
                home, cwd, trimmed, layout,
            )
            .await?
            {
                let resolved = record.id;
                let selected = paths::Paths::from_session_dir(&resolved, record.path);
                Ok((resolved, trimmed.to_string(), None, selected))
            } else {
                let alias = sanitize_alias(trimmed);
                let Some(alias) = alias else {
                    bail!("invalid session name: {trimmed}");
                };
                let sid = if layout == paths::SessionLayout::ProjectScoped {
                    paths::chrono_session_id()
                } else {
                    alias.clone()
                };
                let resolved = paths::paths_for_layout(home, cwd, &sid, layout);
                Ok((sid, trimmed.to_string(), Some(alias), resolved))
            }
        }
        SessionPolicy::Ephemeral => {
            let sid = paths::chrono_session_id();
            let resolved = paths::paths_for_layout(home, cwd, &sid, paths::SessionLayout::Isolated);
            Ok((sid.clone(), sid, None, resolved))
        }
    }
}

#[cfg(test)]
#[path = "builder_tests/mod.rs"]
mod tests;
