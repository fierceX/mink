use super::*;
pub struct Attempt {
    pub id: String,
    pub number: u64,
    pub retry: u16,
    pub spec: V,
    pub cancel: CancellationToken,
    pub dir: PathBuf,
    pub inputs: Values,
}
/// Named outputs plus driver telemetry for one attempt.
#[derive(Clone, Debug, Default)]
pub struct ExecuteResult {
    pub outputs: Values,
    pub metrics: Values,
}
impl ExecuteResult {
    pub fn outputs(outputs: Values) -> Self {
        Self {
            outputs,
            metrics: Map::new(),
        }
    }
    pub fn with_metrics(mut self, metrics: Values) -> Self {
        self.metrics = metrics;
        self
    }
}
impl From<Values> for ExecuteResult {
    fn from(outputs: Values) -> Self {
        Self::outputs(outputs)
    }
}
#[async_trait]
pub trait Driver: Send + Sync {
    /// Allow a host to verify outputs managed outside the content store.
    fn reusable(&self, _action: &str, _spec: &V, _inputs: &Values, _outputs: &Values) -> bool {
        true
    }

    fn validate(&self, _action: &str, _spec: &V) -> Result<()> {
        Ok(())
    }
    fn fingerprint(&self, action: &str, spec: &V) -> Result<String>;
    async fn execute(&self, action: &str, attempt: Attempt) -> Result<ExecuteResult>;
}

/// Exact names take precedence over the longest matching prefix.
#[derive(Default)]
pub struct CompositeDriver {
    exact: Map<String, Box<dyn Driver>>,
    prefixes: Map<String, Box<dyn Driver>>,
}
impl CompositeDriver {
    pub fn register(mut self, name: &str, driver: impl Driver + 'static) -> Self {
        self.exact.insert(name.into(), Box::new(driver));
        self
    }
    pub fn prefix(mut self, name: &str, driver: impl Driver + 'static) -> Self {
        self.prefixes.insert(name.into(), Box::new(driver));
        self
    }
    fn resolve(&self, a: &str) -> Result<&dyn Driver> {
        self.exact
            .get(a)
            .or_else(|| {
                self.prefixes
                    .iter()
                    .filter(|(p, _)| a.starts_with(p.as_str()))
                    .max_by_key(|(p, _)| p.len())
                    .map(|(_, d)| d)
            })
            .map(Box::as_ref)
            .context("unregistered action")
    }
}
#[async_trait]
impl Driver for CompositeDriver {
    fn validate(&self, a: &str, s: &V) -> Result<()> {
        self.resolve(a)?.validate(a, s)
    }
    fn fingerprint(&self, a: &str, s: &V) -> Result<String> {
        self.resolve(a)?.fingerprint(a, s)
    }
    fn reusable(&self, a: &str, s: &V, i: &Values, o: &Values) -> bool {
        self.resolve(a).is_ok_and(|d| d.reusable(a, s, i, o))
    }
    async fn execute(&self, a: &str, r: Attempt) -> Result<ExecuteResult> {
        self.resolve(a)?.execute(a, r).await
    }
}
/// Resolve `path` below `root`, rejecting absolute paths, `..` and symlinked
/// components. Drivers must not follow host links into private state.
#[cfg(any(feature = "mink", feature = "command"))]
pub(super) fn confined(root: &Path, path: &str) -> Result<PathBuf> {
    let path = Path::new(path);
    ensure!(
        path.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
            && !path.as_os_str().is_empty(),
        "expected relative path"
    );
    let mut dest = root.to_path_buf();
    for c in path.components() {
        dest.push(c);
        match dest.symlink_metadata() {
            Ok(m) => ensure!(!m.is_symlink(), "symlink in path"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(dest)
}

#[cfg(feature = "command")]
mod command;
#[cfg(feature = "command")]
pub use command::*;
#[cfg(feature = "mink")]
mod mink;
#[cfg(feature = "mink")]
pub use mink::*;
