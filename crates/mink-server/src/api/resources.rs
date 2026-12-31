use super::*;

use axum::body::Body;
use axum::http::{HeaderMap, header};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Deserialize)]
pub(super) struct FilesQuery {
    project: Option<String>,
    path: Option<String>,
    /// Answer the raw bytes of one file instead of a directory listing.
    #[serde(default)]
    raw: bool,
    /// Force a download disposition even for something the viewer could render.
    #[serde(default)]
    download: bool,
}

#[derive(Deserialize, Default)]
pub(super) struct RevealFileRequest {
    #[serde(default)]
    path: Option<String>,
}

pub(super) async fn get_plan(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
) -> ApiResponse {
    let dir = match session_dir_or_err(&state, &id, query.project.as_deref()).await {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    let plan = match resource_text(&dir, "plan.md").await {
        Ok(plan) => plan,
        Err(response) => return response,
    };
    let draft = match resource_text(&dir, "plan.draft").await {
        Ok(draft) => draft,
        Err(response) => return response,
    };
    ApiResponse::ok(json!({ "plan": plan, "draft": draft }))
}

pub(super) async fn get_todo(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
) -> ApiResponse {
    let dir = match session_dir_or_err(&state, &id, query.project.as_deref()).await {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    let todo = match resource_text(&dir, "todos.json").await {
        Ok(todo) => todo,
        Err(response) => return response,
    };
    match todo {
        Some(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(v) => ApiResponse::ok(json!({ "todos": v })),
            Err(e) => ApiResponse::err(500, format!("todos.json parse error: {e}")),
        },
        None => ApiResponse::ok(json!({ "todos": null })),
    }
}

pub(super) async fn list_artifacts(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
) -> ApiResponse {
    let dir = match session_dir_or_err(&state, &id, query.project.as_deref()).await {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    let artifacts_dir = dir.join("artifacts");
    let index = match resource_text(&artifacts_dir, "index.jsonl").await {
        Ok(index) => index,
        Err(response) => return response,
    };
    let mut records = Vec::new();
    if let Some(index) = index {
        for line in index.lines() {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                records.push(v);
            }
        }
    }
    ApiResponse::ok(json!({ "artifacts": records }))
}

pub(super) const MAX_DIR_ENTRIES: usize = 2_000;

pub(crate) enum BoundedReadError {
    NotFound,
    Symlink,
    NotAFile,
    TooLarge(u64),
    Utf8,
    Io(std::io::Error),
}

pub(super) fn open_no_follow_nonblock(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    opts.open(path)
}

pub(super) fn is_symlink_open_error(error: &std::io::Error) -> bool {
    mink_config::is_symlink_open_error(error)
}

pub(super) fn read_bounded_regular_file(
    path: &std::path::Path,
    max_bytes: u64,
) -> Result<String, BoundedReadError> {
    let bytes = read_bounded_regular_bytes(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|_| BoundedReadError::Utf8)
}

/// The bytes of one regular file, never following a symlink and never blocking
/// on a FIFO or device.
///
/// Every caller goes through here: the workbench serves images, PDF and media
/// from the same route as text, and the artifact reader reuses it for its own
/// text decode.
pub(crate) fn read_bounded_regular_bytes(
    path: &std::path::Path,
    max_bytes: u64,
) -> Result<Vec<u8>, BoundedReadError> {
    use std::io::Read;

    // `O_NOFOLLOW` is Unix-only; this keeps the refusal identical where it is
    // not, instead of silently following a link to somewhere outside.
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(BoundedReadError::Symlink);
    }
    let file = match open_no_follow_nonblock(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(BoundedReadError::NotFound);
        }
        Err(error) if is_symlink_open_error(&error) => {
            return Err(BoundedReadError::Symlink);
        }
        Err(error) => return Err(BoundedReadError::Io(error)),
    };
    let meta = file.metadata().map_err(BoundedReadError::Io)?;
    if !meta.is_file() {
        return Err(BoundedReadError::NotAFile);
    }
    if meta.len() > max_bytes {
        return Err(BoundedReadError::TooLarge(meta.len()));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(BoundedReadError::Io)?;
    if buf.len() as u64 > max_bytes {
        return Err(BoundedReadError::TooLarge(buf.len() as u64));
    }
    Ok(buf)
}

pub(super) fn is_valid_artifact_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.contains('\0')
}

