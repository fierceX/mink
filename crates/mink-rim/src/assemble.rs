//! Declarative startup assembly (`RimProfile -> RimBundle -> Patch`) and
//! scoped runtime hook binding (`RimSession`).

use crate::scope::{Disposer, Scope, ScopeSegmentError};
use crate::seat::{SeatError, SeatHub};
use anyhow::{Context, bail};
use mink::runtime::tools::{ModelRequestHook, ToolExecutionGate, ToolOutputFilter};
use mink::runtime::{AgentOptions, AgentRuntime, AgentRuntimeHandle, SessionEventSink};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

fn default_true() -> bool {
    true
}

/// Declarative activation profile assembling bundles and seat overrides.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RimProfile {
    pub name: String,
    #[serde(default)]
    pub bundles: Vec<BundleActivation>,
    #[serde(default)]
    pub seat_overrides: BTreeMap<String, String>,
}

/// One bundle entry inside a [`RimProfile`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BundleActivation {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub patch: serde_json::Value,
}

/// Context handed to [`RimBundle::install`] during pre-start profile assembly.
pub struct RimInstallContext<'a> {
    options: &'a mut AgentOptions,
    scope: Arc<Scope>,
    seats: &'a Arc<SeatHub>,
    seat_overrides: &'a BTreeMap<String, String>,
}

impl<'a> RimInstallContext<'a> {
    pub fn options(&mut self) -> &mut AgentOptions {
        self.options
    }

    pub fn scope(&self) -> &Arc<Scope> {
        &self.scope
    }

    pub fn seats(&self) -> &Arc<SeatHub> {
        self.seats
    }

    pub fn seat_override(&self, seat: &str) -> Option<&str> {
        self.seat_overrides.get(seat).map(String::as_str)
    }

    pub fn push_disposer(&self, label: impl Into<String>, disposer: Disposer) {
        self.scope.push_labeled(label, disposer);
    }

    /// Register a typed capability provider on `seat` bound to this bundle's
    /// lifecycle [`Scope`].
    pub fn register_seat_provider<P: ?Sized + Send + Sync + 'static>(
        &self,
        seat: &'static str,
        id: impl Into<String>,
        provider: Arc<P>,
        available: impl Fn(&P) -> bool + Send + Sync + 'static,
    ) -> Result<(), SeatError> {
        self.seats
            .registry::<P>(seat)
            .register_in(&self.scope, id, provider, available)
    }
}

/// Context handed to [`RimBundle::post_start`] once [`AgentRuntime`] has started.
pub struct RimPostStartContext<'a> {
    session: &'a RimSession,
    scope: Arc<Scope>,
}

impl<'a> RimPostStartContext<'a> {
    pub fn session(&self) -> &RimSession {
        self.session
    }

    pub fn handle(&self) -> &AgentRuntimeHandle {
        self.session.handle()
    }

    pub fn scope(&self) -> &Arc<Scope> {
        &self.scope
    }

    pub fn seats(&self) -> &Arc<SeatHub> {
        self.session.seats()
    }

    pub fn seat_override(&self, seat: &str) -> Option<&str> {
        self.session.seat_overrides.get(seat).map(String::as_str)
    }

    pub fn push_disposer(&self, label: impl Into<String>, disposer: Disposer) {
        self.scope.push_labeled(label, disposer);
    }

    /// Register a typed capability provider on `seat` bound to this bundle's
    /// lifecycle [`Scope`].
    pub fn register_seat_provider<P: ?Sized + Send + Sync + 'static>(
        &self,
        seat: &'static str,
        id: impl Into<String>,
        provider: Arc<P>,
        available: impl Fn(&P) -> bool + Send + Sync + 'static,
    ) -> Result<(), SeatError> {
        self.session
            .seats()
            .registry::<P>(seat)
            .register_in(&self.scope, id, provider, available)
    }
}

/// Composable domain or cross-cutting bundle supporting async pre-start
/// installation and optional post-start attachment to a live [`AgentRuntime`].
#[async_trait::async_trait]
pub trait RimBundle: Send + Sync {
    fn id(&self) -> &'static str;

