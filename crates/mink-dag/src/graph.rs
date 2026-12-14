use super::*;
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Graph {
    pub schema: String,
    pub imports: Map<String, String>,
    pub inputs: Map<String, String>,
    pub outputs: Map<String, String>,
    pub nodes: Map<String, Node>,
    pub resources: Map<String, usize>,
}
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Node {
    /// Human readable label. Excluded from provenance so renaming a node
    /// never invalidates cached artifacts.
    #[serde(default)]
    pub title: Option<String>,
    pub spec: V,
    pub min_success: Option<usize>,
    pub min_ratio: Option<f64>,
    pub on_failure: Policy,
    pub on_timeout: Policy,
    pub action: Option<String>,
    pub graph: Option<String>,
    pub map: Option<String>,
    pub key: Vec<String>,
    pub limit: usize,
    pub max_items: usize,
    pub switch: Option<String>,
    pub cases: Map<String, String>,
    pub join: Option<String>,
    pub minimum: usize,
    pub ratio: f64,
    pub inputs: Map<String, String>,
    pub outputs: Map<String, String>,
    pub after: Map<String, Vec<Status>>,
    pub when: Option<String>,
    pub pool: Option<String>,
    pub timeout_ms: u64,
    pub retries: u16,
    pub backoff_ms: u64,
    pub external: bool,
    pub mounts: Set<String>,
}
impl Node {
    /// The mutually exclusive node form, resolved in `map`-first order
    /// because a map node also names its child graph.
    pub fn kind(&self) -> InstanceKind {
        if self.action.is_some() {
            InstanceKind::Task
        } else if self.map.is_some() {
            InstanceKind::Map
        } else if self.switch.is_some() {
            InstanceKind::Switch
        } else if self.join.is_some() {
            InstanceKind::Join
        } else {
            InstanceKind::Graph
        }
    }
}
#[derive(Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Policy {
    #[default]
    Fail,
    Partial,
}
#[derive(Clone, Serialize)]
pub struct Plan {
    pub(super) graph: Graph,
    pub(super) children: Map<String, Plan>,
    pub(super) successors: Map<String, Set<String>>,
    pub(super) deps: Map<String, Set<String>>,
    pub bound: usize,
}
fn expression(s: &str) -> Result<(&str, bool, Option<V>)> {
    let (neg, s) = s
        .trim()
        .strip_prefix('!')
        .map_or((false, s.trim()), |s| (true, s.trim()));
    let (path, value) = match s.split_once("==") {
        Some((a, b)) => (a.trim(), Some(serde_json::from_str::<V>(b.trim())?)),
        None => (s, None),
    };
    ensure!(
        path.trim_end_matches('?').split('.').all(valid),
        "invalid expression"
    );
    Ok((path, neg, value))
}
fn check_ref(g: &Graph, r: &str) -> Result<Option<String>> {
    let p = r.trim_end_matches('?');
    if p == "item" || p.starts_with("item.") {
        return Ok(None);
    }
    let (a, b) = p.split_once('.').context("expected source.port")?;
    let b = b.split('.').next().unwrap();
    if a == "input" {
        ensure!(g.inputs.contains_key(b), "unknown input {b}");
        return Ok(None);
    }
    let node = g.nodes.get(a).context(format!("unknown node {a}"))?;
    ensure!(
        b == "outcome" || node.outputs.contains_key(b),
        "unknown output {r}"
    );
    Ok(Some(a.into()))
}
impl Graph {
    pub fn new() -> Self {
        Self {
            schema: "mink-dag/v1".into(),
            ..Default::default()
        }
    }
    pub fn node(mut self, id: &str, n: Node) -> Self {
        self.nodes.insert(id.into(), n);
        self
    }
    pub fn load(path: &Path) -> Result<Plan> {
        fn read(path: &Path, stack: &mut Set<PathBuf>) -> Result<Plan> {
            let path = path.canonicalize()?;
            ensure!(stack.insert(path.clone()), "recursive graph");
            let g: Graph = toml::from_str(&fs::read_to_string(&path)?)?;
            let mut children = Map::new();
            for (k, v) in &g.imports {
                children.insert(k.clone(), read(&path.parent().unwrap().join(v), stack)?);
            }
            stack.remove(&path);
            g.compile(children)
        }
        let plan = read(path, &mut Set::new())?;
        plan.pool_sizes()?;
        Ok(plan)
    }
    pub fn compile(self, children: Map<String, Plan>) -> Result<Plan> {
        ensure!(self.schema == "mink-dag/v1", "schema");
        ensure!(
            self.resources
                .values()
                .all(|n| *n > 0 && *n <= Semaphore::MAX_PERMITS),
            "resource capacity"
        );
        for (port, ty) in &self.inputs {
            ensure!(
                valid(port)
                    && matches!(
                        ty.as_str(),
                        "json" | "bool" | "number" | "string" | "file" | "directory" | "list"
                    ),
                "invalid input {port}"
            );
        }
        let mut deps = Map::new();
        let mut successors: Map<String, Set<String>> = Map::new();
        let mut bound = 0usize;
        for (id, n) in &self.nodes {
            ensure!(
                valid(id)
                    && id != "input"
                    && id != "item"
                    && [&n.action, &n.graph, &n.switch, &n.join]
                        .iter()
                        .filter(|x| x.is_some())
                        .count()
                        == 1,
                "invalid node {id}"
            );
            ensure!(
                n.min_ratio.is_none_or(|r| (0.0..=1.0).contains(&r))
                    && n.min_success.is_none_or(|v| v <= n.max_items),
                "map threshold"
            );
            ensure!(
                n.map.is_some() || (n.min_ratio.is_none() && n.min_success.is_none()),
                "threshold outside map"
            );
            ensure!(
                n.pool.is_none() || n.action.is_some(),
                "only tasks can acquire pools"
            );
            ensure!(
                n.join.as_deref().is_none_or(|j| matches!(
                    j,
                    "all_success" | "all_settled" | "min_success" | "min_ratio"
                )) && (0.0..=1.0).contains(&n.ratio),
                "join"
            );
            ensure!(n.switch.is_some() != n.cases.is_empty(), "switch cases");
            ensure!(
                n.outputs.iter().all(|(k, t)| valid(k)
                    && matches!(
                        t.as_str(),
                        "json" | "bool" | "number" | "string" | "file" | "directory" | "list"
                    )),
                "invalid output"
            );
            for (r, t) in [(&n.when, "bool"), (&n.map, "list"), (&n.switch, "string")] {
                if let Some(r) = r {
                    let (path, neg, eq) = expression(r)?;
                    ensure!(
                        t == "bool" || (!neg && eq.is_none()),
                        "boolean expression only"
                    );
                    let (a, b) = path.split_once('.').context("selector expects port")?;
                    if a != "item" && !b.contains('.') {
                        let source = if a == "input" {
                            self.inputs.get(b)
                        } else {
                            self.nodes.get(a).and_then(|n| n.outputs.get(b))
                        };
                        let ty = source.context("unknown selector")?;
                        ensure!(
                            ty == "json" || eq.as_ref().map_or(ty == t, |v| typed(ty, v)),
                            "expected {t} for {r}"
                        );
                    }
                }
            }
            ensure!(
                n.mounts
                    .iter()
                    .all(|k| valid(k) && n.inputs.contains_key(k)),
                "invalid mount"
            );
            let mut d: Set<_> = n.after.keys().cloned().collect();
            for r in n
                .inputs
                .values()
                .chain(&n.map)
                .chain(&n.when)
                .chain(&n.switch)
            {
                if let Some(a) = check_ref(&self, expression(r)?.0)? {
                    d.insert(a);
                }
            }
            for a in &d {
                ensure!(self.nodes.contains_key(a), "unknown dependency");
                successors.entry(a.clone()).or_default().insert(id.clone());
            }
            deps.insert(id.clone(), d);
            let mut sub = 0;
            for name in n.graph.iter().chain(n.cases.values()) {
                let c = children.get(name).context("missing graph")?;
                ensure!(
                    c.graph.inputs.keys().eq(n.inputs.keys()),
                    "graph input mismatch {id}"
                );
                for (port, expected) in &c.graph.inputs {
                    let binding = &n.inputs[port];
                    let (path, neg, cmp) = expression(binding)?;
                    if expected != "json" {
                        ensure!(
                            !path.ends_with('?'),
                            "optional input for required port {port}"
                        );
                        if neg || cmp.is_some() {
                            ensure!(expected == "bool", "expected bool");
                        } else if let Some((a, b)) = path.split_once('.')
                            && !b.contains('.')
                            && a != "item"
                        {
                            let actual = if a == "input" {
                                self.inputs.get(b)
                            } else {
                                self.nodes.get(a).and_then(|src| src.outputs.get(b))
                            };
                            ensure!(
                                actual.is_none_or(|ty| ty == "json" || ty == expected),
                                "type mismatch for {port}"
                            );
                        }
                    }
                }
                if n.map.is_some() {
                    ensure!(!c.has_map(), "nested map")
                }
                sub = sub.max(c.bound);
            }
            let count = if n.map.is_some() {
                ensure!(
                    n.graph.is_some()
                        && !n.key.is_empty()
                        && n.limit > 0
                        && (1..=5000).contains(&n.max_items),
                    "map config"
                );
                n.max_items
            } else {
                1
            };
            bound += 1 + count * sub;
            ensure!(bound <= 5000, "instance limit");
        }
        for r in self.outputs.values() {
            check_ref(&self, r)?;
        }
        let mut pending = deps.clone();
        let mut queue: Vec<_> = pending
            .iter()
            .filter(|(_, d)| d.is_empty())
            .map(|(id, _)| id.clone())
            .collect();
        while let Some(id) = queue.pop() {
            pending.remove(&id);
            for dst in successors.get(&id).into_iter().flatten() {
                let d = pending.get_mut(dst).unwrap();
                d.remove(&id);
                if d.is_empty() {
                    queue.push(dst.clone())
                }
            }
        }
        ensure!(pending.is_empty(), "cycle");
        Ok(Plan {
            graph: self,
            children,
            deps,
            successors,
            bound,
        })
    }
}
impl Plan {
    pub(super) fn pool_sizes(&self) -> Result<Map<String, usize>> {
        let mut pools = Map::new();
        let mut referenced = Set::new();
        let mut pending = vec![self];
        while let Some(p) = pending.pop() {
            pending.extend(p.children.values());
            for (name, size) in &p.graph.resources {
                ensure!(
                    pools.insert(name.clone(), *size).is_none_or(|v| v == *size),
                    "conflicting pool {name}"
                );
            }
            referenced.extend(p.graph.nodes.values().filter_map(|n| n.pool.as_ref()));
        }
        for name in referenced {
            ensure!(pools.contains_key(name), "unknown pool {name}");
        }
        Ok(pools)
    }
    /// Validate every action, including unselected branches, before acquiring a run lease.
    pub fn validate_driver(&self, driver: &dyn Driver) -> Result<()> {
        for (id, n) in &self.graph.nodes {
            if let Some(a) = &n.action {
                driver
                    .validate(a, &n.spec)
                    .with_context(|| format!("node {id}"))?;
            }
        }
        for child in self.children.values() {
            child.validate_driver(driver)?;
        }
        Ok(())
    }
    /// Whole-plan provenance. Individual task reuse still depends on actual inputs.
    pub fn fingerprint(&self, driver: &dyn Driver) -> Result<String> {
        let mut graph = self.graph.clone();
        graph.imports.clear();
        graph.resources.clear();
        for node in graph.nodes.values_mut() {
            node.title = None;
            node.pool = None;
            node.timeout_ms = 0;
            node.retries = 0;
            node.backoff_ms = 0;
            node.limit = 0;
            if let Some(a) = &node.action {
                node.spec = json!(driver.fingerprint(a, &node.spec)?);
            }
        }
        let children = self
            .children
            .iter()
            .map(|(k, c)| Ok((k, c.fingerprint(driver)?)))
            .collect::<Result<Map<_, _>>>()?;
        Ok(hash(serde_json::to_vec(&(graph, children))?))
    }
    pub fn definition(&self) -> &Graph {
        &self.graph
    }
    pub fn child(&self, name: &str) -> Option<&Plan> {
        self.children.get(name)
    }
    pub fn successors(&self) -> &Map<String, Set<String>> {
        &self.successors
    }
    fn has_map(&self) -> bool {
        self.graph.nodes.values().any(|n| n.map.is_some())
            || self.children.values().any(Self::has_map)
    }
}
pub(super) fn typed(t: &str, v: &V) -> bool {
    match t {
        "json" => true,
        "bool" => v.is_boolean(),
        "string" | "file" => v.is_string(),
        "list" => v.is_array(),
        "directory" => v.is_object() || v.is_string(),
        "number" => v.is_number(),
        _ => false,
    }
}
pub(super) fn lookup(r: &str, input: &Values, done: &Map<String, Outcome>, item: &V) -> Result<V> {
    let (path, neg, eq) = expression(r)?;
    let mut parts = path.trim_end_matches('?').split('.');
    let a = parts.next().unwrap();
    let mut value = if a == "item" {
        Some(item.clone())
    } else {
        let b = parts.next().context("reference")?;
        if a == "input" {
            input.get(b).cloned()
        } else {
            let o = done.get(a).context("missing dependency")?;
            if b == "outcome" {
                Some(json!(o))
            } else {
                o.outputs.get(b).cloned()
            }
        }
    };
    for k in parts {
        value = value.and_then(|v| v.get(k).cloned());
    }
    let Some(mut v) = value else {
        ensure!(path.ends_with('?'), "missing {path}");
        return Ok(V::Null);
    };
    if let Some(rhs) = eq {
        v = json!(v == rhs);
    }
    if neg {
        v = json!(!v.as_bool().context("expected bool")?);
    }
    Ok(v)
}