pub(super) async fn get_artifact(
    State(state): State<Arc<ApiState>>,
    AxumPath((id, name)): AxumPath<(String, String)>,
    Query(query): Query<ProjectQuery>,
) -> ApiResponse {
    let dir = match session_dir_or_err(&state, &id, query.project.as_deref()).await {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    // `artifact://<id>` maps to artifacts/<id>.txt; also accept the raw
    // filename. Reject anything that could escape the artifacts directory.
    if !is_valid_artifact_name(&name) {
        return ApiResponse::err(400, "invalid artifact name");
    }
    let filename = if name.ends_with(".txt") {
        name.clone()
    } else {
        format!("{name}.txt")
    };
    let path = dir.join("artifacts").join(&filename);
    // artifact 正文可达 MB 级（超长工具输出落盘）：与 `/files?raw` 的文本
    // 上限一致，防止内存放大、符号链接穿透与阻塞特殊文件。
    match tokio::task::spawn_blocking(move || read_bounded_regular_file(&path, FILE_TEXT_MAX_BYTES))
        .await
    {
        Ok(Ok(text)) => ApiResponse::ok(json!({ "name": filename, "content": text })),
        Ok(Err(BoundedReadError::NotFound)) => {
            ApiResponse::err(404, format!("artifact {name} not found"))
        }
        Ok(Err(BoundedReadError::TooLarge(len))) => ApiResponse::err(
            413,
            format!(
                "artifact {name} is {len} bytes; the REST API caps text reads at {FILE_TEXT_MAX_BYTES} bytes"
            ),
        ),
        Ok(Err(BoundedReadError::Symlink)) => {
            ApiResponse::err(400, format!("refusing symlink artifact {name}"))
        }
        Ok(Err(BoundedReadError::NotAFile)) => {
            ApiResponse::err(500, format!("failed to read artifact {name}: not a file"))
        }
        Ok(Err(BoundedReadError::Utf8)) => {
            ApiResponse::err(500, format!("artifact {name} is not valid UTF-8"))
        }
        Ok(Err(BoundedReadError::Io(error))) => {
            ApiResponse::err(500, format!("failed to read artifact {name}: {error}"))
        }
        Err(error) => ApiResponse::err(500, format!("artifact read task failed: {error}")),
    }
}

pub(crate) fn is_workspace_config(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            #[cfg(windows)]
            let name = name.split(':').next().unwrap_or(name);
            let name = name.to_ascii_lowercase();
            let name = name.trim_end_matches(['.', ' ']);
            name == ".minkrc" || name == ".minkrc.staged" || name.starts_with(".minkrc.staged-")
        })
}

/// How one workspace file may leave the server.
///
/// The workspace is untrusted input: an agent may have written a `.html` or
/// `.svg` there, and serving markup as an executable type on the app's own
/// origin would be stored XSS against the workbench. Text and code therefore go
/// out as `text/plain`, SVG carries a sandbox CSP, and anything the viewer does
/// not render is handed over as a download.
pub(super) struct FileServing {
    pub(super) content_type: &'static str,
    /// The response must carry `Content-Security-Policy: sandbox`.
    pub(super) sandboxed: bool,
    /// The viewer cannot render this: send it as an attachment.
    pub(super) attachment: bool,
    /// Ceiling for this class; text is read into a string, media into a URL.
    pub(super) max_bytes: u64,
}

