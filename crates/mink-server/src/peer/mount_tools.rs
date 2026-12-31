//! Session mount `ModelRequestHook` and 4 custom `AgentTool`s (`MountList`,
//! `MountRead`, `MountExec`, `MountTransfer`) registered on sessions without
//! modifying `mink-core`.

use crate::api::inputs::write_relative_bytes_sync;
use crate::api::resources::{
    BoundedReadError, is_workspace_config, read_bounded_regular_bytes, resolve_within,
};
use crate::peer::exec_dispatcher::{
    BootIdCache, execute_remote_tool, fetch_remote_file_bytes, write_remote_file_bytes,
};
use crate::peer::exec_protocol::ExecToolCallWire;
use crate::session::mounts::{MOUNTS_FILE, SessionMount, SessionMountTable};
use async_trait::async_trait;
use axum::body::Bytes;
use mink::runtime::tools::{
    AgentTool, ApprovalTier, ModelRequestHook, ModelRequestHookContext, ModelRequestPatch,
    ToolDefinition, ToolError, ToolExecutionContext, ToolExecutionMode, ToolOutput,
    ToolPtcExposure, ToolRoleScope,
};
use mink::runtime::{AgentOptions, CancellationToken};
use mink_peer::PeerHub;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

pub(crate) const MOUNT_TOOL_NAMES: &[&str] =
    &["MountList", "MountRead", "MountExec", "MountTransfer"];
const MAX_TRANSFER_BYTES: usize = 16 * 1024 * 1024;
const REMOTE_TIMEOUT_HEADROOM: Duration = Duration::from_secs(5);
const MIN_REMOTE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct MountShared {
    hub: PeerHub,
    session_id: String,
    mounts: Arc<RwLock<SessionMountTable>>,
    boot_caches: Arc<Mutex<HashMap<String, BootIdCache>>>,
}

impl MountShared {
    fn snapshot(&self) -> Vec<SessionMount> {
        self.mounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .mounts
            .clone()
    }

    fn find_by_alias(&self, alias: &str) -> Option<SessionMount> {
        self.mounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get_by_alias(alias)
            .cloned()
    }

    fn boot_cache(&self, peer_id: &str) -> BootIdCache {
        let mut guard = self.boot_caches.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(peer_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
            .clone()
    }
}

/// Clamps the remote `LocalToolExecutor` timeout strictly below `mink-core`'s
/// `execute_custom_raw` deadline so normal remote timeouts return cleanly rather
/// than triggering `unknown_effect_bail`.
fn clamped_remote_timeout(ctx_timeout: Duration) -> Duration {
    ctx_timeout
        .saturating_sub(REMOTE_TIMEOUT_HEADROOM)
        .max(MIN_REMOTE_TIMEOUT)
}

/// Dynamic `<session-mounts>` ephemeral context hook.
/// Injects 0 bytes when no mounts are attached; leaves `ImmutablePrefix` untouched.
pub(crate) struct MountContextHook {
    mounts: Arc<RwLock<SessionMountTable>>,
}

impl MountContextHook {
    pub(crate) fn new(mounts: Arc<RwLock<SessionMountTable>>) -> Self {
        Self { mounts }
    }
}

#[async_trait]
impl ModelRequestHook for MountContextHook {
    fn id(&self) -> &str {
        "session-mounts"
    }

