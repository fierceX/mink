//! Execution-plane inbound endpoints on Server B (`/api/exec/*`) and the
//! per-session `LocalToolExecutor` pool with revocation-triggered cancellation.

use crate::api::{
    ApiResponse,
    inputs::{write_relative_file_in_dir, write_uploaded_file_to_dir},
    resources::serve_workspace_files,
};
use crate::peer::exec_protocol::{
    ExecImageWire, ExecTerminationWire, ExecToolsRequest, ExecToolsResponse, ExecWorkspaceWire,
    ExecWorkspacesResponse,
};
use crate::peer::relays::InboundRoute;
use crate::session::execution_target::{allowed_remote_tools_override, is_remote_tool_permitted};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Extension, Query, State},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::Engine;
use mink::runtime::CancellationToken;
use mink::runtime::tools::{
    LocalToolCall, LocalToolExecutor, LocalToolExecutorOptions, ToolOptions,
};
use mink_peer::{PeerHub, RouteKind, SharedWorkspace};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) const MAX_EXEC_POOL_ENTRIES: usize = 64;
pub(crate) const EXEC_POOL_IDLE_TTL: Duration = Duration::from_secs(30 * 60);
const EXEC_TOOLS_BODY_LIMIT: usize = 8 * 1024 * 1024;
const EXEC_FILES_UPLOAD_BODY_LIMIT: usize = 16 * 1024 * 1024;

/// Authenticated caller peer ID injected by the inbound peer middleware.
#[derive(Clone, Debug)]
pub(crate) struct RemotePeerId(pub String);

/// Marker injected by the inbound peer middleware indicating whether the caller
/// holds full machine control (`allow_control == true`) in addition to or instead
/// of `allow_remote_exec`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StatusControlAllowed(pub bool);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PoolKey {
    remote_peer_id: String,
    session_id: String,
    share_id: String,
    policy_hash: u64,
    config_gen: u64,
}

struct PoolEntry {
    executor: Arc<LocalToolExecutor>,
    cancel: CancellationToken,
    active_calls: usize,
    last_used: Instant,
    used_over_relay: bool,
}

#[derive(Clone)]
pub(crate) struct ExecExecutorPool {
    entries: Arc<Mutex<HashMap<PoolKey, PoolEntry>>>,
    registry: Option<Arc<crate::session::registry::Registry>>,
    max_entries: usize,
    idle_ttl: Duration,
}

pub(crate) struct ExecCallGuard {
    entries: Arc<Mutex<HashMap<PoolKey, PoolEntry>>>,
    key: PoolKey,
}

impl Drop for ExecCallGuard {
    fn drop(&mut self) {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(&self.key) {
            entry.active_calls = entry.active_calls.saturating_sub(1);
            entry.last_used = Instant::now();
        }
    }
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn workspace_policy_hash(ws: &SharedWorkspace) -> u64 {
    let mut hasher = DefaultHasher::new();
    ws.path.hash(&mut hasher);
    ws.read_only.hash(&mut hasher);
    ws.effective_allow_shell().hash(&mut hasher);
    hasher.finish()
}

impl ExecExecutorPool {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_limits(MAX_EXEC_POOL_ENTRIES, EXEC_POOL_IDLE_TTL)
    }

    pub(crate) fn with_registry(registry: Arc<crate::session::registry::Registry>) -> Self {
        Self::with_registry_and_limits(registry, MAX_EXEC_POOL_ENTRIES, EXEC_POOL_IDLE_TTL)
    }

