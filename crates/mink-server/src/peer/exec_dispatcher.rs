//! Control-plane remote tool dispatcher and exec client on Server A.
//!
//! Opens direct `mink-peer` RPK TLS streams (avoiding `peer::forward`'s 90s idle
//! timeout so long-running `Bash`/`Python` calls honor `ctx.timeout() + 10s`),
//! propagates cancellation by dropping the stream, caches `boot_id` with exact
//! single retry ONLY on `guard`'s `409 stale boot`, and handles Server-A-local
//! Web pasted image attachments (`<session_dir>/attachments/`) without crossing
//! the network.

use crate::api::ApiResponse;
use crate::peer::exec_protocol::{
    ExecToolCallWire, ExecToolsRequest, ExecToolsResponse, ExecWorkspacesResponse,
};
use crate::session::execution_target::{ExecutionTarget, PtcStrategy};
use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::http::{Method, StatusCode, header::CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use mink::runtime::tools::{
    ToolDispatcher, ToolError, ToolExecutionContext, ToolImageOutput, ToolOutput,
};
use mink_peer::{DialError, PeerHub, PeerTransport};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::timeout;

const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
const WORKSPACES_TIMEOUT: Duration = Duration::from_secs(15);
const FILE_PROXY_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_LOCAL_ATTACHMENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_EXEC_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
/// Client-side per-peer concurrency cap for `/api/exec/tools` calls, kept
/// comfortably below Server B's `peer_exec_tools` limit (12) so large parallel
/// read batches queue cleanly instead of tripping HTTP 429 rejections.
const MAX_CLIENT_EXEC_CONCURRENCY_PER_PEER: usize = 8;

fn peer_exec_semaphore(peer_id: &str) -> Arc<tokio::sync::Semaphore> {
    static MAP: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::HashMap<String, std::sync::Weak<tokio::sync::Semaphore>>,
        >,
    > = std::sync::OnceLock::new();
    let map = MAP.get_or_init(Default::default);
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, weak| weak.strong_count() > 0);
    if let Some(existing) = guard.get(peer_id).and_then(std::sync::Weak::upgrade) {
        return existing;
    }
    let sem = Arc::new(tokio::sync::Semaphore::new(
        MAX_CLIENT_EXEC_CONCURRENCY_PER_PEER,
    ));
    guard.insert(peer_id.to_owned(), Arc::downgrade(&sem));
    sem
}

#[derive(Debug)]
pub(crate) enum PeerExecClientError {
    Dial(DialError),
    HttpStatus { code: u16, message: String },
    Transport(String),
    Timeout,
}

impl PeerExecClientError {
    pub(crate) fn status_and_message(&self) -> (u16, String) {
        match self {
            Self::Dial(DialError::Unauthorized(_)) => {
                (403, "目标设备未授权远程执行或未启用设备互控".to_owned())
            }
            Self::Dial(DialError::IdentityMismatch(_)) => (502, "目标设备公钥校验失败".to_owned()),
            Self::Dial(DialError::Protocol(m)) => (502, format!("远程执行协议握手失败：{m}")),
            Self::Dial(DialError::Unreachable(_)) => (502, "目标执行设备离线或不可达".to_owned()),
            Self::HttpStatus { code, message } => (*code, message.clone()),
            Self::Transport(msg) => (502, format!("远程执行连接中断：{msg}")),
            Self::Timeout => (504, "远程执行请求超时".to_owned()),
        }
    }
}

fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Sends one HTTP/1.1 request directly over a `PeerTransport` stream and collects
/// the status, content-type, content-disposition, and bounded response body.
#[allow(clippy::too_many_arguments)]
async fn send_peer_http(
    transport: &impl PeerTransport,
    peer_id: &str,
    method: Method,
    uri: &str,
    boot_id: Option<&str>,
    content_type: Option<&str>,
    body: Bytes,
    max_response_bytes: usize,
) -> Result<(StatusCode, hyper::HeaderMap, Bytes), PeerExecClientError> {
    let (conn, mut stop) = transport
        .open_stream(peer_id)
        .await
        .map_err(PeerExecClientError::Dial)?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(conn.io))
        .await
        .map_err(|e| PeerExecClientError::Transport(e.to_string()))?;
    let conn_task = tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = stop.changed() => {}
            _ = connection => {}
        }
    });
    let _conn_abort = AbortOnDrop(conn_task.abort_handle());

    let mut req_builder = hyper::Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "peer");
    if let Some(boot) = boot_id {
        req_builder = req_builder.header("x-mink-boot", boot);
    }
    if let Some(ct) = content_type {
        req_builder = req_builder.header(CONTENT_TYPE, ct);
    }
    let req = req_builder
        .body(http_body_util::Full::new(body))
        .map_err(|e| PeerExecClientError::Transport(e.to_string()))?;

    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| PeerExecClientError::Transport(e.to_string()))?;
    let status = resp.status();
    let headers = resp.headers().clone();
    let limited = http_body_util::Limited::new(resp.into_body(), max_response_bytes);
    let collected = limited
        .collect()
        .await
        .map_err(|e| PeerExecClientError::Transport(e.to_string()))?;
    Ok((status, headers, collected.to_bytes()))
}

