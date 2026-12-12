use super::*;

#[cfg(feature = "mcp-http")]
pub(super) fn reconcile_mcp_enabled_tools(names: &mut Vec<String>, registered: &[String]) {
    fn is_mcp_tool_token(name: &str) -> bool {
        name == "mcp:*" || name.starts_with("mcp__") || mink_mcp::META_TOOL_NAMES.contains(&name)
    }

    let allow_all_mcp = names.iter().any(|name| name == "mcp:*");
    if allow_all_mcp {
        names.retain(|name| !is_mcp_tool_token(name));
        for tool in registered {
            if !names.iter().any(|existing| existing == tool) {
                names.push(tool.clone());
            }
        }
    } else {
        names.retain(|name| !is_mcp_tool_token(name) || registered.iter().any(|r| r == name));
    }
}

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

    #[cfg(test)]
    pub(super) fn build_options(
        &self,
        session_ref: &str,
        cwd: &Path,
    ) -> anyhow::Result<AgentOptions> {
        self.build_from_layer(session_ref, cwd, self.common_layer(cwd)?)
    }

    pub(super) fn common_layer(
        &self,
        cwd: &Path,
    ) -> anyhow::Result<crate::session::agent_config::AgentConfig> {
        use crate::session::agent_config;

        // Layered merge mirroring the CLI: project .minkrc overrides user
        // ~/.minkrc; server env vars override both (documented server
        // precedence: env > mink-server.toml > project .minkrc > user .minkrc).
        let mut cfg = agent_config::merge(
            self.agent_layer.read().expect("agent layer").clone(),
            agent_config::load_project_layer(cwd)?,
        );
        agent_config::apply_env_overrides(&mut cfg);
        Ok(cfg)
    }
    pub(super) fn build_from_layer(
        &self,
        session_ref: &str,
        cwd: &Path,
        #[allow(unused_mut)] mut cfg: crate::session::agent_config::AgentConfig,
    ) -> anyhow::Result<AgentOptions> {
        use crate::session::agent_config;
        // MCP 工具能不能出现在白名单里，取决于插件最终注册了什么：hub 还没建
        // （后台连接受慢，或 mcp.json 存在但没有任何可用 server）时，名字进了
        // `enabled_tools` 而工具不存在，会话创建会直接 `unknown tool` 失败；
        // 反过来，`McpPlugin` 是按 hub 能力条件注册元工具的（只提供 tools 的
        // server 不会注册 `McpGetPrompt` 之类），白名单不能写死一份。
        //
        // 这里只读一次锁并冻结一份 `McpPlugin` 快照：白名单过滤与 `apply_plugin`
        // 必须共用同一个静态快照，防止并发 refresh/reload 造成 `unknown tool`。
        #[cfg(feature = "mcp-http")]
        let mcp_plugin = self
            .mcp_hub
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .map(mink_mcp::McpPlugin::from_hub);
        #[cfg(feature = "mcp-http")]
        {
            if let Some(names) = cfg.enabled_tools.as_mut() {
                let registered = mcp_plugin
                    .as_ref()
                    .map(mink_mcp::McpPlugin::registered_tool_names)
                    .unwrap_or_default();
                reconcile_mcp_enabled_tools(names, &registered);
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
            if let Some(plugin) = mcp_plugin {
                let plugin = plugin
                    .with_enabled_tools_hint(cfg.enabled_tools.clone())
                    .with_ptc_exclusive_hint(
                        options.ptc().mode == mink::runtime::ptc::PtcMode::Exclusive,
                    );
                options.apply_plugin(&plugin)?;
            }
        }
        Ok(options)
    }
}
