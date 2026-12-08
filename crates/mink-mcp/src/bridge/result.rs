use base64::{Engine as _, engine::general_purpose::STANDARD};
use mink::runtime::tools::{ToolError, ToolOutput};
use rmcp::model::{
    CallToolResult, ContentBlock, GetPromptResult, ReadResourceResult, ResourceContents,
};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_MEDIA_DECODED_BYTES: usize = 16 * 1024 * 1024;
const MAX_MEDIA_BLOCKS_PER_RESULT: usize = 16;
const MAX_MEDIA_CACHE_FILES: usize = 256;
const MAX_MEDIA_CACHE_BYTES: u64 = 128 * 1024 * 1024;

pub async fn convert_call_tool_result_async(
    result: CallToolResult,
    cwd: PathBuf,
) -> Result<ToolOutput, ToolError> {
    tokio::task::spawn_blocking(move || convert_call_tool_result(result, &cwd))
        .await
        .map_err(|err| ToolError::new(format!("rendering MCP tool output failed: {err}")))
}

pub async fn render_read_resource_result_async(
    uri: String,
    result: ReadResourceResult,
    cwd: PathBuf,
) -> Result<String, ToolError> {
    tokio::task::spawn_blocking(move || render_read_resource_result(&uri, result, &cwd))
        .await
        .map_err(|err| ToolError::new(format!("rendering MCP resource failed: {err}")))
}

pub async fn render_prompt_result_async(
    result: GetPromptResult,
    cwd: PathBuf,
) -> Result<String, ToolError> {
    tokio::task::spawn_blocking(move || render_prompt_result(&result, Some(&cwd)))
        .await
        .map_err(|err| ToolError::new(format!("rendering MCP prompt failed: {err}")))
}

pub fn render_prompt_result(result: &GetPromptResult, cwd: Option<&Path>) -> String {
    let mut lines = Vec::new();
    if let Some(desc) = result.description.as_deref()
        && !desc.trim().is_empty()
    {
        lines.push(desc.trim().to_string());
    }
    let mut remaining_media = MAX_MEDIA_BLOCKS_PER_RESULT;
    for msg in &result.messages {
        let rendered = render_content_block_with_budget(&msg.content, cwd, &mut remaining_media);
        if !rendered.is_empty() {
            lines.push(format!("[{:?}]\n{rendered}", msg.role));
        }
    }
    lines.join("\n\n")
}

pub fn convert_call_tool_result(result: CallToolResult, cwd: &Path) -> ToolOutput {
    let mut parts = Vec::new();
    let mut remaining_media = MAX_MEDIA_BLOCKS_PER_RESULT;
    for block in &result.content {
        parts.push(render_content_block_with_budget(
            block,
            Some(cwd),
            &mut remaining_media,
        ));
    }

    let mut text = parts
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");

    if text.is_empty()
        && let Some(structured) = &result.structured_content
    {
        text = serde_json::to_string_pretty(structured).unwrap_or_else(|_| structured.to_string());
    }

    let is_error = result.is_error == Some(true);
    if is_error && text.is_empty() {
        text = "MCP tool returned an error without details.".to_string();
    }

    let mut output = ToolOutput::text(text);
    output.success = !is_error;
    if let Some(structured) = result.structured_content {
        output = output.with_structured_value(structured);
    }
    output
}