/// Files whose name is the whole type: `Dockerfile`, `Makefile`, `LICENSE`,
/// `.gitignore`.
///
/// `Path::extension` answers `None` for every one of them (a leading dot makes
/// the name a stem), so an extension table alone would hand a README or a
/// Dockerfile to the reader as an unknown binary.
const NAMED_TEXT_FILES: &[&str] = &[
    ".babelrc",
    ".bashrc",
    ".dockerignore",
    ".editorconfig",
    ".env",
    ".eslintrc",
    ".gitattributes",
    ".gitignore",
    ".gitmodules",
    ".npmrc",
    ".nvmrc",
    ".prettierrc",
    ".profile",
    ".zshrc",
    "authors",
    "changelog",
    "containerfile",
    "contributors",
    "dockerfile",
    "gemfile",
    "gnumakefile",
    "justfile",
    "licence",
    "license",
    "makefile",
    "notice",
    "procfile",
    "rakefile",
    "readme",
];

/// Classify a workspace path by its extension (case-insensitive), or by its
/// whole name when the name is the type (`Makefile`, `.gitignore`).
///
/// Extensions the table does not name are `application/octet-stream` and are
/// always downloads: guessing a type for an unknown binary is how a viewer ends
/// up executing something it never meant to render.
pub(super) fn serving_for(path: &str) -> FileServing {
    let text = |content_type| FileServing {
        content_type,
        sandboxed: false,
        attachment: false,
        max_bytes: FILE_TEXT_MAX_BYTES,
    };
    let name = path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if NAMED_TEXT_FILES.contains(&name.as_str()) {
        return text("text/plain; charset=utf-8");
    }
    let extension = std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let media = |content_type| FileServing {
        content_type,
        sandboxed: false,
        attachment: false,
        max_bytes: FILE_BINARY_MAX_BYTES,
    };
    match extension.as_str() {
        "svg" => FileServing {
            content_type: "image/svg+xml",
            sandboxed: true,
            attachment: false,
            max_bytes: FILE_BINARY_MAX_BYTES,
        },
        "png" => media("image/png"),
        "jpg" | "jpeg" => media("image/jpeg"),
        "webp" => media("image/webp"),
        "gif" => media("image/gif"),
        "bmp" => media("image/bmp"),
        "ico" => media("image/x-icon"),
        "avif" => media("image/avif"),
        "pdf" => media("application/pdf"),
        "mp3" => media("audio/mpeg"),
        "wav" => media("audio/wav"),
        "ogg" | "oga" => media("audio/ogg"),
        "m4a" => media("audio/mp4"),
        "aac" => media("audio/aac"),
        "flac" => media("audio/flac"),
        "mp4" => media("video/mp4"),
        "webm" => media("video/webm"),
        "mov" => media("video/quicktime"),
        "m4v" => media("video/x-m4v"),
        // Everything below is shown as text; the body never reaches a parser.
        "txt" | "text" | "md" | "markdown" | "rst" | "log" | "csv" | "tsv" | "html" | "htm"
        | "xhtml" | "xml" | "css" | "scss" | "sass" | "less" | "js" | "mjs" | "cjs" | "jsx"
        | "ts" | "tsx" | "json" | "jsonl" | "ndjson" | "yaml" | "yml" | "toml" | "ini" | "cfg"
        | "conf" | "env" | "rs" | "py" | "rb" | "go" | "java" | "kt" | "kts" | "c" | "h" | "cc"
        | "cpp" | "hpp" | "hh" | "cs" | "swift" | "m" | "mm" | "php" | "pl" | "lua" | "r"
        | "scala" | "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat" | "cmd" | "sql" | "graphql"
        | "gql" | "proto" | "diff" | "patch" | "lock" | "ipynb" => {
            text("text/plain; charset=utf-8")
        }
        _ => FileServing {
            content_type: "application/octet-stream",
            sandboxed: false,
            attachment: true,
            max_bytes: FILE_BINARY_MAX_BYTES,
        },
    }
}

/// RFC 5987 `attr-char`: everything else is percent-encoded.
fn is_attr_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
        )
}

