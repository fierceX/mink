//! 工作区配置（`<cwd>/.minkrc`）的读写。
//!
//! 前端设置页用它导入 provider 配置，宿主因此不必再把 `.minkrc` 随安装包打
//! 进 rawfile。密钥只以掩码形式回显，明文不出工作区文件。

use super::*;

use std::io::Write;

const MAX_CONFIG_BYTES: usize = 256 * 1024;

#[derive(Deserialize)]
pub(super) struct ConfigQuery {
    cwd: Option<PathBuf>,
}

impl ConfigQuery {
    fn path(&self, default: &std::path::Path) -> Result<PathBuf, ApiResponse> {
        let cwd = self.cwd.as_deref().unwrap_or(default);
        if !cwd.is_absolute() {
            return Err(ApiResponse::err(400, "workspace path must be absolute"));
        }
        Ok(cwd.join(".minkrc"))
    }
}

/// 只露头尾的密钥表示：回显给客户端和进日志的都是这个形式。
fn mask_secret(secret: &str) -> String {
    let secret = secret.trim();
    if secret.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 8 {
        return "****".to_string();
    }
    let head: String = chars.iter().take(4).collect();
    let tail: String = chars.iter().skip(chars.len() - 4).collect();
    format!("{head}****{tail}")
}

#[derive(Deserialize)]
pub(super) struct ConfigBody {
    text: String,
}

pub(super) async fn get_config(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<ConfigQuery>,
) -> ApiResponse {
    let path = match query.path(&state.cwd) {
        Ok(path) => path,
        Err(error) => return error,
    };
    let source = path.clone();
    let read = tokio::task::spawn_blocking(move || {
        resources::read_bounded_regular_file(&source, MAX_CONFIG_BYTES as u64)
    })
    .await;
    let (text, exists) = match read {
        Ok(Ok(text)) => (text, true),
        Ok(Err(resources::BoundedReadError::NotFound)) => (String::new(), false),
        _ => return ApiResponse::err(500, "cannot read workspace configuration"),
    };
    let parsed = mink::config_file::parse_config_file(&text);
    let (model, base_url, api_key, parse_error) = match parsed {
        Ok(file) => (
            file.provider.model.clone(),
            file.provider.base_url.clone(),
            file.provider.api_key.as_deref().map(mask_secret),
            None,
        ),
        Err(_) => (None, None, None, Some("invalid .minkrc configuration")),
    };
    ApiResponse::ok(json!({
        "path": path.display().to_string(),
        "exists": exists,
        "bytes": text.len(),
        "parse_error": parse_error,
        "model": model,
        "base_url": base_url,
        "api_key": api_key,
    }))
}

pub(super) async fn put_config(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<ConfigQuery>,
    Json(body): Json<ConfigBody>,
) -> ApiResponse {
    if body.text.len() > MAX_CONFIG_BYTES {
        return ApiResponse::err(400, "config too large (max 256 KiB)");
    }
    // 先校验再落盘：一份写坏的 `.minkrc` 会静默改变工具集与 provider，
    // 宁可拒绝也不能覆盖掉现有可用配置。
    if mink::config_file::parse_config_file(&body.text).is_err() {
        return ApiResponse::err(400, "invalid .minkrc configuration");
    }
    let path = match query.path(&state.cwd) {
        Ok(path) => path,
        Err(error) => return error,
    };
    let bytes = body.text.len();
    let target = path.clone();
    let result = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let parent = target.parent().expect("configuration has a workspace");
        // 新工作区可能还没落盘：设置页允许先把配置写到即将使用的目录。
        std::fs::create_dir_all(parent)?;
        let mut staged = tempfile::Builder::new()
            .prefix(".minkrc.staged-")
            .tempfile_in(parent)?;
        staged.write_all(body.text.as_bytes())?;
        staged.persist(target)?;
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => ApiResponse::ok(json!({ "path": path, "bytes": bytes })),
        Ok(Err(error)) => {
            ApiResponse::err(500, format!("cannot save workspace configuration: {error}"))
        }
        Err(error) => ApiResponse::err(500, format!("configuration write task failed: {error}")),
    }
}