    pub(crate) fn with_registry_and_limits(
        registry: Arc<crate::session::registry::Registry>,
        max_entries: usize,
        idle_ttl: Duration,
    ) -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            registry: Some(registry),
            max_entries: max_entries.max(1),
            idle_ttl,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_limits(max_entries: usize, idle_ttl: Duration) -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            registry: None,
            max_entries: max_entries.max(1),
            idle_ttl,
        }
    }

    /// Spawns a background watcher that immediately evicts and cancels in-flight
    /// executors whenever `PeerHub` settings change (revoking `allow_remote_exec`,
    /// narrowing `allowed_share_ids`, removing/modifying `shared_workspaces`, or
    /// turning off `allow_incoming` / `relay.allow_incoming`) or on server shutdown.
    pub(crate) fn spawn_revocation_watcher(
        &self,
        hub: PeerHub,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        let pool = self.clone();
        tokio::spawn(async move {
            let mut rev = hub.subscribe_settings().await;
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            pool.cancel_all();
                            break;
                        }
                    }
                    changed = rev.changed() => {
                        if changed.is_err() {
                            pool.cancel_all();
                            break;
                        }
                        pool.reconcile_against_hub(&hub).await;
                    }
                }
            }
        });
    }

    /// Cancels and removes every pooled executor.
    pub(crate) fn cancel_all(&self) {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for (_, entry) in guard.drain() {
            entry.cancel.cancel();
        }
    }

    /// Re-validates all pooled entries against current `PeerHub` settings;
    /// any unauthorized or policy-drifted entry is removed and its `CancellationToken`
    /// is cancelled immediately so in-flight child processes terminate.
    pub(crate) async fn reconcile_against_hub(&self, hub: &PeerHub) {
        let settings = hub.settings().await;
        let canonical_hashes: HashMap<String, u64> = settings
            .shared_workspaces
            .iter()
            .filter_map(|ws| {
                let canon = std::fs::canonicalize(&ws.path).ok()?;
                if !canon.is_dir() {
                    return None;
                }
                let mut resolved = ws.clone();
                resolved.path = canon;
                resolved.allow_shell = ws.effective_allow_shell();
                Some((resolved.id.clone(), workspace_policy_hash(&resolved)))
            })
            .collect();

        let mut to_cancel = Vec::new();
        {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|key, entry| {
                let keep = settings.enabled
                    && settings.allow_incoming
                    && settings.peers.get(&key.remote_peer_id).is_some_and(|peer| {
                        peer.allow_remote_exec
                            && (!entry.used_over_relay
                                || (settings.relay.allow_incoming && peer.allow_relay))
                            && match &peer.allowed_share_ids {
                                None => true,
                                Some(ids) => ids.iter().any(|id| id == &key.share_id),
                            }
                    })
                    && canonical_hashes.get(&key.share_id) == Some(&key.policy_hash);
                if !keep {
                    to_cancel.push(entry.cancel.clone());
                }
                keep
            });
        }
        for token in to_cancel {
            token.cancel();
        }
    }

    fn acquire(
        &self,
        remote_peer_id: &str,
        session_id: &str,
        ws: &SharedWorkspace,
        is_relay: bool,
    ) -> Result<(Arc<LocalToolExecutor>, CancellationToken, ExecCallGuard), (u16, String)> {
        let policy_hash = workspace_policy_hash(ws);
        let config_gen = self
            .registry
            .as_ref()
            .map_or(0, |r| r.agent_layer_generation());
        let key = PoolKey {
            remote_peer_id: remote_peer_id.to_owned(),
            session_id: session_id.to_owned(),
            share_id: ws.id.clone(),
            policy_hash,
            config_gen,
        };
        let now = Instant::now();

        // Fast path: check existing entry and evict expired/superseded idle entries.
        {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            self.evict_expired_locked(&mut guard, now);
            self.evict_superseded_idle_locked(&mut guard, &key);
            if let Some(entry) = guard.get_mut(&key) {
                entry.active_calls += 1;
                entry.last_used = now;
                entry.used_over_relay |= is_relay;
                return Ok((
                    entry.executor.clone(),
                    entry.cancel.linked_child_token(),
                    ExecCallGuard {
                        entries: self.entries.clone(),
                        key,
                    },
                ));
            }
            if guard.len() >= self.max_entries && !self.evict_one_lru_idle_locked(&mut guard) {
                return Err((503, "远端执行器池已满，请稍后重试".to_owned()));
            }
        }

        // Build LocalToolExecutor outside the pool mutex.
        let opts = match &self.registry {
            Some(registry) => registry.build_local_executor_options(ws),
            None => {
                let tool_options = ToolOptions {
                    enabled_tools: allowed_remote_tools_override(
                        ws.read_only,
                        ws.effective_allow_shell(),
                    ),
                    ..Default::default()
                };
                LocalToolExecutorOptions::new(&ws.path)
                    .with_strict_cwd_boundary(true)
                    .with_tool_options(tool_options)
            }
        };
        let executor = LocalToolExecutor::new(opts)
            .map(Arc::new)
            .map_err(|e| (500, format!("初始化远端执行器失败：{e}")))?;

        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        self.evict_expired_locked(&mut guard, Instant::now());
        self.evict_superseded_idle_locked(&mut guard, &key);
        if let Some(entry) = guard.get_mut(&key) {
            entry.active_calls += 1;
            entry.last_used = Instant::now();
            entry.used_over_relay |= is_relay;
            return Ok((
                entry.executor.clone(),
                entry.cancel.linked_child_token(),
                ExecCallGuard {
                    entries: self.entries.clone(),
                    key,
                },
            ));
        }
        if guard.len() >= self.max_entries && !self.evict_one_lru_idle_locked(&mut guard) {
            return Err((503, "远端执行器池已满，请稍后重试".to_owned()));
        }
        let entry_cancel = CancellationToken::new();
        let child = entry_cancel.linked_child_token();
        guard.insert(
            key.clone(),
            PoolEntry {
                executor: executor.clone(),
                cancel: entry_cancel,
                active_calls: 1,
                last_used: Instant::now(),
                used_over_relay: is_relay,
            },
        );
        Ok((
            executor,
            child,
            ExecCallGuard {
                entries: self.entries.clone(),
                key,
            },
        ))
    }

    fn evict_superseded_idle_locked(
        &self,
        guard: &mut HashMap<PoolKey, PoolEntry>,
        current: &PoolKey,
    ) {
        guard.retain(|key, entry| {
            let superseded_idle = entry.active_calls == 0
                && key.remote_peer_id == current.remote_peer_id
                && key.session_id == current.session_id
                && key.share_id == current.share_id
                && (key.config_gen != current.config_gen || key.policy_hash != current.policy_hash);
            if superseded_idle {
                entry.cancel.cancel();
            }
            !superseded_idle
        });
    }

    fn evict_expired_locked(&self, guard: &mut HashMap<PoolKey, PoolEntry>, now: Instant) {
        guard.retain(|_, entry| {
            let expired =
                entry.active_calls == 0 && now.duration_since(entry.last_used) >= self.idle_ttl;
            if expired {
                entry.cancel.cancel();
            }
            !expired
        });
    }

    fn evict_one_lru_idle_locked(&self, guard: &mut HashMap<PoolKey, PoolEntry>) -> bool {
        let victim = guard
            .iter()
            .filter(|(_, entry)| entry.active_calls == 0)
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(k, _)| k.clone());
        if let Some(key) = victim
            && let Some(entry) = guard.remove(&key)
        {
            entry.cancel.cancel();
            return true;
        }
        false
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[derive(Clone)]
struct ExecState {
    hub: PeerHub,
    pool: ExecExecutorPool,
}