    async fn before_request(
        &self,
        _ctx: &ModelRequestHookContext<'_>,
        patch: &mut ModelRequestPatch,
        _cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        let mounts = self
            .mounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .mounts
            .clone();
        if mounts.is_empty() {
            return Ok(());
        }
        let mut lines = Vec::with_capacity(mounts.len() + 2);
        lines.push(
            "Mounted remote workspaces attached to this session (your primary workspace is `local`):"
                .to_owned(),
        );
        for m in &mounts {
            let mode = if m.read_only {
                "read-only"
            } else {
                "read-write"
            };
            let shell = if m.effective_allow_shell() {
                "enabled"
            } else {
                "disabled"
            };
            let platform = match (m.os.as_str(), m.arch.as_str()) {
                ("", "") => String::new(),
                (os, "") => format!(" ({os})"),
                ("", arch) => format!(" ({arch})"),
                (os, arch) => format!(" ({os}/{arch})"),
            };
            let peer_label = if m.peer_alias_snapshot.is_empty() {
                m.peer_id.chars().take(8).collect::<String>()
            } else {
                m.peer_alias_snapshot.clone()
            };
            lines.push(format!(
                "- alias: `{}` | peer: {}{} | path: {} | mode: {}, shell: {}",
                m.alias, peer_label, platform, m.remote_path_display, mode, shell
            ));
        }
        lines.push(
            "Use built-in tools (Read/Edit/Bash/...) for `local`. Use `MountRead`, `MountExec`, `MountTransfer`, and `MountList` to access mounted workspaces by `alias`."
                .to_owned(),
        );
        patch.push_ephemeral_block("session-mounts", lines.join("\n"));
        Ok(())
    }
}

struct MountListTool(MountShared);

#[async_trait]
impl AgentTool for MountListTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            "MountList",
            "List remote workspaces currently mounted to this session (primary workspace is `local`).",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        )
        .with_approval(ApprovalTier::Read)
        .with_execution(ToolExecutionMode::ParallelReadOnly)
        .with_mutating(false)
        .with_role_scope(ToolRoleScope::PrimaryAndSubAgent)
        .with_ptc_exposure(ToolPtcExposure::Default)
    }

    async fn execute(
        &self,
        input: Value,
        _ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        if let Some(obj) = input.as_object()
            && !obj.is_empty()
        {
            return Err(ToolError::argument("MountList accepts no arguments"));
        }
        let mounts = self.0.snapshot();
        if mounts.is_empty() {
            return Ok(
                ToolOutput::text("当前没有挂载远端目录，仅可使用本机工作区（`local`）。")
                    .with_structured_value(json!({ "mounts": [] })),
            );
        }
        let summaries: Vec<Value> = mounts.iter().map(|m| json!(m.summary())).collect();
        let mut lines = Vec::with_capacity(mounts.len() + 1);
        lines.push(format!("Mounted workspaces ({}):", mounts.len()));
        for m in &mounts {
            let mode = if m.read_only {
                "read-only"
            } else {
                "read-write"
            };
            let shell = if m.effective_allow_shell() {
                "shell: enabled"
            } else {
                "shell: disabled"
            };
            lines.push(format!(
                "- `{}` ({}, {}/{}, {}, {}) -> {}",
                m.alias, m.peer_alias_snapshot, m.os, m.arch, mode, shell, m.remote_path_display
            ));
        }
        Ok(
            ToolOutput::text(lines.join("\n"))
                .with_structured_value(json!({ "mounts": summaries })),
        )
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MountReadArgs {
    mount: String,
    tool: String,
    input: Value,
}

struct MountReadTool(MountShared);

#[async_trait]
impl AgentTool for MountReadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            "MountRead",
            "Run a read-only file/search tool (Read, Glob, Grep) inside a mounted remote workspace by alias.",
            json!({
                "type": "object",
                "properties": {
                    "mount": { "type": "string", "description": "Mounted workspace alias from <session-mounts> or MountList" },
                    "tool": { "type": "string", "enum": ["Read", "Glob", "Grep"] },
                    "input": { "type": "object", "description": "Arguments matching the built-in Read/Glob/Grep tool schema, using paths relative to the mounted root" }
                },
                "required": ["mount", "tool", "input"],
                "additionalProperties": false
            }),
        )
        .with_approval(ApprovalTier::Read)
        .with_execution(ToolExecutionMode::ParallelReadOnly)
        .with_mutating(false)
        .with_role_scope(ToolRoleScope::PrimaryAndSubAgent)
        .with_ptc_exposure(ToolPtcExposure::Default)
    }

    async fn execute(
        &self,
        input: Value,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: MountReadArgs = serde_json::from_value(input)
            .map_err(|e| ToolError::argument(format!("invalid MountRead arguments: {e}")))?;
        if !matches!(args.tool.as_str(), "Read" | "Glob" | "Grep") {
            return Err(ToolError::argument(format!(
                "MountRead only supports Read, Glob, Grep (got `{}`)",
                args.tool
            )));
        }
        if !args.input.is_object() {
            return Err(ToolError::argument(
                "MountRead `input` must be a JSON object",
            ));
        }
        let Some(mount) = self.0.find_by_alias(args.mount.trim()) else {
            return Err(ToolError::argument(format!(
                "未知的挂载别名 `{}`；请用 MountList 查看当前活跃挂载点",
                args.mount
            )));
        };

        let remote_timeout = clamped_remote_timeout(ctx.timeout());
        let call = ExecToolCallWire {
            call_id: ctx.call_id().to_owned(),
            name: args.tool,
            input: args.input,
            allowed_ptc_tools: None,
            memo_epoch: Some(ctx.memo_epoch()),
            timeout_ms: Some(remote_timeout.as_millis().min(u64::MAX as u128) as u64),
        };
        let wire = execute_remote_tool(
            &self.0.hub,
            &mount.peer_id,
            &mount.share_id,
            &self.0.session_id,
            &self.0.boot_cache(&mount.peer_id),
            call,
            ctx.timeout(),
            ctx.cancel_token().clone(),
        )
        .await?;

        if wire.tool_error {
            return if wire.is_argument_error {
                Err(ToolError::argument(wire.text))
            } else {
                Err(ToolError::new(wire.text))
            };
        }

        let mut text = wire.text;
        if !wire.images.is_empty() {
            text.push_str(
                "\n[note: remote image bytes cannot be attached directly via MountRead; use MountTransfer to copy the image to local and inspect it with Read]",
            );
        }
        let mut out = ToolOutput::text(text)
            .with_success(!wire.is_error)
            .with_exit_code(wire.exit_code)
            .with_no_mutation(true);
        if let Some(conv) = wire.conversation_content {
            out = out.with_conversation_content(conv);
        }
        if let Some(val) = wire.structured_value {
            out = out.with_structured_value(val);
        }
        Ok(out)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MountExecArgs {
    mount: String,
    tool: String,
    input: Value,
}

struct MountExecTool(MountShared);

#[async_trait]
impl AgentTool for MountExecTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            "MountExec",
            "Run a mutating or command tool (Write, Edit, Bash, Python, PythonSandbox) inside a mounted remote workspace by alias. Prefer Python over PythonSandbox unless the target peer explicitly enables the WASI sandbox.",
            json!({
                "type": "object",
                "properties": {
                    "mount": { "type": "string", "description": "Mounted workspace alias from <session-mounts> or MountList" },
                    "tool": { "type": "string", "enum": ["Write", "Edit", "Bash", "Python", "PythonSandbox"] },
                    "input": { "type": "object", "description": "Arguments matching the built-in tool schema" }
                },
                "required": ["mount", "tool", "input"],
                "additionalProperties": false
            }),
        )
        .with_approval(ApprovalTier::Exec)
        .with_execution(ToolExecutionMode::Sequential)
        .with_mutating(true)
        .with_role_scope(ToolRoleScope::PrimaryAndSubAgent)
        .with_ptc_exposure(ToolPtcExposure::Default)
    }

    async fn execute(
        &self,
        input: Value,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: MountExecArgs = serde_json::from_value(input)
            .map_err(|e| ToolError::argument(format!("invalid MountExec arguments: {e}")))?;
        if !matches!(
            args.tool.as_str(),
            "Write" | "Edit" | "Bash" | "Python" | "PythonSandbox"
        ) {
            return Err(ToolError::argument(format!(
                "MountExec only supports Write, Edit, Bash, Python, PythonSandbox (got `{}`)",
                args.tool
            )));
        }
        if !args.input.is_object() {
            return Err(ToolError::argument(
                "MountExec `input` must be a JSON object",
            ));
        }
        let Some(mount) = self.0.find_by_alias(args.mount.trim()) else {
            return Err(ToolError::argument(format!(
                "未知的挂载别名 `{}`；请用 MountList 查看当前活跃挂载点",
                args.mount
            )));
        };
        if mount.read_only {
            return Err(ToolError::new(format!(
                "挂载目录 `{}` 为只读模式，禁止执行 {}",
                mount.alias, args.tool
            )));
        }
        if !mount.effective_allow_shell()
            && matches!(args.tool.as_str(), "Bash" | "Python" | "PythonSandbox")
        {
            return Err(ToolError::new(format!(
                "挂载目录 `{}` 禁止执行 Shell/脚本工具 {}",
                mount.alias, args.tool
            )));
        }

        let remote_timeout = clamped_remote_timeout(ctx.timeout());
        let call = ExecToolCallWire {
            call_id: ctx.call_id().to_owned(),
            name: args.tool,
            input: args.input,
            allowed_ptc_tools: None,
            memo_epoch: Some(ctx.memo_epoch()),
            timeout_ms: Some(remote_timeout.as_millis().min(u64::MAX as u128) as u64),
        };
        let wire = execute_remote_tool(
            &self.0.hub,
            &mount.peer_id,
            &mount.share_id,
            &self.0.session_id,
            &self.0.boot_cache(&mount.peer_id),
            call,
            ctx.timeout(),
            ctx.cancel_token().clone(),
        )
        .await?;

        if wire.tool_error {
            return if wire.is_argument_error {
                Err(ToolError::argument(wire.text))
            } else {
                Err(ToolError::new(wire.text))
            };
        }

        let mut out = ToolOutput::text(wire.text)
            .with_success(!wire.is_error)
            .with_exit_code(wire.exit_code)
            .with_no_mutation(wire.no_mutation)
            .with_termination(wire.termination.map(Into::into))
            .with_edited_paths(wire.edited_paths);
        if let Some(conv) = wire.conversation_content {
            out = out.with_conversation_content(conv);
        }
        if let Some(val) = wire.structured_value {
            out = out.with_structured_value(val);
        }
        Ok(out)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MountTransferArgs {
    from_mount: String,
    from_path: String,
    to_mount: String,
    to_path: String,
    #[serde(default)]
    overwrite: bool,
}

struct MountTransferTool(MountShared);

fn read_local_transfer_bytes_sync(
    cwd: &Path,
    rel_path: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, ToolError> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains(['\\', '\0']) {
        return Err(ToolError::argument(
            "from_path must be a relative POSIX path",
        ));
    }
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(ToolError::argument(format!(
                "invalid source path segment: {seg}"
            )));
        }
        if is_workspace_config(Path::new(seg)) || seg.eq_ignore_ascii_case(".minkrc.toml") {
            return Err(ToolError::new("workspace configuration is private"));
        }
    }
    let Some(target) = resolve_within(cwd, trimmed) else {
        return Err(ToolError::new("source path escapes the workspace"));
    };
    if is_workspace_config(&target) || is_workspace_config(Path::new(trimmed)) {
        return Err(ToolError::new("workspace configuration is private"));
    }
    match read_bounded_regular_bytes(&target, max_bytes) {
        Ok(bytes) => Ok(bytes),
        Err(BoundedReadError::NotFound) => {
            Err(ToolError::new(format!("source file not found: {trimmed}")))
        }
        Err(BoundedReadError::Symlink) => Err(ToolError::new("refusing symlink source file")),
        Err(BoundedReadError::NotAFile) => Err(ToolError::new("source path is not a regular file")),
        Err(BoundedReadError::TooLarge(len)) => Err(ToolError::new(format!(
            "source file too large ({len} bytes, limit {max_bytes} bytes)"
        ))),
        Err(BoundedReadError::Utf8) => Err(ToolError::new("unexpected UTF-8 error")),
        Err(BoundedReadError::Io(e)) => Err(ToolError::new(format!("read source failed: {e}"))),
    }
}

