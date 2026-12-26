use super::*;
use mink_config::{ProviderCatalog, ResolvedProvider};

pub(super) fn list(catalog: &ProviderCatalog, current: Option<&str>) -> String {
    catalog
        .diagnostics()
        .into_iter()
        .map(|item| {
            format!(
                "{} {}  {}  {}  {}   web(client={}, search={}, read={}) excluded={:?}",
                if current == Some(&item.provider) {
                    "*"
                } else {
                    " "
                },
                item.provider,
                item.model.as_deref().unwrap_or("flash"),
                item.origin.as_deref().unwrap_or("-"),
                item.error.as_deref().unwrap_or("available"),
                item.web.client,
                item.web.native_search,
                item.web.native_read_url,
                item.excluded_tools
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}
#[cfg(feature = "tui")]
pub(super) fn label(handle: &AgentRuntimeHandle, model: &str) -> String {
    handle
        .provider_name()
        .map_or_else(|| model.into(), |id| format!("{id} / {model}"))
}

#[cfg(feature = "tui")]
#[derive(Clone)]
pub struct RuntimeUpdate {
    pub handle: AgentRuntimeHandle,
    pub goals: Option<Arc<mink_goal::GoalEngine>>,
}
#[cfg(feature = "tui")]
impl std::fmt::Debug for RuntimeUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RuntimeUpdate")
    }
}

pub(super) struct RuntimeSession {
    pub cfg: crate::config::CliConfig,
    pub selected: ResolvedProvider,
    pub runtime: Option<AgentRuntime>,
    pub goals: Option<Arc<mink_goal::GoalEngine>>,
    pub home: PathBuf,
    pub cwd: PathBuf,
    pub display: Arc<dyn Display>,
    pub sub_stream_tx: Option<Arc<dyn SubAgentStreamSink>>,
    pub id: String,
    #[cfg(feature = "mcp")]
    pub mcp: Option<Arc<mink_mcp::McpPlugin>>,
    #[cfg(feature = "tui")]
    pub signals: Option<mpsc::UnboundedSender<crate::tui::TuiSignal>>,
    #[cfg(feature = "tui")]
    pub tui_session_id: Arc<std::sync::OnceLock<String>>,
}
impl RuntimeSession {
    fn assemble(
        &self,
        profile: &ResolvedProvider,
    ) -> Result<(AgentOptions, mink_goal::GoalPlugin)> {
        let mut options = crate::config::to_resolved(&self.cfg)
            .into_agent_options(
                self.home.clone(),
                self.cwd.clone(),
                crate::runtime::SessionPolicy::Resume(self.id.clone()),
                true,
                None,
            )
            .with_project_scoped_sessions()
            .with_provider_profile(profile, true)?;
        if let Some(tx) = self.sub_stream_tx.clone() {
            options = options.with_sub_stream_tx(tx);
        }
        #[cfg(feature = "mcp")]
        if let Some(plugin) = &self.mcp {
            let registration = mink_mcp::McpPlugin::from_hub(plugin.hub().clone())
                .with_enabled_tools_hint(self.cfg.tools.enabled_tools.clone())
                .with_ptc_exclusive_hint(
                    options.ptc().mode == crate::runtime::ptc::PtcMode::Exclusive,
                );
            options.apply_plugin(&registration)?;
        }
        let mut plugin = mink_goal::GoalPlugin::new();
        if let Ok(command) = std::env::var("MINK_GOAL_CHECK") {
            plugin =
                plugin.with_verifier(Arc::new(mink_goal::CommandGoalVerifier::new(command, 60)?));
        }
        let sink = |turns| {
            Arc::new(GoalTerminalSink {
                turns,
                display: self.display.clone(),
                #[cfg(feature = "tui")]
                signals: self.signals.clone(),
            })
        };
        plugin = plugin.with_event_sink(sink(true));
        plugin.install_into(&mut options);
        options = options.with_event_sink(sink(false));
        #[cfg(feature = "tui")]
        if let Some(tx) = &self.signals {
            options = options.with_session_event_sink(Arc::new(
                crate::tui::TuiSessionEventSink::new(self.tui_session_id.clone(), tx.clone()),
            ));
        }
        options.validate_runtime_config()?;
        Ok((options, plugin))
    }

    async fn install(
        &mut self,
        mut token: Option<&mut mink::runtime::SessionRestart>,
        (options, plugin): (AgentOptions, mink_goal::GoalPlugin),
    ) -> Result<()> {
        let rt = match token.as_deref_mut() {
            Some(token) => token.start(options).await?,
            None => AgentRuntime::start(options).await?,
        };
        let h = rt.handle();
        let goals = match mink_goal::GoalEngine::attach(h.clone(), plugin) {
            Ok(g) => g,
            Err(e) => {
                rt.discard_candidate(token).await?;
                return Err(e.into());
            }
        };
        if let Err(e) = goals.start_driver() {
            rt.discard_candidate(token).await?;
            return Err(e.into());
        }
        if let Err(e) = h.commit_provider_selection().await {
            rt.discard_candidate(token).await?;
            return Err(e);
        }
        for code in h.warnings() {
            self.display.render_info(&format!("Warning: {code:?}"));
        }
        #[cfg(feature = "tui")]
        if self.signals.is_some() {
            let (model, stats) = rt.presentation_snapshot().await;
            self.display.render_title_update(&model, &stats);
        }
        self.runtime = Some(rt);
        self.goals = Some(goals.clone());
        #[cfg(feature = "tui")]
        if let Some(tx) = &self.signals {
            let _ = tx.send(crate::tui::TuiSignal::RuntimeChanged(Box::new(
                RuntimeUpdate {
                    handle: h,
                    goals: Some(goals),
                },
            )));
        }
        Ok(())
    }

    pub async fn command(&mut self, args: &str) -> Result<()> {
        let user = mink_config::read_config(&self.home.join(".minkrc"))?;
        let catalog = ProviderCatalog::from_layers(
            user.as_ref(),
            None,
            self.cfg.cli_config.as_ref(),
            crate::sandbox::env_var_with_bridge,
        )?;
        let current = self.selected.id.as_str();
        #[cfg(feature = "tui")]
        if args.is_empty()
            && let Some(tx) = &self.signals
            && catalog.is_named()
        {
            let names = catalog
                .diagnostics()
                .into_iter()
                .filter(|d| d.available)
                .map(|d| d.provider)
                .collect();
            let _ = tx.send(crate::tui::TuiSignal::ProviderChoices(names));
            return Ok(());
        }
        if matches!(args, "" | "list") {
            self.display.render_info(&list(&catalog, Some(current)));
            return Ok(());
        }
        let mut parts = args.split_whitespace();
        let id = match parts.next() {
            None | Some("reload") => current,
            Some(v) => v,
        };
        let mut profile = catalog.resolve(id)?;
        profile.limits = self.selected.limits.clone();
        anyhow::ensure!(
            profile.named || (args == "reload" && !self.selected.named),
            "no named providers configured"
        );
        if let Some(model) = parts.next() {
            profile.config.model = Some(model.into())
        }
        anyhow::ensure!(parts.next().is_none(), "usage: /provider NAME [MODEL]");
        let candidate = self.assemble(&profile)?;
        if self
            .goals
            .as_ref()
            .is_some_and(|g| g.is_running() || g.is_turn_active())
        {
            anyhow::bail!("a goal is active")
        }
        let mut old = self.selected.clone();
        if let Some(rt) = &self.runtime {
            rt.prepare_restart()?;
            old.config.model = Some(rt.handle().current_model());
        }
        self.goals = None;
        let mut token = match self.runtime.take() {
            Some(rt) => Some(rt.shutdown_for_restart().await?),
            None => None,
        };
        if let Err(error) = self.install(token.as_mut(), candidate).await {
            let rollback = self.assemble(&old)?;
            if let Err(restore) = self.install(token.as_mut(), rollback).await {
                anyhow::bail!("session offline: {error}; restore failed: {restore}")
            }
            anyhow::bail!("provider unchanged: {error}")
        }
        self.display.render_info(&format!(
            "Provider {} / {}",
            profile.id.as_str(),
            profile.config.model.as_deref().unwrap_or_default()
        ));
        self.selected = profile;
        Ok(())
    }
}
