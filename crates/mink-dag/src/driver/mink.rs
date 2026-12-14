use super::*;
use ::mink::runtime::{
    AgentOptions, AgentRuntime, SandboxConfig, SessionEvent, SessionEventSink, TurnStatus,
    WebOptions, llm::LlmBackend,
};
use std::sync::Arc;

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HomePolicy {
    #[default]
    Isolated,
    Node,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebSpec {
    pub client: bool,
    pub native_search: bool,
    pub native_read_url: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MinkSpec {
    pub prompts: Vec<String>,
    pub cwd: Option<String>,
    #[serde(default)]
    pub home: HomePolicy,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub max_turns: Option<i32>,
    pub tools: Option<Vec<String>>,
    #[serde(default)]
    pub skills: Vec<String>,
    pub skill_dir: Option<String>,
    pub sandbox: Option<SandboxConfig>,
    #[serde(default)]
    /// Trusted host paths. They may include external read-only knowledge bases.
    /// Never accept these grants from untrusted task inputs.
    pub extra_read_dirs: Vec<String>,
    pub web: Option<WebSpec>,
    #[serde(default)]
    pub required_outputs: Map<String, String>,
}
/// The host supplies resolved profiles and a non-secret revision covering
/// backend and endpoint changes. Credentials never come from node specs.
pub struct MinkDriver {
    pub root: PathBuf,
    pub revision: String,
    pub profiles: Map<String, mink_config::ResolvedProvider>,
    pub backend: Option<Arc<dyn LlmBackend>>,
    host_options: Option<std::sync::Mutex<Option<AgentOptions>>>,
}
struct Prepared {
    spec: MinkSpec,
    prompts: Vec<String>,
    skills: Map<String, String>,
}
impl MinkDriver {
    pub fn new(root: impl Into<PathBuf>, revision: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            revision: revision.into(),
            profiles: Map::new(),
            backend: None,
            host_options: None,
        }
    }
    /// Supply a preconfigured runtime for a single sandboxed worker invocation.
    /// Credentials, limits and host backends stay outside the workflow spec.
    pub fn with_worker_options(mut self, options: AgentOptions) -> Self {
        self.host_options = Some(std::sync::Mutex::new(Some(options)));
        self
    }
    fn prepare(&self, value: &V) -> Result<Prepared> {
        let spec: MinkSpec = serde_json::from_value(value.clone())?;
        ensure!(
            !spec.prompts.is_empty() && spec.max_turns.is_none_or(|n| n > 0),
            "invalid prompts or turns"
        );
        if let Some(name) = &spec.provider {
            ensure!(self.profiles.contains_key(name), "unknown provider");
        }
        if let Some(cwd) = &spec.cwd
            && cwd != "isolated"
        {
            confined(&self.root, cwd)?;
        }
        for (port, path) in &spec.required_outputs {
            ensure!(
                valid(port) && port != "text" && port != "usage",
                "invalid file port"
            );
            ensure!(
                !path.is_empty()
                    && Path::new(path)
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_))),
                "invalid output path"
            );
        }
        let mut prompts = Vec::new();
        for p in &spec.prompts {
            let text = if let Some(s) = p.strip_prefix("inline:") {
                s.into()
            } else if p.ends_with(".md") || p.ends_with(".txt") || p.starts_with("file:") {
                fs::read_to_string(confined(&self.root, p.strip_prefix("file:").unwrap_or(p))?)?
            } else {
                p.clone()
            };
            ensure!(!text.trim().is_empty(), "empty prompt");
            prompts.push(text);
        }
        let mut skills = Map::new();
        if let Some(dir) = &spec.skill_dir {
            for name in &spec.skills {
                ensure!(valid(name), "invalid skill");
                skills.insert(
                    name.clone(),
                    fs::read_to_string(confined(&self.root, &format!("{dir}/{name}/SKILL.md"))?)?,
                );
            }
        }
        Ok(Prepared {
            spec,
            prompts,
            skills,
        })
    }
}
struct Correlation {
    instance: String,
    number: u64,
    retry: u16,
    sessions: std::sync::Mutex<Set<String>>,
}
impl SessionEventSink for Correlation {
    fn on_session_event(&self, id: &str, _: &SessionEvent) {
        if let Ok(mut ids) = self.sessions.lock() {
            ids.insert(id.into());
        }
    }
}
#[async_trait]
impl Driver for MinkDriver {
    fn validate(&self, _: &str, s: &V) -> Result<()> {
        self.prepare(s)?;
        Ok(())
    }
    fn fingerprint(&self, _: &str, s: &V) -> Result<String> {
        let p = self.prepare(s)?;
        Ok(hash(serde_json::to_vec(&(
            s,
            p.prompts,
            p.skills,
            &self.revision,
        ))?))
    }
    async fn execute(&self, _: &str, r: Attempt) -> Result<ExecuteResult> {
        let Prepared {
            spec: s,
            prompts,
            skills,
        } = self.prepare(&r.spec)?;
        let cwd = match s.cwd.as_deref() {
            None | Some("isolated") => r.dir.clone(),
            Some(p) => confined(&self.root, p)?,
        };
        fs::create_dir_all(&cwd)?;
        let home = match s.home {
            HomePolicy::Isolated => r.dir.join(".mink_home"),
            HomePolicy::Node => r
                .dir
                .parent()
                .context("attempt parent")?
                .join("homes")
                .join(hash(&r.id)),
        };
        let sink = Arc::new(Correlation {
            instance: r.id,
            number: r.number,
            retry: r.retry,
            sessions: Default::default(),
        });
        let base = match &self.host_options {
            None => AgentOptions::new(&home, &cwd),
            Some(slot) => slot
                .lock()
                .map_err(|_| anyhow::anyhow!("worker options poisoned"))?
                .take()
                .context("worker options already consumed")?
                .with_home(&home)
                .with_cwd(&cwd),
        };
        let mut options = base
            .with_isolated_sessions()
            .with_log_events(true)
            .with_session_event_sink(sink.clone());
        if let Some(p) = s.provider {
            options = options.with_provider_profile(&self.profiles[&p], true)?;
        }
        if let Some(backend) = &self.backend {
            options = options.with_llm_backend(backend.clone());
        }
        if let Some(m) = s.model {
            options = options.with_model(m);
        }
        if let Some(e) = s.reasoning_effort {
            options = options.with_openai_reasoning_effort(e);
        }
        if let Some(n) = s.max_turns {
            options = options.with_max_turns(n);
        }
        if let Some(t) = s.tools {
            options = options.with_enabled_tools(t);
        }
        for (name, text) in skills {
            options = options.with_runtime_skill_content(&name, &name, text);
        }
        options = options.with_selected_skills(s.skills);
        if s.sandbox.is_some() || !s.extra_read_dirs.is_empty() {
            let mut sandbox = s.sandbox.unwrap_or_default();
            sandbox.read_dirs.extend(s.extra_read_dirs);
            options = options.with_sandbox(sandbox);
        }
        if let Some(w) = s.web {
            options = options.with_web_options(WebOptions {
                client: w.client,
                native_search: w.native_search,
                native_read_url: w.native_read_url,
            });
        }
        let mut paths = Map::new();
        for (port, name) in &s.required_outputs {
            let path = confined(&cwd, name)?;
            if path.exists() {
                // Never move an arbitrary pre-existing file on an initial invocation.
                ensure!(
                    r.retry > 0 && cwd != r.dir && path.is_file(),
                    "required output already exists: {name}"
                );
                let previous = confined(&r.dir, &format!("previous/{name}"))?;
                ensure!(!previous.exists(), "archive collision");
                fs::create_dir_all(previous.parent().unwrap())?;
                fs::rename(&path, previous)?;
            }
            paths.insert(port, path);
        }
        let runtime = AgentRuntime::start(options).await?;
        let handle = runtime.handle();
        let session_dir = handle.session_info().session_dir();
        let result: Result<String> = async {
            let mut text = String::new();
            for prompt in prompts {
                ensure!(!r.cancel.is_cancelled(), "cancelled");
                let prompt = prompt.replace("{{inputs}}", &serde_json::to_string(&r.inputs)?);
                let turn = tokio::select! {
                    biased;
                    _ = r.cancel.cancelled() => {
                        handle.interrupt_current_turn();
                        bail!("cancelled")
                    },
                    v = runtime.run_turn(prompt) => v?,
                };
                ensure!(
                    matches!(turn.status, TurnStatus::Ok),
                    "{:?}: {}",
                    turn.status,
                    turn.error.unwrap_or_default()
                );
                text = turn.text;
            }
            Ok(text)
        }
        .await;
        let shutdown = runtime.shutdown().await;
        let usage = ::mink::runtime::SessionReader::new(&session_dir).usage_records()?;
        let mut totals = [0u64; 5];
        for record in &usage {
            totals[0] = totals[0].saturating_add(1);
            if let Some(tokens) = &record.tokens {
                totals[1] = totals[1].saturating_add(tokens.input_tokens);
                totals[2] = totals[2].saturating_add(tokens.output_tokens);
                totals[3] = totals[3].saturating_add(tokens.cache_read_tokens);
                totals[4] = totals[4].saturating_add(tokens.cache_creation_tokens);
            }
        }
        let sessions = sink.sessions.lock().unwrap().clone();
        let usage_summary = json!({
            "request_count": totals[0],
            "input_tokens": totals[1],
            "output_tokens": totals[2],
            "cache_read_tokens": totals[3],
            "cache_creation_tokens": totals[4],
        });
        let meta = json!({"driver":"mink-dag::MinkDriver","instance_id":sink.instance,"attempt":sink.number,"retry":sink.retry,"sessions":sessions,"session_dir":session_dir,"usage":usage});
        fs::write(r.dir.join("mink-session.json"), serde_json::to_vec(&meta)?)?;
        let metrics = Values::from([
            ("driver".into(), json!("mink")),
            ("session_dir".into(), json!(session_dir)),
            ("sessions".into(), json!(sessions)),
            ("usage".into(), usage_summary),
        ]);
        let text = result?;
        shutdown?;
        let mut out = Values::from([("text".into(), json!(text)), ("usage".into(), json!(usage))]);
        for (port, path) in paths {
            ensure!(
                confined(&cwd, &s.required_outputs[port])? == path && path.is_file(),
                "missing output {port}"
            );
            let data = fs::read(&path)?;
            ensure!(!data.is_empty(), "empty output {port}");
            if path.extension().is_some_and(|x| x == "json") {
                serde_json::from_slice::<V>(&data)?;
            }
            let rel = format!(".outputs/{}", hash(port));
            let dest = confined(&r.dir, &rel)?;
            fs::create_dir_all(dest.parent().unwrap())?;
            fs::write(dest, data)?;
            out.insert(port.clone(), json!(rel));
        }
        Ok(ExecuteResult::outputs(out).with_metrics(metrics))
    }
}
/// Read the session linked to a trusted local attempt.
pub fn attempt_trace(dir: &Path) -> Result<mink_trace::TraceGraph> {
    let meta: V = serde_json::from_slice(&fs::read(dir.join("mink-session.json"))?)?;
    mink_trace::load_trace(
        Path::new(meta["session_dir"].as_str().context("session path")?),
        &Default::default(),
    )
}
