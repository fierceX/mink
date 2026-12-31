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

#[cfg(feature = "peer")]
pub(super) fn reconcile_mount_enabled_tools(names: &mut Vec<String>, mounts_available: bool) {
    fn is_mount_tool_token(name: &str) -> bool {
        name == "mount:*" || crate::peer::mount_tools::MOUNT_TOOL_NAMES.contains(&name)
    }

    let allow_all_mounts = names.iter().any(|name| name == "mount:*");
    if mounts_available && allow_all_mounts {
        names.retain(|name| !is_mount_tool_token(name));
        for &tool in crate::peer::mount_tools::MOUNT_TOOL_NAMES {
            if !names.iter().any(|existing| existing == tool) {
                names.push(tool.to_owned());
            }
        }
    } else if !mounts_available {
        names.retain(|name| !is_mount_tool_token(name));
    }
}

#[cfg(feature = "peer")]
struct RemotePolicyGate {
    read_only: bool,
    allow_shell: bool,
}

#[cfg(feature = "peer")]
#[async_trait::async_trait]
impl mink::runtime::tools::ToolExecutionGate for RemotePolicyGate {
    fn id(&self) -> &str {
        "remote-execution-policy"
    }

    async fn check(
        &self,
        req: &mink::runtime::tools::ToolGateRequest<'_>,
        _cancel: &mink::runtime::CancellationToken,
    ) -> anyhow::Result<mink::runtime::tools::ToolGateDecision> {
        let name = req.tool_name;
        let is_exec_tool = matches!(
            name,
            "Read"
                | "Write"
                | "Edit"
                | "Glob"
                | "Grep"
                | "Bash"
                | "Python"
                | "PythonSandbox"
                | "RunCode"
        );
        if !is_exec_tool {
            return Ok(mink::runtime::tools::ToolGateDecision::Allow);
        }
        if crate::session::execution_target::is_remote_tool_permitted(
            name,
            self.read_only,
            self.allow_shell,
        ) {
            Ok(mink::runtime::tools::ToolGateDecision::Allow)
        } else if self.read_only {
            Ok(mink::runtime::tools::ToolGateDecision::Deny {
                code: "remote_read_only".to_owned(),
                reason: format!("远端共享目录为只读模式，禁止调用 {name}"),
            })
        } else {
            Ok(mink::runtime::tools::ToolGateDecision::Deny {
                code: "remote_shell_disabled".to_owned(),
                reason: format!("远端共享目录禁止执行 Shell/脚本工具 {name}"),
            })
        }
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
        self.build_from_layer_for(session_ref, cwd, self.common_layer(cwd)?, None)
    }

    pub(super) fn load_execution_target_for(
        &self,
        session_id: &str,
        cwd: &Path,
    ) -> anyhow::Result<Option<crate::session::execution_target::ExecutionTarget>> {
        let paths = runtime_session::paths_for(&self.home, cwd, session_id);
        crate::session::execution_target::read_execution_target(&paths.session_dir)
    }

    #[cfg(test)]
    pub(super) fn common_layer(
        &self,
        cwd: &Path,
    ) -> anyhow::Result<crate::session::agent_config::AgentConfig> {
        self.common_layer_for(cwd, false)
    }

    pub(super) fn common_layer_for(
        &self,
        cwd: &Path,
        is_remote: bool,
    ) -> anyhow::Result<crate::session::agent_config::AgentConfig> {
        use crate::session::agent_config;

        // Remote execution sessions never inspect Server A's local disk for `.minkrc`.
        let mut cfg = if is_remote {
            self.agent_layer.read().expect("agent layer").clone()
        } else {
            // Layered merge mirroring the CLI: project .minkrc overrides user
            // ~/.minkrc; server env vars override both (documented server
            // precedence: env > mink-server.toml > project .minkrc > user .minkrc).
            agent_config::merge(
                self.agent_layer.read().expect("agent layer").clone(),
                agent_config::load_project_layer(cwd)?,
            )
        };
        agent_config::apply_env_overrides(&mut cfg);
        Ok(cfg)
    }