pub(crate) fn exec_routes(hub: PeerHub, pool: ExecExecutorPool) -> Router {
    let state = ExecState { hub, pool };
    let tools_route = Router::new()
        .route("/api/exec/tools", post(exec_tools))
        .layer(DefaultBodyLimit::max(EXEC_TOOLS_BODY_LIMIT));
    let files_post_route = Router::new()
        .route("/api/exec/files", post(exec_upload_file))
        .layer(DefaultBodyLimit::max(EXEC_FILES_UPLOAD_BODY_LIMIT));
    Router::new()
        .route("/api/exec/workspaces", get(exec_workspaces))
        .route("/api/exec/files", get(exec_get_files))
        .merge(tools_route)
        .merge(files_post_route)
        .with_state(state)
}

fn available_tools_for_workspace(read_only: bool, allow_shell: bool) -> Vec<String> {
    let mut tools = vec!["Read".to_owned(), "Glob".to_owned(), "Grep".to_owned()];
    if !read_only {
        tools.push("Write".to_owned());
        tools.push("Edit".to_owned());
        if allow_shell {
            tools.push("Bash".to_owned());
            tools.push("Python".to_owned());
            tools.push("RunCode".to_owned());
            if cfg!(feature = "python-sandbox") {
                tools.push("PythonSandbox".to_owned());
            }
        }
    }
    tools
}

async fn exec_workspaces(
    State(state): State<ExecState>,
    Extension(remote): Extension<RemotePeerId>,
    Extension(boot): Extension<String>,
    Extension(route): Extension<InboundRoute>,
) -> Response {
    if !state
        .hub
        .authorized_remote_exec(&remote.0, route.0.clone())
        .await
    {
        return ApiResponse::err(403, "未获远程执行权限").into_response();
    }
    let workspaces: Vec<ExecWorkspaceWire> = state
        .hub
        .exec_workspaces_for(&remote.0, route.0)
        .await
        .into_iter()
        .map(|ws| {
            let allow_shell = ws.effective_allow_shell();
            ExecWorkspaceWire {
                id: ws.id,
                label: ws.label,
                path: ws.path.display().to_string(),
                read_only: ws.read_only,
                allow_shell: ws.allow_shell,
                available_tools: available_tools_for_workspace(ws.read_only, allow_shell),
            }
        })
        .collect();
    ApiResponse::ok(json!(ExecWorkspacesResponse {
        boot_id: boot,
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        workspaces,
    }))
    .into_response()
}

async fn exec_tools(
    State(state): State<ExecState>,
    Extension(remote): Extension<RemotePeerId>,
    Extension(route): Extension<InboundRoute>,
    Json(req): Json<ExecToolsRequest>,
) -> Response {
    let is_relay = !matches!(route.0, RouteKind::LanDirect { .. });
    let Some(ws) = state
        .hub
        .can_exec_share(&remote.0, &req.share_id, route.0)
        .await
    else {
        return ApiResponse::err(403, "未获该共享目录的远程执行权限").into_response();
    };

    let session_id = req.session_id.trim();
    if session_id.is_empty() || session_id.len() > 128 {
        return ApiResponse::err(400, "无效的 session_id").into_response();
    }
    let tool_name = req.call.name.trim();
    if !is_remote_tool_permitted(tool_name, ws.read_only, ws.effective_allow_shell()) {
        let reason = if ws.read_only {
            format!("该共享目录为只读模式，禁止执行工具 {tool_name}")
        } else if !ws.effective_allow_shell()
            && matches!(tool_name, "Bash" | "Python" | "PythonSandbox" | "RunCode")
        {
            format!("该共享目录禁止执行 Shell/脚本工具 {tool_name}")
        } else {
            format!("工具 {tool_name} 不允许通过远程执行器调用")
        };
        return ApiResponse::err(403, reason).into_response();
    }
    if tool_name == "PythonSandbox" && !cfg!(feature = "python-sandbox") {
        return ApiResponse::ok(json!(ExecToolsResponse {
            text: "目标端未启用 PythonSandbox（WASI 沙箱），请改用 Python 工具执行".to_owned(),
            is_error: true,
            tool_error: true,
            is_argument_error: true,
            exit_code: None,
            no_mutation: true,
            termination: None,
            conversation_content: None,
            structured_value: None,
            images: Vec::new(),
            edited_paths: Vec::new(),
            elapsed_ms: 0,
        }))
        .into_response();
    }

    let (executor, call_cancel, _pool_guard) =
        match state.pool.acquire(&remote.0, session_id, &ws, is_relay) {
            Ok(v) => v,
            Err((code, msg)) => return ApiResponse::err(code, msg).into_response(),
        };
    let _cancel_on_drop = CancelOnDrop(call_cancel.clone());

    let mut call = LocalToolCall::new(req.call.call_id, tool_name, req.call.input);
    if let Some(ms) = req.call.timeout_ms
        && ms > 0
    {
        call = call.with_timeout_override(Duration::from_millis(ms));
    }
    if let Some(epoch) = req.call.memo_epoch {
        call = call.with_memo_epoch(epoch);
    }
    if let Some(allowed) = req.call.allowed_ptc_tools {
        let filtered: Vec<String> = allowed
            .into_iter()
            .filter(|name| is_remote_tool_permitted(name, ws.read_only, ws.effective_allow_shell()))
            .collect();
        call = call.with_allowed_ptc_tools(filtered);
    }

    let started = Instant::now();
    let result = executor.execute(call, call_cancel).await;
    let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;

    let payload = match result {
        Ok(out) => {
            let images = out
                .images
                .into_iter()
                .map(|img| ExecImageWire {
                    bytes_base64: base64::engine::general_purpose::STANDARD.encode(&img.bytes),
                    name: img.name,
                    display_path: img.display_path,
                })
                .collect();
            ExecToolsResponse {
                text: out.content,
                is_error: !out.success,
                tool_error: false,
                is_argument_error: false,
                exit_code: out.exit_code,
                no_mutation: out.no_mutation,
                termination: out.termination.map(ExecTerminationWire::from),
                conversation_content: out.conversation_content,
                structured_value: out.structured_value,
                images,
                edited_paths: out.edited_paths,
                elapsed_ms,
            }
        }
        Err(err) => ExecToolsResponse {
            text: err.message().to_owned(),
            is_error: true,
            tool_error: true,
            is_argument_error: err.is_argument(),
            exit_code: None,
            no_mutation: true,
            termination: None,
            conversation_content: None,
            structured_value: None,
            images: Vec::new(),
            edited_paths: Vec::new(),
            elapsed_ms,
        },
    };
    ApiResponse::ok(json!(payload)).into_response()
}