fn parse_envelope_message(body: &[u8], status: StatusCode) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v["message"].as_str().map(str::to_owned))
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()))
}

fn is_strict_stale_boot(status: StatusCode, body: &[u8]) -> bool {
    status == StatusCode::CONFLICT
        && serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_owned))
            .is_some_and(|m| m == "stale boot")
}

/// Fetches the remote node's `boot_id` from `GET /status`.
pub(crate) async fn fetch_boot_id(
    hub: &PeerHub,
    peer_id: &str,
) -> Result<String, PeerExecClientError> {
    let (status, _headers, body) = timeout(
        STATUS_TIMEOUT,
        send_peer_http(
            hub,
            peer_id,
            Method::GET,
            "/status",
            None,
            None,
            Bytes::new(),
            1024 * 1024,
        ),
    )
    .await
    .map_err(|_| PeerExecClientError::Timeout)??;
    if !status.is_success() {
        return Err(PeerExecClientError::HttpStatus {
            code: status.as_u16(),
            message: parse_envelope_message(&body, status),
        });
    }
    let parsed: Value = serde_json::from_slice(&body)
        .map_err(|e| PeerExecClientError::Transport(format!("invalid /status json: {e}")))?;
    parsed["data"]["boot_id"]
        .as_str()
        .map(str::to_owned)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| PeerExecClientError::Transport("missing boot_id in /status".to_owned()))
}

/// Queries `GET /api/exec/workspaces` on a paired remote peer.
pub(crate) async fn list_remote_workspaces(
    hub: &PeerHub,
    peer_id: &str,
) -> Result<ExecWorkspacesResponse, PeerExecClientError> {
    let (status, _headers, body) = timeout(
        WORKSPACES_TIMEOUT,
        send_peer_http(
            hub,
            peer_id,
            Method::GET,
            "/api/exec/workspaces",
            None,
            None,
            Bytes::new(),
            2 * 1024 * 1024,
        ),
    )
    .await
    .map_err(|_| PeerExecClientError::Timeout)??;
    if !status.is_success() {
        return Err(PeerExecClientError::HttpStatus {
            code: status.as_u16(),
            message: parse_envelope_message(&body, status),
        });
    }
    let parsed: Value = serde_json::from_slice(&body)
        .map_err(|e| PeerExecClientError::Transport(format!("invalid workspaces json: {e}")))?;
    serde_json::from_value(parsed["data"].clone())
        .map_err(|e| PeerExecClientError::Transport(format!("invalid workspaces payload: {e}")))
}

