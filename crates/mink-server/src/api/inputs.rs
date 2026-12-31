use super::*;
use crate::session::runtime::ReceiptView;

pub(super) fn runtime_or_err(
    state: &ApiState,
    id: &str,
    project: Option<&str>,
) -> Result<Arc<crate::session::runtime::SessionRuntime>, ApiResponse> {
    state
        .registry
        .active_runtime(id, project)
        .map_err(registry_error)?
        .filter(|runtime| !runtime.closed())
        .ok_or_else(|| ApiResponse::err(409, "session is not open"))
}
pub(super) fn input_query(
    entries: Vec<mink::runtime::InputReceipt>,
    request_id: Option<&str>,
) -> Vec<ReceiptView> {
    entries
        .into_iter()
        .filter(|entry| {
            request_id.map_or(
                matches!(
                    entry.status,
                    mink::runtime::InputStatus::Pending
                        | mink::runtime::InputStatus::Applying
                        | mink::runtime::InputStatus::Unapplied
                ),
                |id| entry.input_id == id,
            )
        })
        .map(ReceiptView::from)
        .collect()
}
pub(super) async fn list_inputs(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
) -> ApiResponse {
    if let Ok(runtime) = runtime_or_err(&state, &id, query.project.as_deref()) {
        return ApiResponse::ok(json!(input_query(
            runtime.inbox().entries(),
            query.request_id.as_deref()
        )));
    }
    let dir = match session_dir_or_err(&state, &id, query.project.as_deref()).await {
        Ok(d) => d,
        Err(e) => return e,
    };
    match tokio::task::spawn_blocking(move || {
        mink::runtime::session::SessionReader::new(dir).inputs()
    })
    .await
    {
        Ok(Ok(inputs)) => ApiResponse::ok(json!(input_query(inputs, query.request_id.as_deref()))),
        Ok(Err(error)) => ApiResponse::err(500, format!("cannot read inputs: {error}")),
        Err(error) => ApiResponse::err(500, format!("inputs read task failed: {error}")),
    }
}
pub(super) async fn submit_input(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
    Json(mut input): Json<mink::runtime::HumanInput>,
) -> ApiResponse {
    let runtime = match runtime_or_err(&state, &id, query.project.as_deref()) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let Some(_op) = runtime.begin_operation() else {
        return ApiResponse::err(409, "session is switching or closed");
    };
    if input.request_id.trim().is_empty() {
        return ApiResponse::err(400, "request_id must not be empty");
    }
    if input.request_id.len() > 256 {
        return ApiResponse::err(400, "request_id too long (max 256 bytes)");
    }
    if input.text.len() > 128 * 1024 {
        return ApiResponse::err(400, "input too large (max 128 KiB)");
    }
    let submitted_text = input.text.trim().to_string();
    if input.attachment_ids.len() > 8 {
        return ApiResponse::err(400, "max 8 attachments");
    }
    if !input.attachment_ids.is_empty() {
        let Some(limits) = runtime.current_image_input().limits().cloned() else {
            return ApiResponse::err(400, "image input unavailable for this session");
        };
        if input.attachment_ids.len() > limits.max_images_per_request {
            return ApiResponse::err(413, "attachments exceed session limits");
        }
        let store = runtime.attachments().clone();
        let attachment_ids = input.attachment_ids.clone();
        let read_res = tokio::task::spawn_blocking(move || {
            let mut total = 0u64;
            let mut paths = Vec::with_capacity(attachment_ids.len());
            let max_total = limits.max_image_bytes_per_request.min(16 * 1024 * 1024);
            for attachment in &attachment_ids {
                let (path, bytes) = store
                    .read(attachment, limits.max_image_bytes)
                    .map_err(|e| (400u16, e.to_string()))?;
                total += bytes.len() as u64;
                if total > max_total {
                    return Err((413u16, "attachments exceed session limits".to_string()));
                }
                paths.push(path);
            }
            Ok(paths)
        })
        .await;
        let paths = match read_res {
            Ok(Ok(paths)) => paths,
            Ok(Err((code, msg))) => return ApiResponse::err(code, msg),
            Err(error) => return ApiResponse::err(500, format!("attachment read failed: {error}")),
        };
        if input.text.trim().is_empty() {
            input.text =
                "Please use Read to inspect the attached images and respond to their contents."
                    .into();
        }
        for path in paths {
            input
                .text
                .push_str(&format!("\n[Attached image: \"{}\"]", path.display()));
        }
    }
    match state
        .registry
        .submit_input(&id, query.project.as_deref(), input, None)
    {
        Ok(receipt) => {
            // A session created without text stays untitled until a real human
            // message arrives. Run the fill under the registry's per-session
            // lock: a delete racing this write must not recreate the metadata
            // directory. Image-only input deliberately does not fill it.
            if !submitted_text.is_empty()
                && let Err(error) = state
                    .registry
                    .backfill_title(&id, query.project.as_deref(), &submitted_text)
                    .await
            {
                eprintln!("[mink-server] title backfill failed: {error}");
            }
            ApiResponse::ok(json!(ReceiptView::from(receipt)))
        }
        Err(e) => registry_error(e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InputEdit {
    revision: u64,
    text: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Revision {
    revision: u64,
}
pub(super) async fn edit_input(
    State(state): State<Arc<ApiState>>,
    AxumPath((id, input_id)): AxumPath<(String, String)>,
    Query(query): Query<ProjectQuery>,
    Json(edit): Json<InputEdit>,
) -> ApiResponse {
    if edit.text.len() > 128 * 1024 {
        return ApiResponse::err(400, "input too large (max 128 KiB)");
    }
    update_input(
        &state,
        &id,
        &input_id,
        query.project.as_deref(),
        edit.revision,
        Some(edit.text),
    )
}
pub(super) async fn withdraw_input(
    State(state): State<Arc<ApiState>>,
    AxumPath((id, input_id)): AxumPath<(String, String)>,
    Query(query): Query<ProjectQuery>,
    Json(edit): Json<Revision>,
) -> ApiResponse {
    update_input(
        &state,
        &id,
        &input_id,
        query.project.as_deref(),
        edit.revision,
        None,
    )
}
pub(super) fn update_input(
    state: &ApiState,
    id: &str,
    input_id: &str,
    project: Option<&str>,
    revision: u64,
    text: Option<String>,
) -> ApiResponse {
    let runtime = match runtime_or_err(state, id, project) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let Some(_op) = runtime.begin_operation() else {
        return ApiResponse::err(409, "session is switching or closed");
    };
    match runtime.inbox().update(input_id, revision, text) {
        Ok(receipt) => {
            runtime.publish_inputs();
            ApiResponse::ok(json!(ReceiptView::from(receipt)))
        }
        Err(e) => ApiResponse::err(409, e.to_string()),
    }
}
pub(super) async fn resume_input(
    State(state): State<Arc<ApiState>>,
    AxumPath((id, input_id)): AxumPath<(String, String)>,
    Query(query): Query<ProjectQuery>,
    Json(edit): Json<Revision>,
) -> ApiResponse {
    let runtime = match runtime_or_err(&state, &id, query.project.as_deref()) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let Some(_op) = runtime.begin_operation() else {
        return ApiResponse::err(409, "session is switching or closed");
    };
    let Some(receipt) = runtime
        .inbox()
        .entries()
        .into_iter()
        .find(|e| e.input_id == input_id)
    else {
        return ApiResponse::err(404, "input not found");
    };
    match state.registry.submit_input(
        &id,
        query.project.as_deref(),
        receipt.input,
        Some((&input_id, edit.revision)),
    ) {
        Ok(r) => ApiResponse::ok(json!(ReceiptView::from(r))),
        Err(e) => registry_error(e),
    }
}
/// 上传文件到会话工作目录的查询参数。
#[derive(serde::Deserialize)]
pub(super) struct UploadFileQuery {
    pub(super) project: Option<String>,
    /// 目标文件名（相对工作目录，不允许路径分隔符与 `..`）。
    pub(super) name: String,
}

/// 把用户给的文件名收敛成工作目录内的安全文件名。
///
/// 只接受单层名字：带路径分隔符、`..`、或以 `.` 开头（隐藏文件）的
/// 都拒绝——上传是给 agent 用的普通文件，不需要目录穿越能力。
/// 排他发布：`create_new` 是 `O_CREAT|O_EXCL`，目标已存在（含符号链接）时
/// 返回 `AlreadyExists`，不会截断也不会跟随。写入失败时删掉半成品。
fn publish_exclusive(target: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = std::fs::remove_file(target);
        return Err(error);
    }
    Ok(())
}

fn sanitize_upload_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("file name must not be empty".to_string());
    }
    if trimmed.len() > 255 {
        return Err("file name too long".to_string());
    }
    if trimmed.contains(['/', '\\', '\0']) || trimmed == "." || trimmed == ".." {
        return Err("file name must not contain path separators".to_string());
    }
    #[cfg(windows)]
    if trimmed.contains(':') {
        return Err("file name must not contain a drive or stream".to_string());
    }
    Ok(trimmed.to_string())
}

#[cfg(feature = "peer")]
pub(crate) fn write_relative_bytes_sync(
    root: &std::path::Path,
    rel_path: &str,
    bytes: &[u8],
    overwrite: bool,
) -> Result<(std::path::PathBuf, usize), (u16, String)> {
    use std::io::Write;

    let trimmed = rel_path.trim();
    if trimmed.is_empty() {
        return Err((400, "file path must not be empty".to_owned()));
    }
    if trimmed.starts_with('/') || trimmed.contains(['\\', '\0']) {
        return Err((400, "file path must be a relative POSIX path".to_owned()));
    }
    let segments: Vec<&str> = trimmed.split('/').collect();
    if segments.is_empty() || segments.len() > 32 {
        return Err((400, "invalid file path depth".to_owned()));
    }
    for seg in &segments {
        if seg.is_empty()
            || *seg == "."
            || *seg == ".."
            || seg.len() > 255
            || seg.chars().any(|c| c.is_control())
        {
            return Err((400, format!("invalid path segment: {seg}")));
        }
        #[cfg(windows)]
        if seg.contains(':') {
            return Err((400, "path segment must not contain ':'".to_owned()));
        }
        if super::resources::is_workspace_config(std::path::Path::new(seg))
            || seg.eq_ignore_ascii_case(".minkrc.toml")
        {
            return Err((403, "workspace configuration is private".to_owned()));
        }
    }

    let canonical_root = std::fs::canonicalize(root)
        .map_err(|e| (500, format!("workspace root unavailable: {e}")))?;
    if !canonical_root.is_dir() {
        return Err((400, "workspace root is not a directory".to_owned()));
    }

    // Walk and create parent directories safely, rejecting any symlink along the way.
    let mut cur = canonical_root.clone();
    for dir_seg in &segments[..segments.len() - 1] {
        cur.push(dir_seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err((400, "refusing symlink directory".to_owned()));
                }
                if !meta.is_dir() {
                    return Err((400, "parent path component is not a directory".to_owned()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&cur)
                    .map_err(|err| (500, format!("cannot create parent directory: {err}")))?;
            }
            Err(e) => return Err((500, format!("stat parent directory failed: {e}"))),
        }
        let canon_cur = std::fs::canonicalize(&cur)
            .map_err(|e| (500, format!("canonicalize parent failed: {e}")))?;
        if !canon_cur.starts_with(&canonical_root) {
            return Err((400, "path escapes the workspace".to_owned()));
        }
    }

    let file_name = segments[segments.len() - 1];
    let target = cur.join(file_name);
    match std::fs::symlink_metadata(&target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err((400, "refusing symlink target".to_owned()));
            }
            if meta.is_dir() {
                return Err((400, "target path is a directory".to_owned()));
            }
            if !overwrite {
                return Err((409, format!("file already exists: {trimmed}")));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err((500, format!("stat target failed: {e}"))),
    }

    let mut staged = tempfile::NamedTempFile::new_in(&cur)
        .map_err(|e| (500, format!("stage file failed: {e}")))?;
    staged
        .write_all(bytes)
        .and_then(|()| staged.flush())
        .map_err(|e| (500, format!("write staged file failed: {e}")))?;
    if overwrite {
        staged
            .persist(&target)
            .map_err(|e| (500, format!("atomic replace failed: {}", e.error)))?;
    } else {
        match staged.persist_noclobber(&target) {
            Ok(_file) => {}
            Err(error)
                if matches!(
                    error.error.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
                ) =>
            {
                drop(error.file);
                publish_exclusive(&target, bytes).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        (409, format!("file already exists: {trimmed}"))
                    } else {
                        (500, e.to_string())
                    }
                })?;
            }
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err((409, format!("file already exists: {trimmed}")));
            }
            Err(error) => return Err((500, error.error.to_string())),
        }
    }
    Ok((target, bytes.len()))
}

