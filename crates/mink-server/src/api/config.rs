//! 工作区配置（`<cwd>/.minkrc`）的读写。
//!
//! 前端设置页用它导入 provider 配置，宿主因此不必再把 `.minkrc` 随安装包打
//! 进 rawfile。密钥只以掩码形式回显，明文不出工作区文件。

use super::*;

use std::io::Write;

use toml_edit::{DocumentMut, Item, Table, value};

use mink_config::MAX_CONFIG_BYTES;

#[derive(Deserialize)]
pub(super) struct ConfigQuery {
    cwd: Option<PathBuf>,
    /// `user` = 用户级（`$MINK_HOME/.minkrc`）；缺省或 `workspace` = `<cwd>/.minkrc`。
    scope: Option<String>,
}

/// 配置落盘的作用域。
///
/// `User` 是跨工作区的默认值（桌面 `~/.minkrc`、手机 `<filesDir>/home/.minkrc`），
/// `Workspace` 只覆盖当前工作区。两者的路径都由服务端算，客户端不传路径。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    User,
    Workspace,
}

impl Scope {
    fn as_str(self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::Workspace => "workspace",
        }
    }
}

impl ConfigQuery {
    fn scope(&self) -> Result<Scope, ApiResponse> {
        match self.scope.as_deref().map(str::trim).unwrap_or_default() {
            "" | "workspace" => Ok(Scope::Workspace),
            "user" => Ok(Scope::User),
            other => Err(ApiResponse::err(400, format!("unknown scope `{other}`"))),
        }
    }

    fn path(&self, default: &std::path::Path) -> Result<(PathBuf, Scope), ApiResponse> {
        let scope = self.scope()?;
        let path = match scope {
            Scope::User => crate::session::agent_config::user_config_path().ok_or_else(|| {
                ApiResponse::err(
                    409,
                    "user-level configuration path is unavailable (set MINK_HOME or HOME)",
                )
            })?,
            Scope::Workspace => {
                let cwd = self.cwd.as_deref().unwrap_or(default);
                if !cwd.is_absolute() {
                    return Err(ApiResponse::err(400, "workspace path must be absolute"));
                }
                cwd.join(".minkrc")
            }
        };
        Ok((path, scope))
    }
}