/// Transparently proxies `GET /api/sessions/{id}/files` to Server B's `GET /api/exec/files`,
/// enforcing the same MIME whitelist and security response headers as `peer::forward`.
pub(crate) async fn proxy_exec_get_files(
    hub: &PeerHub,
    peer_id: &str,
    share_id: &str,
    rel: &str,
    raw: bool,
    download: bool,
) -> Response {
    let uri = format!(
        "/api/exec/files?share_id={}&path={}&raw={raw}&download={download}",
        percent_encode_query(share_id),
        percent_encode_query(rel),
    );
    let result = timeout(
        FILE_PROXY_TIMEOUT,
        send_peer_http(
            hub,
            peer_id,
            Method::GET,
            &uri,
            None,
            None,
            Bytes::new(),
            MAX_EXEC_RESPONSE_BYTES,
        ),
    )
    .await;
    let (status, headers, body) = match result {
        Ok(Ok(v)) => v,
        Ok(Err(err)) => {
            let (code, msg) = err.status_and_message();
            return ApiResponse::err(code, msg).into_response();
        }
        Err(_) => return ApiResponse::err(504, "读取远端文件超时").into_response(),
    };
    let mime = headers
        .get(CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("");
    let allowed_media = matches!(
        mime,
        "text/plain"
            | "application/pdf"
            | "application/octet-stream"
            | "image/svg+xml"
            | "image/bmp"
            | "image/x-icon"
            | "image/avif"
            | "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "audio/mpeg"
            | "audio/wav"
            | "audio/ogg"
            | "audio/mp4"
            | "audio/aac"
            | "audio/flac"
            | "video/mp4"
            | "video/webm"
            | "video/quicktime"
            | "video/x-m4v"
            | "application/json"
    );
    if status.is_redirection() || !allowed_media {
        return ApiResponse::err(502, "invalid remote file response").into_response();
    }
    let mut out = Response::builder()
        .status(status)
        .header(
            CONTENT_TYPE,
            if mime == "text/plain" {
                "text/plain; charset=utf-8"
            } else {
                mime
            },
        )
        .header("cache-control", "no-store")
        .header("x-content-type-options", "nosniff");
    if mime == "image/svg+xml" {
        out = out.header("content-security-policy", "sandbox");
    }
    if let Some(disp) = headers.get("content-disposition") {
        out = out.header("content-disposition", disp);
    }
    out.body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Transparently proxies `POST /api/sessions/{id}/files` to Server B's `POST /api/exec/files`,
/// with single retry ONLY on strict `409 stale boot`.
pub(crate) async fn proxy_exec_upload_file(
    hub: &PeerHub,
    peer_id: &str,
    share_id: &str,
    name: &str,
    bytes: Bytes,
) -> ApiResponse {
    let uri = format!(
        "/api/exec/files?share_id={}&name={}",
        percent_encode_query(share_id),
        percent_encode_query(name),
    );
    let mut boot_id = match fetch_boot_id(hub, peer_id).await {
        Ok(b) => b,
        Err(err) => {
            let (code, msg) = err.status_and_message();
            return ApiResponse::err(code, msg);
        }
    };
    for attempt in 0..2 {
        let res = timeout(
            FILE_PROXY_TIMEOUT,
            send_peer_http(
                hub,
                peer_id,
                Method::POST,
                &uri,
                Some(&boot_id),
                Some("application/octet-stream"),
                bytes.clone(),
                1024 * 1024,
            ),
        )
        .await;
        match res {
            Ok(Ok((status, _headers, body))) => {
                if attempt == 0 && is_strict_stale_boot(status, &body) {
                    match fetch_boot_id(hub, peer_id).await {
                        Ok(fresh) => {
                            boot_id = fresh;
                            continue;
                        }
                        Err(err) => {
                            let (code, msg) = err.status_and_message();
                            return ApiResponse::err(code, msg);
                        }
                    }
                }
                if let Ok(parsed) = serde_json::from_slice::<Value>(&body)
                    && let Some(code) = parsed["code"].as_u64()
                {
                    return ApiResponse {
                        code: code.min(u16::MAX as u64) as u16,
                        message: parsed["message"].as_str().unwrap_or_default().to_owned(),
                        data: parsed["data"].clone(),
                    };
                }
                if status.is_success() {
                    return ApiResponse::ok(json!({ "bytes": bytes.len() }));
                }
                return ApiResponse::err(status.as_u16(), parse_envelope_message(&body, status));
            }
            Ok(Err(err)) => {
                let (code, msg) = err.status_and_message();
                return ApiResponse::err(code, msg);
            }
            Err(_) => return ApiResponse::err(504, "上传文件到远端目录超时"),
        }
    }
    ApiResponse::err(502, "上传文件到远端目录失败")
}

pub(crate) type BootIdCache = Arc<Mutex<Option<String>>>;

/// Single-flight `boot_id` resolution: holds the cache mutex across the network
/// probe so concurrent cold-start calls (or concurrent `409 stale boot` retries)
/// coalesce onto a single `GET /status` request instead of stampeding over relay.
async fn resolve_cached_boot_id_with<F, Fut>(
    cache: &BootIdCache,
    stale_boot_to_replace: Option<&str>,
    fetch: F,
) -> Result<String, PeerExecClientError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<String, PeerExecClientError>>,
{
    let mut guard = cache.lock().await;
    if let Some(cached) = guard.as_deref()
        && stale_boot_to_replace != Some(cached)
    {
        return Ok(cached.to_owned());
    }
    let fresh = fetch().await?;
    *guard = Some(fresh.clone());
    Ok(fresh)
}

async fn resolve_cached_boot_id(
    hub: &PeerHub,
    peer_id: &str,
    cache: &BootIdCache,
    stale_boot_to_replace: Option<&str>,
) -> Result<String, PeerExecClientError> {
    resolve_cached_boot_id_with(cache, stale_boot_to_replace, || fetch_boot_id(hub, peer_id)).await
}

/// Executes one tool call against a paired remote peer's `POST /api/exec/tools`
/// with client-side per-peer concurrency queueing, single-flight `boot_id`
/// resolution, `AbortOnDrop` cancellation cascade, and strict single retry ONLY
/// on `guard`'s `409 stale boot`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_remote_tool(
    hub: &PeerHub,
    peer_id: &str,
    share_id: &str,
    session_id: &str,
    boot_cache: &BootIdCache,
    call: ExecToolCallWire,
    http_timeout: Duration,
    cancel: mink::runtime::CancellationToken,
) -> Result<ExecToolsResponse, ToolError> {
    let sem = peer_exec_semaphore(peer_id);
    let _exec_permit = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(ToolError::new("remote tool execution cancelled"));
        }
        permit = sem.acquire_owned() => {
            permit.map_err(|_| ToolError::new("remote tool execution cancelled"))?
        }
    };

    let req_payload = ExecToolsRequest {
        share_id: share_id.to_owned(),
        session_id: session_id.to_owned(),
        call,
    };
    let body_bytes = Bytes::from(
        serde_json::to_vec(&req_payload)
            .map_err(|e| ToolError::new(format!("serialize remote tool call failed: {e}")))?,
    );

    let mut boot_id = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(ToolError::new("remote tool execution cancelled"));
        }
        res = resolve_cached_boot_id(hub, peer_id, boot_cache, None) => {
            res.map_err(|e| map_client_err_to_tool_err(&e, true))?
        }
    };

    for attempt in 0..2 {
        let fut = timeout(
            http_timeout,
            send_peer_http(
                hub,
                peer_id,
                Method::POST,
                "/api/exec/tools",
                Some(&boot_id),
                Some("application/json"),
                body_bytes.clone(),
                MAX_EXEC_RESPONSE_BYTES,
            ),
        );
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(ToolError::new("remote tool execution cancelled"));
            }
            res = fut => res,
        };
        let (status, _headers, resp_bytes) = match outcome {
            Ok(Ok(v)) => v,
            Ok(Err(err)) => return Err(map_client_err_to_tool_err(&err, false)),
            Err(_) => {
                return Err(ToolError::new(
                    "remote tool execution timed out waiting for execution peer (result unknown)",
                ));
            }
        };

        if attempt == 0 && is_strict_stale_boot(status, &resp_bytes) {
            let stale = boot_id.clone();
            boot_id = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(ToolError::new("remote tool execution cancelled"));
                }
                res = resolve_cached_boot_id(hub, peer_id, boot_cache, Some(&stale)) => {
                    res.map_err(|e| map_client_err_to_tool_err(&e, true))?
                }
            };
            continue;
        }

        if !status.is_success() {
            let msg = parse_envelope_message(&resp_bytes, status);
            return Err(ToolError::new(format!(
                "remote execution rejected (HTTP {}): {msg}",
                status.as_u16()
            )));
        }

        let envelope: Value = serde_json::from_slice(&resp_bytes)
            .map_err(|e| ToolError::new(format!("invalid remote tool response envelope: {e}")))?;
        let wire: ExecToolsResponse = serde_json::from_value(envelope["data"].clone())
            .map_err(|e| ToolError::new(format!("invalid remote tool response payload: {e}")))?;
        return Ok(wire);
    }

    Err(ToolError::new(
        "remote tool execution failed after stale boot refresh",
    ))
}