#[cfg(feature = "peer")]
pub(crate) async fn write_relative_file_in_dir(
    root: std::path::PathBuf,
    rel_path: &str,
    bytes: axum::body::Bytes,
    overwrite: bool,
) -> ApiResponse {
    let rel_owned = rel_path.to_owned();
    match tokio::task::spawn_blocking(move || {
        write_relative_bytes_sync(&root, &rel_owned, &bytes, overwrite)
    })
    .await
    {
        Ok(Ok((target, written))) => ApiResponse::ok(json!({
            "path": target.display().to_string(),
            "bytes": written,
        })),
        Ok(Err((code, msg))) => ApiResponse::err(code, msg),
        Err(error) => ApiResponse::err(500, error.to_string()),
    }
}

pub(crate) async fn write_uploaded_file_to_dir(
    cwd: std::path::PathBuf,
    raw_name: &str,
    bytes: axum::body::Bytes,
    reject_workspace_config: bool,
) -> ApiResponse {
    let file_name = match sanitize_upload_name(raw_name) {
        Ok(name) => name,
        Err(error) => return ApiResponse::err(400, error),
    };
    if reject_workspace_config
        && (super::resources::is_workspace_config(std::path::Path::new(&file_name))
            || file_name.eq_ignore_ascii_case(".minkrc.toml"))
    {
        return ApiResponse::err(403, "workspace configuration is private");
    }
    let target = cwd.join(&file_name);
    let written = bytes.len();
    let write_target = target.clone();
    match tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::Write;
        let parent = write_target.parent().expect("upload has a workspace");
        std::fs::create_dir_all(parent)?;
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        staged.write_all(&bytes)?;
        match staged.persist_noclobber(&write_target) {
            Ok(_file) => Ok(()),
            // `persist_noclobber` 在 Unix 上靠 link/linkat 发布，而鸿蒙沙箱
            // 明确拒绝 linkat（EPERM）。`O_CREAT|O_EXCL` 同样排他、不截断、
            // 不跟随符号链接，冲突仍是 AlreadyExists（→409）。
            Err(error)
                if matches!(
                    error.error.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
                ) =>
            {
                drop(error.file);
                publish_exclusive(&write_target, &bytes)
            }
            Err(error) => Err(error.into()),
        }
    })
    .await
    {
        Ok(Ok(())) => ApiResponse::ok(json!({
            "path": target.display().to_string(),
            "bytes": written,
        })),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            ApiResponse::err(409, format!("file already exists: {file_name}"))
        }
        Ok(Err(error)) => ApiResponse::err(500, error.to_string()),
        Err(error) => ApiResponse::err(500, error.to_string()),
    }
}