pub fn render_read_resource_result(uri: &str, result: ReadResourceResult, cwd: &Path) -> String {
    if result.contents.is_empty() {
        return format!("Resource {uri} returned empty contents.");
    }
    let mut remaining = MAX_MEDIA_BLOCKS_PER_RESULT;
    result
        .contents
        .iter()
        .map(|item| render_resource_contents(item, Some(cwd), &mut remaining))
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn render_content_block(block: &ContentBlock, cwd: Option<&Path>) -> String {
    let mut remaining = MAX_MEDIA_BLOCKS_PER_RESULT;
    render_content_block_with_budget(block, cwd, &mut remaining)
}

fn render_content_block_with_budget(
    block: &ContentBlock,
    cwd: Option<&Path>,
    remaining_media: &mut usize,
) -> String {
    match block {
        ContentBlock::Text(text) => text.text.clone(),
        ContentBlock::Image(img) => {
            if *remaining_media == 0 {
                return format!(
                    "[MCP image ({}): omitted because result exceeded {} media blocks]",
                    img.mime_type, MAX_MEDIA_BLOCKS_PER_RESULT
                );
            }
            *remaining_media -= 1;
            persist_base64_media(&img.data, &img.mime_type, "image", cwd, true)
        }
        ContentBlock::Audio(audio) => {
            if *remaining_media == 0 {
                return format!(
                    "[MCP audio ({}): omitted because result exceeded {} media blocks]",
                    audio.mime_type, MAX_MEDIA_BLOCKS_PER_RESULT
                );
            }
            *remaining_media -= 1;
            persist_base64_media(&audio.data, &audio.mime_type, "audio", cwd, false)
        }
        ContentBlock::Resource(embedded) => {
            render_resource_contents(&embedded.resource, cwd, remaining_media)
        }
        ContentBlock::ResourceLink(link) => {
            let desc = link
                .description
                .as_deref()
                .map(|d| format!(" — {d}"))
                .unwrap_or_default();
            let mime = link
                .mime_type
                .as_deref()
                .map(|m| format!(" ({m})"))
                .unwrap_or_default();
            format!("[ResourceLink: {} ({}){mime}{desc}]", link.name, link.uri)
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "<unknown MCP content>".into()),
    }
}

fn render_resource_contents(
    contents: &ResourceContents,
    cwd: Option<&Path>,
    remaining_media: &mut usize,
) -> String {
    match contents {
        ResourceContents::TextResourceContents {
            uri,
            mime_type,
            text,
            ..
        } => {
            let mime = mime_type
                .as_deref()
                .map(|m| format!(" ({m})"))
                .unwrap_or_default();
            format!("[Resource: {uri}{mime}]\n{text}")
        }
        ResourceContents::BlobResourceContents {
            uri,
            mime_type,
            blob,
            ..
        } => {
            let mime = mime_type.as_deref().unwrap_or("application/octet-stream");
            if mime.starts_with("image/") {
                if *remaining_media == 0 {
                    return format!(
                        "[Resource: {uri} ({mime})]\n[MCP image ({mime}): omitted because result exceeded {MAX_MEDIA_BLOCKS_PER_RESULT} media blocks]"
                    );
                }
                *remaining_media -= 1;
                let saved = persist_base64_media(blob, mime, "image", cwd, true);
                format!("[Resource: {uri} ({mime})]\n{saved}")
            } else {
                format!(
                    "[Binary resource: {uri} ({mime}), {} base64 chars]",
                    blob.len()
                )
            }
        }
        _ => "<unsupported MCP resource contents>".to_string(),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn persist_base64_media(
    b64: &str,
    mime_type: &str,
    kind: &str,
    cwd: Option<&Path>,
    hint_read: bool,
) -> String {
    let trimmed = b64.trim();
    let max_b64_len = (MAX_MEDIA_DECODED_BYTES / 3 + 2) * 4;
    if trimmed.len() > max_b64_len {
        return format!(
            "[MCP {kind} ({mime_type}): payload exceeds 16 MiB limit and was not saved]"
        );
    }
    let Ok(bytes) = STANDARD.decode(trimmed) else {
        return format!("[MCP {kind} ({mime_type}): invalid base64 payload]");
    };
    if bytes.len() > MAX_MEDIA_DECODED_BYTES {
        return format!(
            "[MCP {kind} ({mime_type}): payload exceeds 16 MiB limit and was not saved]"
        );
    }
    let Some(_cwd) = cwd else {
        return format!(
            "[MCP {kind} ({mime_type}, {} bytes, omitted from prompt preview)]",
            bytes.len()
        );
    };
    let base_dir = resolve_media_dir();
    persist_base64_media_in_dir(
        &bytes,
        mime_type,
        kind,
        hint_read,
        &base_dir,
        MAX_MEDIA_CACHE_FILES,
        MAX_MEDIA_CACHE_BYTES,
    )
}

fn persist_base64_media_in_dir(
    bytes: &[u8],
    mime_type: &str,
    kind: &str,
    hint_read: bool,
    base_dir: &Path,
    max_files: usize,
    max_bytes: u64,
) -> String {
    let ext = extension_for_mime(mime_type);
    let digest = hex_encode(&Sha256::digest(bytes));
    let filename = format!("{}-{}.{ext}", kind, &digest[..16]);

    if create_private_media_dir(base_dir) {
        let target = base_dir.join(&filename);
        let already_present = fs::symlink_metadata(&target)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file());
        if already_present && let Ok(file) = fs::OpenOptions::new().write(true).open(&target) {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
        let written = if already_present {
            true
        } else {
            evict_media_cache(
                base_dir,
                max_files.saturating_sub(1),
                max_bytes.saturating_sub(bytes.len() as u64),
            );
            write_private_media_file(base_dir, &target, bytes).is_ok()
        };
        if written && hint_read {
            return format!(
                "[MCP {kind} ({mime_type}, {} bytes) saved to {}. Use Read on this path if vision is enabled.]",
                bytes.len(),
                target.display()
            );
        }
        if written {
            return format!(
                "[MCP {kind} ({mime_type}, {} bytes) saved to {}.]",
                bytes.len(),
                target.display()
            );
        }
    }

    format!(
        "[MCP {kind} ({mime_type}, {} bytes, could not persist to disk)]",
        bytes.len()
    )
}

fn evict_media_cache(base_dir: &Path, target_max_files: usize, target_max_bytes: u64) {
    let Ok(entries) = fs::read_dir(base_dir) else {
        return;
    };
    let mut items: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total_bytes = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(".media.tmp-") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let len = meta.len();
        total_bytes = total_bytes.saturating_add(len);
        let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        items.push((path, len, mtime));
    }
    if items.len() <= target_max_files && total_bytes <= target_max_bytes {
        return;
    }
    items.sort_by_key(|(_, _, mtime)| *mtime);
    let mut remaining_files = items.len();
    for (path, len, _) in items {
        if remaining_files <= target_max_files && total_bytes <= target_max_bytes {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            remaining_files = remaining_files.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
}

fn create_private_media_dir(base_dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        if let Ok(meta) = fs::symlink_metadata(base_dir) {
            if meta.file_type().is_symlink()
                || !meta.is_dir()
                || meta.uid() != unsafe { libc::geteuid() }
            {
                return false;
            }
            if meta.permissions().mode() & 0o777 != 0o700 {
                return fs::set_permissions(base_dir, fs::Permissions::from_mode(0o700)).is_ok();
            }
            return true;
        }
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        if builder.create(base_dir).is_err() {
            return false;
        }
        let Ok(meta) = fs::symlink_metadata(base_dir) else {
            return false;
        };
        if meta.file_type().is_symlink()
            || !meta.is_dir()
            || meta.uid() != unsafe { libc::geteuid() }
        {
            return false;
        }
        fs::set_permissions(base_dir, fs::Permissions::from_mode(0o700)).is_ok()
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(base_dir).is_ok()
    }
}

fn write_private_media_file(base_dir: &Path, target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = base_dir.join(format!(".media.tmp-{pid}-{seq}"));
    struct TempCleanup(Option<PathBuf>);
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                let _ = fs::remove_file(p);
            }
        }
    }
    let mut cleanup = TempCleanup(Some(tmp_path.clone()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_path, target)?;
    cleanup.0 = None;
    Ok(())
}

pub fn resolve_media_dir() -> PathBuf {
    #[cfg(unix)]
    {
        let uid = unsafe { libc::geteuid() };
        std::env::temp_dir().join(format!("mink-mcp-media-{uid}"))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("mink-mcp-media")
    }
}

fn extension_for_mime(mime: &str) -> &'static str {
    let main = mime.split(';').next().unwrap_or("").trim();
    match main {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/ogg" => "ogg",
        _ => "bin",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::PromptMessage;

    #[test]
    fn media_cache_eviction_caps_count_and_bytes_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("media");
        let a = vec![1u8; 64];
        let b = vec![2u8; 64];
        let c = vec![3u8; 64];

        let out_a = persist_base64_media_in_dir(&a, "image/png", "image", true, &base, 2, 160);
        assert!(out_a.contains("saved to"), "{out_a}");
        std::thread::sleep(std::time::Duration::from_millis(15));
        let out_b = persist_base64_media_in_dir(&b, "image/png", "image", true, &base, 2, 160);
        assert!(out_b.contains("saved to"), "{out_b}");
        std::thread::sleep(std::time::Duration::from_millis(15));
        let out_c = persist_base64_media_in_dir(&c, "image/png", "image", true, &base, 2, 160);
        assert!(out_c.contains("saved to"), "{out_c}");

        let count = fs::read_dir(&base).unwrap().count();
        assert_eq!(count, 2, "oldest entry must be evicted at max_files=2");
    }

    #[test]
    fn render_prompt_result_shares_media_budget_across_messages() {
        let b64 = STANDARD.encode(b"fake-img");
        let mut messages = Vec::new();
        for _ in 0..18 {
            let msg: PromptMessage = serde_json::from_value(serde_json::json!({
                "role": "user",
                "content": {
                    "type": "image",
                    "data": b64,
                    "mimeType": "image/png"
                }
            }))
            .unwrap();
            messages.push(msg);
        }
        let result = GetPromptResult::new(messages);
        let rendered = render_prompt_result(&result, None);
        let omitted = rendered.matches("exceeded 16 media blocks").count();
        assert_eq!(
            omitted, 2,
            "expected 16 allowed + 2 omitted across messages: {rendered}"
        );
    }
}