/// Fetches raw bytes of a file inside a remote peer's shared workspace via
/// `GET /api/exec/files?share_id=...&path=...&raw=true`.
pub(crate) async fn fetch_remote_file_bytes(
    hub: &PeerHub,
    peer_id: &str,
    share_id: &str,
    rel_path: &str,
    max_bytes: usize,
    cancel: mink::runtime::CancellationToken,
) -> Result<Bytes, ToolError> {
    let uri = format!(
        "/api/exec/files?share_id={}&path={}&raw=true&download=true",
        percent_encode_query(share_id),
        percent_encode_query(rel_path),
    );
    let fut = timeout(
        FILE_PROXY_TIMEOUT,
        send_peer_http(
            hub,
            peer_id,
            Method::GET,
            &uri,
            None,
            None,
            Bytes::new(),
            max_bytes,
        ),
    );
    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(ToolError::new("remote file read cancelled"));
        }
        res = fut => res,
    };
    let (status, _headers, body) = match outcome {
        Ok(Ok(v)) => v,
        Ok(Err(err)) => return Err(map_client_err_to_tool_err(&err, true)),
        Err(_) => return Err(ToolError::new("读取远端文件超时")),
    };
    if !status.is_success() {
        let msg = parse_envelope_message(&body, status);
        return Err(ToolError::new(format!(
            "读取远端文件失败 (HTTP {}): {msg}",
            status.as_u16()
        )));
    }
    Ok(body)
}