/// A `Content-Disposition` that survives a non-ASCII file name.
///
/// The quoted `filename` is the ASCII-safe fallback every client understands;
/// `filename*` carries the real name for the ones that do.
fn content_disposition(rel: &str, attachment: bool) -> String {
    let name = rel
        .rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or("file");
    let fallback: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::with_capacity(name.len());
    for byte in name.as_bytes() {
        if is_attr_char(*byte) {
            encoded.push(*byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!(
        "{}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}",
        if attachment { "attachment" } else { "inline" }
    )
}

/// The raw-bytes response for one workspace file.
fn raw_file_response(rel: &str, bytes: Vec<u8>, serving: &FileServing, download: bool) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, serving.content_type)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        // A file the agent just wrote is exactly what the reader came back to
        // see, so no intermediate cache may answer with the previous bytes.
        .header(header::CACHE_CONTROL, "no-store")
        .header(
            header::CONTENT_DISPOSITION,
            content_disposition(rel, download || serving.attachment),
        );
    if serving.sandboxed {
        // An inline SVG is a document: it may carry script and it is same
        // origin. Sandboxing it keeps `<img>` rendering while forbidding any
        // script, form or navigation it tries to run.
        builder = builder.header("content-security-policy", "sandbox");
    }
    builder
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn bounded_read_error_response(error: BoundedReadError, class_limit: u64) -> Response {
    let response = match error {
        BoundedReadError::NotFound => ApiResponse::err(404, "file not found"),
        BoundedReadError::Symlink => ApiResponse::err(400, "refusing symlink"),
        BoundedReadError::NotAFile => ApiResponse::err(400, "not a file"),
        BoundedReadError::TooLarge(len) => ApiResponse::err(
            413,
            format!("file too large ({len} bytes, limit {class_limit} bytes)"),
        ),
        BoundedReadError::Utf8 => ApiResponse::err(500, "file is not valid UTF-8"),
        BoundedReadError::Io(e) => ApiResponse::err(500, format!("read failed: {e}")),
    };
    response.into_response()
}

/// Shared workspace file listing / raw-bytes serving logic used by both
/// `GET /api/sessions/{id}/files` and `GET /api/exec/files`.
pub(crate) async fn serve_workspace_files(
    cwd: std::path::PathBuf,
    rel: String,
    raw: bool,
    download: bool,
) -> Response {
    match tokio::task::spawn_blocking(move || -> Response {
        let Some(target) = resolve_within(&cwd, &rel) else {
            return ApiResponse::err(400, "path escapes the workspace").into_response();
        };
        if raw {
            if is_workspace_config(&target) || is_workspace_config(std::path::Path::new(&rel)) {
                return ApiResponse::err(403, "workspace configuration is private").into_response();
            }
            let serving = serving_for(&rel);
            // Only relax text-file size limits for explicit attachment downloads;
            // inline text previews stay capped at `FILE_TEXT_MAX_BYTES` (2 MiB).
            let max_bytes = if download {
                FILE_BINARY_MAX_BYTES
            } else {
                serving.max_bytes
            };
            return match read_bounded_regular_bytes(&target, max_bytes) {
                Ok(bytes) => raw_file_response(&rel, bytes, &serving, download),
                Err(error) => bounded_read_error_response(error, max_bytes),
            };
        }
        let entries = match std::fs::read_dir(&target) {
            Ok(entries) => entries,
            Err(_) => return ApiResponse::err(404, "directory not found").into_response(),
        };
        let mut items = Vec::new();
        let mut truncated = false;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    return ApiResponse::err(500, format!("directory read failed: {error}"))
                        .into_response();
                }
            };
            if items.len() >= MAX_DIR_ENTRIES {
                truncated = true;
                break;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            // The size lets the panel label an entry it will not render
            // without another round trip; a broken link simply has none.
            let size = entry
                .metadata()
                .ok()
                .filter(|meta| meta.is_file())
                .map(|meta| meta.len());
            items.push(json!({ "name": name, "dir": is_dir, "size": size }));
        }
        items.sort_by(|a, b| {
            let da = a["dir"].as_bool().unwrap_or(false);
            let db = b["dir"].as_bool().unwrap_or(false);
            db.cmp(&da)
                .then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
        });
        ApiResponse::ok(json!({
            "path": rel,
            "dir": true,
            "items": items,
            "truncated": truncated,
        }))
        .into_response()
    })
    .await
    {
        Ok(response) => response,
        Err(error) => ApiResponse::err(500, format!("files task failed: {error}")).into_response(),
    }
}