/// 上传一个普通文件到会话工作目录。
///
/// 与 `/attachments` 不同：那边是给模型的图片附件（存 session 私有目录，
/// 只能作为图片输入）；这里落到 `cwd`，agent 用 Read / Bash / Python 都能
/// 直接拿到。
pub(super) async fn upload_file(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<UploadFileQuery>,
    bytes: axum::body::Bytes,
) -> ApiResponse {
    let dir = match session_dir_or_err(&state, &id, query.project.as_deref()).await {
        Ok(dir) => dir,
        Err(e) => return e,
    };
    if let Ok(Some(target)) = crate::session::execution_target::read_execution_target(&dir) {
        if target.read_only {
            return ApiResponse::err(403, "该远端共享目录为只读模式，禁止上传文件");
        }
        #[cfg(feature = "peer")]
        {
            let Some(hub) = state.registry.peer_hub() else {
                return ApiResponse::err(503, "peer hub unavailable");
            };
            return crate::peer::exec_dispatcher::proxy_exec_upload_file(
                hub,
                &target.peer_id,
                &target.share_id,
                &query.name,
                bytes,
            )
            .await;
        }
        #[cfg(not(feature = "peer"))]
        {
            let _ = target;
            return ApiResponse::err(400, "remote execution requires the 'peer' feature");
        }
    }
    let runtime = match runtime_or_err(&state, &id, query.project.as_deref()) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let Some(_op) = runtime.begin_operation() else {
        return ApiResponse::err(409, "session is switching or closed");
    };
    let Some(handle) = runtime.handle() else {
        return ApiResponse::err(409, "session is not open");
    };
    write_uploaded_file_to_dir(handle.session_info().cwd.clone(), &query.name, bytes, false).await
}

