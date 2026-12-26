//! Host-side LLM Bridge for `allow_network = false` OS sandboxes.
//!
//! When the sandbox blocks network access for the entire session, the outer
//! host process keeps outbound network access and real API keys, listens on a
//! private Unix Domain Socket, and forwards strictly allow-listed
//! `POST /v1/chat/completions` requests to configured upstream providers.
//!
//! Secrets never enter the sandbox environment:
//! - Provider API keys are stripped from the child environment and injected
//!   only on the outer host when forwarding to the upstream URL.
//! - The one-shot bridge token is delivered via a `0600` file that the inner
//!   process reads and immediately unlinks during single-threaded startup
//!   (avoiding `unsafe env::remove_var` and `/proc/$PPID/environ` leaks).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Environment variable carrying the UDS path of the Host LLM Bridge.
pub const ENV_BRIDGE_SOCK: &str = "MINK_LLM_BRIDGE_SOCK";
/// Environment variable carrying the path to the one-shot `0600` token file.
pub const ENV_BRIDGE_TOKEN_FILE: &str = "MINK_LLM_BRIDGE_TOKEN_FILE";
/// Test/fallback environment variable carrying the token directly when no token file is set.
pub const ENV_BRIDGE_TOKEN: &str = "MINK_LLM_BRIDGE_TOKEN";
/// Comma-separated list of stripped provider env var **names** (never values)
/// managed by the outer Host LLM Bridge.
pub const ENV_BRIDGE_MANAGED_ENVS: &str = "MINK_LLM_BRIDGE_MANAGED_ENVS";

/// Request header carrying the per-session bridge authentication token.
pub const HEADER_BRIDGE_TOKEN: &str = "x-mink-bridge-token";
/// Request header carrying the normalized provider base URL to select an upstream route.
pub const HEADER_BRIDGE_BASE_URL: &str = "x-mink-bridge-base-url";

/// Synthetic loopback URL used by the inner `reqwest` UDS client.
pub const BRIDGE_CLIENT_URL: &str = "http://mink-bridge.local/v1/chat/completions";

/// Placeholder credential returned by [`env_var_with_bridge`] for stripped
/// provider `api_key_env` variables while running behind a Host LLM Bridge.
pub const BRIDGE_MANAGED_PLACEHOLDER: &str = "mink-bridge-managed";

/// One upstream provider route authorized for forwarding through the bridge.
#[derive(Clone)]
pub struct LlmBridgeUpstream {
    /// Provider base URL (e.g. `https://api.deepseek.com/v1`), validated by
    /// `mink_config::validate_endpoint`.
    pub base_url: String,
    /// Optional real API key injected only by the outer host.
    pub api_key: Option<String>,
    /// Upstream HTTP total request timeout in seconds (`0` disables total timeout).
    pub http_timeout_secs: u64,
}

impl std::fmt::Debug for LlmBridgeUpstream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmBridgeUpstream")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("http_timeout_secs", &self.http_timeout_secs)
            .finish()
    }
}

/// Pure-data bridge specification passed from CLI / host binaries into
/// `reexec_in_sandbox_with_bridge` (keeps `mink-core` free of TOML coupling).
#[derive(Debug, Clone, Default)]
pub struct LlmBridgeSpec {
    /// Authorized upstream provider routes.
    pub upstreams: Vec<LlmBridgeUpstream>,
    /// Additional environment variable names (e.g. custom `api_key_env` from
    /// `.minkrc`) to strip from the sandboxed child environment.
    pub strip_env_vars: Vec<String>,
    /// Subset of `strip_env_vars` representing provider (not retrieval-only)
    /// credential variables whose absence in the sandbox should be treated as
    /// bridge-managed by `ProviderCatalog::from_layers`.
    pub managed_provider_env_vars: Vec<String>,
}

/// In-memory client settings initialized once during inner process startup.
#[derive(Clone)]
pub struct BridgeClientConfig {
    pub sock_path: PathBuf,
    pub token: String,
    pub managed_envs: Vec<String>,
}

impl std::fmt::Debug for BridgeClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeClientConfig")
            .field("sock_path", &self.sock_path)
            .field("token", &"[REDACTED]")
            .field("managed_envs", &self.managed_envs)
            .finish()
    }
}