    pub(super) fn build_from_layer_for(
        &self,
        session_ref: &str,
        cwd: &Path,
        #[allow(unused_mut)] mut cfg: crate::session::agent_config::AgentConfig,
        execution_target: Option<&crate::session::execution_target::ExecutionTarget>,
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
        #[cfg(feature = "peer")]
        let mounts_available = execution_target.is_none() && self.peer_hub().is_some();
        #[cfg(feature = "peer")]
        {
            if let Some(names) = cfg.enabled_tools.as_mut() {
                reconcile_mount_enabled_tools(names, mounts_available);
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
        options = options.with_fork_excluded_entry(crate::session::mounts::MOUNTS_FILE);
        #[cfg(feature = "peer")]
        if mounts_available && let Some(hub) = self.peer_hub() {
            let session_dir = runtime_session::paths_for(&self.home, cwd, session_ref).session_dir;
            let locator = locator_from_dir(&session_dir, session_ref);
            let mount_table = self.bind_mount_table(&locator, &session_dir)?;
            options = crate::peer::mount_tools::install_mount_extensions(
                options,
                hub.clone(),
                session_ref.to_owned(),
                mount_table,
            );
        }
        if let Some(target) = execution_target {
            #[cfg(not(feature = "peer"))]
            {
                let _ = target;
                anyhow::bail!(
                    "remote execution requires mink-server compiled with the 'peer' feature"
                );
            }
            #[cfg(feature = "peer")]
            {
                options = options
                    .with_local_workspace_discovery(false)
                    .with_fork_excluded_entry(
                        crate::session::execution_target::EXECUTION_TARGET_FILE,
                    );
                if target.read_only || !target.effective_allow_shell() {
                    options =
                        options.with_tool_execution_gate(std::sync::Arc::new(RemotePolicyGate {
                            read_only: target.read_only,
                            allow_shell: target.effective_allow_shell(),
                        }));
                }
                let Some(hub) = self.peer_hub() else {
                    anyhow::bail!("peer hub is not initialized for remote execution session");
                };
                let session_dir =
                    runtime_session::paths_for(&self.home, cwd, session_ref).session_dir;
                let dispatcher = crate::peer::exec_dispatcher::PeerToolDispatcher::new(
                    hub.clone(),
                    target,
                    session_ref,
                    session_dir,
                );
                options = options.with_tool_dispatcher(std::sync::Arc::new(dispatcher));
            }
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

    /// Builds headless `LocalToolExecutorOptions` for remote execution against a
    /// shared workspace, inheriting host-level execution config and platform
    /// backends (`shell_backend`, `python_backend`, `ptc_runtime`, `image_input`)
    /// without ever reading project `.minkrc` inside `ws.path`.
    #[cfg(feature = "peer")]
    pub(crate) fn build_local_executor_options(
        &self,
        ws: &mink_peer::SharedWorkspace,
    ) -> mink::runtime::tools::LocalToolExecutorOptions {
        use crate::session::agent_config;
        use mink::runtime::ptc::{PtcBackendKind, PtcMode};

        let mut cfg = self.agent_layer.read().expect("agent layer").clone();
        agent_config::apply_env_overrides(&mut cfg);

        let allow_shell = ws.effective_allow_shell();
        let mut opts = mink::runtime::tools::LocalToolExecutorOptions::new(&ws.path)
            .with_strict_cwd_boundary(true);
        opts = agent_config::apply_host_execution_config(opts, &cfg);
        opts.tool_options.enabled_tools =
            crate::session::execution_target::allowed_remote_tools_override(
                ws.read_only,
                allow_shell,
            );

        if let Some(backend) = &self.shell_backend {
            opts = opts.with_shell_backend(backend.clone());
        }
        if let Some(backend) = &self.python_backend {
            opts = opts.with_python_backend(backend.clone());
        }
        if let Some(runtime) = &self.ptc_runtime {
            opts = opts.with_ptc_runtime(runtime.clone());
        }
        if let Some(capability) = self.image_input.clone() {
            opts = opts.with_image_input(capability);
        }

        // Guard against `LocalToolExecutor::new` PTC validation failures:
        // 1. Read-only / no-shell shares never allow `RunCode`, so skip
        //    subprocess `python3` probing altogether.
        // 2. `LocalToolExecutorOptions` does not carry `sandbox_python.wasm_path`,
        //    so without a custom `ptc_runtime`, `wasi_python` would fail startup
        //    even for ordinary `Read`/`Bash` calls.
        if !allow_shell
            || (opts.ptc_runtime.is_none() && opts.ptc.backend == PtcBackendKind::WasiPython)
        {
            opts.ptc.mode = PtcMode::Off;
        }

        opts
    }
}