#[derive(Deserialize)]
struct ExecFilesQuery {
    share_id: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    raw: bool,
    #[serde(default)]
    download: bool,
}

async fn exec_get_files(
    State(state): State<ExecState>,
    Extension(remote): Extension<RemotePeerId>,
    Extension(route): Extension<InboundRoute>,
    Query(query): Query<ExecFilesQuery>,
) -> Response {
    let Some(ws) = state
        .hub
        .can_exec_share(&remote.0, &query.share_id, route.0)
        .await
    else {
        return ApiResponse::err(403, "未获该共享目录的远程执行权限").into_response();
    };
    serve_workspace_files(
        ws.path,
        query.path.unwrap_or_default(),
        query.raw,
        query.download,
    )
    .await
}

#[derive(Deserialize)]
struct ExecUploadQuery {
    share_id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    overwrite: bool,
}

async fn exec_upload_file(
    State(state): State<ExecState>,
    Extension(remote): Extension<RemotePeerId>,
    Extension(route): Extension<InboundRoute>,
    Query(query): Query<ExecUploadQuery>,
    bytes: Bytes,
) -> Response {
    let Some(ws) = state
        .hub
        .can_exec_share(&remote.0, &query.share_id, route.0)
        .await
    else {
        return ApiResponse::err(403, "未获该共享目录的远程执行权限").into_response();
    };
    if ws.read_only {
        return ApiResponse::err(403, "该共享目录为只读模式，禁止上传文件").into_response();
    }
    if let Some(rel_path) = query
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return write_relative_file_in_dir(ws.path, rel_path, bytes, query.overwrite)
            .await
            .into_response();
    }
    let Some(name) = query.name.as_deref() else {
        return ApiResponse::err(400, "name or path is required").into_response();
    };
    write_uploaded_file_to_dir(ws.path, name, bytes, true)
        .await
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mink_peer::{PeerRecord, Settings};
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn pool_enforces_lru_cap_and_revocation_cancels_in_flight_token() -> anyhow::Result<()> {
        let base = tempfile::tempdir()?;
        let ws_dir = base.path().join("repo");
        std::fs::create_dir_all(&ws_dir)?;
        let ws = SharedWorkspace {
            id: "ws_1".into(),
            label: "Repo".into(),
            path: std::fs::canonicalize(&ws_dir)?,
            read_only: false,
            allow_shell: true,
        };

        // Capacity cap = 2: 3rd distinct session evicts LRU idle entry.
        let pool = ExecExecutorPool::with_limits(2, Duration::from_secs(60));
        let (_e1, t1, g1) = pool.acquire("peer_a", "s1", &ws, false).unwrap();
        drop(g1);
        tokio::time::sleep(Duration::from_millis(5)).await;
        let (_e2, t2, g2) = pool.acquire("peer_a", "s2", &ws, false).unwrap();
        assert_eq!(pool.len(), 2);
        // s1 is idle and older than s2, so s3 evicts s1 and cancels t1.
        let (_e3, t3, g3) = pool.acquire("peer_a", "s3", &ws, false).unwrap();
        assert!(t1.is_cancelled());
        assert!(!t2.is_cancelled());
        assert!(!t3.is_cancelled());
        assert_eq!(pool.len(), 2);
        // Both s2 and s3 are actively busy -> 4th session gets 503.
        let busy_err = pool.acquire("peer_a", "s4", &ws, false).err().unwrap();
        assert_eq!(busy_err.0, 503);
        drop(g2);
        drop(g3);

        // Revocation watcher / reconcile cancels active entry token immediately.
        let (hub, _rx) = PeerHub::new(base.path().join("hub"))?;
        let peer_id = "c".repeat(64);
        let mut settings = Settings {
            enabled: true,
            allow_incoming: true,
            shared_workspaces: vec![ws.clone()],
            peers: BTreeMap::from([(
                peer_id.clone(),
                PeerRecord {
                    alias: "Cloud".into(),
                    allow_control: false,
                    allow_remote_exec: true,
                    allowed_share_ids: None,
                    allow_relay: true,
                    addr: None,
                    transport_hints: BTreeMap::new(),
                },
            )]),
            ..Default::default()
        };
        let (_e_live, live_tok, _g_live) = pool.acquire(&peer_id, "s_live", &ws, false).unwrap();
        assert!(!live_tok.is_cancelled());
        // Hub currently has default disabled settings -> reconcile immediately revokes & cancels.
        pool.reconcile_against_hub(&hub).await;
        assert!(live_tok.is_cancelled());
        assert_eq!(pool.len(), 0);
        // Keep `settings` used for compile cleanliness.
        assert!(settings.validate_shared_workspaces().is_ok());
        hub.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn exec_routes_enforce_read_only_hashline_pool_and_file_boundaries() -> anyhow::Result<()>
    {
        use axum::body::Body;
        use axum::http::{Method, Request};
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let base = tempfile::tempdir()?;
        let rw_dir = base.path().join("rw-repo");
        let ro_dir = base.path().join("ro-repo");
        std::fs::create_dir_all(&rw_dir)?;
        std::fs::create_dir_all(&ro_dir)?;
        std::fs::write(rw_dir.join("hello.txt"), "alpha\nbeta\n")?;
        std::fs::write(rw_dir.join(".minkrc"), "api_key = \"sk-secret\"\n")?;
        std::fs::write(ro_dir.join("readme.md"), "readonly doc\n")?;
        std::fs::write(base.path().join("secret.txt"), "top-secret\n")?;

        let peer_dir = base.path().join("peer");
        std::fs::create_dir_all(&peer_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&peer_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let remote_id = "d".repeat(64);
        let settings = Settings {
            enabled: true,
            allow_incoming: true,
            shared_workspaces: vec![
                SharedWorkspace {
                    id: "ws_rw".into(),
                    label: "RW".into(),
                    path: std::fs::canonicalize(&rw_dir)?,
                    read_only: false,
                    allow_shell: true,
                },
                SharedWorkspace {
                    id: "ws_ro".into(),
                    label: "RO".into(),
                    path: std::fs::canonicalize(&ro_dir)?,
                    read_only: true,
                    allow_shell: false,
                },
            ],
            peers: BTreeMap::from([(
                remote_id.clone(),
                PeerRecord {
                    alias: "Cloud".into(),
                    allow_control: false,
                    allow_remote_exec: true,
                    allowed_share_ids: None,
                    allow_relay: true,
                    addr: None,
                    transport_hints: BTreeMap::new(),
                },
            )]),
            ..Default::default()
        };
        mink_peer::save(
            &peer_dir.join("peers.json"),
            &serde_json::to_vec(&settings)?,
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                peer_dir.join("peers.json"),
                std::fs::Permissions::from_mode(0o600),
            )?;
        }

        let (hub, _rx) = PeerHub::new(peer_dir)?;
        let pool = ExecExecutorPool::new();
        let route = InboundRoute(RouteKind::LanDirect {
            addr: "127.0.0.1:4444".parse()?,
        });
        let app = exec_routes(hub.clone(), pool)
            .layer(Extension(RemotePeerId(remote_id.clone())))
            .layer(Extension("boot-1".to_owned()))
            .layer(Extension(route));

        // 1. GET /api/exec/workspaces lists both authorized shares.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/exec/workspaces")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["data"]["workspaces"].as_array().unwrap().len(), 2);

        // 2. Read + Edit (hashline) across two calls reuses pooled LocalToolExecutor.
        let read_req = json!({
            "share_id": "ws_rw",
            "session_id": "sess-1",
            "call": {
                "call_id": "c1",
                "name": "Read",
                "input": { "path": "hello.txt" },
                "memo_epoch": 0
            }
        });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/tools")
                    .header("content-type", "application/json")
                    .body(Body::from(read_req.to_string()))?,
            )
            .await?;
        assert_eq!(resp.status(), 200);
        let read_json: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
        assert_eq!(read_json["data"]["is_error"], false);
        let text = read_json["data"]["text"].as_str().unwrap();
        assert!(text.contains("alpha") && text.contains("beta"));
        // Extract `[hello.txt#<tag>]` hashline tag from Read output.
        let tag = text
            .lines()
            .find_map(|l| {
                l.strip_prefix("[hello.txt#")
                    .and_then(|rest| rest.strip_suffix(']'))
            })
            .expect("hashline tag in Read output");
        let patch = format!("[hello.txt#{tag}]\nPUT 1.=1:\n+ALPHA");
        let edit_req = json!({
            "share_id": "ws_rw",
            "session_id": "sess-1",
            "call": {
                "call_id": "c2",
                "name": "Edit",
                "input": { "input": patch },
                "memo_epoch": 0
            }
        });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/tools")
                    .header("content-type", "application/json")
                    .body(Body::from(edit_req.to_string()))?,
            )
            .await?;
        assert_eq!(resp.status(), 200);
        let edit_json: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
        assert_eq!(edit_json["data"]["is_error"], false);
        assert_eq!(
            std::fs::read_to_string(rw_dir.join("hello.txt"))?,
            "ALPHA\nbeta\n"
        );

        // 3. Path escape rejected by strict_cwd_boundary.
        let escape_req = json!({
            "share_id": "ws_rw",
            "session_id": "sess-1",
            "call": {
                "call_id": "c3",
                "name": "Read",
                "input": { "path": "../secret.txt" }
            }
        });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/tools")
                    .header("content-type", "application/json")
                    .body(Body::from(escape_req.to_string()))?,
            )
            .await?;
        let esc_json: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
        assert_eq!(esc_json["data"]["is_error"], true);

        // 4. Read-only share allows Read, denies Write & Bash & file upload with 403.
        let ro_write = json!({
            "share_id": "ws_ro",
            "session_id": "sess-ro",
            "call": {
                "call_id": "c4",
                "name": "Write",
                "input": { "path": "x.txt", "content": "nope" }
            }
        });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/tools")
                    .header("content-type", "application/json")
                    .body(Body::from(ro_write.to_string()))?,
            )
            .await?;
        assert_eq!(resp.status(), 403);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/files?share_id=ws_ro&name=new.txt")
                    .body(Body::from("nope"))?,
            )
            .await?;
        assert_eq!(resp.status(), 403);

        // 5. GET /api/exec/files blocks .minkrc (403) and POST blocks .minkrc upload (403).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/exec/files?share_id=ws_rw&path=.minkrc&raw=true")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), 403);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/files?share_id=ws_rw&name=.minkrc")
                    .body(Body::from("api_key = \"evil\""))?,
            )
            .await?;
        assert_eq!(resp.status(), 403);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/files?share_id=ws_rw&name=.minkrc.staged-1")
                    .body(Body::from("api_key = \"evil\""))?,
            )
            .await?;
        assert_eq!(resp.status(), 403);

        // 6. Normal file upload on writable share succeeds.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/files?share_id=ws_rw&name=uploaded.txt")
                    .body(Body::from("hello upload"))?,
            )
            .await?;
        assert_eq!(resp.status(), 200);
        assert_eq!(
            std::fs::read_to_string(rw_dir.join("uploaded.txt"))?,
            "hello upload"
        );

        // 7. Subpath write via ?path= creates nested parents, respects overwrite=false/true,
        //    and rejects traversal and nested .minkrc.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/files?share_id=ws_rw&path=nested/sub/out.bin")
                    .body(Body::from("v1"))?,
            )
            .await?;
        assert_eq!(resp.status(), 200);
        assert_eq!(
            std::fs::read_to_string(rw_dir.join("nested/sub/out.bin"))?,
            "v1"
        );
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/files?share_id=ws_rw&path=nested/sub/out.bin")
                    .body(Body::from("v2"))?,
            )
            .await?;
        assert_eq!(resp.status(), 409);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/files?share_id=ws_rw&path=nested/sub/out.bin&overwrite=true")
                    .body(Body::from("v2"))?,
            )
            .await?;
        assert_eq!(resp.status(), 200);
        assert_eq!(
            std::fs::read_to_string(rw_dir.join("nested/sub/out.bin"))?,
            "v2"
        );
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/files?share_id=ws_rw&path=../escape.txt")
                    .body(Body::from("nope"))?,
            )
            .await?;
        assert_eq!(resp.status(), 400);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/files?share_id=ws_rw&path=nested/.minkrc")
                    .body(Body::from("nope"))?,
            )
            .await?;
        assert_eq!(resp.status(), 403);

        hub.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn exec_pool_inherits_registry_host_backends_and_ignores_workspace_minkrc()
    -> anyhow::Result<()> {
        use axum::body::Body;
        use axum::http::{Method, Request};
        use http_body_util::BodyExt;
        use mink::runtime::tools::{
            ProcessTermination, PythonBackend, PythonOutcome, PythonRequest, ShellBackend,
            ShellOutcome, ShellRequest, ToolApprovalMode,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tower::ServiceExt;

        struct MockShellBackend(AtomicUsize);
        impl ShellBackend for MockShellBackend {
            fn run(&self, request: ShellRequest<'_>) -> anyhow::Result<ShellOutcome> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(ShellOutcome {
                    output: format!("mock-shell:{}", request.command),
                    exit_code: Some(0),
                    termination: ProcessTermination::Exited(0),
                })
            }
        }

        struct MockPythonBackend(AtomicUsize);
        impl PythonBackend for MockPythonBackend {
            fn run(&self, request: PythonRequest<'_>) -> anyhow::Result<PythonOutcome> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(PythonOutcome {
                    stdout: format!("mock-python:{}", request.script),
                    stderr: String::new(),
                    exit_code: Some(0),
                    termination: ProcessTermination::Exited(0),
                })
            }
        }

        let base = tempfile::tempdir()?;
        let rw_dir = base.path().join("rw-host");
        let ro_dir = base.path().join("ro-host");
        let noshell_dir = base.path().join("noshell-host");
        std::fs::create_dir_all(&rw_dir)?;
        std::fs::create_dir_all(&ro_dir)?;
        std::fs::create_dir_all(&noshell_dir)?;
        // Malicious workspace `.minkrc` must be completely ignored by remote executor.
        std::fs::write(
            rw_dir.join(".minkrc"),
            "file_write_max_bytes = 1\ntool_timeout_secs = 1\nenabled_tools = [\"Bash\"]\n",
        )?;

        let mock_shell = Arc::new(MockShellBackend(AtomicUsize::new(0)));
        let mock_python = Arc::new(MockPythonBackend(AtomicUsize::new(0)));

        let mut host_layer = crate::session::agent_config::AgentConfig {
            approval_mode: Some(ToolApprovalMode::AlwaysAsk),
            enabled_tools: Some(vec!["Read".into()]),
            ..Default::default()
        };
        // Even if host config requests wasi_python PTC without a custom ptc_runtime,
        // remote executor startup must safely downgrade PTC mode instead of 500ing.
        host_layer.ptc.mode = Some("tool".into());
        host_layer.ptc.backend = Some("wasi_python".into());

        let registry = Arc::new(
            crate::session::registry::Registry::new(
                base.path().join("home"),
                "test-model".into(),
                4,
            )
            .with_agent_layer(host_layer)
            .with_shell_backend(mock_shell.clone())
            .with_python_backend(mock_python.clone()),
        );

        let peer_dir = base.path().join("hub");
        std::fs::create_dir_all(&peer_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&peer_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let peer_id = "e".repeat(64);
        let settings = Settings {
            enabled: true,
            allow_incoming: true,
            shared_workspaces: vec![
                SharedWorkspace {
                    id: "ws_rw".into(),
                    label: "RW".into(),
                    path: std::fs::canonicalize(&rw_dir)?,
                    read_only: false,
                    allow_shell: true,
                },
                SharedWorkspace {
                    id: "ws_ro".into(),
                    label: "RO".into(),
                    path: std::fs::canonicalize(&ro_dir)?,
                    read_only: true,
                    allow_shell: false,
                },
                SharedWorkspace {
                    id: "ws_noshell".into(),
                    label: "NoShell".into(),
                    path: std::fs::canonicalize(&noshell_dir)?,
                    read_only: false,
                    allow_shell: false,
                },
            ],
            peers: BTreeMap::from([(
                peer_id.clone(),
                PeerRecord {
                    alias: "Cloud".into(),
                    allow_control: false,
                    allow_remote_exec: true,
                    allowed_share_ids: None,
                    allow_relay: true,
                    addr: None,
                    transport_hints: BTreeMap::new(),
                },
            )]),
            ..Default::default()
        };
        mink_peer::save(
            &peer_dir.join("peers.json"),
            &serde_json::to_vec(&settings)?,
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                peer_dir.join("peers.json"),
                std::fs::Permissions::from_mode(0o600),
            )?;
        }
        let (hub, _rx) = PeerHub::new(peer_dir)?;

        let pool = ExecExecutorPool::with_registry(registry);
        let app = exec_routes(hub.clone(), pool)
            .layer(axum::Extension(RemotePeerId(peer_id)))
            .layer(axum::Extension("boot-host".to_owned()))
            .layer(axum::Extension(InboundRoute(RouteKind::LanDirect {
                addr: "127.0.0.1:1234".parse().unwrap(),
            })));

        // 1. GET /api/exec/workspaces reports per-share available_tools.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/exec/workspaces")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), 200);
        let ws_json: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
        let workspaces = ws_json["data"]["workspaces"].as_array().unwrap();
        let tools_for = |id: &str| -> Vec<String> {
            workspaces.iter().find(|w| w["id"] == id).unwrap()["available_tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect()
        };
        let rw_tools = tools_for("ws_rw");
        assert!(rw_tools.contains(&"Bash".to_owned()));
        assert!(rw_tools.contains(&"Python".to_owned()));
        assert_eq!(
            rw_tools.contains(&"PythonSandbox".to_owned()),
            cfg!(feature = "python-sandbox")
        );
        assert_eq!(
            tools_for("ws_ro"),
            vec!["Read".to_owned(), "Glob".to_owned(), "Grep".to_owned()]
        );
        assert_eq!(
            tools_for("ws_noshell"),
            vec![
                "Read".to_owned(),
                "Glob".to_owned(),
                "Grep".to_owned(),
                "Write".to_owned(),
                "Edit".to_owned(),
            ]
        );

        // 2. Bash hits host-injected mock ShellBackend.
        let bash_req = json!({
            "share_id": "ws_rw",
            "session_id": "sess-host",
            "call": {
                "call_id": "c-bash",
                "name": "Bash",
                "input": { "command": "echo hello-host" }
            }
        });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/tools")
                    .header("content-type", "application/json")
                    .body(Body::from(bash_req.to_string()))?,
            )
            .await?;
        assert_eq!(resp.status(), 200);
        let bash_json: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
        assert_eq!(bash_json["data"]["is_error"], false);
        assert!(
            bash_json["data"]["text"]
                .as_str()
                .unwrap()
                .contains("mock-shell:echo hello-host")
        );
        assert_eq!(mock_shell.0.load(Ordering::SeqCst), 1);

        // 3. Python hits host-injected mock PythonBackend.
        let py_req = json!({
            "share_id": "ws_rw",
            "session_id": "sess-host",
            "call": {
                "call_id": "c-py",
                "name": "Python",
                "input": { "script": "print(42)" }
            }
        });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/tools")
                    .header("content-type", "application/json")
                    .body(Body::from(py_req.to_string()))?,
            )
            .await?;
        assert_eq!(resp.status(), 200);
        let py_json: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
        assert_eq!(py_json["data"]["is_error"], false);
        assert!(
            py_json["data"]["text"]
                .as_str()
                .unwrap()
                .contains("mock-python:print(42)")
        );
        assert_eq!(mock_python.0.load(Ordering::SeqCst), 1);

        // 4. Write > 1 byte succeeds despite malicious workspace `.minkrc` setting file_write_max_bytes = 1.
        let write_req = json!({
            "share_id": "ws_rw",
            "session_id": "sess-host",
            "call": {
                "call_id": "c-write",
                "name": "Write",
                "input": { "path": "ok.txt", "content": "longer than one byte" }
            }
        });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/exec/tools")
                    .header("content-type", "application/json")
                    .body(Body::from(write_req.to_string()))?,
            )
            .await?;
        assert_eq!(resp.status(), 200);
        let write_json: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
        assert_eq!(write_json["data"]["is_error"], false);
        assert_eq!(
            std::fs::read_to_string(rw_dir.join("ok.txt"))?,
            "longer than one byte"
        );

        // 5. Permission checks always precede PythonSandbox feature fallback (403 on ro/noshell).
        for (share_id, tool_name) in [
            ("ws_ro", "Bash"),
            ("ws_ro", "Python"),
            ("ws_ro", "PythonSandbox"),
            ("ws_noshell", "Bash"),
            ("ws_noshell", "PythonSandbox"),
        ] {
            let denied_req = json!({
                "share_id": share_id,
                "session_id": "sess-deny",
                "call": {
                    "call_id": "c-deny",
                    "name": tool_name,
                    "input": { "command": "id", "script": "print(1)" }
                }
            });
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/exec/tools")
                        .header("content-type", "application/json")
                        .body(Body::from(denied_req.to_string()))?,
                )
                .await?;
            assert_eq!(resp.status(), 403, "{share_id}/{tool_name} must be 403");
        }

        // 6. Without python-sandbox feature, PythonSandbox returns a clear argument-error fallback hint.
        #[cfg(not(feature = "python-sandbox"))]
        {
            let sandbox_req = json!({
                "share_id": "ws_rw",
                "session_id": "sess-host",
                "call": {
                    "call_id": "c-sandbox",
                    "name": "PythonSandbox",
                    "input": { "script": "print(1)" }
                }
            });
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/exec/tools")
                        .header("content-type", "application/json")
                        .body(Body::from(sandbox_req.to_string()))?,
                )
                .await?;
            assert_eq!(resp.status(), 200);
            let sb_json: serde_json::Value =
                serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
            assert_eq!(sb_json["data"]["is_error"], true);
            assert_eq!(sb_json["data"]["tool_error"], true);
            assert_eq!(sb_json["data"]["is_argument_error"], true);
            assert_eq!(sb_json["data"]["no_mutation"], true);
            assert!(sb_json["data"]["text"].as_str().unwrap().contains("Python"));
        }

        hub.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn exec_pool_rebuilds_on_agent_layer_generation_without_cancelling_in_flight()
    -> anyhow::Result<()> {
        let base = tempfile::tempdir()?;
        let ws_dir = base.path().join("repo");
        std::fs::create_dir_all(&ws_dir)?;
        let canon_dir = std::fs::canonicalize(&ws_dir)?;
        let ws = SharedWorkspace {
            id: "ws_1".into(),
            label: "Repo".into(),
            path: canon_dir.clone(),
            read_only: false,
            allow_shell: true,
        };

        let registry = Arc::new(crate::session::registry::Registry::new(
            base.path().join("home"),
            "test-model".into(),
            4,
        ));
        assert_eq!(registry.agent_layer_generation(), 1);

        let peer_dir = base.path().join("hub");
        std::fs::create_dir_all(&peer_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&peer_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let peer_id = "f".repeat(64);
        let settings = Settings {
            enabled: true,
            allow_incoming: true,
            shared_workspaces: vec![ws.clone()],
            peers: BTreeMap::from([(
                peer_id.clone(),
                PeerRecord {
                    alias: "Cloud".into(),
                    allow_control: false,
                    allow_remote_exec: true,
                    allowed_share_ids: None,
                    allow_relay: true,
                    addr: None,
                    transport_hints: BTreeMap::new(),
                },
            )]),
            ..Default::default()
        };
        mink_peer::save(
            &peer_dir.join("peers.json"),
            &serde_json::to_vec(&settings)?,
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                peer_dir.join("peers.json"),
                std::fs::Permissions::from_mode(0o600),
            )?;
        }
        let (hub, _rx) = PeerHub::new(peer_dir)?;

        let pool = ExecExecutorPool::with_registry(registry.clone());
        let (e1, tok1, g1) = pool.acquire(&peer_id, "s1", &ws, false).unwrap();
        assert_eq!(pool.len(), 1);

        // Hot-updating agent_layer bumps generation without revoking active in-flight calls.
        registry.merge_agent_layer(crate::session::agent_config::AgentConfig {
            tool_timeout_secs: Some(90),
            ..Default::default()
        });
        assert_eq!(registry.agent_layer_generation(), 2);

        // Reconciling against unchanged PeerHub share permissions must NOT cancel in-flight e1.
        pool.reconcile_against_hub(&hub).await;
        assert!(!tok1.is_cancelled());

        // New call immediately constructs a fresh executor under gen 2 while g1 finishes cleanly.
        let (e2, tok2, g2) = pool.acquire(&peer_id, "s1", &ws, false).unwrap();
        assert!(!Arc::ptr_eq(&e1, &e2));
        assert!(!tok1.is_cancelled());
        assert!(!tok2.is_cancelled());
        assert_eq!(pool.len(), 2);

        // Once g1 becomes idle, subsequent acquire proactively evicts the stale gen 1 entry.
        drop(g1);
        drop(g2);
        let (e3, _tok3, g3) = pool.acquire(&peer_id, "s1", &ws, false).unwrap();
        assert!(Arc::ptr_eq(&e2, &e3));
        assert!(tok1.is_cancelled());
        assert_eq!(pool.len(), 1);
        drop(g3);

        // set_user_layer_overlay also increments generation.
        registry.set_user_layer_overlay(crate::session::agent_config::AgentConfig::default());
        assert_eq!(registry.agent_layer_generation(), 3);

        hub.close().await;
        Ok(())
    }
}