    /// Pre-start phase: asynchronously connect external services, install tools/hooks/seats,
    /// and attach cleanup disposers onto `ctx.scope()`.
    async fn install(
        &self,
        ctx: &mut RimInstallContext<'_>,
        patch: &serde_json::Value,
    ) -> anyhow::Result<()>;

    /// Post-start phase: attach extensions that require a live [`AgentRuntimeHandle`]
    /// (such as `GoalEngine::attach` or scoped [`RimSession`] hooks).
    async fn post_start(
        &self,
        _ctx: &mut RimPostStartContext<'_>,
        _patch: &serde_json::Value,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

type InstalledBundle = (Arc<dyn RimBundle>, Arc<Scope>, serde_json::Value);

/// Startup assembler for [`RimProfile`]s with ownership-consuming atomic LIFO
/// async rollback on failure.
#[derive(Default)]
pub struct RuntimeAssembler {
    bundles: HashMap<String, Arc<dyn RimBundle>>,
}

impl RuntimeAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_bundle(mut self, bundle: Arc<dyn RimBundle>) -> Self {
        self.add_bundle(bundle);
        self
    }

    pub fn add_bundle(&mut self, bundle: Arc<dyn RimBundle>) {
        self.bundles.insert(bundle.id().to_string(), bundle);
    }

    /// Consume `options`, install enabled bundles from `profile`, and bind the
    /// created root [`Scope`] to runtime closing and teardown.
    ///
    /// On any failure, already-installed disposers are rolled back in strict LIFO
    /// async order and `options` is dropped before returning `Err`.
    ///
    /// Note: when any bundle registers an async disposer (`Disposer::async_fn`),
    /// callers should prefer [`RuntimeAssembler::start_runtime`] +
    /// [`RimSession::shutdown`] (or explicitly await `root_scope.dispose_async()`
    /// after `runtime.shutdown().await`), because `AgentRuntime`'s synchronous
    /// teardown fallback invokes [`Scope::dispose`], which runs async disposers
    /// only on a best-effort detached task.
    pub async fn assemble_options(
        &self,
        profile: &RimProfile,
        options: AgentOptions,
    ) -> anyhow::Result<(AgentOptions, Arc<Scope>)> {
        let seats = Arc::new(SeatHub::new());
        self.assemble_options_with_seats(profile, options, seats)
            .await
    }

    /// Consume `options` and assemble `profile` against a caller-supplied
    /// [`SeatHub`] (for example, a process-shared hub hosting multi-session
    /// capabilities).
    ///
    /// Note: when any bundle registers an async disposer (`Disposer::async_fn`),
    /// callers should prefer [`RuntimeAssembler::start_runtime_with_seats`] +
    /// [`RimSession::shutdown`] (or explicitly await `root_scope.dispose_async()`
    /// after `runtime.shutdown().await`), because `AgentRuntime`'s synchronous
    /// teardown fallback invokes [`Scope::dispose`], which runs async disposers
    /// only on a best-effort detached task.
    pub async fn assemble_options_with_seats(
        &self,
        profile: &RimProfile,
        options: AgentOptions,
        seats: Arc<SeatHub>,
    ) -> anyhow::Result<(AgentOptions, Arc<Scope>)> {
        let (options, root_scope, _) = self
            .assemble_options_internal(profile, options, &seats)
            .await?;
        Ok((options, root_scope))
    }

    async fn assemble_options_internal(
        &self,
        profile: &RimProfile,
        mut options: AgentOptions,
        seats: &Arc<SeatHub>,
    ) -> anyhow::Result<(AgentOptions, Arc<Scope>, Vec<InstalledBundle>)> {
        let root_scope = Scope::root();
        let bundles_root = root_scope.fork("bundle");
        let mut seen_enabled = HashSet::new();
        let mut installed = Vec::new();
        for activation in &profile.bundles {
            if !activation.enabled {
                continue;
            }
            if !seen_enabled.insert(activation.id.as_str()) {
                let report = root_scope.dispose_async().await;
                drop(options);
                return Err(merge_dispose_report(
                    anyhow::anyhow!(
                        "rim profile {:?} enables duplicate bundle {:?}",
                        profile.name,
                        activation.id
                    ),
                    report,
                ));
            }
            let Some(bundle) = self.bundles.get(&activation.id) else {
                let report = root_scope.dispose_async().await;
                drop(options);
                return Err(merge_dispose_report(
                    anyhow::anyhow!(
                        "rim profile {:?} references unknown bundle {:?}",
                        profile.name,
                        activation.id
                    ),
                    report,
                ));
            };
            let bundle_scope = match bundles_root.try_fork(bundle.id()) {
                Ok(scope) => scope,
                Err(error) => {
                    let report = root_scope.dispose_async().await;
                    drop(options);
                    return Err(merge_dispose_report(error.into(), report));
                }
            };
            let mut ctx = RimInstallContext {
                options: &mut options,
                scope: Arc::clone(&bundle_scope),
                seats,
                seat_overrides: &profile.seat_overrides,
            };
            if let Err(error) = bundle
                .install(&mut ctx, &activation.patch)
                .await
                .with_context(|| {
                    format!(
                        "failed to install bundle {:?} in rim profile {:?}",
                        activation.id, profile.name
                    )
                })
            {
                let report = root_scope.dispose_async().await;
                drop(options);
                return Err(merge_dispose_report(error, report));
            }
            installed.push((Arc::clone(bundle), bundle_scope, activation.patch.clone()));
        }
        let scope_for_close = Arc::clone(&root_scope);
        options.add_on_closing("mink-rim:close-root-scope", move || {
            scope_for_close.close();
        });
        let scope_for_teardown = Arc::clone(&root_scope);
        options.add_teardown("mink-rim:root-scope", move || {
            if !scope_for_teardown.is_sync_teardown_deferred() {
                scope_for_teardown.dispose();
            }
        });
        Ok((options, root_scope, installed))
    }

    /// Assemble `profile` into `options`, start [`AgentRuntime`], and run each
    /// enabled bundle's [`RimBundle::post_start`] hook.
    pub async fn start_runtime(
        &self,
        profile: &RimProfile,
        options: AgentOptions,
    ) -> anyhow::Result<(AgentRuntime, RimSession)> {
        self.start_runtime_with_seats(profile, options, Arc::new(SeatHub::new()))
            .await
    }

    /// Assemble `profile` with a shared [`SeatHub`], start [`AgentRuntime`], and
    /// run [`RimBundle::post_start`] hooks.
    ///
    /// If runtime startup or any `post_start` hook fails, shuts down the runtime
    /// (if started) and awaits full LIFO async rollback of the root [`Scope`].
    /// Shared seats registered on caller-owned scopes are left intact.
    pub async fn start_runtime_with_seats(
        &self,
        profile: &RimProfile,
        options: AgentOptions,
        shared_seats: Arc<SeatHub>,
    ) -> anyhow::Result<(AgentRuntime, RimSession)> {
        let (options, root_scope, installed) = self
            .assemble_options_internal(profile, options, &shared_seats)
            .await?;
        let defer_guard = DeferSyncTeardownGuard::new(&root_scope);
        let runtime = match AgentRuntime::start(options).await {
            Ok(runtime) => runtime,
            Err(error) => {
                let report = root_scope.dispose_async().await;
                defer_guard.disarm();
                return Err(merge_dispose_report(error.into(), report));
            }
        };
        let session = RimSession::new(runtime.handle(), Arc::clone(&root_scope))
            .with_seats(shared_seats, profile.seat_overrides.clone());
        for (bundle, bundle_scope, patch) in installed {
            let bundle_id = bundle.id();
            let mut post_ctx = RimPostStartContext {
                session: &session,
                scope: bundle_scope,
            };
            if let Err(error) = bundle
                .post_start(&mut post_ctx, &patch)
                .await
                .with_context(|| {
                    format!(
                        "failed post_start for bundle {:?} in rim profile {:?}",
                        bundle_id, profile.name
                    )
                })
            {
                let shutdown_err = runtime.shutdown().await.err();
                let report = root_scope.dispose_async().await;
                defer_guard.disarm();
                let err = match shutdown_err {
                    Some(shutdown_err) => error.context(format!(
                        "runtime shutdown after post_start failure: {shutdown_err}"
                    )),
                    None => error,
                };
                return Err(merge_dispose_report(err, report));
            }
        }
        defer_guard.disarm();
        Ok((runtime, session))
    }
}

struct DeferSyncTeardownGuard<'a> {
    scope: &'a Scope,
    armed: bool,
}