static CLIENT_CONFIG: OnceLock<Option<BridgeClientConfig>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_CLIENT_OVERRIDE: std::cell::RefCell<Option<BridgeClientConfig>> =
        const { std::cell::RefCell::new(None) };
}

/// Read bridge settings from environment variables during single-threaded
/// process startup, consuming and unlinking the one-shot token file.
pub fn init_llm_bridge_from_env() {
    let _ = CLIENT_CONFIG.get_or_init(load_client_config_from_env);
}

fn load_client_config_from_env() -> Option<BridgeClientConfig> {
    let sock_raw = std::env::var_os(ENV_BRIDGE_SOCK)?;
    if sock_raw.is_empty() {
        return None;
    }
    let sock_path = PathBuf::from(sock_raw);
    let token = if let Some(token_file) = std::env::var_os(ENV_BRIDGE_TOKEN_FILE)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        read_and_unlink_token_file(&token_file)
    } else {
        std::env::var(ENV_BRIDGE_TOKEN)
            .ok()
            .map(|t| t.trim().to_string())
    }?;
    if token.is_empty() {
        return None;
    }
    let managed_envs = std::env::var(ENV_BRIDGE_MANAGED_ENVS)
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Some(BridgeClientConfig {
        sock_path,
        token,
        managed_envs,
    })
}

#[cfg(unix)]
fn read_and_unlink_token_file(path: &Path) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).custom_flags(libc::O_NOFOLLOW);
    let file = opts.open(path).ok();
    let _ = std::fs::remove_file(path);
    let file = file?;
    let mut buf = String::new();
    if file.take(1024).read_to_string(&mut buf).is_err() {
        return None;
    }
    let trimmed = buf.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

#[cfg(not(unix))]
fn read_and_unlink_token_file(_path: &Path) -> Option<String> {
    None
}

/// Active Host LLM Bridge client configuration, if running inside a bridged sandbox.
pub fn client_config() -> Option<BridgeClientConfig> {
    #[cfg(test)]
    if let Some(cfg) = TEST_CLIENT_OVERRIDE.with(|slot| slot.borrow().clone()) {
        return Some(cfg);
    }
    CLIENT_CONFIG.get().and_then(|opt| opt.clone())
}

/// Whether this process was launched behind a Host LLM Bridge.
pub fn llm_bridge_active() -> bool {
    client_config().is_some()
}

/// Whether `name` is a provider credential env var stripped by the outer host
/// and managed by the active Host LLM Bridge.
pub fn is_bridge_managed_env(name: &str) -> bool {
    client_config().is_some_and(|cfg| cfg.managed_envs.iter().any(|item| item == name))
}

/// Look up an environment variable for `ProviderCatalog::from_layers`, falling
/// back to a non-secret placeholder only when running behind a Host LLM Bridge
/// and the variable was declared as bridge-managed by the outer host.
pub fn env_var_with_bridge(name: &str) -> Option<String> {
    if let Ok(value) = std::env::var(name) {
        return Some(value);
    }
    is_bridge_managed_env(name).then(|| BRIDGE_MANAGED_PLACEHOLDER.to_string())
}

/// Compute the normalized provider base URL sent in `X-Mink-Bridge-Base-Url`.
pub fn normalize_base_url_from_api_url(api_url: &str) -> String {
    let trimmed = api_url.trim().trim_end_matches('/');
    trimmed
        .strip_suffix("/chat/completions")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_string()
}

/// Standard credential environment variables stripped from sandboxed children.
pub(crate) const EXPLICIT_CREDENTIAL_ENV_VARS: &[&str] = &[
    "DEEPSEEK_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OPENROUTER_API_KEY",
    "MINK_API_KEY",
];

/// Collect provider credential env vars that should be stripped from the child
/// and marked as bridge-managed if present in the outer host environment.
pub(crate) fn is_standard_credential_env(name: &str) -> bool {
    if EXPLICIT_CREDENTIAL_ENV_VARS.contains(&name) {
        return true;
    }
    let upper = name.to_ascii_uppercase();
    upper.ends_with("_API_KEY")
        || (upper.starts_with("MINK_")
            && (upper.contains("_KEY") || upper.contains("_TOKEN") || upper.contains("_SECRET")))
}

