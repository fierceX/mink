use super::*;

impl Registry {
    pub fn verifier_configured(&self) -> bool {
        std::env::var("MINK_GOAL_CHECK")
            .ok()
            .filter(|c| !c.trim().is_empty())
            .is_some_and(|command| mink_goal::CommandGoalVerifier::new(command, 60).is_ok())
    }

    pub(super) fn build_goal_plugin(&self) -> mink_goal::GoalPlugin {
        let mut plugin = mink_goal::GoalPlugin::new();
        // Checker acceptance needs a verifier. The terminal reads MINK_GOAL_CHECK;
        // without the same wiring the workbench would offer an acceptance mode
        // the server cannot honour.
        if let Ok(command) = std::env::var("MINK_GOAL_CHECK")
            && !command.trim().is_empty()
        {
            match mink_goal::CommandGoalVerifier::new(command, 60) {
                Ok(verifier) => {
                    plugin = plugin.with_verifier(std::sync::Arc::new(verifier));
                }
                // A bad command disables checker acceptance rather than failing
                // session startup; the capability is reported as unavailable.
                Err(error) => {
                    eprintln!("MINK_GOAL_CHECK ignored: {error:#}");
                }
            }
        }
        plugin
    }

    pub(super) fn build_options(
        &self,
        session_ref: &str,
        cwd: &Path,
    ) -> anyhow::Result<AgentOptions> {
        use crate::session::agent_config;

        // Layered merge mirroring the CLI: project .minkrc overrides user
        // ~/.minkrc; server env vars override both (documented server
        // precedence: env > mink-server.toml > project .minkrc > user .minkrc).
        let mut cfg = agent_config::merge(
            self.agent_layer.read().expect("agent layer").clone(),
            agent_config::load_project_layer(cwd)?,
        );
        agent_config::apply_env_overrides(&mut cfg);
        // MCP 元工具能不能出现在白名单里，取决于插件是否真的挂上：hub 还没建
        // （后台连接受慢，或 mcp.json 存在但没有任何可用 server）时，名字进了
        // `enabled_tools` 而工具不存在，会话创建会直接 `unknown tool` 失败。
        // 所以这里按 hub 的就绪状态动态增删，宿主启动时不必静态猜测。
        #[cfg(feature = "mcp-http")]
        {
            let hub_ready = self
                .mcp_hub
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .is_some();
            if let Some(names) = cfg.enabled_tools.as_mut() {
                names.retain(|name| !mink_mcp::META_TOOL_NAMES.contains(&name.as_str()));
                if hub_ready {
                    names.extend(
                        mink_mcp::META_TOOL_NAMES
                            .iter()
                            .map(|name| (*name).to_string()),
                    );
                }
            }
        }
        let model = cfg.model.clone().unwrap_or_else(|| self.model.clone());

        let mut options = AgentOptions::new(&self.home, cwd)
            .with_session(SessionPolicy::UseOrCreate(session_ref.to_string()));
        options = agent_config::apply_to(options, &cfg);
        // Re-apply identity fields after `with_provider_options` replaced them
        // with defaults.
        options = options.with_model(&model);
        if let Some(key) = &cfg.api_key {
            options = options.with_api_key(key);
        }
        if let Some(url) = &cfg.base_url {
            options = options.with_base_url(url);
        }
        options = options
            .with_project_scoped_sessions()
            .with_log_events(cfg.log_events.unwrap_or(true));
        if let Some(backend) = &self.llm_backend {
            options = options.with_llm_backend(backend.clone());
        }
        if let Some(backend) = &self.shell_backend {
            options = options.with_shell_backend(backend.clone());
        }
        if let Some(backend) = &self.python_backend {
            options = options.with_python_backend(backend.clone());
        }
        if let Some(runtime) = &self.ptc_runtime {
            options = options.with_ptc_runtime(runtime.clone());
        }
        // 最后应用：胜过 `.minkrc` 与环境变量的解析结果。
        if let Some(capability) = self.image_input.clone() {
            options = options.with_image_input(capability);
        }
        #[cfg(feature = "mcp-http")]
        {
            let mcp_hub = self
                .mcp_hub
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(hub) = mcp_hub {
                let plugin = mink_mcp::McpPlugin::from_hub(hub)
                    .with_enabled_tools_hint(cfg.enabled_tools.clone())
                    .with_ptc_exclusive_hint(
                        options.ptc().mode == mink::runtime::PtcMode::Exclusive,
                    );
                options.apply_plugin(&plugin)?;
            }
        }
        Ok(options)
    }
}