impl<'a> DeferSyncTeardownGuard<'a> {
    fn new(scope: &'a Scope) -> Self {
        scope.set_defer_sync_teardown(true);
        Self { scope, armed: true }
    }

    fn disarm(mut self) {
        self.armed = false;
        self.scope.set_defer_sync_teardown(false);
    }
}

impl Drop for DeferSyncTeardownGuard<'_> {
    fn drop(&mut self) {
        self.scope.set_defer_sync_teardown(false);
        if self.armed {
            self.scope.dispose();
        }
    }
}

fn merge_dispose_report(err: anyhow::Error, report: crate::scope::DisposeReport) -> anyhow::Error {
    match report.into_result() {
        Ok(()) => err,
        Err(dispose_err) => err.context(format!("rollback disposal errors: {dispose_err}")),
    }
}

/// Live session facade pairing an [`AgentRuntimeHandle`] with a rim [`Scope`]
/// tree and [`SeatHub`] for zero-residual, scope-isolated dynamic extensions.
#[derive(Clone)]
pub struct RimSession {
    handle: AgentRuntimeHandle,
    root_scope: Arc<Scope>,
    primary_scope: Arc<Scope>,
    subagents_scope: Arc<Scope>,
    seats: Arc<SeatHub>,
    seat_overrides: BTreeMap<String, String>,
}