/// Writes raw bytes to a relative subpath inside a remote peer's shared workspace
/// via `POST /api/exec/files?share_id=...&path=...&overwrite=...`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn write_remote_file_bytes(
    hub: &PeerHub,
    peer_id: &str,
    share_id: &str,
    rel_path: &str,
    bytes: Bytes,
    overwrite: bool,
    boot_cache: &BootIdCache,
    cancel: mink::runtime::CancellationToken,
) -> Result<usize, ToolError> {
    let uri = format!(
        "/api/exec/files?share_id={}&path={}&overwrite={overwrite}",
        percent_encode_query(share_id),
        percent_encode_query(rel_path),
    );
    let mut boot_id = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(ToolError::new("remote file write cancelled"));
        }
        res = resolve_cached_boot_id(hub, peer_id, boot_cache, None) => {
            res.map_err(|e| map_client_err_to_tool_err(&e, true))?
        }
    };
    let written = bytes.len();
    for attempt in 0..2 {
        let fut = timeout(
            FILE_PROXY_TIMEOUT,
            send_peer_http(
                hub,
                peer_id,
                Method::POST,
                &uri,
                Some(&boot_id),
                Some("application/octet-stream"),
                bytes.clone(),
                1024 * 1024,
            ),
        );
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(ToolError::new("remote file write cancelled"));
            }
            res = fut => res,
        };
        let (status, _headers, body) = match outcome {
            Ok(Ok(v)) => v,
            Ok(Err(err)) => return Err(map_client_err_to_tool_err(&err, false)),
            Err(_) => return Err(ToolError::new("写入远端文件超时（结果未知）")),
        };
        if attempt == 0 && is_strict_stale_boot(status, &body) {
            let stale = boot_id.clone();
            boot_id = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(ToolError::new("remote file write cancelled"));
                }
                res = resolve_cached_boot_id(hub, peer_id, boot_cache, Some(&stale)) => {
                    res.map_err(|e| map_client_err_to_tool_err(&e, true))?
                }
            };
            continue;
        }
        if !status.is_success() {
            let msg = parse_envelope_message(&body, status);
            return Err(ToolError::new(format!(
                "写入远端文件失败 (HTTP {}): {msg}",
                status.as_u16()
            )));
        }
        return Ok(written);
    }
    Err(ToolError::new("写入远端文件失败（boot_id 刷新后仍冲突）"))
}

/// `ToolDispatcher` implementation routing execution-plane tools to a remote
/// `mink-server` execution node via `mink-peer`.
pub(crate) struct PeerToolDispatcher {
    hub: PeerHub,
    peer_id: String,
    share_id: String,
    session_id: String,
    session_dir: PathBuf,
    ptc_strategy: PtcStrategy,
    boot_id_cache: Arc<Mutex<Option<String>>>,
}

impl PeerToolDispatcher {
    pub(crate) fn new(
        hub: PeerHub,
        target: &ExecutionTarget,
        session_id: impl Into<String>,
        session_dir: PathBuf,
    ) -> Self {
        Self {
            hub,
            peer_id: target.peer_id.clone(),
            share_id: target.share_id.clone(),
            session_id: session_id.into(),
            session_dir,
            ptc_strategy: target.ptc_strategy,
            boot_id_cache: Arc::new(Mutex::new(None)),
        }
    }

