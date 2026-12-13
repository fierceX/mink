//! Per-field file precedence. The exhaustive struct expressions force any
//! added field to declare whether it replaces, merges by key, or recurses.
use super::*;

fn keyed<T>(
    mut base: Option<BTreeMap<String, T>>,
    over: Option<BTreeMap<String, T>>,
) -> Option<BTreeMap<String, T>> {
    if let Some(values) = over {
        base.get_or_insert_default().extend(values);
    }
    base
}

macro_rules! section {
    ($ty:ident, [$($field:ident),*], [$($map:ident),*], [$($nested:ident),*]) => {
        impl $ty {
            /// A present list (including an empty list) replaces the previous list.
            pub fn overlay(self, over: Self) -> Self {
                Self {
                    $($field: over.$field.or(self.$field),)*
                    $($map: keyed(self.$map, over.$map),)*
                    $($nested: self.$nested.overlay(over.$nested),)*
                }
            }
        }
    };
}

section!(TuiConfigFile, [theme], [], []);
section!(
    ProviderConfigFile,
    [
        default,
        web,
        api_key,
        base_url,
        model,
        openai_reasoning_effort,
        openai_include_usage,
        openai_token_param,
        openai_tool_choice,
        http_timeout_secs,
        image_input,
        vision_models
    ],
    [model_aliases, openai_extra_body],
    [image]
);
section!(
    ImageConfigFile,
    [
        detail,
        max_images_per_request,
        max_image_bytes_per_request,
        max_image_bytes,
        max_dimension,
        max_pixels
    ],
    [],
    []
);
section!(
    GenerationConfigFile,
    [
        max_tokens,
        max_turns,
        llm_first_event_timeout,
        llm_idle_timeout,
        llm_wait_heartbeat,
        log_events,
        output_format
    ],
    [],
    []
);
section!(
    RecoveryConfigFile,
    [
        format_window_size,
        format_max_errors,
        request_max_retries,
        request_timeout_secs
    ],
    [],
    []
);
section!(
    ContextConfigFile,
    [
        max_context,
        context_compact_pct,
        context_reserve_tokens,
        context_compact_tail_tokens,
        context_compact_max_output_tokens,
        context_compact_input_reduction,
        strategy
    ],
    [],
    []
);
section!(
    EditConfigFile,
    [mode, fuzzy_match, fuzzy_threshold, enforce_seen_lines],
    [],
    []
);
section!(
    ToolsConfigFile,
    [
        approval_mode,
        enabled_tools,
        skills,
        tool_timeout,
        tool_timeout_max,
        sub_agent_timeout,
        sub_agent_max_depth,
        max_search_files,
        max_search_results
    ],
    [approval],
    [edit]
);
section!(SignalPolicyFile, [policy], [], []);
section!(
    SandboxConfigFile,
    [
        enabled,
        backend,
        read_dirs,
        write_dirs,
        allow_network,
        max_memory_mb,
        max_pids,
        timeout_secs
    ],
    [],
    []
);
section!(
    SandboxPythonConfigFile,
    [
        wasm_path,
        stdlib_dir,
        timeout,
        max_memory_mb,
        read_dirs,
        write_dirs,
        package_dirs
    ],
    [],
    []
);
section!(
    PtcConfigFile,
    [
        mode,
        backend,
        python_executable,
        timeout_secs,
        max_timeout_secs,
        max_parallel_sub_calls,
        max_sub_calls_per_minute,
        max_output_bytes,
        max_message_bytes,
        max_pending_calls,
        stop_grace_ms
    ],
    [],
    []
);
section!(
    WebConfigFile,
    [client, native_search, native_read_url, retrieval],
    [],
    []
);

impl MinkConfigFile {
    /// Merge two trusted documents. Validate project restrictions via ConfigSources
    /// before merging. Named endpoints replace whole profiles to isolate credentials.
    pub fn overlay(self, over: Self) -> Self {
        let mut providers = self.providers;
        providers.extend(over.providers);
        Self {
            providers,
            provider: self.provider.overlay(over.provider),
            generation: self.generation.overlay(over.generation),
            context: self.context.overlay(over.context),
            tools: self.tools.overlay(over.tools),
            signal: self.signal.overlay(over.signal),
            recovery: self.recovery.overlay(over.recovery),
            sandbox: self.sandbox.overlay(over.sandbox),
            sandbox_python: self.sandbox_python.overlay(over.sandbox_python),
            ptc: self.ptc.overlay(over.ptc),
            web: self.web.overlay(over.web),
            tui: self.tui.overlay(over.tui),
        }
    }
}
