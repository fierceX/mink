use super::*;
use crate::session::runtime::Binding;
use mink_config::{ConfigDocument, ProviderCatalog};

impl Registry {
    pub fn with_user_providers(mut self) -> Self {
        self.provider_file = crate::session::agent_config::user_config_path();
        self
    }
    pub fn with_provider_document(mut self, doc: ConfigDocument) -> Self {
        self.provider_doc = Some(doc);
        self
    }
    /// The factory only constructs clients. It must not send a model request.
    pub fn with_provider_factory(
        mut self,
        factory: impl Fn(
            &mink_config::ResolvedProvider,
        ) -> Result<Arc<dyn mink::runtime::llm::LlmBackend>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.provider_factory = Some(Arc::new(factory));
        self
    }
    pub fn providers(&self) -> Result<ProviderCatalog> {
        if self.llm_backend.is_some() && self.provider_factory.is_none() {
            return Ok(ProviderCatalog::default());
        }
        let user = self
            .provider_file
            .as_deref()
            .map(mink_config::read_config)
            .transpose()?
            .flatten();
        let catalog =
            ProviderCatalog::from_layers(user.as_ref(), None, self.provider_doc.as_ref(), |key| {
                std::env::var(key).ok()
            })?;
        if self.llm_backend.is_some() && !catalog.is_named() {
            return Ok(ProviderCatalog::default());
        }
        Ok(catalog)
    }

    fn bind_backend(
        &self,
        options: AgentOptions,
        profile: &mink_config::ResolvedProvider,
        explicit: bool,
    ) -> Result<AgentOptions> {
        let mut options = options.with_provider_profile(profile, explicit)?;
        if profile.named
            && let Some(factory) = &self.provider_factory
        {
            // Host diagnostics can contain private credentials.
            let backend = factory(profile).map_err(|_| anyhow!("provider factory failed"))?;
            options = options.with_llm_backend(backend);
        }
        if let Some(image) = self.image_input.clone() {
            options = options.with_image_input(image);
        }
        Ok(options)
    }

    pub(super) async fn open_provider(&self, id: &str, cwd: &Path) -> Result<SessionRuntime> {
        let execution_target = self.load_execution_target_for(id, cwd)?;
        let common = self.common_layer_for(cwd, execution_target.is_some())?;
        let mut options = {
            let paths = runtime_session::paths_for(&self.home, cwd, id);
            let mount_lock = self.mount_lock(&locator_from_dir(&paths.session_dir, id));
            let _mount_guard = mount_lock.lock().await;
            self.build_from_layer_for(id, cwd, common.clone(), execution_target.as_ref())?
                .with_session(SessionPolicy::Resume(id.into()))
        };
        let mut binding = None;
        let catalog = self.providers()?;
        if self.llm_backend.is_none() || catalog.is_named() {
            let saved = options.saved_provider().await?;
            let selected = catalog.select(None, saved.as_deref())?;
            options = self.bind_backend(options, &selected, false)?;
            binding = Some((common, selected));
        }
        SessionRuntime::open_bound(options, self.build_goal_plugin(), binding, None).await
    }

    fn reassemble(
        &self,
        id: &str,
        cwd: &Path,
        binding: &Binding,
        execution_target: Option<&crate::session::execution_target::ExecutionTarget>,
    ) -> Result<(AgentOptions, mink_goal::GoalPlugin)> {
        let options = self
            .build_from_layer_for(id, cwd, binding.0.clone(), execution_target)?
            .with_session(SessionPolicy::Resume(id.into()));
        let mut options = self.bind_backend(options, &binding.1, true)?;
        let plugin = self.build_goal_plugin();
        plugin.install_into(&mut options);
        options.validate_runtime_config()?;
        Ok((options, plugin))
    }

