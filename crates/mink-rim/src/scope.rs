//! Hierarchical reversible disposer scopes (`Scope` / `Disposer` / `ScopeGuard`).

pub use mink::runtime::ext::scopes_related;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// Validation error returned by [`Scope::try_fork`] when a segment is empty
/// or contains `'/'`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeSegmentError {
    pub segment: String,
}

impl fmt::Display for ScopeSegmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SCOPE_SEGMENT_INVALID: scope segment {:?} must be non-empty and must not contain '/'",
            self.segment
        )
    }
}

impl std::error::Error for ScopeSegmentError {}

/// Single failure recorded during [`Scope::dispose_async`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisposeError {
    pub scope_path: String,
    pub label: String,
    pub message: String,
    pub timed_out: bool,
}

impl fmt::Display for DisposeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = if self.timed_out {
            "timed out"
        } else {
            "failed"
        };
        write!(
            f,
            "scope `{}` disposer `{}` {kind}: {}",
            self.scope_path, self.label, self.message
        )
    }
}

impl std::error::Error for DisposeError {}

/// Aggregated non-short-circuiting result of [`Scope::dispose_async`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DisposeReport {
    pub errors: Vec<DisposeError>,
}

impl DisposeReport {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    pub fn into_result(self) -> anyhow::Result<()> {
        if self.errors.is_empty() {
            return Ok(());
        }
        let summary = self
            .errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        anyhow::bail!(
            "scope disposal recorded {} error(s): {summary}",
            self.errors.len()
        )
    }
}

type AsyncDisposeFn =
    Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send>;

enum DisposerInner {
    Sync(Box<dyn FnOnce() + Send>),
    Async(AsyncDisposeFn),
}

/// Single-use reversible cleanup action supporting both synchronous and
/// asynchronous disposal.
///
/// `Drop` does not execute the cleanup action; ownership is normally handed to
/// a [`Scope`] (or executed explicitly via [`Disposer::dispose`] /
/// [`Disposer::dispose_async`]).
pub struct Disposer(Option<DisposerInner>);

impl Disposer {
    /// Wrap a synchronous cleanup closure.
    pub fn sync(f: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(DisposerInner::Sync(Box::new(f))))
    }

    /// Alias for [`Disposer::sync`].
    pub fn new(f: impl FnOnce() + Send + 'static) -> Self {
        Self::sync(f)
    }

    /// Wrap an asynchronous cleanup factory returning a `Future<Output = anyhow::Result<()>>`.
    pub fn async_fn<F, Fut>(f: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        Self(Some(DisposerInner::Async(Box::new(move || Box::pin(f())))))
    }

    pub fn noop() -> Self {
        Self(None)
    }

    /// Synchronously run this disposer. If this disposer is async, spawns it
    /// best-effort on the current Tokio runtime (if any) without blocking.
    /// Prefer [`Disposer::dispose_async`] / [`Scope::dispose_async`] for async cleanup.
    pub fn dispose(mut self) {
        match self.0.take() {
            Some(DisposerInner::Sync(f)) => f(),
            Some(DisposerInner::Async(f)) => {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let fut = f();
                    handle.spawn(async move {
                        let _ = fut.await;
                    });
                }
            }
            None => {}
        }
    }

    /// Execute this disposer asynchronously without a timeout.
    pub async fn dispose_async(self) -> anyhow::Result<()> {
        match self.dispose_async_with_timeout(None).await {
            Ok(()) => Ok(()),
            Err((message, _)) => Err(anyhow::anyhow!(message)),
        }
    }

    async fn dispose_async_with_timeout(
        mut self,
        timeout: Option<Duration>,
    ) -> Result<(), (String, bool)> {
        match self.0.take() {
            None => Ok(()),
            Some(DisposerInner::Sync(f)) => {
                f();
                Ok(())
            }
            Some(DisposerInner::Async(f)) => {
                let fut = f();
                match timeout {
                    Some(dur) => match tokio::time::timeout(dur, fut).await {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(err)) => Err((format!("{err:#}"), false)),
                        Err(_) => Err((format!("disposer timed out after {dur:?}"), true)),
                    },
                    None => fut.await.map_err(|err| (format!("{err:#}"), false)),
                }
            }
        }
    }
}

impl From<mink::runtime::ext::RegistrationGuard> for Disposer {
    fn from(guard: mink::runtime::ext::RegistrationGuard) -> Self {
        Self::sync(move || guard.unregister())
    }
}

enum ScopeAction {
    Disposer(Disposer),
    ChildScope(Arc<Scope>),
}

impl ScopeAction {
    fn dispose_sync(self) {
        match self {
            Self::Disposer(disposer) => disposer.dispose(),
            Self::ChildScope(child) => child.dispose(),
        }
    }
}

struct ScopeEntry {
    label: String,
    action: ScopeAction,
    spent_when: Option<Arc<AtomicBool>>,
}

