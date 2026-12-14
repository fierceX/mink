use super::*;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};
pub struct Run<'a> {
    pub root: &'a Path,
    pub id: &'a str,
    pub driver: &'a dyn Driver,
    pub concurrency: usize,
    /// Whole-run wall clock budget. `None` or `Some(0)` means unlimited.
    pub deadline_ms: Option<u64>,
    pub observer: Option<Arc<dyn Observer>>,
    pub reset: Set<String>,
    pub retry_confirmed: Set<String>,
}
impl<'a> Run<'a> {
    pub fn new(root: &'a Path, id: &'a str, driver: &'a dyn Driver) -> Self {
        Self {
            root,
            id,
            driver,
            concurrency: 4,
            deadline_ms: None,
            observer: None,
            reset: Set::new(),
            retry_confirmed: Set::new(),
        }
    }
    pub fn with_concurrency(mut self, concurrency: usize) -> Self {
        self.concurrency = concurrency;
        self
    }
    pub fn with_deadline_ms(mut self, deadline_ms: Option<u64>) -> Self {
        self.deadline_ms = deadline_ms;
        self
    }
    pub fn with_observer(mut self, observer: Arc<dyn Observer>) -> Self {
        self.observer = Some(observer);
        self
    }
    pub fn with_reset(mut self, reset: impl IntoIterator<Item = String>) -> Self {
        self.reset = reset.into_iter().collect();
        self
    }
    pub fn with_retry_confirmed(
        mut self,
        retry_confirmed: impl IntoIterator<Item = String>,
    ) -> Self {
        self.retry_confirmed = retry_confirmed.into_iter().collect();
        self
    }
}
struct Runtime<'a> {
    run: Run<'a>,
    journal: Mutex<Journal>,
    slots: Semaphore,
    pools: Map<String, Semaphore>,
    instances: Mutex<Map<String, Instance>>,
    attempts: Mutex<Map<String, Vec<AttemptSummary>>>,
}
impl Runtime<'_> {
    fn notify(&self, event: DagEvent) {
        if let Some(observer) = &self.run.observer {
            observer.on_event(&event);
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceKind {
    Task,
    Graph,
    Map,
    Switch,
    Join,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Succeeded,
    /// At least one task settled successfully but the graph is not complete.
    Partial,
    Failed,
    TimedOut,
}
/// A logical instance in this run. Dependencies are scoped to its containing graph.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Instance {
    pub status: Status,
    pub kind: InstanceKind,
    /// Node identifier inside its own module, without the instance prefix.
    pub node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Map folded identity: `{map_id}.{relative_path}`, identical for every
    /// item of the same logical step. `None` outside a map subtree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_key: Option<String>,
    pub diagnostic: String,
    pub dependencies: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    pub reused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Every attempt this run executed for the instance; empty when reused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<AttemptSummary>,
    /// Driver telemetry of the settling attempt, preserved across reuse.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub metrics: Values,
}
#[derive(Serialize, Debug)]
pub struct Report {
    /// Populated only on the public root report.
    pub run_id: String,
    pub status: RunStatus,
    pub timed_out: bool,
    pub started_at_ms: u64,
    pub finished_at_ms: u64,
    pub duration_ms: u64,
    /// Populated only on the public root report. Nested Map values remain stable.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub instances: Map<String, Instance>,
    pub nodes: Map<String, Outcome>,
    pub outputs: Values,
}
impl Report {
    /// Self contained structured trace: instances plus the edges derived from
    /// their dependencies. Hosts render their own view from this document.
    pub fn to_trace_json(&self) -> V {
        let mut edges = Vec::new();
        for (id, instance) in &self.instances {
            for dependency in &instance.dependencies {
                edges.push(json!({"from": dependency, "to": id}));
            }
        }
        json!({
            "schema": "mink-dag-trace/v1",
            "run_id": self.run_id,
            "status": self.status,
            "timed_out": self.timed_out,
            "started_at_ms": self.started_at_ms,
            "finished_at_ms": self.finished_at_ms,
            "duration_ms": self.duration_ms,
            "instances": self.instances,
            "edges": edges,
        })
    }
}
/// Wall clock span of one settled instance. A task reports its own attempt
/// span; structural nodes report the time spent evaluating them.
fn span(o: &Outcome, started_at_ms: u64, finished_at_ms: u64, duration_ms: u64) -> (u64, u64, u64) {
    match &o.timing {
        Some(t) => (t.started_at_ms, t.finished_at_ms, t.duration_ms),
        None => (started_at_ms, finished_at_ms, duration_ms),
    }
}
/// Fold a map item's instance path back onto its logical step.
fn step(id: &str, map_ctx: Option<(&str, &str)>) -> (Option<String>, Option<String>) {
    let Some((map_id, item_key)) = map_ctx else {
        return (None, None);
    };
    let tag = format!("{map_id}[{item_key}].");
    let relative = id.strip_prefix(&tag).unwrap_or(id);
    (
        Some(format!("{map_id}.{relative}")),
        Some(item_key.to_owned()),
    )
}
impl Plan {
    pub async fn run(&self, run: Run<'_>, inputs: Values) -> Result<Report> {
        self.run_with_cancel(run, inputs, CancellationToken::new())
            .await
    }
    pub async fn run_with_cancel(
        &self,
        run: Run<'_>,
        inputs: Values,
        cancel: CancellationToken,
    ) -> Result<Report> {
        ensure!(
            (1..=Semaphore::MAX_PERMITS).contains(&run.concurrency),
            "capacity"
        );
        let resources = self.pool_sizes()?;
        self.validate_driver(run.driver)?;
        let deadline_ms = run.deadline_ms;
        let rt = Runtime {
            pools: resources
                .into_iter()
                .map(|(k, v)| (k, Semaphore::new(v)))
                .collect(),
            journal: Mutex::new(Journal::open(run.root, run.id)?),
            slots: Semaphore::new(run.concurrency),
            instances: Mutex::default(),
            attempts: Mutex::default(),
            run,
        };
        let run_id = rt.run.id.to_owned();
        let observer = rt.run.observer.clone();
        let cancel = cancel.child_token();
        let deadline_hit = Arc::new(AtomicBool::new(false));
        let timer = deadline_ms.filter(|ms| *ms > 0).map(|ms| {
            let cancel = cancel.clone();
            let hit = deadline_hit.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                hit.store(true, Ordering::SeqCst);
                cancel.cancel();
            })
        });
        let started_at_ms = now_ms();
        let started = Instant::now();
        if let Some(observer) = &observer {
            observer.on_event(&DagEvent::RunStarted {
                run_id: run_id.clone(),
                timestamp_ms: started_at_ms,
            });
        }
        let evaluated = self
            .eval(&rt, String::new(), inputs, cancel, V::Null, None)
            .await;
        if let Some(timer) = timer {
            timer.abort();
        }
        // Nodes that settled before a deadline, cancellation or error must be
        // resumable, so the checkpoint is written unconditionally.
        rt.journal.lock().await.checkpoint()?;
        let mut report = match evaluated {
            Ok(report) => report,
            Err(error) => {
                // Observers must always see a terminal event for a started run.
                if let Some(observer) = &observer {
                    observer.on_event(&DagEvent::RunFinished {
                        run_id,
                        status: RunStatus::Failed,
                        timed_out: deadline_hit.load(Ordering::SeqCst),
                        duration_ms: started.elapsed().as_millis() as u64,
                        timestamp_ms: now_ms(),
                    });
                }
                return Err(error);
            }
        };
        report.instances = rt.instances.into_inner();
        let hit = deadline_hit.load(Ordering::SeqCst);
        let complete = self.complete(&report);
        report.timed_out = hit && !complete;
        report.status = if complete {
            RunStatus::Succeeded
        } else if hit {
            RunStatus::TimedOut
        } else if report
            .instances
            .values()
            .any(|i| i.kind == InstanceKind::Task && i.status == Status::Succeeded)
        {
            RunStatus::Partial
        } else {
            RunStatus::Failed
        };
        report.run_id = run_id.clone();
        report.started_at_ms = started_at_ms;
        report.finished_at_ms = now_ms();
        report.duration_ms = started.elapsed().as_millis() as u64;
        if let Some(observer) = &observer {
            observer.on_event(&DagEvent::RunFinished {
                run_id,
                status: report.status,
                timed_out: report.timed_out,
                duration_ms: report.duration_ms,
                timestamp_ms: report.finished_at_ms,
            });
        }
        Ok(report)
    }
    fn eval<'a>(
        &'a self,
        rt: &'a Runtime<'a>,
        prefix: String,
        inputs: Values,
        cancel: CancellationToken,
        item: V,
        map_ctx: Option<(&'a str, &'a str)>,
    ) -> BoxFuture<'a, Result<Report>> {
        async move {
            for (k, t) in &self.graph.inputs {
                ensure!(inputs.get(k).is_some_and(|v| typed(t, v)), "input {k}");
            }
            let mut deps = self.deps.clone();
            let mut done: Map<String, Outcome> = Map::new();
            let mut ready: Vec<_> = deps
                .iter()
                .filter(|(_, d)| d.is_empty())
                .map(|(k, _)| k.clone())
                .collect();
            let mut active = stream::FuturesUnordered::new();
            loop {
                while let Some(k) = ready.pop() {
                    let n = &self.graph.nodes[&k];
                    let id = format!("{prefix}{k}");
                    let upstream: Map<_, _> = self.deps[&k]
                        .iter()
                        .map(|a| (a.clone(), done[a].clone()))
                        .collect();
                    let args = &inputs;
                    let token = cancel.child_token();
                    let item = &item;
                    active.push(async move {
                        let started_at_ms = now_ms();
                        let started = Instant::now();
                        let work = self.dispatch(
                            rt,
                            &id,
                            n,
                            args,
                            &upstream,
                            token.clone(),
                            item,
                            map_ctx,
                        );
                        tokio::pin!(work);
                        let mut result = if n.timeout_ms > 0 && n.action.is_none() {
                            tokio::select! {
                                r = &mut work => r?,
                                _ = tokio::time::sleep(std::time::Duration::from_millis(n.timeout_ms)) => {
                                    token.cancel();
                                    work.await?
                                }
                            }
                        } else {
                            work.await?
                        };
                        if token.is_cancelled() && n.action.is_none() && result.status != Status::NeedsReconciliation {
                            result.status = Status::TimedOut;
                            result.diagnostic = "deadline exceeded or cancelled".into();
                            if n.on_timeout == Policy::Fail {
                                result.outputs.clear();
                            }
                            let mut log = rt.journal.lock().await;
                            log.append(&id, "timeout", result.clone(), Map::new())?;
                            log.barrier()?;
                        }
                        let finished_at_ms = now_ms();
                        let elapsed = started.elapsed().as_millis() as u64;
                        let timing = span(&result, started_at_ms, finished_at_ms, elapsed);
                        rt.notify(DagEvent::InstanceSettled {
                            run_id: rt.run.id.to_owned(),
                            instance: id.clone(),
                            title: n.title.clone(),
                            kind: n.kind(),
                            status: result.status,
                            reused: result.reused,
                            duration_ms: Some(timing.2),
                            diagnostic: result.diagnostic.clone(),
                            timestamp_ms: finished_at_ms,
                        });
                        Ok::<_, anyhow::Error>((k, result, timing))
                    });
                }
                let Some(event) = active.next().await else {
                    break;
                };
                let (k, o, (started_at_ms, finished_at_ms, duration_ms)) = event?;
                let id = format!("{prefix}{k}");
                let n = &self.graph.nodes[&k];
                let (step_id, item_key) = step(&id, map_ctx);
                rt.instances.lock().await.insert(
                    id.clone(),
                    Instance {
                        status: o.status,
                        kind: n.kind(),
                        node_id: k.clone(),
                        title: n.title.clone(),
                        step_id,
                        item_key,
                        diagnostic: o.diagnostic.clone(),
                        dependencies: self.deps[&k]
                            .iter()
                            .map(|a| format!("{prefix}{a}"))
                            .collect(),
                        action: n.action.clone(),
                        reused: o.reused,
                        started_at_ms: Some(started_at_ms),
                        finished_at_ms: Some(finished_at_ms),
                        duration_ms: Some(duration_ms),
                        attempts: rt.attempts.lock().await.remove(&id).unwrap_or_default(),
                        metrics: o.metrics.clone(),
                    },
                );
                for dst in self.successors.get(&k).into_iter().flatten() {
                    let d = deps.get_mut(dst).unwrap();
                    d.remove(&k);
                    if d.is_empty() {
                        ready.push(dst.clone())
                    }
                }
                done.insert(k, o);
            }
            let outputs = self
                .graph
                .outputs
                .iter()
                .filter_map(|(k, r)| {
                    lookup(r, &inputs, &done, &item)
                        .ok()
                        .map(|v| (k.clone(), v))
                })
                .collect();
            // Nested reports are returned to the parent graph and `map` embeds
            // them in its `results` output, which is hashed into downstream
            // cache keys. Keep every run scoped field constant here (and leave
            // `instances` empty) so reuse cannot perturb those bytes.
            let mut report = Report {
                run_id: String::new(),
                status: RunStatus::Failed,
                timed_out: false,
                started_at_ms: 0,
                finished_at_ms: 0,
                duration_ms: 0,
                instances: Map::new(),
                nodes: done,
                outputs,
            };
            if self.complete(&report) {
                report.status = RunStatus::Succeeded;
            }
            Ok(report)
        }
        .boxed()
    }
    #[allow(clippy::too_many_arguments)]
    async fn dispatch(
        &self,
        rt: &Runtime<'_>,
        id: &str,
        n: &Node,
        input: &Values,
        done: &Map<String, Outcome>,
        cancel: CancellationToken,
        current: &V,
        map_ctx: Option<(&str, &str)>,
    ) -> Result<Outcome> {
        if cancel.is_cancelled() {
            return Ok(outcome(Status::TimedOut));
        }
        let get = |s: &str| lookup(s, input, done, current);
        if done
            .values()
            .any(|o| o.status == Status::NeedsReconciliation)
        {
            return Ok(outcome(Status::NeedsReconciliation));
        }
        if n.when
            .iter()
            .chain(&n.map)
            .chain(&n.switch)
            .any(|r| get(r).is_err())
        {
            return Ok(outcome(Status::Blocked));
        }
        if let Some(w) = &n.when {
            match get(w)?.as_bool() {
                Some(false) => return Ok(outcome(Status::Skipped)),
                Some(true) => (),
                None => bail!("expected bool"),
            }
        }
        if let Some(j) = &n.join {
            let count = done
                .values()
                .filter(|o| o.status == Status::Succeeded)
                .count();
            let pass = match j.as_str() {
                "all_success" => count == done.len(),
                "min_success" => count >= n.minimum,
                "min_ratio" => count as f64 >= n.ratio * done.len() as f64,
                _ => true,
            };
            let mut o = outcome(if pass {
                Status::Succeeded
            } else {
                Status::Failed
            });
            o.outputs.insert("results".into(), json!(done));
            o.outputs.insert(
                "summary".into(),
                json!({"success":count,"total":done.len()}),
            );
            return Ok(o);
        }
        if n.after.iter().any(|(a, s)| !s.contains(&done[a].status)) {
            return Ok(outcome(Status::Blocked));
        }
        let bind = |item: &V| {
            n.inputs
                .iter()
                .map(|(k, r)| Ok((k.clone(), lookup(r, input, done, item)?)))
                .collect::<Result<Values>>()
        };
        if let Some(source) = &n.map {
            let list = get(source)?;
            let items = list.as_array().context("map requires array")?;
            if items.len() > n.max_items {
                return Ok(Outcome {
                    diagnostic: "map limit".into(),
                    ..outcome(Status::Failed)
                });
            }
            let child = &self.children[n.graph.as_ref().unwrap()];
            let mut jobs = Map::new();
            for item in items {
                let Ok(key) = n
                    .key
                    .iter()
                    .map(|k| item.get(k).context("missing key"))
                    .collect::<Result<Vec<_>>>()
                else {
                    return Ok(Outcome {
                        diagnostic: "missing key".into(),
                        ..outcome(Status::Failed)
                    });
                };
                let key = hash(serde_json::to_vec(&key)?);
                if jobs.insert(key, (bind(item)?, item.clone())).is_some() {
                    return Ok(Outcome {
                        diagnostic: "duplicate key".into(),
                        ..outcome(Status::Failed)
                    });
                }
            }
            let parent = &cancel;
            let mut running = stream::iter(jobs)
                .map(|(key, (args, item))| async move {
                    let r = child
                        .eval(
                            rt,
                            format!("{id}[{key}]."),
                            args,
                            parent.child_token(),
                            item,
                            Some((id, &key)),
                        )
                        .await?;
                    Ok::<_, anyhow::Error>((key, r))
                })
                .buffer_unordered(n.limit);
            let mut results = Map::new();
            let mut steps = 0;
            let mut success = 0;
            while let Some(r) = running.next().await {
                let (key, r) = r?;
                steps += r.nodes.len();
                success += usize::from(child.complete(&r));
                results.insert(key, r);
            }
            let mut o = outcome(
                if results.values().any(|r| {
                    r.nodes
                        .values()
                        .any(|v| v.status == Status::NeedsReconciliation)
                }) {
                    Status::NeedsReconciliation
                } else if success < n.min_success.unwrap_or(0)
                    || (success as f64) < n.min_ratio.unwrap_or(0.) * results.len() as f64
                    || (success < results.len()
                        && (success == 0
                            || (n.on_failure == Policy::Fail
                                && n.min_ratio.is_none()
                                && n.min_success.is_none())))
                {
                    Status::Failed
                } else {
                    Status::Succeeded
                },
            );
            if success < results.len() {
                o.diagnostic = format!("{success}/{} items succeeded", results.len());
            }
            o.outputs.insert("results".into(), json!(results));
            o.outputs.insert(
                "summary".into(),
                json!({"items":results.len(),"steps":steps,"success":success}),
            );
            return Ok(o);
        }
        let Ok(args) = bind(current) else {
            return Ok(outcome(Status::Blocked));
        };
        if let Some(action) = &n.action {
            return rt.task(id, action, n, args, cancel).await;
        }
        let name = if let Some(s) = &n.switch {
            let key = get(s)?;
            n.cases
                .get(key.as_str().context("switch string")?)
                .or_else(|| n.cases.get("_"))
                .context("no case")?
        } else {
            n.graph.as_ref().unwrap()
        };
        let child = &self.children[name];
        let r = child
            .eval(rt, format!("{id}."), args, cancel, current.clone(), map_ctx)
            .await?;
        let mut o = outcome(
            if r.nodes
                .values()
                .any(|v| v.status == Status::NeedsReconciliation)
            {
                Status::NeedsReconciliation
            } else if child.complete(&r) {
                Status::Succeeded
            } else {
                Status::Failed
            },
        );
        if o.status == Status::Failed {
            o.diagnostic = r
                .nodes
                .iter()
                .filter(|(_, v)| !v.diagnostic.is_empty())
                .map(|(k, v)| format!("{k}: {}", v.diagnostic))
                .collect::<Vec<_>>()
                .join(", ");
            if n.on_failure == Policy::Partial
                && r.nodes.values().any(|v| v.status == Status::Succeeded)
            {
                o.status = Status::Succeeded;
            }
        }
        o.outputs = r.outputs;
        Ok(o)
    }
    fn complete(&self, r: &Report) -> bool {
        (!self.graph.outputs.is_empty()
            || r.nodes
                .values()
                .all(|v| matches!(v.status, Status::Succeeded | Status::Skipped)))
            && self
                .graph
                .outputs
                .iter()
                .all(|(k, v)| v.ends_with('?') || r.outputs.contains_key(k))
            && !r
                .nodes
                .values()
                .any(|o| o.status == Status::NeedsReconciliation)
    }
}
impl Runtime<'_> {
    async fn task(
        &self,
        id: &str,
        action: &str,
        n: &Node,
        args: Values,
        cancel: CancellationToken,
    ) -> Result<Outcome> {
        let key = hash(serde_json::to_vec(&(
            action,
            &n.outputs,
            &n.mounts,
            n.external,
            &args,
            self.run.driver.fingerprint(action, &n.spec)?,
        ))?);
        let mut o = outcome(Status::Failed);
        for retry in 0..=n.retries {
            let acquire = async {
                if retry > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(n.backoff_ms)).await;
                }
                acquire_pair(&self.slots, n.pool.as_ref().map(|k| &self.pools[k])).await
            };
            let _permits = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(outcome(Status::TimedOut)),
                permits = acquire => permits?,
            };
            let number = {
                let mut log = self.journal.lock().await;
                if let Some(prev) = log.last.get(id) {
                    if prev.status == Status::NeedsReconciliation
                        && !self.run.retry_confirmed.contains(id)
                    {
                        let mut prev = prev.clone();
                        prev.reused = true;
                        return Ok(prev);
                    }
                    if retry == 0
                        && !self.run.reset.contains(id)
                        && log.keys[id] == key
                        && prev.status == Status::Succeeded
                        && log.intact(id)
                        && self
                            .run
                            .driver
                            .reusable(action, &n.spec, &args, &prev.outputs)
                    {
                        let mut prev = prev.clone();
                        prev.reused = true;
                        return Ok(prev);
                    }
                }
                log.append(
                    id,
                    &key,
                    outcome(if n.external {
                        Status::NeedsReconciliation
                    } else {
                        Status::Running
                    }),
                    Map::new(),
                )?
            };
            // Batch concurrent starts behind a shared durability barrier.
            if !n.external {
                tokio::task::yield_now().await;
            }
            self.journal.lock().await.before_execute(number)?;
            let dir = self.run.root.join("attempts").join(number.to_string());
            fs::create_dir_all(dir.parent().unwrap())?;
            fs::create_dir(&dir)?;
            let signal = cancel.child_token();
            let request = Attempt {
                retry,
                spec: n.spec.clone(),
                cancel: signal.clone(),
                id: id.into(),
                number,
                dir: dir.clone(),
                inputs: artifact::materialize(self.run.root, &dir, n, &args)?,
            };
            let started_at_ms = now_ms();
            let started = Instant::now();
            self.notify(DagEvent::AttemptStarted {
                run_id: self.run.id.to_owned(),
                instance: id.to_owned(),
                title: n.title.clone(),
                attempt: number,
                retry,
                timestamp_ms: started_at_ms,
            });
            let f = self.run.driver.execute(action, request);
            tokio::pin!(f);
            let result = tokio::select! {
                biased;
                _=signal.cancelled()=>None,
                r=&mut f=>Some(r),
                _=tokio::time::sleep(std::time::Duration::from_millis(n.timeout_ms)),if n.timeout_ms>0=>None,
            };
            if result.is_none() {
                signal.cancel();
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), &mut f).await;
            }
            let mut files = Map::new();
            o = match result {
                Some(Ok(ExecuteResult { outputs, metrics })) => {
                    let mut o = outcome(Status::Succeeded);
                    o.metrics = metrics;
                    for (k, t) in &n.outputs {
                        let Some(v) = outputs.get(k).filter(|v| typed(t, v)) else {
                            o.status = Status::Failed;
                            o.diagnostic = format!("invalid output {k}");
                            break;
                        };
                        if t == "file" || t == "directory" {
                            match v.as_str().context("output path").and_then(|name| {
                                artifact::publish(self.run.root, &dir, name, t, &mut files)
                            }) {
                                Ok(value) => {
                                    o.outputs.insert(k.clone(), value);
                                }
                                Err(e) => {
                                    o.status = Status::Failed;
                                    o.diagnostic = e.to_string();
                                    break;
                                }
                            }
                        } else {
                            o.outputs.insert(k.clone(), v.clone());
                        }
                    }
                    if o.status != Status::Succeeded {
                        o.outputs.clear()
                    }
                    o
                }
                Some(Err(e)) => Outcome {
                    diagnostic: format!("{e:#}"),
                    ..outcome(Status::Failed)
                },
                None => Outcome {
                    diagnostic: "deadline exceeded or cancelled".into(),
                    ..outcome(Status::TimedOut)
                },
            };
            if n.external && o.status != Status::Succeeded {
                o.status = Status::NeedsReconciliation
            }
            let summary = AttemptSummary {
                number,
                retry,
                status: o.status,
                started_at_ms,
                finished_at_ms: now_ms(),
                duration_ms: started.elapsed().as_millis() as u64,
                diagnostic: o.diagnostic.clone(),
            };
            o.timing = Some(summary.clone());
            self.notify(DagEvent::AttemptFinished {
                run_id: self.run.id.to_owned(),
                instance: id.to_owned(),
                attempt: number,
                status: summary.status,
                duration_ms: summary.duration_ms,
                timestamp_ms: summary.finished_at_ms,
            });
            self.attempts
                .lock()
                .await
                .entry(id.to_owned())
                .or_default()
                .push(summary);
            self.journal
                .lock()
                .await
                .append(id, &key, o.clone(), files)?;
            if n.external {
                self.journal.lock().await.barrier()?;
            }
            if cancel.is_cancelled()
                || matches!(o.status, Status::Succeeded | Status::NeedsReconciliation)
            {
                break;
            }
        }
        Ok(o)
    }
}

