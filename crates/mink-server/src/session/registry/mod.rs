//! Session registry: scans the mink home, manages the active runtime map,
//! and owns the `session.lock` mutual-exclusion protocol.
//!
//! All writable runtimes and deletion share the core advisory lease. The stable lock file is
//! retained permanently; an open, exclusively locked file handle owns lease.

use crate::session::admission::{
    CapacityOwner, CapacityPool, PermitLease, ReserveError, SessionInstanceKey,
};
use crate::session::runtime::SessionRuntime;
use anyhow::{Result, anyhow};
use mink::runtime::SessionLease;
use mink::runtime::session::{self as runtime_session, SessionMetadata};
use mink::runtime::{AgentOptions, SessionPolicy};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

pub(super) const LOCK_FILE: &str = "session.lock";

mod discovery;
mod execution;
mod options;
mod providers;
#[cfg(test)]
pub(super) fn crash_at(point: &str) {
    if std::env::var_os("MINK_PROVIDER_CHILD_ROOT").is_some()
        && std::env::var("MINK_PROVIDER_EXIT_AT").as_deref() == Ok(point)
    {
        std::process::exit(71)
    }
}
#[cfg(test)]
mod tests;

use discovery::*;

#[derive(Debug)]
pub enum RegistryError {
    NotFound(String),
    Ambiguous(String),
    Locked(String),
    Busy(String),
    Capacity(String),
    Internal(anyhow::Error),
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(message)
            | Self::Ambiguous(message)
            | Self::Locked(message)
            | Self::Busy(message)
            | Self::Capacity(message) => f.write_str(message),
            Self::Internal(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for RegistryError {}

impl From<anyhow::Error> for RegistryError {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

impl RegistryError {
    fn from_resolution(error: anyhow::Error) -> Self {
        match error.downcast_ref::<runtime_session::SessionReferenceError>() {
            Some(runtime_session::SessionReferenceError::Ambiguous(message)) => {
                Self::Ambiguous(message.clone())
            }
            Some(runtime_session::SessionReferenceError::Other(_)) | None => Self::Internal(error),
        }
    }

    fn from_lease(error: anyhow::Error) -> Self {
        let is_lock_contention = error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
        });
        if is_lock_contention {
            Self::Locked(error.to_string())
        } else {
            Self::Internal(error)
        }
    }
}

pub type RegistryResult<T> = std::result::Result<T, RegistryError>;

pub use crate::session::summary::SessionSummary;
pub(crate) use crate::session::summary::summarize_usage;

struct ActiveSession {
    runtime: Arc<SessionRuntime>,
    watcher: Option<tokio::task::AbortHandle>,
}

impl Drop for ActiveSession {
    fn drop(&mut self) {
        if let Some(handle) = self.watcher.take() {
            handle.abort();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct SessionLocator {
    pub(super) project_key: String,
    pub(super) id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct CreateLocator {
    pub(super) project_key: String,
    pub(super) alias: String,
}

pub(super) type ScannedSession = (PathBuf, Option<SessionMetadata>, Option<SystemTime>);

type ProviderFactory = dyn Fn(&mink_config::ResolvedProvider) -> Result<Arc<dyn mink::runtime::llm::LlmBackend>>
    + Send
    + Sync;

pub struct Registry {
    provider_factory: Option<Arc<ProviderFactory>>,
    provider_file: Option<PathBuf>,
    provider_doc: Option<mink_config::ConfigDocument>,
    pub(super) home: PathBuf,
    pub(super) model: String,
    active: Mutex<HashMap<SessionLocator, ActiveSession>>,
    /// The single capacity ledger shared by ordinary turns, resumed inputs
    /// and goal drivers. Every execution that spends `max_running` holds a
    /// permit for exactly as long as it runs.
    pub(crate) capacity: Arc<CapacityPool>,
    /// Per-session instance generation: closing a session bumps it so a
    /// permit from the closed instance can never be released into the
    /// reopened one.
    pub(super) generations: Mutex<HashMap<SessionLocator, u64>>,
    operation_locks: Mutex<HashMap<SessionLocator, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    mount_locks: Mutex<HashMap<SessionLocator, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    mount_tables: Mutex<
        HashMap<
            SessionLocator,
            std::sync::Weak<std::sync::RwLock<crate::session::mounts::SessionMountTable>>,
        >,
    >,
    create_locks: Mutex<HashMap<CreateLocator, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    pub(super) llm_backend: Option<Arc<dyn mink::runtime::llm::LlmBackend>>,
    /// User-level agent config from `~/.minkrc`（与 CLI 同格式同文件）。
    /// 导入配置后由 `reload_user_layer` 原地替换，新会话立即生效。
    pub(super) agent_layer: std::sync::RwLock<crate::session::agent_config::AgentConfig>,
    /// Monotonic generation bumped on every runtime `agent_layer` mutation so
    /// remote `ExecExecutorPool` entries pick up hot-reloaded host settings.
    agent_layer_generation: std::sync::atomic::AtomicU64,
    /// Unoverlaid base user-level agent config so overlay updates do not
    /// get shadowed by previously materialized `agent_layer` defaults.
    base_agent_layer: std::sync::RwLock<crate::session::agent_config::AgentConfig>,
    /// 嵌入方注入的**默认值层**（移动端用它补 vision 模型默认值）。
    ///
    /// 合并方向是"用户层在上、这层在下"：`.minkrc` 里写了的字段以文件为准，
    /// 没写的才用这层填。否则用户自己配的 vision 列表会被宿主默认值盖掉。
    ///
    /// 它不能直接合进 `agent_layer` 就算完：`reload_user_layer` 是从磁盘重建
    /// 整层，不重放这层的话，每次保存配置都会把嵌入方注入的内容冲掉
    /// （手机上的表现是"保存配置后图片输入静默失效"）。
    pub(super) user_layer_overlay: std::sync::RwLock<crate::session::agent_config::AgentConfig>,
    /// 宿主注入的 `Bash` 执行后端（移动端走外部执行核）。
    pub(super) shell_backend: Option<Arc<dyn mink::runtime::tools::ShellBackend>>,
    /// 宿主注入的 PTC 运行时（移动端用进程内 CPython）。
    pub(super) ptc_runtime: Option<Arc<dyn mink::runtime::ptc::PtcRuntime>>,
    /// 宿主注入的 `Python` 工具执行后端。
    pub(super) python_backend: Option<Arc<dyn mink::runtime::tools::PythonBackend>>,
    /// 宿主注入的图片输入能力（胜过配置文件与环境变量）。
    pub(super) image_input: Option<mink::runtime::ImageInputCapability>,
    /// 进程级共享 MCP 连接池（跨会话复用，不随单会话关闭拆建）。
    #[cfg(feature = "mcp-http")]
    pub(super) mcp_hub: std::sync::RwLock<Option<Arc<mink_mcp::McpHub>>>,
    /// Serializes `reload_mcp` calls so concurrent reloads cannot race hub swap/shutdown.
    #[cfg(feature = "mcp-http")]
    mcp_reload_lock: Arc<tokio::sync::Mutex<()>>,
    /// Prevents in-flight or late `reload_mcp` from reviving `mcp_hub` after `shutdown_all`.
    #[cfg(feature = "mcp-http")]
    mcp_closed: std::sync::atomic::AtomicBool,
    /// Serializes `.minkrc` reads/writes/reloads across concurrent PUT/PATCH requests.
    pub(crate) config_write_lock: tokio::sync::Mutex<()>,
    /// Process-wide notification bus (local session transitions + aggregated remote peers).
    notifications: Arc<crate::notifications::NotificationHub>,
    /// Optional `PeerHub` attached by `peer::mount_managed` for remote tool execution.
    #[cfg(feature = "peer")]
    peer_hub: std::sync::OnceLock<mink_peer::PeerHub>,
}

impl Registry {
    pub fn new(home: PathBuf, model: String, max_running: usize) -> Self {
        Self {
            home,
            model,
            provider_file: None,
            provider_factory: None,
            provider_doc: None,
            active: Mutex::new(HashMap::new()),
            capacity: Arc::new(CapacityPool::new(max_running)),
            generations: Mutex::new(HashMap::new()),
            operation_locks: Mutex::new(HashMap::new()),
            mount_locks: Mutex::new(HashMap::new()),
            mount_tables: Mutex::new(HashMap::new()),
            create_locks: Mutex::new(HashMap::new()),
            llm_backend: None,
            agent_layer: std::sync::RwLock::new(
                crate::session::agent_config::AgentConfig::default(),
            ),
            agent_layer_generation: std::sync::atomic::AtomicU64::new(1),
            base_agent_layer: std::sync::RwLock::new(
                crate::session::agent_config::AgentConfig::default(),
            ),
            user_layer_overlay: std::sync::RwLock::new(
                crate::session::agent_config::AgentConfig::default(),
            ),
            shell_backend: None,
            ptc_runtime: None,
            python_backend: None,
            image_input: None,
            #[cfg(feature = "mcp-http")]
            mcp_hub: std::sync::RwLock::new(None),
            #[cfg(feature = "mcp-http")]
            mcp_reload_lock: Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(feature = "mcp-http")]
            mcp_closed: std::sync::atomic::AtomicBool::new(false),
            config_write_lock: tokio::sync::Mutex::new(()),
            notifications: Arc::new(crate::notifications::NotificationHub::new()),
            #[cfg(feature = "peer")]
            peer_hub: std::sync::OnceLock::new(),
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub(super) fn mount_lock(&self, locator: &SessionLocator) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .mount_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = locks.get(locator).and_then(std::sync::Weak::upgrade) {
            return existing;
        }
        locks.retain(|_, weak| weak.strong_count() > 0);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(locator.clone(), Arc::downgrade(&lock));
        lock
    }

    #[cfg(feature = "peer")]
    pub(super) fn bind_mount_table(
        &self,
        locator: &SessionLocator,
        session_dir: &Path,
    ) -> anyhow::Result<Arc<std::sync::RwLock<crate::session::mounts::SessionMountTable>>> {
        let mut guard = self
            .mount_tables
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.get(locator).and_then(std::sync::Weak::upgrade) {
            return Ok(existing);
        }
        guard.retain(|_, weak| weak.strong_count() > 0);
        let table = crate::session::mounts::read_mounts(session_dir)?;
        let shared = Arc::new(std::sync::RwLock::new(table));
        guard.insert(locator.clone(), Arc::downgrade(&shared));
        Ok(shared)
    }

    pub async fn list_mounts(
        &self,
        id: &str,
        project: Option<&str>,
    ) -> RegistryResult<Vec<crate::session::mounts::SessionMount>> {
        let dir = self.session_dir(id, project).await?;
        let locator = locator_from_dir(&dir, id);
        if let Some(shared) = self
            .mount_tables
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&locator)
            .and_then(std::sync::Weak::upgrade)
        {
            return Ok(shared
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .mounts
                .clone());
        }
        tokio::task::spawn_blocking(move || crate::session::mounts::read_mounts(&dir))
            .await
            .map_err(|e| RegistryError::Internal(e.into()))?
            .map(|t| t.mounts)
            .map_err(RegistryError::Internal)
    }

    pub async fn get_mount(
        &self,
        id: &str,
        project: Option<&str>,
        mount_id: &str,
    ) -> RegistryResult<Option<crate::session::mounts::SessionMount>> {
        let mounts = self.list_mounts(id, project).await?;
        Ok(mounts.into_iter().find(|m| m.mount_id == mount_id))
    }

    pub async fn upsert_mount(
        &self,
        id: &str,
        project: Option<&str>,
        input: crate::session::mounts::UpsertMountInput,
    ) -> RegistryResult<crate::session::mounts::SessionMount> {
        let dir = self.session_dir(id, project).await?;
        let locator = locator_from_dir(&dir, id);
        let lock = self.mount_lock(&locator);
        let _guard = lock.lock().await;
        if !dir.is_dir() {
            return Err(RegistryError::NotFound(format!("session {id} not found")));
        }
        let dir_clone = dir.clone();
        let (table, updated) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let mut table = crate::session::mounts::read_mounts(&dir_clone)?;
            let updated = table.upsert(input)?;
            crate::session::mounts::write_mounts(&dir_clone, &table)?;
            Ok((table, updated))
        })
        .await
        .map_err(|e| RegistryError::Internal(e.into()))?
        .map_err(RegistryError::Internal)?;

        if let Some(shared) = self
            .mount_tables
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&locator)
            .and_then(std::sync::Weak::upgrade)
        {
            *shared.write().unwrap_or_else(|e| e.into_inner()) = table;
        }
        Ok(updated)
    }