/// Hierarchical lifecycle container whose state advances monotonically:
/// `Live -> Closing -> Disposed`.
pub struct Scope {
    path: Arc<str>,
    items: Mutex<Vec<ScopeEntry>>,
    children: Mutex<Vec<Weak<Scope>>>,
    closing: AtomicBool,
    disposed: Arc<AtomicBool>,
    defer_sync_teardown: AtomicBool,
}

impl Scope {
    pub const DEFAULT_DISPOSER_TIMEOUT: Duration = Duration::from_secs(30);

    /// Create a root scope (`""`).
    pub fn root() -> Arc<Self> {
        Arc::new(Self {
            path: Arc::from(""),
            items: Mutex::new(Vec::new()),
            children: Mutex::new(Vec::new()),
            closing: AtomicBool::new(false),
            disposed: Arc::new(AtomicBool::new(false)),
            defer_sync_teardown: AtomicBool::new(false),
        })
    }

    pub(crate) fn set_defer_sync_teardown(&self, defer: bool) {
        self.defer_sync_teardown.store(defer, Ordering::SeqCst);
    }

    pub(crate) fn is_sync_teardown_deferred(&self) -> bool {
        self.defer_sync_teardown.load(Ordering::SeqCst)
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    pub fn is_disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    /// Fallibly fork a child scope under `segment`, returning
    /// [`ScopeSegmentError`] when `segment` is empty or contains `'/'`.
    pub fn try_fork(self: &Arc<Self>, segment: &str) -> Result<Arc<Self>, ScopeSegmentError> {
        if segment.is_empty() || segment.contains('/') {
            return Err(ScopeSegmentError {
                segment: segment.to_string(),
            });
        }
        let child_path: Arc<str> = if self.path.is_empty() {
            Arc::from(segment)
        } else {
            Arc::from(format!("{}/{}", self.path, segment))
        };
        let child = Arc::new(Self {
            path: child_path,
            items: Mutex::new(Vec::new()),
            children: Mutex::new(Vec::new()),
            closing: AtomicBool::new(self.is_closing()),
            disposed: Arc::new(AtomicBool::new(false)),
            defer_sync_teardown: AtomicBool::new(false),
        });
        let child_for_dispose = Arc::clone(&child);
        let spent_when = Arc::clone(&child.disposed);
        let entry = ScopeEntry {
            label: format!("child:{}", child.path),
            action: ScopeAction::ChildScope(child_for_dispose),
            spent_when: Some(spent_when),
        };
        let immediate = {
            let mut children = self
                .children
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            children.retain(|weak| weak.strong_count() > 0);
            children.push(Arc::downgrade(&child));
            drop(children);

            // Re-check `self.is_closing()` after registering into `children` so a
            // concurrent `parent.close()` can never miss this new child.
            if self.is_closing() {
                child.close();
            }

            let mut items = self.items.lock().unwrap_or_else(|error| error.into_inner());
            prune_spent(&mut items);
            if self.disposed.load(Ordering::SeqCst) {
                Some(entry.action)
            } else {
                items.push(entry);
                None
            }
        };
        if let Some(action) = immediate {
            action.dispose_sync();
        }
        Ok(child)
    }

    /// Fork a child scope under `segment`.
    ///
    /// Panics if `segment` is empty or contains `'/'`. Prefer
    /// [`Scope::try_fork`] when `segment` comes from external/untrusted input.
    pub fn fork(self: &Arc<Self>, segment: &str) -> Arc<Self> {
        self.try_fork(segment)
            .expect("scope segment must be non-empty and must not contain '/'")
    }

    fn try_push_inner(&self, label: String, disposer: Disposer) -> Option<Disposer> {
        let mut items = self.items.lock().unwrap_or_else(|error| error.into_inner());
        prune_spent(&mut items);
        if self.closing.load(Ordering::SeqCst) || self.disposed.load(Ordering::SeqCst) {
            Some(disposer)
        } else {
            items.push(ScopeEntry {
                label,
                action: ScopeAction::Disposer(disposer),
                spent_when: None,
            });
            None
        }
    }

    fn push_inner(&self, label: String, disposer: Disposer) -> Option<Disposer> {
        let mut items = self.items.lock().unwrap_or_else(|error| error.into_inner());
        prune_spent(&mut items);
        if self.disposed.load(Ordering::SeqCst) {
            Some(disposer)
        } else {
            items.push(ScopeEntry {
                label,
                action: ScopeAction::Disposer(disposer),
                spent_when: None,
            });
            None
        }
    }

    /// Atomically attach `disposer` only if this scope is still live (neither
    /// `closing` nor `disposed`). If closing/disposed, executes `disposer`
    /// immediately outside locks and returns `false`.
    pub fn try_push_labeled(&self, label: impl Into<String>, disposer: Disposer) -> bool {
        if let Some(disposer) = self.try_push_inner(label.into(), disposer) {
            disposer.dispose();
            return false;
        }
        true
    }

    /// Async variant of [`Scope::try_push_labeled`], awaiting immediate disposal
    /// if the scope is already closing or disposed.
    pub async fn try_push_labeled_async(
        &self,
        label: impl Into<String>,
        disposer: Disposer,
    ) -> (bool, DisposeReport) {
        let label = label.into();
        if let Some(disposer) = self.try_push_inner(label.clone(), disposer) {
            let mut report = DisposeReport::default();
            if let Err((message, timed_out)) = disposer
                .dispose_async_with_timeout(Some(Self::DEFAULT_DISPOSER_TIMEOUT))
                .await
            {
                report.errors.push(DisposeError {
                    scope_path: self.path.to_string(),
                    label,
                    message,
                    timed_out,
                });
            }
            return (false, report);
        }
        (true, DisposeReport::default())
    }

    /// Push a labeled disposer into this scope. If the scope is already
    /// disposed, the disposer runs immediately outside any lock.
    pub fn push_labeled(&self, label: impl Into<String>, disposer: Disposer) {
        if let Some(disposer) = self.push_inner(label.into(), disposer) {
            disposer.dispose();
        }
    }

    /// Async variant of [`Scope::push_labeled`], awaiting immediate disposal if
    /// the scope is already disposed.
    pub async fn push_labeled_async(
        &self,
        label: impl Into<String>,
        disposer: Disposer,
    ) -> DisposeReport {
        let label = label.into();
        let mut report = DisposeReport::default();
        if let Some(disposer) = self.push_inner(label.clone(), disposer)
            && let Err((message, timed_out)) = disposer
                .dispose_async_with_timeout(Some(Self::DEFAULT_DISPOSER_TIMEOUT))
                .await
        {
            report.errors.push(DisposeError {
                scope_path: self.path.to_string(),
                label,
                message,
                timed_out,
            });
        }
        report
    }

    /// Recursively mark this scope and all live descendants as `closing`.
    pub fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        let live_children: Vec<Arc<Scope>> = {
            let mut children = self
                .children
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            children.retain(|weak| weak.strong_count() > 0);
            children.iter().filter_map(Weak::upgrade).collect()
        };
        for child in live_children {
            child.close();
        }
    }