type Permit<'a> = tokio::sync::SemaphorePermit<'a>;
/// Retain neither permit while waiting for the other. A busy pool must not
/// monopolize global capacity, and a busy run must not reserve a pool.
async fn acquire_pair<'a>(
    slots: &'a Semaphore,
    pool: Option<&'a Semaphore>,
) -> Result<(Permit<'a>, Option<Permit<'a>>)> {
    loop {
        let slot = slots.acquire().await?;
        let Some(pool) = pool else {
            return Ok((slot, None));
        };
        if let Ok(local) = pool.try_acquire() {
            return Ok((slot, Some(local)));
        }
        drop(slot);
        let local = pool.acquire().await?;
        if let Ok(slot) = slots.try_acquire() {
            return Ok((slot, Some(local)));
        }
        drop(local);
    }
}
#[tokio::test]
async fn waiting_never_reserves_half_a_pair() -> Result<()> {
    let slots = Semaphore::new(1);
    let pool = Semaphore::new(1);
    for (busy, free) in [(&slots, &pool), (&pool, &slots)] {
        let held = busy.acquire().await?;
        let waiting = acquire_pair(&slots, Some(&pool));
        tokio::pin!(waiting);
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        assert_eq!(free.available_permits(), 1);
        drop(held);
        let _pair = waiting.await?;
        assert_eq!(free.available_permits(), 0);
    }
    Ok(())
}

#[tokio::test]
async fn saturated_pairs_make_progress() -> Result<()> {
    let slots = Semaphore::new(3);
    let pool = Semaphore::new(1);
    let (slots, pool) = (&slots, &pool);
    let jobs = stream::iter(0..128)
        .map(|i| async move {
            let _pair = acquire_pair(slots, (i % 11 != 0).then_some(pool)).await?;
            tokio::task::yield_now().await;
            Ok::<_, anyhow::Error>(())
        })
        .buffer_unordered(64);
    let results =
        tokio::time::timeout(std::time::Duration::from_secs(3), jobs.collect::<Vec<_>>()).await?;
    assert_eq!(results.len(), 128);
    assert!(results.into_iter().all(|r| r.is_ok()));
    Ok(())
}