/// `GET /api/sessions/{id}/files`.
///
/// One route, two shapes. Without `raw` it answers the directory listing in the
/// usual `ApiResponse` envelope; with `raw=true` it streams the file's bytes
/// with a type derived from the extension, because wrapping a PDF, an image or
/// an audio file in JSON would mean escaping it twice and buffering it in the
/// page just to hand it back to the browser.
pub(super) async fn get_files(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<FilesQuery>,
) -> Response {
    let dir = match session_dir_or_err(&state, &id, query.project.as_deref()).await {
        Ok(dir) => dir,
        Err(response) => return response.into_response(),
    };
    let rel = query.path.unwrap_or_default();
    let raw = query.raw;
    let download = query.download;
    if let Ok(Some(target)) = crate::session::execution_target::read_execution_target(&dir) {
        #[cfg(feature = "peer")]
        {
            let Some(hub) = state.registry.peer_hub() else {
                return ApiResponse::err(503, "peer hub unavailable").into_response();
            };
            return crate::peer::exec_dispatcher::proxy_exec_get_files(
                hub,
                &target.peer_id,
                &target.share_id,
                &rel,
                raw,
                download,
            )
            .await;
        }
        #[cfg(not(feature = "peer"))]
        {
            let _ = target;
            return ApiResponse::err(400, "remote execution requires the 'peer' feature")
                .into_response();
        }
    }
    let cwd = match tokio::task::spawn_blocking(move || Registry::read_session_cwd_sync(&dir)).await
    {
        Ok(Ok(Some(c))) => std::path::PathBuf::from(c),
        Ok(Ok(None)) => {
            return ApiResponse::err(500, "session metadata cwd is missing").into_response();
        }
        Ok(Err(error)) => {
            return ApiResponse::err(500, format!("failed to read session cwd: {error}"))
                .into_response();
        }
        Err(error) => {
            return ApiResponse::err(500, format!("files task failed: {error}")).into_response();
        }
    };
    serve_workspace_files(cwd, rel, raw, download).await
}

/// Read an optional resource file.
///
/// Only `NotFound` means "absent". Every other failure — permission denied,
/// invalid UTF-8, a directory where a file belongs, an interrupted read — is
/// returned so the caller can report a real error instead of an empty state.
pub(super) async fn read_optional(path: &std::path::Path) -> std::io::Result<Option<String>> {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Read one authoritative resource file, naming it when the read fails.
pub(super) async fn resource_text(
    dir: &std::path::Path,
    name: &str,
) -> Result<Option<String>, ApiResponse> {
    match read_optional(&dir.join(name)).await {
        Ok(text) => Ok(text),
        Err(error) => Err(ApiResponse::err(
            500,
            format!("failed to read {name}: {error}"),
        )),
    }
}

/// Join `rel` onto `root`, refusing any path that escapes `root`.
pub(crate) fn resolve_within(root: &std::path::Path, rel: &str) -> Option<std::path::PathBuf> {
    let rel_path = std::path::Path::new(rel);
    let joined = root.join(rel_path);
    let canonical_root = std::fs::canonicalize(root).ok()?;
    // 目标可能不存在（目录浏览场景 target 是已存在目录；raw 场景是文件）。
    // 对已存在路径做 canonicalize 校验；不存在的路径按组件词法校验。
    if let Ok(canonical) = std::fs::canonicalize(&joined) {
        return canonical.starts_with(&canonical_root).then_some(canonical);
    }
    if rel_path.is_absolute() {
        return None;
    }
    let mut components = std::path::PathBuf::from(&canonical_root);
    for comp in rel_path.components() {
        match comp {
            std::path::Component::Normal(c) => components.push(c),
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    Some(components)
}

const REVEAL_MIN_INTERVAL: Duration = Duration::from_millis(500);
static LAST_REVEAL_AT: Mutex<Option<Instant>> = Mutex::new(None);

#[cfg(all(unix, not(target_os = "macos")))]
fn find_executable_in_path(name: &str, path_var: Option<&std::ffi::OsStr>) -> bool {
    let Some(paths) = path_var else {
        return false;
    };
    for dir in std::env::split_paths(paths) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if candidate
                    .metadata()
                    .map(|m| m.permissions().mode() & 0o111 != 0)
                    .unwrap_or(false)
                {
                    return true;
                }
            }
            #[cfg(not(unix))]
            {
                return true;
            }
        }
    }
    false
}