impl RimSession {
    pub fn new(handle: AgentRuntimeHandle, root_scope: Arc<Scope>) -> Self {
        let primary_scope = root_scope.fork("primary");
        let subagents_scope = root_scope.fork("subagent");
        Self {
            handle,
            root_scope,
            primary_scope,
            subagents_scope,
            seats: Arc::new(SeatHub::new()),
            seat_overrides: BTreeMap::new(),
        }
    }

    pub fn with_seats(
        mut self,
        seats: Arc<SeatHub>,
        seat_overrides: BTreeMap<String, String>,
    ) -> Self {
        self.seats = seats;
        self.seat_overrides = seat_overrides;
        self
    }

    pub fn handle(&self) -> &AgentRuntimeHandle {
        &self.handle
    }

    /// Session-wide root scope (`""`); hooks attached here apply across the
    /// primary agent and all inherited sub-agents.
    pub fn root_scope(&self) -> &Arc<Scope> {
        &self.root_scope
    }

    /// Primary-agent scope (`"primary"`); hooks attached here or in child
    /// scopes forked via [`RimSession::fork_scope`] apply to the primary agent
    /// without bleeding into delegated sub-agents.
    pub fn primary_scope(&self) -> &Arc<Scope> {
        &self.primary_scope
    }

    /// Fork a primary-agent child scope (`"primary/<segment>"`).
    ///
    /// Panics if `segment` is empty or contains `'/'`.
    pub fn fork_scope(&self, segment: &str) -> Arc<Scope> {
        self.primary_scope.fork(segment)
    }

    /// Fallibly fork a primary-agent child scope (`"primary/<segment>"`).
    pub fn try_fork_scope(&self, segment: &str) -> Result<Arc<Scope>, ScopeSegmentError> {
        self.primary_scope.try_fork(segment)
    }

    /// Fallibly fork a scope isolated to one delegated sub-agent
    /// (`"subagent/<sub_session_id>"`) and its nested descendants.
    pub fn try_fork_subagent_scope(
        &self,
        sub_session_id: &str,
    ) -> Result<Arc<Scope>, ScopeSegmentError> {
        self.subagents_scope.try_fork(sub_session_id)
    }

