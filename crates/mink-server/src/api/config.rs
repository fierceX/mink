//! 工作区配置（`<cwd>/.minkrc`）的读写。
//!
//! 前端设置页用它导入 provider 配置，宿主因此不必再把 `.minkrc` 随安装包打
//! 进 rawfile。密钥只以掩码形式回显，明文不出工作区文件。

use super::*;

fn config_path(cwd: &std::path::Path) -> PathBuf {
    cwd.join(".minkrc")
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

pub(super) async fn get_config(State(state): State<Arc<ApiState>>) -> ApiResponse {
    let path = config_path(&state.cwd);
    let text = match tokio::fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return ApiResponse::err(500, format!("cannot read {}: {error}", path.display()));
        }
    };
    let parsed = mink::config_file::parse_config_file(&text);
    let (model, base_url, api_key, parse_error) = match parsed {
        Ok(file) => (
            file.provider.model.clone(),
            file.provider.base_url.clone(),
            file.provider.api_key.as_deref().map(mask_secret),
            None,
        ),
        Err(error) => (None, None, None, Some(error.to_string())),
    };
    ApiResponse::ok(json!({
        "path": path.display().to_string(),
        "exists": !text.is_empty(),
        "bytes": text.len(),
        "parse_error": parse_error,
        "model": model,
        "base_url": base_url,
        "api_key": api_key,
    }))
}

pub(super) async fn put_config(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<ConfigBody>,
) -> ApiResponse {
    if body.text.len() > 256 * 1024 {
        return ApiResponse::err(400, "config too large (max 256 KiB)");
    }
    // 先校验再落盘：一份写坏的 `.minkrc` 会静默改变工具集与 provider，
    // 宁可拒绝也不能覆盖掉现有可用配置。
    if let Err(error) = mink::config_file::parse_config_file(&body.text) {
        return ApiResponse::err(400, format!("invalid config: {error}"));
    }
    let path = config_path(&state.cwd);
    if let Some(parent) = path.parent()
        && let Err(error) = tokio::fs::create_dir_all(parent).await
    {
        return ApiResponse::err(500, format!("cannot create {}: {error}", parent.display()));
    }
    // 原子替换：先写临时文件再 rename，避免中途失败留下半截配置。
    let staged = path.with_file_name(".minkrc.staged");
    if let Err(error) = tokio::fs::write(&staged, &body.text).await {
        return ApiResponse::err(500, format!("cannot write {}: {error}", staged.display()));
    }
    if let Err(error) = tokio::fs::rename(&staged, &path).await {
        let _ = tokio::fs::remove_file(&staged).await;
        return ApiResponse::err(500, format!("cannot replace {}: {error}", path.display()));
    }
    ApiResponse::ok(json!({
        "path": path.display().to_string(),
        "bytes": body.text.len(),
    }))
}