#[async_trait]
impl AgentTool for MountTransferTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            "MountTransfer",
            "Transfer raw file bytes (up to 16 MiB) directly between `local` and mounted remote workspaces without placing file contents into model context.",
            json!({
                "type": "object",
                "properties": {
                    "from_mount": { "type": "string", "description": "'local' for primary workspace, or a mounted workspace alias" },
                    "from_path": { "type": "string", "description": "Relative file path inside source workspace" },
                    "to_mount": { "type": "string", "description": "'local' for primary workspace, or a mounted workspace alias" },
                    "to_path": { "type": "string", "description": "Relative destination file path inside target workspace" },
                    "overwrite": { "type": "boolean", "description": "Overwrite destination if it already exists (default false)", "default": false }
                },
                "required": ["from_mount", "from_path", "to_mount", "to_path"],
                "additionalProperties": false
            }),
        )
        .with_approval(ApprovalTier::Write)
        .with_execution(ToolExecutionMode::Sequential)
        .with_mutating(true)
        .with_role_scope(ToolRoleScope::PrimaryAndSubAgent)
        .with_ptc_exposure(ToolPtcExposure::Default)
    }

    async fn execute(
        &self,
        input: Value,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: MountTransferArgs = serde_json::from_value(input)
            .map_err(|e| ToolError::argument(format!("invalid MountTransfer arguments: {e}")))?;
        let from_mount = args.from_mount.trim();
        let to_mount = args.to_mount.trim();
        let from_path = args.from_path.trim();
        let to_path = args.to_path.trim();
        if from_mount.eq_ignore_ascii_case("local") && to_mount.eq_ignore_ascii_case("local") {
            return Err(ToolError::argument(
                "local -> local copy is not supported by MountTransfer; use built-in tools instead",
            ));
        }
        let src_remote = if from_mount.eq_ignore_ascii_case("local") {
            None
        } else {
            Some(self.0.find_by_alias(from_mount).ok_or_else(|| {
                ToolError::argument(format!(
                    "未知的源挂载别名 `{from_mount}`；请用 MountList 查看当前活跃挂载点"
                ))
            })?)
        };
        let dst_remote = if to_mount.eq_ignore_ascii_case("local") {
            None
        } else {
            let m = self.0.find_by_alias(to_mount).ok_or_else(|| {
                ToolError::argument(format!(
                    "未知的目标挂载别名 `{to_mount}`；请用 MountList 查看当前活跃挂载点"
                ))
            })?;
            if m.read_only {
                return Err(ToolError::new(format!(
                    "目标挂载目录 `{}` 为只读模式，禁止写入文件",
                    m.alias
                )));
            }
            Some(m)
        };

        // 1. Read source bytes (bounded at 16 MiB).
        let bytes = match src_remote {
            None => {
                let cwd = ctx.cwd().to_path_buf();
                let rel = from_path.to_owned();
                let raw = tokio::task::spawn_blocking(move || {
                    read_local_transfer_bytes_sync(&cwd, &rel, MAX_TRANSFER_BYTES as u64)
                })
                .await
                .map_err(|e| ToolError::new(format!("local read task failed: {e}")))??;
                Bytes::from(raw)
            }
            Some(src) => {
                fetch_remote_file_bytes(
                    &self.0.hub,
                    &src.peer_id,
                    &src.share_id,
                    from_path,
                    MAX_TRANSFER_BYTES,
                    ctx.cancel_token().clone(),
                )
                .await?
            }
        };

        if bytes.len() > MAX_TRANSFER_BYTES {
            return Err(ToolError::new(format!(
                "file exceeds 16 MiB transfer limit ({} bytes)",
                bytes.len()
            )));
        }

        // 2. Write destination bytes.
        let written = match dst_remote {
            None => {
                let cwd = ctx.cwd().to_path_buf();
                let rel = to_path.to_owned();
                let overwrite = args.overwrite;
                let data = bytes.clone();
                tokio::task::spawn_blocking(move || {
                    write_relative_bytes_sync(&cwd, &rel, &data, overwrite)
                })
                .await
                .map_err(|e| ToolError::new(format!("local write task failed: {e}")))?
                .map(|(_, n)| n)
                .map_err(|(_code, msg)| ToolError::new(msg))?
            }
            Some(dst) => {
                write_remote_file_bytes(
                    &self.0.hub,
                    &dst.peer_id,
                    &dst.share_id,
                    to_path,
                    bytes,
                    args.overwrite,
                    &self.0.boot_cache(&dst.peer_id),
                    ctx.cancel_token().clone(),
                )
                .await?
            }
        };

        let summary = format!(
            "Transferred {written} bytes from {from_mount}:{from_path} to {to_mount}:{to_path}"
        );
        Ok(ToolOutput::text(summary).with_structured_value(json!({
            "bytes": written,
            "from_mount": from_mount,
            "from_path": from_path,
            "to_mount": to_mount,
            "to_path": to_path,
            "overwrite": args.overwrite,
        })))
    }
}