    pub async fn remove_mount(
        &self,
        id: &str,
        project: Option<&str>,
        mount_id: &str,
    ) -> RegistryResult<Option<crate::session::mounts::SessionMount>> {
        let dir = self.session_dir(id, project).await?;
        let locator = locator_from_dir(&dir, id);
        let lock = self.mount_lock(&locator);
        let _guard = lock.lock().await;
        if !dir.is_dir() {
            return Err(RegistryError::NotFound(format!("session {id} not found")));
        }
        let dir_clone = dir.clone();
        let mount_id_owned = mount_id.to_owned();
        let (table, removed) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let mut table = crate::session::mounts::read_mounts(&dir_clone)?;
            let removed = table.remove(&mount_id_owned);
            if removed.is_some() {
                crate::session::mounts::write_mounts(&dir_clone, &table)?;
            }
            Ok((table, removed))
        })
        .await
        .map_err(|e| RegistryError::Internal(e.into()))?
        .map_err(RegistryError::Internal)?;

        if removed.is_some()
            && let Some(shared) = self
                .mount_tables
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&locator)
                .and_then(std::sync::Weak::upgrade)
        {
            *shared.write().unwrap_or_else(|e| e.into_inner()) = table;
        }
        Ok(removed)
    }

    #[cfg(feature = "peer")]
    pub fn attach_peer_hub(&self, hub: mink_peer::PeerHub) {
        let _ = self.peer_hub.set(hub);
    }

    #[cfg(feature = "peer")]
    pub fn peer_hub(&self) -> Option<&mink_peer::PeerHub> {
        self.peer_hub.get()
    }

    /// Access the process-wide notification hub.
    ///
    /// Embedded mobile hosts (e.g. HarmonyOS `libmink_mobile.so`) can call
    /// `registry.notifications().subscribe()` in Rust to receive both local
    /// and remote-peer notifications even while WebView JS is suspended.
    pub fn notifications(&self) -> &Arc<crate::notifications::NotificationHub> {
        &self.notifications
    }

    pub(super) fn spawn_notification_watcher(
        &self,
        locator: &SessionLocator,
        runtime: &Arc<SessionRuntime>,
        session_dir: PathBuf,
    ) -> Option<tokio::task::AbortHandle> {
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let hub = self.notifications.clone();
        let mut rx = runtime.event_receiver();
        let session_id = locator.id.clone();
        let project_key = locator.project_key.clone();
        let fallback_title =
            session_title_from_dir(&session_dir).unwrap_or_else(|| session_id.clone());
        let join = handle.spawn(async move {
            let mut tracker = crate::notifications::SessionNotificationTracker::new(
                session_id,
                project_key,
                fallback_title,
            );
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        let Ok(value) = serde_json::from_str::<serde_json::Value>(&event.payload)
                        else {
                            continue;
                        };
                        let is_notable = matches!(
                            value.get("type").and_then(serde_json::Value::as_str),
                            Some("turn_final" | "goal_updated" | "goal_finished")
                        );
                        let title_override = if is_notable {
                            session_title_from_dir(&session_dir)
                        } else {
                            None
                        };
                        tracker.observe(&hub, &value, title_override.as_deref());
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        Some(join.abort_handle())
    }

    /// 构造 Registry 并加载用户级配置（`$MINK_HOME/.minkrc` 或 `$HOME/.minkrc`）。
    ///
    /// 宿主没有自己的配置层时用这个入口；测试用 [`Registry::new`] 保持环境无关。
    pub fn new_with_user_layer(
        home: PathBuf,
        model: String,
        max_running: usize,
    ) -> anyhow::Result<Self> {
        let layer = crate::session::agent_config::load_user_layer()?;
        Ok(Self::new(home, model, max_running)
            .with_agent_layer(layer)
            .with_user_providers())
    }

    /// Attach the user-level `~/.minkrc` layer parsed once at startup.
    ///
    /// 与已加载的用户级层 **merge**，不是替换：移动端只提供增量覆盖
    /// （例如 vision 模型列表），不应把 api_key / base_url 一起抹掉。
    pub fn with_agent_layer(mut self, layer: crate::session::agent_config::AgentConfig) -> Self {
        let overlay = self
            .user_layer_overlay
            .get_mut()
            .expect("user layer overlay")
            .clone();
        let base = self.base_agent_layer.get_mut().expect("base agent layer");
        *base = crate::session::agent_config::merge(base.clone(), layer);
        let slot = self.agent_layer.get_mut().expect("agent layer");
        *slot = crate::session::agent_config::merge(overlay, base.clone());
        self
    }

    /// 重新读取用户级 `.minkrc` 并原地替换；只影响之后新建的会话。
    ///
    /// 宿主通过 [`Registry::with_user_layer_overlay`] 注入的增量会重放一次：
    /// 否则保存配置就等于把宿主注入的内容清掉。
    pub fn reload_user_layer(&self) -> anyhow::Result<()> {
        let layer = crate::session::agent_config::load_user_layer()?;
        // Lock ordering invariant: `user_layer_overlay` -> `base_agent_layer` -> `agent_layer`.
        let overlay = self.user_layer_overlay.read().expect("user layer overlay");
        let mut base = self.base_agent_layer.write().expect("base agent layer");
        let mut slot = self.agent_layer.write().expect("agent layer");
        *base = layer;
        *slot = crate::session::agent_config::merge(overlay.clone(), base.clone());
        self.agent_layer_generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// 注册宿主注入的**默认值层**（例如移动端的 vision 模型默认值）。
    ///
    /// 与 [`Registry::with_agent_layer`] 的区别：这层会被记住，
    /// `reload_user_layer` 之后自动重放；`with_agent_layer` 只是一次性合并。
    /// 合并顺序是"用户层在上"：`.minkrc` 声明过的字段不会被这层覆盖。
    pub fn with_user_layer_overlay(
        mut self,
        layer: crate::session::agent_config::AgentConfig,
    ) -> Self {
        let overlay = {
            let slot = self
                .user_layer_overlay
                .get_mut()
                .expect("user layer overlay");
            *slot = crate::session::agent_config::merge(slot.clone(), layer);
            slot.clone()
        };
        let base = self
            .base_agent_layer
            .get_mut()
            .expect("base agent layer")
            .clone();
        let slot = self.agent_layer.get_mut().expect("agent layer");
        *slot = crate::session::agent_config::merge(overlay, base);
        self
    }

    /// 运行时更新默认值层（与 [`Registry::with_user_layer_overlay`] 同语义）。
    pub fn set_user_layer_overlay(&self, layer: crate::session::agent_config::AgentConfig) {
        // Lock ordering invariant: `user_layer_overlay` -> `base_agent_layer` -> `agent_layer`.
        let mut overlay_slot = self.user_layer_overlay.write().expect("user layer overlay");
        let base = self.base_agent_layer.read().expect("base agent layer");
        let mut slot = self.agent_layer.write().expect("agent layer");
        *overlay_slot = crate::session::agent_config::merge(overlay_slot.clone(), layer);
        *slot = crate::session::agent_config::merge(overlay_slot.clone(), base.clone());
        self.agent_layer_generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// 在已加载的用户层上再合并一层（移动端用于补 vision 默认值）。
    pub fn merge_agent_layer(&self, layer: crate::session::agent_config::AgentConfig) {
        // Lock ordering invariant: `user_layer_overlay` -> `base_agent_layer` -> `agent_layer`.
        let overlay = self.user_layer_overlay.read().expect("user layer overlay");
        let mut base = self.base_agent_layer.write().expect("base agent layer");
        let mut slot = self.agent_layer.write().expect("agent layer");
        *base = crate::session::agent_config::merge(base.clone(), layer);
        *slot = crate::session::agent_config::merge(overlay.clone(), base.clone());
        self.agent_layer_generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    #[cfg(feature = "peer")]
    pub(crate) fn agent_layer_generation(&self) -> u64 {
        self.agent_layer_generation
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// 替换 `Bash` 工具的执行后端（受限平台由宿主提供自己的实现）。
    pub fn with_shell_backend(
        mut self,
        backend: Arc<dyn mink::runtime::tools::ShellBackend>,
    ) -> Self {
        self.shell_backend = Some(backend);
        self
    }

    /// 替换 `Python` 工具的执行后端。
    pub fn with_python_backend(
        mut self,
        backend: Arc<dyn mink::runtime::tools::PythonBackend>,
    ) -> Self {
        self.python_backend = Some(backend);
        self
    }

    /// 显式声明图片输入能力，覆盖配置文件与环境变量的解析结果。
    pub fn with_image_input(mut self, capability: mink::runtime::ImageInputCapability) -> Self {
        self.image_input = Some(capability);
        self
    }

    /// 注入自定义 PTC 运行时（例如进程内嵌 CPython）。
    pub fn with_ptc_runtime(mut self, runtime: Arc<dyn mink::runtime::ptc::PtcRuntime>) -> Self {
        self.ptc_runtime = Some(runtime);
        self
    }

    #[cfg(feature = "mcp-http")]
    pub fn with_mcp_hub(self, hub: Arc<mink_mcp::McpHub>) -> Self {
        *self.mcp_hub.write().unwrap_or_else(|e| e.into_inner()) = Some(hub);
        self
    }

    #[cfg(feature = "mcp-http")]
    pub async fn init_mcp_from_user_layer(&self) -> anyhow::Result<()> {
        self.reload_mcp().await
    }

    #[cfg(feature = "mcp-http")]
    pub async fn reload_mcp(&self) -> anyhow::Result<()> {
        let _reload_guard = self.mcp_reload_lock.lock().await;
        if self.mcp_closed.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        let user_home = std::env::var("MINK_HOME")
            .ok()
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.home.clone());
        let loaded =
            mink_mcp::load_layered_async(user_home, None, None, mink_mcp::McpTrustPolicy::UserOnly)
                .await?;
        let next_hub = if loaded.has_any_servers() {
            Some(mink_mcp::McpHub::connect_loaded(loaded).await?)
        } else {
            None
        };
        if self.mcp_closed.load(std::sync::atomic::Ordering::Acquire) {
            if let Some(hub) = next_hub {
                hub.shutdown(Duration::from_secs(2)).await;
            }
            return Ok(());
        }
        let previous = {
            let mut slot = self.mcp_hub.write().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *slot, next_hub)
        };
        if let Some(old_hub) = previous {
            // Do not forcefully cancel hubs still shared with live sessions; when those
            // sessions drop their `Arc<McpHub>`, `McpHub::drop` handles cleanup cleanly.
            if Arc::strong_count(&old_hub) == 1 {
                old_hub.shutdown(Duration::from_secs(2)).await;
            }
        }
        Ok(())
    }

    #[cfg(feature = "mcp-http")]
    pub fn mcp_statuses(&self) -> Vec<mink_mcp::McpServerStatus> {
        let hub = self
            .mcp_hub
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        hub.map(|h| h.statuses()).unwrap_or_default()
    }

    #[cfg(feature = "mcp-http")]
    pub fn mcp_warnings(&self) -> Vec<String> {
        let hub = self
            .mcp_hub
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        hub.map(|h| h.warnings().to_vec()).unwrap_or_default()
    }

    #[cfg(feature = "mcp-http")]
    pub(super) async fn refresh_mcp_if_dirty(&self) {
        let hub = self
            .mcp_hub
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(hub) = hub {
            hub.refresh_dirty().await;
        }
    }

    /// Install a fixed backend. HTTP cannot replace it unless a host explicitly
    /// registers both a named catalog and a factory.
    pub fn with_llm_backend(
        home: PathBuf,
        model: String,
        max_running: usize,
        llm_backend: Arc<dyn mink::runtime::llm::LlmBackend>,
    ) -> Self {
        let mut registry = Self::new(home, model, max_running);
        registry.llm_backend = Some(llm_backend);
        registry
    }

    /// Scan all sessions under `~/.mink/projects/<project_key>/<id>` across
    /// every project (workspace), not just the current cwd's project — the
    /// three-pane UI groups sessions by workspace directory.
    pub async fn open(&self, id: &str, project: Option<&str>) -> RegistryResult<()> {
        self.open_inner(id, project).await
    }

    async fn open_inner(&self, id: &str, project: Option<&str>) -> RegistryResult<()> {
        let dir = self.session_dir(id, project).await?;
        let locator = locator_from_dir(&dir, id);
        let operation_lock = self.operation_lock(&locator);
        let _operation = operation_lock.lock().await;
        // 锁内只做“决定”，所有 .await 都在锁外（std MutexGuard 是 !Send，
        // 且词法层面“可能被后续分支使用”会让 future 非 Send）。
        {
            let mut active = self.lock_active_state()?;
            match active.get(&locator).map(|session| session.runtime.phase()) {
                Some(crate::session::runtime::RuntimePhase::Idle)
                | Some(crate::session::runtime::RuntimePhase::Running)
                | Some(crate::session::runtime::RuntimePhase::Cancelling) => return Ok(()),
                Some(
                    crate::session::runtime::RuntimePhase::Closing
                    | crate::session::runtime::RuntimePhase::Switching,
                ) => {
                    return Err(RegistryError::Busy(format!(
                        "session {id} runtime is closing"
                    )));
                }
                Some(crate::session::runtime::RuntimePhase::Closed) => {
                    active.remove(&locator);
                }
                None => {}
            }
        }
        if !dir.is_dir() {
            return Err(RegistryError::NotFound(format!("session {id} not found")));
        }
        // 使用 session 自身的 cwd（跨工作区打开的关键：UseOrCreate 需要在
        // 正确的 project 布局下解析，而不是服务启动目录）。
        let session_cwd =
            session_cwd_from_dir(&self.home, id, &dir).map_err(RegistryError::Internal)?;
        #[cfg(feature = "mcp-http")]
        self.refresh_mcp_if_dirty().await;
        let runtime = self
            .open_provider(id, &session_cwd)
            .await
            .map_err(RegistryError::from_lease)?;
        let actual_id = runtime.session_id();
        // 校验与插入顺序：先验证实际解析出的 id，再入 active——
        // 校验失败时不得留下不一致状态。
        if actual_id != id {
            let _ = runtime.shutdown().await;
            return Err(RegistryError::Internal(anyhow!(
                "opened session {actual_id} instead of {id}"
            )));
        }

        // 同一 locator 的 operation lock 覆盖最终 recheck、构造与 lease 转移。
        {
            let runtime = Arc::new(runtime);
            let watcher = self.spawn_notification_watcher(&locator, &runtime, dir);
            let mut active = self.lock_active_state()?;
            active.insert(locator, ActiveSession { runtime, watcher });
        }
        Ok(())
    }

    /// Submit a user input on an open session. The turn runs on its own task;
    /// events land in `events.jsonl` via the core (same file as the TUI).
    /// 获取活动 runtime 的事件 receiver（SSE 订阅；Arc 在取 receiver 后释放）。
    pub fn active_runtime(
        &self,
        id: &str,
        project: Option<&str>,
    ) -> RegistryResult<Option<Arc<SessionRuntime>>> {
        let locator = self.active_locator(id, project)?;
        let Some(locator) = locator else {
            return Ok(None);
        };
        let active = self.lock_active_state()?;
        Ok(active.get(&locator).map(|a| a.runtime.clone()))
    }

    pub(super) fn active_locator(
        &self,
        id: &str,
        project: Option<&str>,
    ) -> RegistryResult<Option<SessionLocator>> {
        let active = self.lock_active_state()?;
        let candidates = active
            .keys()
            .filter(|locator| {
                locator.id == id && project.is_none_or(|project| locator.project_key == project)
            })
            .cloned()
            .collect::<Vec<_>>();
        match candidates.as_slice() {
            [] => Ok(None),
            [locator] => Ok(Some(locator.clone())),
            many => Err(RegistryError::Ambiguous(format!(
                "session {id} is ambiguous across projects: {}",
                many.iter()
                    .map(|locator| locator.project_key.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    pub(super) fn required_active_locator(
        &self,
        id: &str,
        project: Option<&str>,
    ) -> RegistryResult<SessionLocator> {
        self.active_locator(id, project)?
            .ok_or_else(|| RegistryError::NotFound(format!("session {id} is not open")))
    }

    pub async fn close(&self, id: &str, project: Option<&str>) -> RegistryResult<()> {
        self.close_inner(id, project).await
    }

    async fn close_inner(&self, id: &str, project: Option<&str>) -> RegistryResult<()> {
        // Web clients always provide the project key. Constructing the locator
        // before consulting `active` lets close queue behind an in-flight open
        // on the same per-session operation lock.
        let locator = match project {
            Some(project_key) => SessionLocator {
                project_key: project_key.to_string(),
                id: id.to_string(),
            },
            None => self.required_active_locator(id, None)?,
        };
        let operation_lock = self.operation_lock(&locator);
        let _operation = operation_lock.lock().await;
        let runtime = {
            let active = self.lock_active_state()?;
            let session = active
                .get(&locator)
                .ok_or_else(|| RegistryError::NotFound(format!("session {id} is not open")))?;
            session.runtime.clone()
        };
        let shutdown_result = runtime.shutdown().await;
        self.lock_active_state()?.remove(&locator);
        // A permit from the closed instance must never be released into the
        // reopened one: give the next open a new generation.
        if let Ok(mut generations) = self.generations.lock() {
            let entry = generations.entry(locator).or_insert(1);
            *entry = entry.saturating_add(1);
        }
        shutdown_result.map_err(RegistryError::Internal)
    }

    /// Fail-closed error for poisoned registry state locks.
    ///
    /// `active` / `operation_locks` / `create_locks` guard active runtimes and
    /// leases: after a panic mid-update their invariants cannot be trusted, so
    /// callers that can report an error must refuse the operation instead of
    /// continuing on unverified state.
    fn poisoned(&self, area: &str) -> RegistryError {
        RegistryError::Internal(anyhow::anyhow!(
            "{area} lock poisoned by a previous panic; restart the server to recover"
        ))
    }

    /// Fallible state lock used by operations that can report an error.
    fn lock_active_state(
        &self,
    ) -> RegistryResult<std::sync::MutexGuard<'_, HashMap<SessionLocator, ActiveSession>>> {
        self.active
            .lock()
            .map_err(|_| self.poisoned("session registry state"))
    }

    pub(super) fn operation_lock(&self, locator: &SessionLocator) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .operation_locks
            .lock()
            .unwrap_or_else(|_| panic!("operation lock table poisoned; restart the server"));
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(locator).and_then(std::sync::Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(locator.clone(), Arc::downgrade(&lock));
        lock
    }

    pub(super) fn create_lock(&self, locator: &CreateLocator) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .create_locks
            .lock()
            .unwrap_or_else(|_| panic!("create lock table poisoned; restart the server"));
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(locator).and_then(std::sync::Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(locator.clone(), Arc::downgrade(&lock));
        lock
    }

    pub(super) fn active_status(&self, locator: &SessionLocator) -> Option<&'static str> {
        // Infallible signature: a poisoned state lock is unrecoverable here,
        // so fail fast with an explicit message instead of continuing.
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|_| panic!("session registry state lock poisoned; restart the server"));
        match active.get(locator).map(|session| session.runtime.phase()) {
            Some(crate::session::runtime::RuntimePhase::Running)
            | Some(crate::session::runtime::RuntimePhase::Cancelling)
            | Some(
                crate::session::runtime::RuntimePhase::Closing
                | crate::session::runtime::RuntimePhase::Switching,
            ) => Some("running"),
            Some(crate::session::runtime::RuntimePhase::Idle) => Some("active"),
            Some(crate::session::runtime::RuntimePhase::Closed) => {
                active.remove(locator);
                None
            }
            None => None,
        }
    }

    pub async fn delete(&self, id: &str, project: Option<&str>) -> RegistryResult<()> {
        self.delete_inner(id, project).await
    }

    async fn delete_inner(&self, id: &str, project: Option<&str>) -> RegistryResult<()> {
        let dir = self.session_dir(id, project).await?;
        let locator = locator_from_dir(&dir, id);
        let operation_lock = self.operation_lock(&locator);
        let _operation = operation_lock.lock().await;
        let active_session = self
            .lock_active_state()?
            .get(&locator)
            .map(|session| session.runtime.clone());
        if let Some(runtime) = active_session {
            runtime.shutdown().await.map_err(RegistryError::Internal)?;
            self.lock_active_state()?.remove(&locator);
        }
        if !dir.is_dir() {
            return Err(RegistryError::NotFound(format!("session {id} not found")));
        }

        // `active` only describes runtimes owned by this Registry instance. A
        // different server process (or another Registry in the same process)
        // may still have the session open and own the advisory file lock. Take
        // the lease here, after any locally owned runtime has shut down, so the
        // destructive operation is protected by the same cross-process gate as
        // open(). Keep the file handle alive through remove_dir_all: releasing
        // it before deletion would introduce a lock-to-delete TOCTOU window.
        let _delete_lease =
            SessionLease::acquire(dir.join(LOCK_FILE)).map_err(RegistryError::from_lease)?;
        tokio::task::spawn_blocking(move || fs::remove_dir_all(dir))
            .await
            .map_err(|error| RegistryError::Internal(error.into()))?
            .map_err(|error| RegistryError::Internal(error.into()))?;
        self.generations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&locator);
        self.mount_tables
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&locator);
        self.mount_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&locator);
        Ok(())
    }

    pub fn is_open(&self, id: &str, project: Option<&str>) -> RegistryResult<bool> {
        Ok(self.active_locator(id, project)?.is_some())
    }

    pub fn running(&self, id: &str, project: Option<&str>) -> RegistryResult<bool> {
        let locator = self.active_locator(id, project)?;
        Ok(locator
            .and_then(|locator| {
                // Pure-read status: recover a poisoned lock instead of
                // panicking the request path.
                let guard = self
                    .active
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.get(&locator).map(|a| a.runtime.running())
            })
            .unwrap_or(false))
    }

    /// 是否有任何已打开会话正在执行一轮。
    ///
    /// 宿主用它决定是否申请长时任务：没有活跃工作时不应占用后台配额，
    /// 也不该在通知栏挂着“正在运行”。
    pub fn has_running_sessions(&self) -> bool {
        let guard = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.values().any(|session| session.runtime.running())
    }

    /// 返回当前正在执行一轮的已打开会话 ID 列表，供宿主切后台时初始化通知基线。
    pub fn running_session_ids(&self) -> Vec<String> {
        let guard = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .iter()
            .filter(|(_, session)| session.runtime.running())
            .map(|(locator, _)| locator.id.clone())
            .collect()
    }

    pub fn closed_session_ids(&self) -> Vec<(String, String)> {
        let guard = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .iter()
            .filter(|(_, session)| session.runtime.closed())
            .map(|(locator, _)| (locator.id.clone(), locator.project_key.clone()))
            .collect()
    }

    pub fn idle_session_ids(&self, minimum_idle: Duration) -> Vec<(String, String)> {
        let guard = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .iter()
            .filter(|(_, session)| {
                session
                    .runtime
                    .idle_for()
                    .is_some_and(|idle| idle >= minimum_idle)
            })
            .map(|(locator, _)| (locator.id.clone(), locator.project_key.clone()))
            .collect()
    }

    pub async fn shutdown_all(&self) -> Result<()> {
        let ids = self
            .lock_active_state()?
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let results = futures::future::join_all(
            ids.iter()
                .map(|locator| self.close(&locator.id, Some(&locator.project_key))),
        )
        .await;
        #[cfg(feature = "mcp-http")]
        {
            let _reload_guard = self.mcp_reload_lock.lock().await;
            self.mcp_closed
                .store(true, std::sync::atomic::Ordering::Release);
            let hub = self
                .mcp_hub
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(hub) = hub {
                hub.shutdown(Duration::from_secs(2)).await;
            }
        }
        let errors = ids
            .into_iter()
            .zip(results)
            .filter_map(|(locator, result)| {
                result
                    .err()
                    .map(|error| format!("{}: {error:#}", locator.id))
            })
            .collect::<Vec<_>>();
        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("failed to close sessions: {}", errors.join("; "))
        }
    }
}

fn session_title_from_dir(dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(dir.join("session.json")).ok()?;
    let meta: SessionMetadata = serde_json::from_str(&raw).ok()?;
    meta.title
        .as_deref()
        .or(meta.alias.as_deref())
        .or(meta.first_prompt.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}