pub(super) async fn upload_attachment(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
    bytes: axum::body::Bytes,
) -> ApiResponse {
    let runtime = match runtime_or_err(&state, &id, query.project.as_deref()) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let Some(_op) = runtime.begin_operation() else {
        return ApiResponse::err(409, "session is switching or closed");
    };
    let Some(limits) = runtime.current_image_input().limits().cloned() else {
        return ApiResponse::err(400, "image input unavailable for this session");
    };
    let store = runtime.attachments().clone();
    match tokio::task::spawn_blocking(move || store.upload(&bytes, &limits)).await {
        Ok(Ok(a)) => ApiResponse::ok(json!(a)),
        Ok(Err(e)) => ApiResponse::err(400, e.to_string()),
        Err(e) => ApiResponse::err(500, e.to_string()),
    }
}
pub(super) async fn read_attachment(
    State(state): State<Arc<ApiState>>,
    AxumPath((id, attachment_id)): AxumPath<(String, String)>,
    Query(query): Query<ProjectQuery>,
) -> Response {
    let dir = match session_dir_or_err(&state, &id, query.project.as_deref()).await {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let result = tokio::task::spawn_blocking(move || {
        let (_, bytes) = mink::runtime::AttachmentStore::new(dir.join("attachments"))
            .read(&attachment_id, 16 * 1024 * 1024)?;
        let info =
            mink::runtime::probe_image(&bytes).ok_or_else(|| anyhow::anyhow!("invalid image"))?;
        Ok::<_, anyhow::Error>((info.mime(), bytes))
    })
    .await;
    match result {
        Ok(Ok((mime, bytes))) => (
            [
                (axum::http::header::CONTENT_TYPE, mime),
                (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (axum::http::header::CACHE_CONTROL, "private, max-age=3600"),
            ],
            bytes,
        )
            .into_response(),
        _ => ApiResponse::err(404, "attachment unavailable").into_response(),
    }
}
