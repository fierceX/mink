use base64::{Engine as _, engine::general_purpose::STANDARD};
use mink::runtime::tools::ToolOutput;
use rmcp::model::{CallToolResult, ContentBlock, ReadResourceResult, ResourceContents};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_MEDIA_DECODED_BYTES: usize = 16 * 1024 * 1024;
const MAX_MEDIA_BLOCKS_PER_RESULT: usize = 16;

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
    let ext = extension_for_mime(mime_type);
    let digest = hex_encode(&Sha256::digest(&bytes));
    let filename = format!("{}-{}.{ext}", kind, &digest[..16]);

    let base_dir = resolve_media_dir();
    if create_private_media_dir(&base_dir) {
        let target = base_dir.join(&filename);
        let already_present = fs::symlink_metadata(&target)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file());
        let written =
            already_present || write_private_media_file(&base_dir, &target, &bytes).is_ok();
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