#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn unix_desktop_reveal_available(
    display: Option<&str>,
    wayland_display: Option<&str>,
    has_xdg_open: bool,
    has_dbus_send: bool,
) -> bool {
    let has_session = display.is_some_and(|v| !v.trim().is_empty())
        || wayland_display.is_some_and(|v| !v.trim().is_empty());
    has_session && (has_xdg_open || has_dbus_send)
}

fn platform_supports_reveal() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::path::Path::new("/usr/bin/open").is_file()
    }
    #[cfg(target_os = "windows")]
    {
        true
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let display = std::env::var("DISPLAY").ok();
        let wayland = std::env::var("WAYLAND_DISPLAY").ok();
        let path_env = std::env::var_os("PATH");
        let has_xdg = find_executable_in_path("xdg-open", path_env.as_deref());
        let has_dbus = find_executable_in_path("dbus-send", path_env.as_deref());
        unix_desktop_reveal_available(display.as_deref(), wayland.as_deref(), has_xdg, has_dbus)
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// Whether this server process may reveal workspace files in the local OS file
/// manager. Strictly requires loopback-only binding with no remote allowlist
/// and an available local desktop file manager.
pub(crate) fn can_reveal_files(guard: Option<&super::middleware::HostGuardConfig>) -> bool {
    guard.is_some_and(|g| g.loopback_only && g.allowed_hosts.is_empty())
        && platform_supports_reveal()
}

fn validate_reveal_headers(headers: &HeaderMap) -> Result<(), ApiResponse> {
    if headers.contains_key("forwarded")
        || headers.contains_key("x-forwarded-for")
        || headers.contains_key("x-real-ip")
    {
        return Err(ApiResponse::err(403, "loopback only"));
    }
    if let Some(host_raw) = headers.get(header::HOST) {
        let Some((host_auth, hostname)) = host_raw
            .to_str()
            .ok()
            .and_then(super::middleware::parse_authority)
        else {
            return Err(ApiResponse::err(403, "loopback only"));
        };
        if !super::middleware::is_loopback_hostname(&hostname) {
            return Err(ApiResponse::err(403, "loopback only"));
        }
        if let Some(origin_raw) = headers.get(header::ORIGIN) {
            let valid = origin_raw.to_str().ok().is_some_and(|origin| {
                let origin = origin.trim().to_ascii_lowercase();
                origin == format!("http://{host_auth}") || origin == format!("https://{host_auth}")
            });
            if !valid {
                return Err(ApiResponse::err(403, "loopback only"));
            }
        }
    }
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        let site = site.trim();
        if !site.eq_ignore_ascii_case("same-origin") && !site.eq_ignore_ascii_case("none") {
            return Err(ApiResponse::err(403, "loopback only"));
        }
    }
    Ok(())
}

fn check_reveal_throttle_at(last_slot: &Mutex<Option<Instant>>, now: Instant) -> bool {
    let mut last = last_slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(prev) = *last
        && now.saturating_duration_since(prev) < REVEAL_MIN_INTERVAL
    {
        return false;
    }
    *last = Some(now);
    true
}