    fn take_entries_for_dispose(&self) -> Option<Vec<ScopeEntry>> {
        self.closing.store(true, Ordering::SeqCst);
        if self.disposed.swap(true, Ordering::SeqCst) {
            return None;
        }
        let entries = {
            let mut items = self.items.lock().unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut *items)
        };
        self.children
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        Some(entries)
    }

    /// Idempotently dispose this scope and all attached disposers in strict
    /// LIFO order outside any lock.
    pub fn dispose(&self) {
        let Some(entries) = self.take_entries_for_dispose() else {
            return;
        };
        for entry in entries.into_iter().rev() {
            entry.action.dispose_sync();
        }
    }

    /// Idempotently dispose this scope and all child scopes / disposers in
    /// strict LIFO order, using [`Scope::DEFAULT_DISPOSER_TIMEOUT`] per
    /// disposer and continuing through errors/timeouts.
    pub async fn dispose_async(&self) -> DisposeReport {
        self.dispose_async_with_timeout(Some(Self::DEFAULT_DISPOSER_TIMEOUT))
            .await
    }

    /// Idempotently dispose this scope and all child scopes / disposers in
    /// strict LIFO order with an optional per-disposer timeout, recording all
    /// errors without short-circuiting remaining cleanup.
    pub async fn dispose_async_with_timeout(
        &self,
        per_disposer_timeout: Option<Duration>,
    ) -> DisposeReport {
        let mut report = DisposeReport::default();
        let Some(entries) = self.take_entries_for_dispose() else {
            return report;
        };
        for entry in entries.into_iter().rev() {
            match entry.action {
                ScopeAction::ChildScope(child) => {
                    let child_report =
                        Box::pin(child.dispose_async_with_timeout(per_disposer_timeout)).await;
                    report.errors.extend(child_report.errors);
                }
                ScopeAction::Disposer(disposer) => {
                    if let Err((message, timed_out)) = disposer
                        .dispose_async_with_timeout(per_disposer_timeout)
                        .await
                    {
                        report.errors.push(DisposeError {
                            scope_path: self.path.to_string(),
                            label: entry.label,
                            message,
                            timed_out,
                        });
                    }
                }
            }
        }
        report
    }

    pub fn live_labels(&self) -> Vec<String> {
        let mut items = self.items.lock().unwrap_or_else(|error| error.into_inner());
        prune_spent(&mut items);
        items.iter().map(|entry| entry.label.clone()).collect()
    }

    pub fn len(&self) -> usize {
        let mut items = self.items.lock().unwrap_or_else(|error| error.into_inner());
        prune_spent(&mut items);
        items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn prune_spent(items: &mut Vec<ScopeEntry>) {
    items.retain(|entry| {
        !entry
            .spent_when
            .as_ref()
            .is_some_and(|spent| spent.load(Ordering::Acquire))
    });
}

/// RAII guard that disposes the wrapped [`Scope`] on drop.
pub struct ScopeGuard(Arc<Scope>);

impl ScopeGuard {
    pub fn new(scope: Arc<Scope>) -> Self {
        Self(scope)
    }

    pub fn scope(&self) -> &Arc<Scope> {
        &self.0
    }
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        self.0.dispose();
    }
}