/// 校验失败时的错误文案。
///
/// 解析器的完整错误会**回显出错的那段源码**（`2 | api_key = "sk-…"`），
/// 而配置里就有密钥，所以只回它的第一行定位（`TOML parse error at line N,
/// column M`），其余信息一概不带。
fn describe_parse_error(error: &anyhow::Error) -> String {
    const GENERIC: &str = "invalid .minkrc configuration";
    let text = error.to_string();
    let first = text.lines().next().unwrap_or_default();
    match first.strip_prefix("TOML parse error at ") {
        Some(location) => format!("{GENERIC} ({location})"),
        None => GENERIC.to_string(),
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

enum SaveConfigError {
    BadTarget(String),
    Io(std::io::Error),
}

fn describe_read_error(error: &resources::BoundedReadError) -> Option<(u16, String)> {
    match error {
        resources::BoundedReadError::NotFound => None,
        resources::BoundedReadError::Symlink => Some((400, "refusing to follow a symlink".into())),
        resources::BoundedReadError::NotAFile => Some((400, "not a regular file".into())),
        // The payload is the file's size; the limit the reader hit is ours.
        resources::BoundedReadError::TooLarge(bytes) => Some((
            400,
            format!("{bytes} bytes, larger than {MAX_CONFIG_BYTES} bytes"),
        )),
        resources::BoundedReadError::Utf8 => Some((400, "not valid UTF-8".into())),
        resources::BoundedReadError::Io(err) => Some((500, err.to_string())),
    }
}

pub(super) async fn get_config(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<ConfigQuery>,
) -> ApiResponse {
    let (path, scope) = match query.path(&state.cwd) {
        Ok(resolved) => resolved,
        Err(error) => return error,
    };
    let source = path.clone();
    let read = tokio::task::spawn_blocking(move || {
        resources::read_bounded_regular_file(&source, MAX_CONFIG_BYTES as u64)
    })
    .await;
    let (text, exists) = match read {
        Ok(Ok(text)) => (text, true),
        Ok(Err(error)) => match describe_read_error(&error) {
            None => (String::new(), false),
            Some((status, reason)) => {
                return ApiResponse::err(
                    status,
                    format!("cannot read {} configuration: {reason}", scope.as_str()),
                );
            }
        },
        Err(error) => {
            return ApiResponse::err(500, format!("configuration read task failed: {error}"));
        }
    };
    let parsed = mink::config_file::parse_config_file(&text);
    let (model, base_url, api_key, fields, parse_error) = match parsed {
        Ok(file) => (
            file.provider.model.clone(),
            file.provider.base_url.clone(),
            file.provider.api_key.as_deref().map(mask_secret),
            Some(json!({
                "provider": {
                    "model": file.provider.model,
                    "base_url": file.provider.base_url,
                    "has_api_key": file
                        .provider
                        .api_key
                        .as_deref()
                        .is_some_and(|key| !key.trim().is_empty()),
                    // `on` / `off` / `null`（没写 = 看 vision_models 白名单）。
                    "image_input": file.provider.image_input,
                    "openai_reasoning_effort": file.provider.openai_reasoning_effort,
                },
            })),
            None,
        ),
        Err(_) => (
            None,
            None,
            None,
            None,
            Some("invalid .minkrc configuration"),
        ),
    };
    ApiResponse::ok(json!({
        "path": path.display().to_string(),
        "scope": scope.as_str(),
        "exists": exists,
        "bytes": text.len(),
        "parse_error": parse_error,
        "model": model,
        "base_url": base_url,
        "api_key": api_key,
        "fields": fields,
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
    // 宁可拒绝也不能覆盖掉现有可用配置。带上解析器的原始错误，设置页的
    // 高级编辑器才能指出是哪一行。
    if let Err(error) = mink::config_file::parse_config_file(&body.text) {
        return ApiResponse::err(400, describe_parse_error(&error));
    }
    let (path, scope) = match query.path(&state.cwd) {
        Ok(resolved) => resolved,
        Err(error) => return error,
    };
    let _write_guard = state.registry.config_write_lock.lock().await;
    // Full-file imports cannot replace a catalog the client cannot read.
    if path.is_symlink() {
        return ApiResponse::err(400, "refusing to follow a symlink");
    }
    match mink_config::read_config(&path) {
        Ok(Some(file))
            if !file.providers.is_empty()
                || file.web.retrieval.is_some()
                || file.provider.web.is_some() =>
        {
            return ApiResponse::err(
                409,
                "providers and retrieval settings require field-level edits",
            );
        }
        Err(_) if path.exists() => {
            return ApiResponse::err(409, "cannot verify existing provider settings");
        }
        _ => {}
    }
    if mink_config::parse_config_file(&body.text).is_ok_and(|f| {
        !f.providers.is_empty()
            || f.provider.default.is_some()
            || f.web.retrieval.is_some()
            || f.provider.web.is_some()
    }) {
        return ApiResponse::err(422, "configure providers and retrieval locally");
    }
    save_config(&state, path, body.text, scope).await
}

/// 原子写 + （用户级时）热重载。PUT 整份替换与 PATCH 字段合并共用。
async fn save_config(
    state: &Arc<ApiState>,
    path: PathBuf,
    text: String,
    scope: Scope,
) -> ApiResponse {
    let bytes = text.len();
    let target = path.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), SaveConfigError> {
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(SaveConfigError::BadTarget(
                    "refusing to overwrite a symlink".to_string(),
                ));
            }
            Ok(meta) if !meta.is_file() => {
                return Err(SaveConfigError::BadTarget(
                    "target is not a regular file".to_string(),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(SaveConfigError::Io(error)),
        }
        let parent = target.parent().ok_or_else(|| {
            SaveConfigError::Io(std::io::Error::other(
                "configuration has no parent directory",
            ))
        })?;
        // 新工作区可能还没落盘：设置页允许先把配置写到即将使用的目录。
        std::fs::create_dir_all(parent).map_err(SaveConfigError::Io)?;
        let mut staged = tempfile::Builder::new()
            .prefix(".minkrc.staged-")
            .tempfile_in(parent)
            .map_err(SaveConfigError::Io)?;
        staged
            .write_all(text.as_bytes())
            .map_err(SaveConfigError::Io)?;
        staged
            .persist(target)
            .map_err(|error| SaveConfigError::Io(error.error))?;
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => {
            // 用户层是启动时加载的：写完必须重读，否则新会话还用旧配置。
            // 工作区层由会话创建时读取，不需要热重载。
            let mut reloaded = false;
            if scope == Scope::User {
                let registry = state.registry.clone();
                match tokio::task::spawn_blocking(move || registry.reload_user_layer()).await {
                    Ok(Ok(())) => reloaded = true,
                    Ok(Err(error)) => {
                        return ApiResponse::err(
                            500,
                            format!("configuration saved but reload failed: {error}"),
                        );
                    }
                    Err(error) => {
                        return ApiResponse::err(500, format!("reload task failed: {error}"));
                    }
                }
            }
            ApiResponse::ok(json!({
                "path": path,
                "bytes": bytes,
                "scope": scope.as_str(),
                "reloaded": reloaded,
            }))
        }
        Ok(Err(SaveConfigError::BadTarget(reason))) => ApiResponse::err(
            400,
            format!("cannot save {} configuration: {reason}", scope.as_str()),
        ),
        Ok(Err(SaveConfigError::Io(error))) => {
            ApiResponse::err(500, format!("cannot save configuration: {error}"))
        }
        Err(error) => ApiResponse::err(500, format!("configuration write task failed: {error}")),
    }
}

/// 设置页「结构化表单」能改的字段。
///
/// 只收**确定生效**的那几项：`tools.enabled_tools`、`ptc.mode` 等字段在手机上
/// 由宿主的 `MINK_*` 环境变量决定，写进来也不会生效，所以留在「高级」的原始
/// TOML 里，不做控件。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConfigPatch {
    provider: Option<ProviderPatch>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderPatch {
    /// 缺省 = 不改；空串 = 删除这一项。
    api_key: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    /// `on` / `off`；空串 = 删掉这一项（回到 `vision_models` 白名单判定）。
    image_input: Option<String>,
    /// `off` 表示不发送 `reasoning_effort`（归一化规则见 `config_file`）。
    openai_reasoning_effort: Option<String>,
}

/// 字段级更新：读现有文件 → 只改表单里的几项 → 校验 → 原子写 + reload。
///
/// 用 `toml_edit` 而不是"解析成结构体再序列化"：用户文件里的注释、段落顺序和
/// 表单没覆盖的字段都必须原样保留，否则保存一次就把手写配置洗掉了。
pub(super) async fn patch_config(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<ConfigQuery>,
    Json(body): Json<ConfigPatch>,
) -> ApiResponse {
    let (path, scope) = match query.path(&state.cwd) {
        Ok(resolved) => resolved,
        Err(error) => return error,
    };
    let _write_guard = state.registry.config_write_lock.lock().await;

    let source = path.clone();
    let existing = tokio::task::spawn_blocking(move || {
        resources::read_bounded_regular_file(&source, MAX_CONFIG_BYTES as u64)
    })
    .await;
    let text = match existing {
        Ok(Ok(text)) => text,
        Ok(Err(error)) => match describe_read_error(&error) {
            None => String::new(),
            Some((status, reason)) => {
                return ApiResponse::err(
                    status,
                    format!("cannot read {} configuration: {reason}", scope.as_str()),
                );
            }
        },
        Err(error) => {
            return ApiResponse::err(500, format!("configuration read task failed: {error}"));
        }
    };

    let mut doc: DocumentMut = match text.parse() {
        Ok(doc) => doc,
        Err(error) => {
            return ApiResponse::err(400, describe_toml_edit_error(&error));
        }
    };
    if let Err(message) = apply_patch(&mut doc, &body) {
        return ApiResponse::err(400, message);
    }

    let patched = doc.to_string();
    if patched.len() > MAX_CONFIG_BYTES {
        return ApiResponse::err(400, "config too large (max 256 KiB)");
    }
    if let Err(error) = mink::config_file::parse_config_file(&patched) {
        return ApiResponse::err(400, describe_parse_error(&error));
    }
    save_config(&state, path, patched, scope).await
}

fn describe_toml_edit_error(error: &toml_edit::TomlError) -> String {
    if let Some(span) = error.span() {
        format!(
            "existing .minkrc is not valid TOML (bytes {}..{})",
            span.start, span.end
        )
    } else {
        "existing .minkrc is not valid TOML".to_string()
    }
}

fn apply_patch(doc: &mut DocumentMut, patch: &ConfigPatch) -> Result<(), String> {
    if let Some(provider) = &patch.provider {
        let table = table_for(doc, "provider")?;
        if let Some(key) = &provider.api_key {
            write_string(table, "api_key", key);
        }
        if let Some(url) = &provider.base_url {
            write_string(table, "base_url", url);
        }
        if let Some(model) = &provider.model {
            write_string(table, "model", model);
        }
        if let Some(image_input) = &provider.image_input {
            let choice = image_input.trim().to_ascii_lowercase();
            match choice.as_str() {
                // 显式开关：设置后 `vision_models` 白名单不再参与判定。
                "on" | "off" => table["image_input"] = value(choice),
                "" => {
                    table.remove("image_input");
                }
                other => {
                    return Err(format!(
                        "image_input must be \"on\" or \"off\", got {other:?}"
                    ));
                }
            }
        }
        if let Some(effort) = &provider.openai_reasoning_effort {
            // 「关闭」必须写成 "off"：删掉这个键会回落到默认的 "max"，
            // 反而开始发送 reasoning_effort。
            write_string(table, "openai_reasoning_effort", effort);
        }
    }
    Ok(())
}

fn table_for<'a>(doc: &'a mut DocumentMut, name: &str) -> Result<&'a mut Table, String> {
    let item = doc.entry(name).or_insert(Item::Table(Table::new()));
    item.as_table_mut()
        .ok_or_else(|| format!("`[{name}]` must be a table, found an inline value"))
}

/// 空串 = 删除这一项（表单清空即"回到默认"）；其余按字符串写入。
fn write_string(table: &mut Table, key: &str, value_text: &str) {
    let trimmed = value_text.trim();
    if trimmed.is_empty() {
        table.remove(key);
    } else {
        table[key] = value(trimmed);
    }
}