/// Normalize and validate an upstream base URL using `mink_config::validate_endpoint`.
pub(crate) fn normalize_upstream_base_url(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    mink_config::validate_endpoint(trimmed)?;
    Ok(trimmed.to_string())
}

#[cfg(unix)]
mod server {
    use super::*;
    use anyhow::{Context, bail};
    use bytes::Bytes;
    use futures::StreamExt;
    use http::{HeaderValue, Method, Request, Response, StatusCode};
    use http_body_util::combinators::BoxBody;
    use http_body_util::{BodyExt, Full, Limited, StreamBody};
    use hyper::body::{Frame, Incoming};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::collections::HashMap;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::net::UnixListener;
    use tokio::sync::oneshot;

    const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024 * 1024;
    const BRIDGE_PATH: &str = "/v1/chat/completions";

    #[derive(Clone)]
    struct ValidatedUpstream {
        chat_completions_url: String,
        api_key: Option<String>,
        http_timeout_secs: u64,
    }

    struct BridgeState {
        token: Vec<u8>,
        routes: BTreeMap<String, ValidatedUpstream>,
        clients: HashMap<u64, reqwest::Client>,
    }

    /// Running Host LLM Bridge listening on a private UDS.
    pub struct LlmBridgeServer {
        pub bridge_dir: PathBuf,
        pub sock_path: PathBuf,
        pub token_file: PathBuf,
        #[cfg_attr(not(test), allow(dead_code))]
        pub token: String,
        shutdown_tx: Option<oneshot::Sender<()>>,
        task: Option<tokio::task::JoinHandle<()>>,
    }

    impl LlmBridgeServer {
        pub fn start(spec: &LlmBridgeSpec) -> anyhow::Result<Self> {
            if spec.upstreams.is_empty() {
                bail!("LLM bridge requires at least one upstream provider route");
            }
            let mut routes = BTreeMap::new();
            let mut clients: HashMap<u64, reqwest::Client> = HashMap::new();
            for upstream in &spec.upstreams {
                let normalized = normalize_upstream_base_url(&upstream.base_url)?;
                let api_key = upstream
                    .api_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let client = if let Some(existing) = clients.get(&upstream.http_timeout_secs) {
                    existing.clone()
                } else {
                    let built = build_upstream_client(upstream.http_timeout_secs)?;
                    clients.insert(upstream.http_timeout_secs, built.clone());
                    built
                };
                let _ = client;
                routes.insert(
                    normalized.clone(),
                    ValidatedUpstream {
                        chat_completions_url: format!("{normalized}/chat/completions"),
                        api_key,
                        http_timeout_secs: upstream.http_timeout_secs,
                    },
                );
            }

            cleanup_stale_bridge_paths();

            let suffix = random_hex(4)?;
            let pid = std::process::id();
            let bridge_dir = PathBuf::from(format!("/tmp/mb-{pid}-{suffix}"));
            create_private_dir(&bridge_dir)?;

            let sock_path = bridge_dir.join("s");
            let token = random_hex(32)?;
            // On macOS, SBPL denies writes to `bridge_dir` while allowing `/tmp`
            // writes so sandboxed tools cannot replace `s`, yet the inner agent
            // can still unlink the one-shot token file on startup.
            let token_file = if cfg!(target_os = "macos") {
                PathBuf::from(format!("/tmp/mbt-{pid}-{suffix}"))
            } else {
                bridge_dir.join("t")
            };

            if let Err(err) = write_private_token_file(&token_file, &token) {
                let _ = std::fs::remove_dir_all(&bridge_dir);
                return Err(err);
            }

            let listener = match UnixListener::bind(&sock_path) {
                Ok(l) => l,
                Err(err) => {
                    let _ = std::fs::remove_file(&token_file);
                    let _ = std::fs::remove_dir_all(&bridge_dir);
                    return Err(err).context("failed to bind LLM bridge Unix socket");
                }
            };
            if let Err(err) =
                std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))
            {
                let _ = std::fs::remove_file(&sock_path);
                let _ = std::fs::remove_file(&token_file);
                let _ = std::fs::remove_dir_all(&bridge_dir);
                return Err(err).context("failed to chmod LLM bridge Unix socket");
            }