#[cfg(all(unix, not(target_os = "macos")))]
fn file_uri_for_path(path: &std::path::Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

async fn run_reveal_command(target: &std::path::Path, is_dir: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = tokio::process::Command::new("/usr/bin/open");
        if !is_dir {
            cmd.arg("-R");
        }
        cmd.arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let output = tokio::time::timeout(Duration::from_secs(5), cmd.output())
            .await
            .map_err(|_| "timed out opening Finder".to_string())?
            .map_err(|e| format!("failed to launch Finder: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                "Finder failed to reveal target".to_string()
            } else {
                stderr
            });
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let mut cmd = tokio::process::Command::new("explorer.exe");
        if is_dir {
            cmd.arg(target);
        } else {
            let mut arg = std::ffi::OsString::from("/select,");
            arg.push(target.as_os_str());
            cmd.arg(arg);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn()
            .map_err(|e| format!("failed to launch Explorer: {e}"))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let path_env = std::env::var_os("PATH");
        if !is_dir && find_executable_in_path("dbus-send", path_env.as_deref()) {
            let uri = file_uri_for_path(target);
            let mut cmd = tokio::process::Command::new("dbus-send");
            cmd.args([
                "--session",
                "--dest=org.freedesktop.FileManager1",
                "--type=method_call",
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1.ShowItems",
                &format!("array:string:{uri}"),
                "string:",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
            if let Ok(Ok(status)) = tokio::time::timeout(Duration::from_secs(3), cmd.status()).await
                && status.success()
            {
                return Ok(());
            }
        }
        let open_dir = if is_dir {
            target
        } else {
            target.parent().unwrap_or(target)
        };
        let mut cmd = tokio::process::Command::new("xdg-open");
        cmd.arg(open_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let output = tokio::time::timeout(Duration::from_secs(5), cmd.output())
            .await
            .map_err(|_| "timed out opening file manager".to_string())?
            .map_err(|e| format!("failed to launch file manager: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                "file manager failed to open target".to_string()
            } else {
                stderr
            });
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, is_dir);
        Err("file reveal is not supported on this platform".to_string())
    }
}

/// `POST /api/sessions/{id}/files/reveal` (local desktop loopback only).
///
/// Never mounted in `peer_business`: a remote peer must never trigger OS UI
/// windows on the host.
pub(super) async fn reveal_file(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
    guard: Option<axum::Extension<Arc<super::middleware::HostGuardConfig>>>,
    headers: HeaderMap,
    payload: Option<Json<RevealFileRequest>>,
) -> ApiResponse {
    if !can_reveal_files(guard.as_ref().map(|g| g.0.as_ref())) {
        return ApiResponse::err(
            403,
            "file reveal is only available on a local desktop server",
        );
    }
    if let Err(err_resp) = validate_reveal_headers(&headers) {
        return err_resp;
    }
    let dir = match session_dir_or_err(&state, &id, query.project.as_deref()).await {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    if crate::session::execution_target::read_execution_target(&dir)
        .ok()
        .flatten()
        .is_some()
    {
        return ApiResponse::err(403, "remote execution workspace cannot be revealed locally");
    }
    let rel = payload.and_then(|Json(body)| body.path).unwrap_or_default();
    let rel_for_lookup = rel.clone();
    let resolved =
        tokio::task::spawn_blocking(move || -> Result<(std::path::PathBuf, bool), ApiResponse> {
            let cwd = match Registry::read_session_cwd_sync(&dir) {
                Ok(Some(c)) => std::path::PathBuf::from(c),
                Ok(None) => return Err(ApiResponse::err(500, "session metadata cwd is missing")),
                Err(error) => {
                    return Err(ApiResponse::err(
                        500,
                        format!("failed to read session cwd: {error}"),
                    ));
                }
            };
            let canonical_root = match std::fs::canonicalize(&cwd) {
                Ok(root) => root,
                Err(_) => return Err(ApiResponse::err(404, "workspace directory not found")),
            };
            let Some(target) = resolve_within(&cwd, &rel_for_lookup) else {
                return Err(ApiResponse::err(400, "path escapes the workspace"));
            };
            if is_workspace_config(&target)
                || is_workspace_config(std::path::Path::new(&rel_for_lookup))
            {
                return Err(ApiResponse::err(403, "workspace configuration is private"));
            }
            // Explicitly verify target exists and is not a symlink (`resolve_within`
            // lexically joins non-existent paths).
            let joined = cwd.join(std::path::Path::new(&rel_for_lookup));
            let meta = match std::fs::symlink_metadata(&joined) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(ApiResponse::err(404, "file not found"));
                }
                Err(error) => return Err(ApiResponse::err(500, format!("stat failed: {error}"))),
            };
            if meta.file_type().is_symlink() {
                return Err(ApiResponse::err(400, "refusing symlink"));
            }
            if !meta.is_file() && !meta.is_dir() {
                return Err(ApiResponse::err(
                    400,
                    "target must be a regular file or directory",
                ));
            }
            let canonical = match std::fs::canonicalize(&joined) {
                Ok(c) => c,
                Err(_) => return Err(ApiResponse::err(404, "file not found")),
            };
            if !canonical.starts_with(&canonical_root) {
                return Err(ApiResponse::err(400, "path escapes the workspace"));
            }
            Ok((canonical, meta.is_dir()))
        })
        .await;

    let (target, is_dir) = match resolved {
        Ok(Ok(pair)) => pair,
        Ok(Err(err_resp)) => return err_resp,
        Err(error) => return ApiResponse::err(500, format!("reveal task failed: {error}")),
    };

    if !check_reveal_throttle_at(&LAST_REVEAL_AT, Instant::now()) {
        return ApiResponse::err(429, "too many reveal requests");
    }

    match run_reveal_command(&target, is_dir).await {
        Ok(()) => ApiResponse::ok(json!({
            "revealed": true,
            "path": rel,
            "dir": is_dir,
        })),
        Err(message) => ApiResponse::err(422, message),
    }
}

#[cfg(test)]
mod reveal_tests {
    use super::*;

    #[test]
    fn unix_desktop_reveal_requires_display_and_tool() {
        assert!(!unix_desktop_reveal_available(None, None, true, true));
        assert!(!unix_desktop_reveal_available(
            Some(""),
            Some("   "),
            true,
            true
        ));
        assert!(!unix_desktop_reveal_available(
            Some(":0"),
            None,
            false,
            false
        ));
        assert!(unix_desktop_reveal_available(Some(":0"), None, true, false));
        assert!(unix_desktop_reveal_available(
            None,
            Some("wayland-0"),
            false,
            true
        ));
    }

    #[test]
    fn reveal_header_guard_rejects_forwarded_and_cross_site() {
        let mut forwarded = HeaderMap::new();
        forwarded.insert("x-forwarded-for", "1.2.3.4".parse().unwrap());
        assert!(validate_reveal_headers(&forwarded).is_err());

        let mut cross_site = HeaderMap::new();
        cross_site.insert("sec-fetch-site", "cross-site".parse().unwrap());
        assert!(validate_reveal_headers(&cross_site).is_err());

        let mut same_site = HeaderMap::new();
        same_site.insert("sec-fetch-site", "same-site".parse().unwrap());
        assert!(validate_reveal_headers(&same_site).is_err());

        let mut bad_origin = HeaderMap::new();
        bad_origin.insert(header::HOST, "127.0.0.1:8765".parse().unwrap());
        bad_origin.insert(header::ORIGIN, "http://evil.example".parse().unwrap());
        assert!(validate_reveal_headers(&bad_origin).is_err());

        let mut valid = HeaderMap::new();
        valid.insert(header::HOST, "127.0.0.1:8765".parse().unwrap());
        valid.insert(header::ORIGIN, "http://127.0.0.1:8765".parse().unwrap());
        valid.insert("sec-fetch-site", "same-origin".parse().unwrap());
        assert!(validate_reveal_headers(&valid).is_ok());
    }

    #[test]
    fn reveal_throttle_blocks_burst_within_window() {
        let slot = Mutex::new(None);
        let t0 = Instant::now();
        assert!(check_reveal_throttle_at(&slot, t0));
        assert!(!check_reveal_throttle_at(
            &slot,
            t0 + Duration::from_millis(100)
        ));
        assert!(check_reveal_throttle_at(
            &slot,
            t0 + Duration::from_millis(500)
        ));
    }
}