    /// Checks whether a `Read` tool call targets a Web-pasted image attachment
    /// inside Server A's `<session_dir>/attachments/` directory.
    ///
    /// Security invariants:
    /// - Double-side `canonicalize` on both `<session_dir>/attachments` and target
    ///   (handles macOS `/var` -> `/private/var`).
    /// - Rejects symlinks (`symlink_metadata().is_symlink()`).
    /// - Requires a regular file inside `attachments/` that passes `probe_image`.
    fn try_read_local_attachment(&self, input: &Value) -> Option<Result<ToolOutput, ToolError>> {
        let obj = input.as_object()?;
        // Allow `{"path": "..."}` and optional `"raw": false` (unknown keys or `raw: true`
        // fall through to standard Read validation/handling).
        if !obj.keys().all(|k| matches!(k.as_str(), "path" | "raw")) {
            return None;
        }
        if let Some(raw_val) = obj.get("raw") {
            match raw_val {
                Value::Bool(false) | Value::Null => {}
                _ => return None,
            }
        }
        let raw_path = obj.get("path")?.as_str()?;
        if raw_path.ends_with(":raw") {
            return None;
        }
        let attachments_dir = self.session_dir.join("attachments");
        let canon_attachments = std::fs::canonicalize(&attachments_dir).ok()?;
        if !canon_attachments.is_dir() {
            return None;
        }
        let candidate = Path::new(raw_path);
        if !candidate.is_absolute() {
            return None;
        }
        let sym_meta = std::fs::symlink_metadata(candidate).ok()?;
        if sym_meta.file_type().is_symlink() {
            // If a symlink sits directly inside the attachments dir, fail closed locally.
            if let Some(parent) = candidate.parent()
                && let Ok(canon_parent) = std::fs::canonicalize(parent)
                && canon_parent.starts_with(&canon_attachments)
            {
                return Some(Err(ToolError::new(
                    "refusing symlink inside session attachments directory",
                )));
            }
            return None;
        }
        let canon_target = std::fs::canonicalize(candidate).ok()?;
        if !canon_target.starts_with(&canon_attachments) {
            return None;
        }
        if !sym_meta.is_file() {
            return Some(Err(ToolError::new(
                "attachment target is not a regular file",
            )));
        }
        if sym_meta.len() as usize > MAX_LOCAL_ATTACHMENT_BYTES {
            return Some(Err(ToolError::new(format!(
                "attachment file too large ({} bytes, limit {} bytes)",
                sym_meta.len(),
                MAX_LOCAL_ATTACHMENT_BYTES
            ))));
        }
        let bytes = match std::fs::read(&canon_target) {
            Ok(b) => b,
            Err(err) => {
                return Some(Err(ToolError::new(format!(
                    "failed to read attachment: {err}"
                ))));
            }
        };
        let Some(probe) = mink::runtime::probe_image(&bytes) else {
            return Some(Err(ToolError::new(
                "attachment file is not a valid supported image",
            )));
        };
        let file_name = canon_target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("attachment")
            .to_owned();
        let summary = format!(
            "Read({raw_path}) [image: {}, {}x{}, {} bytes]",
            probe.format.mime(),
            probe.width,
            probe.height,
            bytes.len(),
        );
        let image = ToolImageOutput::new(bytes)
            .with_name(file_name)
            .with_display_path(raw_path.to_owned());
        Some(Ok(ToolOutput::text(summary).with_image(image)))
    }
}

#[async_trait]
impl ToolDispatcher for PeerToolDispatcher {
    fn handles(&self, tool_name: &str) -> bool {
        match self.ptc_strategy {
            PtcStrategy::AtomicOnly => matches!(
                tool_name,
                "Read" | "Write" | "Edit" | "Glob" | "Grep" | "Bash" | "Python" | "PythonSandbox"
            ),
            PtcStrategy::OffloadRunCode => matches!(
                tool_name,
                "Read"
                    | "Write"
                    | "Edit"
                    | "Glob"
                    | "Grep"
                    | "Bash"
                    | "Python"
                    | "PythonSandbox"
                    | "RunCode"
            ),
        }
    }