/// Registers the session mount context hook, the 4 fixed mount `AgentTool`s,
/// and `mounts.json` fork exclusion onto `options`.
pub(crate) fn install_mount_extensions(
    options: AgentOptions,
    hub: PeerHub,
    session_id: String,
    mounts: Arc<RwLock<SessionMountTable>>,
) -> AgentOptions {
    let shared = MountShared {
        hub,
        session_id,
        mounts: mounts.clone(),
        boot_caches: Arc::new(Mutex::new(HashMap::new())),
    };
    options
        .with_fork_excluded_entry(MOUNTS_FILE)
        .with_model_request_hook(Arc::new(MountContextHook::new(mounts)))
        .with_tool(Arc::new(MountListTool(shared.clone())))
        .with_tool(Arc::new(MountReadTool(shared.clone())))
        .with_tool(Arc::new(MountExecTool(shared.clone())))
        .with_tool(Arc::new(MountTransferTool(shared)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::mounts::UpsertMountInput;
    use std::sync::atomic::AtomicBool;

    #[tokio::test]
    async fn mount_context_hook_injects_nothing_when_empty_and_updates_live() -> anyhow::Result<()>
    {
        let table = Arc::new(RwLock::new(SessionMountTable::default()));
        let hook = MountContextHook::new(table.clone());
        let cancel = CancellationToken::new();
        let ctx = ModelRequestHookContext {
            session_id: "s1",
            scope_path: "primary",
            round: 1,
            model_name: "test-model",
            is_sub_agent: false,
            message_count: 1,
            estimated_prefix_tokens: 100,
        };

        let mut empty_patch = ModelRequestPatch::default();
        hook.before_request(&ctx, &mut empty_patch, &cancel).await?;
        assert!(empty_patch.blocks().is_empty());

        table.write().unwrap().upsert(UpsertMountInput {
            peer_id: "a".repeat(64),
            peer_alias: "MacBook".into(),
            share_id: "ws_1".into(),
            share_label: "mink".into(),
            remote_path: "/Users/dev/mink".into(),
            os: "macos".into(),
            arch: "aarch64".into(),
            read_only: true,
            allow_shell: false,
            alias: Some("mac-mink".into()),
        })?;

        let mut live_patch = ModelRequestPatch::default();
        hook.before_request(&ctx, &mut live_patch, &cancel).await?;
        assert_eq!(live_patch.blocks().len(), 1);
        assert_eq!(live_patch.blocks()[0].tag, "session-mounts");
        assert!(live_patch.blocks()[0].content.contains("`mac-mink`"));
        assert!(live_patch.blocks()[0].content.contains("read-only"));
        Ok(())
    }

    #[tokio::test]
    async fn mount_tools_enforce_read_only_fast_fail_and_local_config_guards() -> anyhow::Result<()>
    {
        let base = tempfile::tempdir()?;
        let cwd = base.path().join("local-ws");
        std::fs::create_dir_all(&cwd)?;
        std::fs::write(cwd.join(".minkrc"), "api_key = \"secret\"")?;
        std::fs::write(cwd.join("ok.txt"), "hello")?;

        let (hub, _rx) = PeerHub::new(base.path().join("peer"))?;
        let table = Arc::new(RwLock::new(SessionMountTable::default()));
        table.write().unwrap().upsert(UpsertMountInput {
            peer_id: "b".repeat(64),
            peer_alias: "Mac".into(),
            share_id: "ws_ro".into(),
            share_label: "docs".into(),
            remote_path: "/Users/dev/docs".into(),
            os: "macos".into(),
            arch: "aarch64".into(),
            read_only: true,
            allow_shell: false,
            alias: Some("mac-docs".into()),
        })?;

        let shared = MountShared {
            hub: hub.clone(),
            session_id: "sess-1".into(),
            mounts: table,
            boot_caches: Arc::new(Mutex::new(HashMap::new())),
        };
        let tool_ctx = || ToolExecutionContext::new(cwd.clone(), Arc::new(AtomicBool::new(false)));

        // MountList returns the mounted workspace.
        let list_out = MountListTool(shared.clone())
            .execute(json!({}), tool_ctx())
            .await
            .unwrap();
        assert!(list_out.content.contains("mac-docs"));

        // MountExec fails fast on read-only mount without dialing.
        let exec_err = MountExecTool(shared.clone())
            .execute(
                json!({
                    "mount": "mac-docs",
                    "tool": "Write",
                    "input": { "path": "x.txt", "content": "1" }
                }),
                tool_ctx(),
            )
            .await
            .unwrap_err();
        assert!(exec_err.message().contains("只读"));

        // MountTransfer rejects local->local, read-only destination, and local .minkrc source.
        let l2l = MountTransferTool(shared.clone())
            .execute(
                json!({
                    "from_mount": "local",
                    "from_path": "ok.txt",
                    "to_mount": "local",
                    "to_path": "copy.txt"
                }),
                tool_ctx(),
            )
            .await
            .unwrap_err();
        assert!(l2l.is_argument());

        let ro_dst = MountTransferTool(shared.clone())
            .execute(
                json!({
                    "from_mount": "local",
                    "from_path": "ok.txt",
                    "to_mount": "mac-docs",
                    "to_path": "copy.txt"
                }),
                tool_ctx(),
            )
            .await
            .unwrap_err();
        assert!(ro_dst.message().contains("只读"));

        let cfg_err = read_local_transfer_bytes_sync(&cwd, ".minkrc", 1024).unwrap_err();
        assert!(cfg_err.message().contains("private"));
        assert_eq!(
            read_local_transfer_bytes_sync(&cwd, "ok.txt", 1024).unwrap(),
            b"hello"
        );

        assert_eq!(
            clamped_remote_timeout(Duration::from_secs(120)),
            Duration::from_secs(115)
        );
        assert_eq!(
            clamped_remote_timeout(Duration::from_secs(4)),
            Duration::from_secs(5)
        );

        hub.close().await;
        Ok(())
    }
}