            let state = Arc::new(BridgeState {
                token: token.as_bytes().to_vec(),
                routes,
                clients,
            });
            let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
            let task = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut shutdown_rx => break,
                        accepted = listener.accept() => {
                            match accepted {
                                Ok((stream, _)) => {
                                    let state = state.clone();
                                    tokio::spawn(async move {
                                        let io = TokioIo::new(stream);
                                        let service = service_fn(move |req| {
                                            handle_request(state.clone(), req)
                                        });
                                        let _ = http1::Builder::new()
                                            .serve_connection(io, service)
                                            .await;
                                    });
                                }
                                Err(_) => break,
                            }
                        }
                    }
                }
            });

            Ok(Self {
                bridge_dir,
                sock_path,
                token_file,
                token,
                shutdown_tx: Some(shutdown_tx),
                task: Some(task),
            })
        }

        pub async fn shutdown(mut self) {
            if let Some(tx) = self.shutdown_tx.take() {
                let _ = tx.send(());
            }
            if let Some(task) = self.task.take() {
                let _ = task.await;
            }
            self.cleanup_files();
        }

        fn cleanup_files(&self) {
            let _ = std::fs::remove_file(&self.sock_path);
            let _ = std::fs::remove_file(&self.token_file);
            let _ = std::fs::remove_dir_all(&self.bridge_dir);
        }
    }

    impl Drop for LlmBridgeServer {
        fn drop(&mut self) {
            if let Some(tx) = self.shutdown_tx.take() {
                let _ = tx.send(());
            }
            if let Some(task) = self.task.take() {
                task.abort();
            }
            self.cleanup_files();
        }
    }

    fn build_upstream_client(http_timeout_secs: u64) -> anyhow::Result<reqwest::Client> {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(30))
            .user_agent(concat!("mink-bridge/", env!("CARGO_PKG_VERSION")));
        if http_timeout_secs > 0 {
            builder = builder.timeout(Duration::from_secs(http_timeout_secs));
        }
        builder
            .build()
            .context("failed to build upstream HTTP client for LLM bridge")
    }

    async fn handle_request(
        state: Arc<BridgeState>,
        req: Request<Incoming>,
    ) -> Result<Response<BoxBody<Bytes, io::Error>>, std::convert::Infallible> {
        Ok(process_request(state, req).await)
    }

    async fn process_request(
        state: Arc<BridgeState>,
        req: Request<Incoming>,
    ) -> Response<BoxBody<Bytes, io::Error>> {
        // Strictly reject CONNECT tunnels and any non-POST method.
        if req.method() == Method::CONNECT {
            return plain_response(StatusCode::FORBIDDEN, "CONNECT tunneling is forbidden");
        }
        if req.method() != Method::POST {
            return plain_response(StatusCode::METHOD_NOT_ALLOWED, "only POST is allowed");
        }
        // Strictly allow only the fixed completions path with no query string.
        let uri = req.uri();
        if uri.path() != BRIDGE_PATH || uri.query().is_some() {
            return plain_response(StatusCode::FORBIDDEN, "path not allowed");
        }

        let headers = req.headers();
        let token_ok = headers
            .get(HEADER_BRIDGE_TOKEN)
            .is_some_and(|val| constant_time_eq(val.as_bytes(), &state.token));
        if !token_ok {
            return plain_response(StatusCode::FORBIDDEN, "invalid bridge token");
        }

        let Some(base_url) = headers
            .get(HEADER_BRIDGE_BASE_URL)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().trim_end_matches('/'))
        else {
            return plain_response(StatusCode::FORBIDDEN, "missing target base URL header");
        };
        let Some(upstream) = state.routes.get(base_url) else {
            return plain_response(StatusCode::FORBIDDEN, "upstream base URL not allow-listed");
        };
        let Some(client) = state.clients.get(&upstream.http_timeout_secs) else {
            return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "upstream client missing");
        };

        let content_type = headers.get(http::header::CONTENT_TYPE).cloned();
        let accept = headers.get(http::header::ACCEPT).cloned();

        let body_bytes = match Limited::new(req.into_body(), MAX_REQUEST_BODY_BYTES)
            .collect()
            .await
        {
            Ok(collected) => collected.to_bytes(),
            Err(err) => {
                if err
                    .downcast_ref::<http_body_util::LengthLimitError>()
                    .is_some()
                {
                    return plain_response(StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
                }
                return plain_response(StatusCode::BAD_REQUEST, "failed to read request body");
            }
        };

        let mut out_req = client.post(&upstream.chat_completions_url).body(body_bytes);
        if let Some(ct) = content_type {
            out_req = out_req.header(http::header::CONTENT_TYPE, ct);
        } else {
            out_req = out_req.header(http::header::CONTENT_TYPE, "application/json");
        }
        if let Some(accept) = accept {
            out_req = out_req.header(http::header::ACCEPT, accept);
        }
        if let Some(key) = upstream.api_key.as_deref() {
            out_req = out_req.bearer_auth(key);
        }

        let upstream_resp = match out_req.send().await {
            Ok(resp) => resp,
            Err(err) => {
                let status = if err.is_timeout() {
                    StatusCode::GATEWAY_TIMEOUT
                } else {
                    StatusCode::BAD_GATEWAY
                };
                return plain_response(
                    status,
                    &format!("upstream request failed: {}", err.without_url()),
                );
            }
        };

        let status = upstream_resp.status();
        let mut resp_builder = Response::builder().status(status);
        for name in [http::header::CONTENT_TYPE, http::header::RETRY_AFTER] {
            if let Some(val) = upstream_resp.headers().get(&name)
                && let Ok(copied) = HeaderValue::from_bytes(val.as_bytes())
            {
                resp_builder = resp_builder.header(name, copied);
            }
        }

        // Zero-buffering SSE pass-through. Dropping the UDS connection drops
        // this body stream and cancels the upstream `reqwest::Response`.
        let byte_stream = upstream_resp
            .bytes_stream()
            .map(|item| item.map(Frame::data).map_err(io::Error::other));
        let body = BoxBody::new(StreamBody::new(byte_stream));
        resp_builder
            .body(body)
            .unwrap_or_else(|_| plain_response(StatusCode::BAD_GATEWAY, "response build error"))
    }

    fn plain_response(status: StatusCode, msg: &str) -> Response<BoxBody<Bytes, io::Error>> {
        let body = Full::new(Bytes::copy_from_slice(msg.as_bytes()))
            .map_err(|never| match never {})
            .boxed();
        Response::builder()
            .status(status)
            .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(body)
            .expect("valid static response")
    }

    fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        let mut diff = 0u8;
        for (x, y) in a.iter().zip(b.iter()) {
            diff |= x ^ y;
        }
        diff == 0
    }

    fn random_hex(num_bytes: usize) -> anyhow::Result<String> {
        use std::io::Read;
        let mut buf = vec![0u8; num_bytes];
        let mut file =
            std::fs::File::open("/dev/urandom").context("failed to open /dev/urandom")?;
        file.read_exact(&mut buf)
            .context("failed to read randomness from /dev/urandom")?;
        Ok(hex::encode(buf))
    }

    fn create_private_dir(path: &Path) -> anyhow::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .with_context(|| format!("failed to create private bridge dir {}", path.display()))
    }

    fn write_private_token_file(path: &Path, token: &str) -> anyhow::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .with_context(|| format!("failed to create bridge token file {}", path.display()))?;
        file.write_all(token.as_bytes())
            .context("failed to write bridge token")?;
        file.flush().context("failed to flush bridge token")?;
        Ok(())
    }

    fn cleanup_stale_bridge_paths() {
        use std::os::unix::fs::MetadataExt;
        let my_uid = unsafe { libc::geteuid() };
        let Ok(entries) = std::fs::read_dir("/tmp") else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let rest = name_str
                .strip_prefix("mb-")
                .or_else(|| name_str.strip_prefix("mbt-"));
            let Some(rest) = rest else {
                continue;
            };
            let Some((pid_str, _)) = rest.split_once('-') else {
                continue;
            };
            let Ok(pid) = pid_str.parse::<libc::pid_t>() else {
                continue;
            };
            if pid <= 0 {
                continue;
            }
            let alive = unsafe {
                libc::kill(pid, 0) == 0
                    || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
            };
            if alive {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.uid() != my_uid || meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else if meta.is_file() {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

#[cfg(unix)]
pub use server::LlmBridgeServer;

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use futures::StreamExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    async fn spawn_mock_upstream() -> (
        String,
        Arc<tokio::sync::Mutex<Option<String>>>,
        Arc<AtomicBool>,
        Arc<Notify>,
    ) {
        let seen_auth = Arc::new(tokio::sync::Mutex::new(None));
        let dropped = Arc::new(AtomicBool::new(false));
        let started = Arc::new(Notify::new());

        let auth_clone = seen_auth.clone();
        let dropped_clone = dropped.clone();
        let started_clone = started.clone();

        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap, body: String| {
                let auth_clone = auth_clone.clone();
                let dropped_clone = dropped_clone.clone();
                let started_clone = started_clone.clone();
                async move {
                    *auth_clone.lock().await = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    if body.contains("\"mode\":\"retry\"") {
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            [("retry-after", "7"), ("content-type", "application/json")],
                            r#"{"error":"rate_limited"}"#,
                        )
                            .into_response();
                    }
                    if body.contains("\"mode\":\"redirect\"") {
                        return (
                            StatusCode::FOUND,
                            [("location", "http://127.0.0.1:1/secret")],
                            "",
                        )
                            .into_response();
                    }
                    if body.contains("\"mode\":\"slow\"") {
                        struct DropFlag(Arc<AtomicBool>);
                        impl Drop for DropFlag {
                            fn drop(&mut self) {
                                self.0.store(true, Ordering::SeqCst);
                            }
                        }
                        let flag = DropFlag(dropped_clone);
                        let stream = futures::stream::unfold(
                            (0u8, Some(flag), started_clone),
                            |(step, flag, notify)| async move {
                                match step {
                                    0 => {
                                        notify.notify_one();
                                        Some((
                                            Ok::<_, std::io::Error>(bytes::Bytes::from_static(
                                                b"data: {\"id\":1}\n\n",
                                            )),
                                            (1, flag, notify),
                                        ))
                                    }
                                    1 => {
                                        tokio::time::sleep(Duration::from_secs(30)).await;
                                        Some((
                                            Ok::<_, std::io::Error>(bytes::Bytes::from_static(
                                                b"data: [DONE]\n\n",
                                            )),
                                            (2, flag, notify),
                                        ))
                                    }
                                    _ => {
                                        drop(flag);
                                        None
                                    }
                                }
                            },
                        );
                        return (
                            StatusCode::OK,
                            [("content-type", "text/event-stream")],
                            Body::from_stream(stream),
                        )
                            .into_response();
                    }
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        "data: {\"ok\":true}\n\ndata: [DONE]\n\n",
                    )
                        .into_response()
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/v1"), seen_auth, dropped, started)
    }

    fn uds_client(sock: &Path) -> reqwest::Client {
        reqwest::Client::builder()
            .unix_socket(sock.to_path_buf())
            .no_proxy()
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn bridge_injects_key_streams_sse_and_preserves_retry_after() {
        let (base_url, seen_auth, _dropped, _started) = spawn_mock_upstream().await;
        let bridge = LlmBridgeServer::start(&LlmBridgeSpec {
            upstreams: vec![LlmBridgeUpstream {
                base_url: base_url.clone(),
                api_key: Some("real-secret-key".into()),
                http_timeout_secs: 60,
            }],
            strip_env_vars: Vec::new(),
            managed_provider_env_vars: Vec::new(),
        })
        .unwrap();

        let client = uds_client(&bridge.sock_path);
        // Valid request: injects real Bearer key, ignores client spoofed Authorization.
        let resp = client
            .post(BRIDGE_CLIENT_URL)
            .header(HEADER_BRIDGE_TOKEN, &bridge.token)
            .header(HEADER_BRIDGE_BASE_URL, &base_url)
            .header("authorization", "Bearer spoofed")
            .body(r#"{"mode":"ok"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let text = resp.text().await.unwrap();
        assert!(text.contains(r#"{"ok":true}"#), "{text}");
        assert_eq!(
            seen_auth.lock().await.as_deref(),
            Some("Bearer real-secret-key")
        );

        // Retry-After and status code pass through verbatim.
        let resp = client
            .post(BRIDGE_CLIENT_URL)
            .header(HEADER_BRIDGE_TOKEN, &bridge.token)
            .header(HEADER_BRIDGE_BASE_URL, &base_url)
            .body(r#"{"mode":"retry"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            resp.headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()),
            Some("7")
        );
        assert!(resp.text().await.unwrap().contains("rate_limited"));

        // Redirects must NOT be followed by the bridge.
        let resp = client
            .post(BRIDGE_CLIENT_URL)
            .header(HEADER_BRIDGE_TOKEN, &bridge.token)
            .header(HEADER_BRIDGE_BASE_URL, &base_url)
            .body(r#"{"mode":"redirect"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FOUND);

        let dir = bridge.bridge_dir.clone();
        let token_file = bridge.token_file.clone();
        bridge.shutdown().await;
        assert!(!dir.exists());
        assert!(!token_file.exists());
    }

    #[tokio::test]
    async fn bridge_rejects_bad_token_disallowed_url_path_and_method() {
        let (base_url, _seen_auth, _dropped, _started) = spawn_mock_upstream().await;
        let bridge = LlmBridgeServer::start(&LlmBridgeSpec {
            upstreams: vec![LlmBridgeUpstream {
                base_url: base_url.clone(),
                api_key: Some("k".into()),
                http_timeout_secs: 60,
            }],
            strip_env_vars: Vec::new(),
            managed_provider_env_vars: Vec::new(),
        })
        .unwrap();
        let client = uds_client(&bridge.sock_path);

        // Wrong token
        let resp = client
            .post(BRIDGE_CLIENT_URL)
            .header(HEADER_BRIDGE_TOKEN, "wrong")
            .header(HEADER_BRIDGE_BASE_URL, &base_url)
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Disallowed base URL
        let resp = client
            .post(BRIDGE_CLIENT_URL)
            .header(HEADER_BRIDGE_TOKEN, &bridge.token)
            .header(HEADER_BRIDGE_BASE_URL, "http://169.254.169.254/latest")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Disallowed path / query
        let resp = client
            .post("http://mink-bridge.local/v1/models")
            .header(HEADER_BRIDGE_TOKEN, &bridge.token)
            .header(HEADER_BRIDGE_BASE_URL, &base_url)
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let resp = client
            .post("http://mink-bridge.local/v1/chat/completions?foo=bar")
            .header(HEADER_BRIDGE_TOKEN, &bridge.token)
            .header(HEADER_BRIDGE_BASE_URL, &base_url)
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // CONNECT rejected with 403
        let resp = client
            .request(
                reqwest::Method::from_bytes(b"CONNECT").unwrap(),
                BRIDGE_CLIENT_URL,
            )
            .header(HEADER_BRIDGE_TOKEN, &bridge.token)
            .header(HEADER_BRIDGE_BASE_URL, &base_url)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // GET rejected with 405
        let resp = client
            .get(BRIDGE_CLIENT_URL)
            .header(HEADER_BRIDGE_TOKEN, &bridge.token)
            .header(HEADER_BRIDGE_BASE_URL, &base_url)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);

        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn bridge_cancels_upstream_when_client_drops_stream() {
        let (base_url, _seen_auth, dropped, started) = spawn_mock_upstream().await;
        let bridge = LlmBridgeServer::start(&LlmBridgeSpec {
            upstreams: vec![LlmBridgeUpstream {
                base_url: base_url.clone(),
                api_key: Some("k".into()),
                http_timeout_secs: 60,
            }],
            strip_env_vars: Vec::new(),
            managed_provider_env_vars: Vec::new(),
        })
        .unwrap();
        let client = uds_client(&bridge.sock_path);

        let resp = client
            .post(BRIDGE_CLIENT_URL)
            .header(HEADER_BRIDGE_TOKEN, &bridge.token)
            .header(HEADER_BRIDGE_BASE_URL, &base_url)
            .body(r#"{"mode":"slow"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        started.notified().await;
        let mut stream = resp.bytes_stream();
        let first = stream.next().await.unwrap().unwrap();
        assert!(first.starts_with(b"data: {\"id\":1}"));
        drop(stream);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !dropped.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            dropped.load(Ordering::SeqCst),
            "dropping UDS stream must cancel upstream request"
        );

        bridge.shutdown().await;
    }

    #[test]
    fn token_file_is_read_and_unlinked() {
        let dir = std::env::temp_dir().join(format!("mink-tok-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t");
        std::fs::write(&path, "abc123\n").unwrap();
        assert_eq!(read_and_unlink_token_file(&path).as_deref(), Some("abc123"));
        assert!(!path.exists(), "token file must be unlinked immediately");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