    async fn execute(
        &self,
        tool_name: &str,
        input: Value,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.is_cancelled() {
            return Err(ToolError::new("remote tool execution cancelled"));
        }
        if tool_name == "Read"
            && let Some(local_result) = self.try_read_local_attachment(&input)
        {
            return local_result;
        }

        let call = ExecToolCallWire {
            call_id: ctx.call_id().to_owned(),
            name: tool_name.to_owned(),
            input,
            allowed_ptc_tools: ctx.allowed_ptc_tools().map(|s| s.to_vec()),
            memo_epoch: Some(ctx.memo_epoch()),
            timeout_ms: Some(ctx.timeout().as_millis().min(u64::MAX as u128) as u64),
        };
        let wire = execute_remote_tool(
            &self.hub,
            &self.peer_id,
            &self.share_id,
            &self.session_id,
            &self.boot_id_cache,
            call,
            ctx.timeout() + Duration::from_secs(10),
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

        let mut images = Vec::with_capacity(wire.images.len());
        for img in wire.images {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(img.bytes_base64.as_bytes())
                .map_err(|e| ToolError::new(format!("invalid base64 image from peer: {e}")))?;
            let mut out_img = ToolImageOutput::new(decoded);
            if let Some(name) = img.name {
                out_img = out_img.with_name(name);
            }
            if let Some(path) = img.display_path {
                out_img = out_img.with_display_path(path);
            }
            images.push(out_img);
        }

        let mut out = ToolOutput::text(wire.text)
            .with_success(!wire.is_error)
            .with_exit_code(wire.exit_code)
            .with_no_mutation(wire.no_mutation)
            .with_termination(wire.termination.map(Into::into))
            .with_edited_paths(wire.edited_paths)
            .with_images(images);
        if let Some(conv) = wire.conversation_content {
            out = out.with_conversation_content(conv);
        }
        if let Some(val) = wire.structured_value {
            out = out.with_structured_value(val);
        }
        Ok(out)
    }
}

fn map_client_err_to_tool_err(err: &PeerExecClientError, before_send: bool) -> ToolError {
    match err {
        PeerExecClientError::Dial(DialError::Unauthorized(msg)) => {
            ToolError::new(format!("远端执行节点未授权（命令未发出）：{msg}"))
        }
        PeerExecClientError::Dial(DialError::IdentityMismatch(msg)) => {
            ToolError::new(format!("远端执行节点公钥不匹配（命令未发出）：{msg}"))
        }
        PeerExecClientError::Dial(DialError::Unreachable(msg)) => {
            ToolError::new(format!("远端执行节点离线或不可达（命令未发出）：{msg}"))
        }
        PeerExecClientError::Dial(DialError::Protocol(msg)) => {
            ToolError::new(format!("远端执行节点协议握手失败（命令未发出）：{msg}"))
        }
        PeerExecClientError::HttpStatus { code, message } => {
            ToolError::new(format!("远端执行节点返回错误 (HTTP {code})：{message}"))
        }
        PeerExecClientError::Transport(msg) => {
            if before_send {
                ToolError::new(format!("获取远端节点状态失败（命令未发出）：{msg}"))
            } else {
                ToolError::new(format!("远端执行期间连接中断（执行结果未知）：{msg}"))
            }
        }
        PeerExecClientError::Timeout => {
            if before_send {
                ToolError::new("获取远端节点状态超时（命令未发出）")
            } else {
                ToolError::new("等待远端工具执行响应超时（执行结果未知）")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::execution_target::{
        EXECUTION_TARGET_VERSION, ExecutionTarget, PtcStrategy, read_execution_target, virtual_cwd,
        virtual_project_key, write_execution_target,
    };

    // Minimal valid 1x1 PNG bytes.
    const TINY_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, b'I',
        b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn stale_boot_detection_is_strict() {
        assert!(is_strict_stale_boot(
            StatusCode::CONFLICT,
            br#"{"code":409,"message":"stale boot","data":null}"#
        ));
        assert!(!is_strict_stale_boot(
            StatusCode::CONFLICT,
            br#"{"code":409,"message":"file already exists","data":null}"#
        ));
        assert!(!is_strict_stale_boot(
            StatusCode::INTERNAL_SERVER_ERROR,
            br#"{"code":500,"message":"stale boot","data":null}"#
        ));
    }

    #[test]
    fn local_attachment_guard_handles_valid_image_and_rejects_symlinks() -> anyhow::Result<()> {
        let base = tempfile::tempdir()?;
        let session_dir = base.path().join("sess-1");
        let attachments_dir = session_dir.join("attachments");
        std::fs::create_dir_all(&attachments_dir)?;
        let img_path = attachments_dir.join("att-1.png");
        std::fs::write(&img_path, TINY_PNG)?;
        let outside_img = base.path().join("outside.png");
        std::fs::write(&outside_img, TINY_PNG)?;

        let (hub, _rx) = PeerHub::new(base.path().join("peer"))?;
        let target = ExecutionTarget {
            version: EXECUTION_TARGET_VERSION,
            mode: "remote_peer".into(),
            peer_id: "a".repeat(64),
            peer_alias_snapshot: "Mac".into(),
            share_id: "ws_1".into(),
            share_label_snapshot: "Repo".into(),
            remote_path_display: "/tmp/repo".into(),
            read_only: false,
            allow_shell: true,
            ptc_strategy: PtcStrategy::AtomicOnly,
        };
        let dispatcher = PeerToolDispatcher::new(hub, &target, "sess-1", session_dir.clone());

        // Valid attachment inside <session_dir>/attachments/ succeeds locally,
        // including when `raw: false` is passed explicitly.
        let out = dispatcher
            .try_read_local_attachment(&json!({ "path": img_path.display().to_string() }))
            .expect("should intercept attachment")
            .expect("valid PNG should succeed");
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].bytes, TINY_PNG);

        let out_raw_false = dispatcher
            .try_read_local_attachment(&json!({
                "path": img_path.display().to_string(),
                "raw": false
            }))
            .expect("should intercept attachment with raw: false")
            .expect("valid PNG with raw: false should succeed");
        assert_eq!(out_raw_false.images.len(), 1);
        assert_eq!(out_raw_false.images[0].bytes, TINY_PNG);

        // `raw: true` or unknown fields are NOT intercepted as an image.
        assert!(
            dispatcher
                .try_read_local_attachment(&json!({
                    "path": img_path.display().to_string(),
                    "raw": true
                }))
                .is_none()
        );
        assert!(
            dispatcher
                .try_read_local_attachment(&json!({
                    "path": img_path.display().to_string(),
                    "extra": 1
                }))
                .is_none()
        );

        // Outside file is NOT intercepted (routes to Server B).
        assert!(
            dispatcher
                .try_read_local_attachment(&json!({ "path": outside_img.display().to_string() }))
                .is_none()
        );

        // `:raw` suffix is NOT intercepted as an image.
        assert!(
            dispatcher
                .try_read_local_attachment(&json!({
                    "path": format!("{}:raw", img_path.display())
                }))
                .is_none()
        );

        // Symlink inside attachments pointing outside is rejected locally.
        #[cfg(unix)]
        {
            let link_path = attachments_dir.join("evil.png");
            std::os::unix::fs::symlink(&outside_img, &link_path)?;
            let err = dispatcher
                .try_read_local_attachment(&json!({ "path": link_path.display().to_string() }))
                .expect("symlink inside attachments must be caught locally")
                .unwrap_err();
            assert!(err.message().contains("symlink"));
        }

        // ExecutionTarget sidecar round-trip + virtual_cwd / project_key determinism.
        let mut ro_target = target.clone();
        ro_target.read_only = true;
        ro_target.allow_shell = true;
        write_execution_target(&session_dir, &ro_target)?;
        let loaded = read_execution_target(&session_dir)?.expect("sidecar written");
        assert!(loaded.read_only && !loaded.allow_shell);
        let v1 = virtual_cwd(base.path(), &target.peer_id, &target.share_id)?;
        let v2 = virtual_cwd(base.path(), &target.peer_id, &target.share_id)?;
        assert_eq!(v1, v2);
        assert!(!v1.exists());
        assert_eq!(
            virtual_project_key(base.path(), &target.peer_id, &target.share_id)?,
            virtual_project_key(base.path(), &target.peer_id, &target.share_id)?
        );
        Ok(())
    }

    #[tokio::test]
    async fn resolve_cached_boot_id_coalesces_concurrent_cold_and_stale_refreshes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache: BootIdCache = Arc::new(Mutex::new(None));
        let fetch_count = Arc::new(AtomicUsize::new(0));

        // 12 concurrent cold-start callers coalesce into 1 fetch.
        let mut handles = Vec::new();
        for _ in 0..12 {
            let cache = cache.clone();
            let count = fetch_count.clone();
            handles.push(tokio::spawn(async move {
                resolve_cached_boot_id_with(&cache, None, || {
                    let count = count.clone();
                    async move {
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                        Ok(format!("boot-{n}"))
                    }
                })
                .await
                .unwrap()
            }));
        }
        for h in handles {
            assert_eq!(h.await.unwrap(), "boot-1");
        }
        assert_eq!(fetch_count.load(Ordering::SeqCst), 1);

        // 12 concurrent stale-boot retries for "boot-1" coalesce into 1 refresh -> "boot-2".
        let mut retry_handles = Vec::new();
        for _ in 0..12 {
            let cache = cache.clone();
            let count = fetch_count.clone();
            retry_handles.push(tokio::spawn(async move {
                resolve_cached_boot_id_with(&cache, Some("boot-1"), || {
                    let count = count.clone();
                    async move {
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                        Ok(format!("boot-{n}"))
                    }
                })
                .await
                .unwrap()
            }));
        }
        for h in retry_handles {
            assert_eq!(h.await.unwrap(), "boot-2");
        }
        assert_eq!(fetch_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn peer_exec_semaphore_queues_burst_and_honors_cancellation() {
        let peer = format!("test-peer-sem-{}", std::process::id());
        let sem = peer_exec_semaphore(&peer);

        // Fill all client-side permits.
        let mut held = Vec::new();
        for _ in 0..MAX_CLIENT_EXEC_CONCURRENCY_PER_PEER {
            held.push(sem.clone().try_acquire_owned().expect("slot available"));
        }
        assert!(sem.clone().try_acquire_owned().is_err());

        // A queued caller cancelled before a slot frees returns immediately.
        let cancel = mink::runtime::CancellationToken::new();
        let cancel_clone = cancel.clone();
        let sem_cancel = sem.clone();
        let cancelled_task = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = cancel_clone.cancelled() => "cancelled",
                _ = sem_cancel.acquire_owned() => "acquired",
            }
        });
        tokio::task::yield_now().await;
        cancel.cancel();
        assert_eq!(cancelled_task.await.unwrap(), "cancelled");

        // Another queued caller acquires cleanly as soon as one slot is released.
        let sem_waiter = sem.clone();
        let waiter = tokio::spawn(async move { sem_waiter.acquire_owned().await.is_ok() });
        tokio::task::yield_now().await;
        drop(held.pop());
        assert!(waiter.await.unwrap());
    }
}