    /// Detach work from the caller's future. HTTP cancellation must not
    /// abandon a generation after admission has been closed.
    pub async fn switch_provider(
        self: &Arc<Self>,
        id: &str,
        project: Option<&str>,
        name: &str,
        model: Option<&str>,
        expected: &str,
    ) -> Result<Arc<SessionRuntime>, (u16, String)> {
        let registry = self.clone();
        let (id, project, name, model, expected) = (
            id.to_owned(),
            project.map(str::to_owned),
            name.to_owned(),
            model.map(str::to_owned),
            expected.to_owned(),
        );
        tokio::spawn(async move {
            registry
                .switch_inner(&id, project.as_deref(), &name, model.as_deref(), &expected)
                .await
        })
        .await
        .map_err(|_| (503, "provider task unavailable".to_string()))?
    }
    async fn switch_inner(
        &self,
        id: &str,
        project: Option<&str>,
        name: &str,
        model: Option<&str>,
        expected: &str,
    ) -> Result<Arc<SessionRuntime>, (u16, String)> {
        let unavailable = |_: anyhow::Error| (503, "provider runtime unavailable".into());
        let invalid = |e: anyhow::Error| (422, e.to_string());
        let conflict = || (409, "session is busy or generation changed".to_owned());
        let catalog = self.providers().map_err(invalid)?;
        if !catalog.contains(name) {
            return Err((404, "provider not registered".into()));
        }
        let mut target = catalog.resolve(name).map_err(invalid)?;
        if !target.named {
            return Err((422, "no named providers configured".into()));
        }
        if let Some(m) = model {
            if m.trim().is_empty() {
                return Err((422, "model must not be empty".into()));
            }
            target.config.model = Some(m.trim().into());
        }
        let dir = self
            .session_dir(id, project)
            .await
            .map_err(|_| (404, "session not found".into()))?;
        let locator = locator_from_dir(&dir, id);
        let lock = self.operation_lock(&locator);
        let _switch = lock.try_lock().map_err(|_| conflict())?;
        let old = self
            .lock_active_state()
            .map_err(|_| conflict())?
            .get(&locator)
            .map(|a| a.runtime.clone());
        if old
            .as_ref()
            .map(|s| s.generation())
            .as_deref()
            .unwrap_or("offline")
            != expected
        {
            return Err(conflict());
        }
        let cwd = session_cwd_from_dir(&self.home, id, &dir).map_err(unavailable)?;
        let execution_target =
            crate::session::execution_target::read_execution_target(&dir).map_err(invalid)?;
        let mut previous = old.as_ref().and_then(|r| r.binding.clone());
        let common = match &previous {
            Some(b) => b.0.clone(),
            None => self
                .common_layer_for(&cwd, execution_target.is_some())
                .map_err(invalid)?,
        };
        if let Some((_, profile)) = &previous {
            target.limits = profile.limits.clone();
        }
        let candidate = (common, target);
        let (options, plugin) = {
            let mount_lock = self.mount_lock(&locator);
            let _mount_guard = mount_lock.lock().await;
            self.reassemble(id, &cwd, &candidate, execution_target.as_ref())
                .map_err(invalid)?
        };
        let mut restart = if let Some(old) = &old {
            if let Some((_, profile)) = &mut previous
                && let Some(h) = old.handle()
            {
                profile.config.model = Some(h.current_model());
            }
            let runtime = old.take_idle().map_err(|_| conflict())?;
            #[cfg(test)]
            crash_at("admission");
            match runtime.shutdown_for_restart().await {
                Ok(t) => {
                    #[cfg(test)]
                    crash_at("shutdown");
                    Some(t)
                }
                Err(e) => {
                    self.lock_active_state()
                        .map_err(|_| conflict())?
                        .remove(&locator);
                    old.replaced();
                    return Err((503, e.to_string()));
                }
            }
        } else {
            None
        };
        #[cfg(test)]
        crash_at("handoff");
        let attempt =
            SessionRuntime::open_prepared(options, plugin, Some(candidate), restart.as_mut()).await;
        let failed = attempt.is_err();
        let result = match (attempt, previous) {
            (Err(_), Some(binding)) => {
                match self.reassemble(id, &cwd, &binding, execution_target.as_ref()) {
                    Ok((options, plugin)) => {
                        #[cfg(test)]
                        crash_at("rollback");
                        SessionRuntime::open_prepared(
                            options,
                            plugin,
                            Some(binding),
                            restart.as_mut(),
                        )
                        .await
                    }
                    Err(e) => Err(e),
                }
            }
            (result, _) => result,
        };
        #[cfg(test)]
        crash_at("publish");
        let result = result.map(Arc::new);
        {
            let mut active = self.lock_active_state().map_err(|_| conflict())?;
            let mut generations = self.generations.lock().map_err(|_| conflict())?;
            let entry = generations.entry(locator.clone()).or_insert(1);
            *entry = entry.saturating_add(1);
            active.remove(&locator);
            if let Ok(rt) = &result {
                let watcher = self.spawn_notification_watcher(&locator, rt, dir);
                active.insert(
                    locator,
                    ActiveSession {
                        runtime: rt.clone(),
                        watcher,
                    },
                );
            }
        }
        if let Some(old) = old {
            old.replaced();
        }
        let current = result.map_err(unavailable)?;
        if failed {
            return Err((
                422,
                "provider startup failed, previous selection restored".into(),
            ));
        }
        Ok(current)
    }
}