    pub fn seats(&self) -> &Arc<SeatHub> {
        &self.seats
    }

    /// Resolve a typed capability provider on `seat`, honoring
    /// [`RimProfile::seat_overrides`] for this session.
    pub fn resolve_seat<P: ?Sized + Send + Sync + 'static>(
        &self,
        seat: &'static str,
    ) -> Result<Arc<P>, SeatError> {
        let configured = self.seat_overrides.get(seat).map(String::as_str);
        self.seats.resolve::<P>(seat, configured)
    }

    pub fn attach_session_event_sink(
        &self,
        scope: &Scope,
        label: impl Into<String>,
        sink: Arc<dyn SessionEventSink>,
    ) -> bool {
        if self.handle.ext().is_closing() || scope.is_closing() || scope.is_disposed() {
            return false;
        }
        let guard = self
            .handle
            .ext()
            .register_session_event_sink_scoped(scope.path(), sink);
        scope.try_push_labeled(label, Disposer::from(guard))
    }

    pub fn attach_tool_execution_gate(
        &self,
        scope: &Scope,
        label: impl Into<String>,
        gate: Arc<dyn ToolExecutionGate>,
    ) -> bool {
        if self.handle.ext().is_closing() || scope.is_closing() || scope.is_disposed() {
            return false;
        }
        let guard = self
            .handle
            .ext()
            .register_tool_execution_gate_scoped(scope.path(), gate);
        scope.try_push_labeled(label, Disposer::from(guard))
    }

    pub fn attach_tool_output_filter(
        &self,
        scope: &Scope,
        label: impl Into<String>,
        filter: Arc<dyn ToolOutputFilter>,
    ) -> bool {
        if self.handle.ext().is_closing() || scope.is_closing() || scope.is_disposed() {
            return false;
        }
        let guard = self
            .handle
            .ext()
            .register_tool_output_filter_scoped(scope.path(), filter);
        scope.try_push_labeled(label, Disposer::from(guard))
    }

    pub fn attach_model_request_hook(
        &self,
        scope: &Scope,
        label: impl Into<String>,
        hook: Arc<dyn ModelRequestHook>,
    ) -> bool {
        if self.handle.ext().is_closing() || scope.is_closing() || scope.is_disposed() {
            return false;
        }
        let guard = self
            .handle
            .ext()
            .register_model_request_hook_scoped(scope.path(), hook);
        scope.try_push_labeled(label, Disposer::from(guard))
    }

    /// Gracefully shut down `runtime` and await full LIFO async disposal of the
    /// session's root [`Scope`] using [`Scope::DEFAULT_DISPOSER_TIMEOUT`].
    pub async fn shutdown(self, runtime: AgentRuntime) -> anyhow::Result<()> {
        self.shutdown_with_timeout(runtime, Some(Scope::DEFAULT_DISPOSER_TIMEOUT))
            .await
    }

    /// Gracefully shut down `runtime` and await full LIFO async disposal of the
    /// session's root [`Scope`] with an explicit per-disposer timeout.
    pub async fn shutdown_with_timeout(
        self,
        runtime: AgentRuntime,
        per_disposer_timeout: Option<Duration>,
    ) -> anyhow::Result<()> {
        let defer_guard = DeferSyncTeardownGuard::new(&self.root_scope);
        let runtime_result = runtime.shutdown().await;
        let dispose_result = self
            .root_scope
            .dispose_async_with_timeout(per_disposer_timeout)
            .await
            .into_result();
        defer_guard.disarm();
        match (runtime_result, dispose_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(runtime_err), Ok(())) => Err(runtime_err.into()),
            (Ok(()), Err(dispose_err)) => Err(dispose_err),
            (Err(runtime_err), Err(dispose_err)) => {
                bail!(
                    "runtime shutdown failed: {runtime_err}; scope disposal failed: {dispose_err}"
                )
            }
        }
    }
}
