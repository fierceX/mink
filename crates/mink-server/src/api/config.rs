//! 工作区配置（`<cwd>/.minkrc`）的读写。
//!
//! 前端设置页用它导入 provider 配置，宿主因此不必再把 `.minkrc` 随安装包打
//! 进 rawfile。密钥只以掩码形式回显，明文不出工作区文件。

use super::*;

use std::io::Write;

use toml_edit::{Array, DocumentMut, Item, Table, Value, value};

use std::collections::{BTreeMap, BTreeSet};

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
                if is_remote_target_virtual_cwd(cwd) {
                    return Err(ApiResponse::err(
                        403,
                        "remote execution workspace does not support local workspace config; use user scope",
                    ));
                }
                cwd.join(".minkrc")
            }
        };
        Ok((path, scope))
    }
}

fn is_remote_target_virtual_cwd(cwd: &std::path::Path) -> bool {
    let mut prev_mink = false;
    for comp in cwd.components() {
        if let std::path::Component::Normal(name) = comp {
            if prev_mink && name == "remote-targets" {
                return true;
            }
            prev_mink = name == ".mink";
        } else {
            prev_mink = false;
        }
    }
    false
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

/// 诊断文案只取首行：目录错误可能带上下文，源行与地址一律不进响应。
fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().to_string()
}

/// 命名端点的脱敏摘要。
///
/// 只回地址的 origin（内嵌凭据、查询或片段的 URL 不得进响应）、凭据形态与
/// 能力声明；密钥明文与 `[web.retrieval]` 一概不出现。可用性与原因与
/// `/api/providers` 同源（同一份目录诊断）。
fn provider_entries(file: &mink::config_file::MinkConfigFile) -> Vec<serde_json::Value> {
    let catalog = mink_config::ProviderCatalog::from_layers(Some(file), None, None, |key| {
        std::env::var(key).ok()
    });
    let diagnostics = catalog
        .as_ref()
        .map(|catalog| catalog.diagnostics())
        .unwrap_or_default();
    let catalog_error = catalog
        .as_ref()
        .err()
        .map(|error| first_line(&error.to_string()));
    file.providers
        .iter()
        .map(|(name, profile)| {
            let diagnostic = diagnostics.iter().find(|entry| &entry.provider == name);
            let web = profile.config.web.as_ref();
            json!({
                "name": name,
                "model": profile.config.model,
                "base_url": profile
                    .config
                    .base_url
                    .as_deref()
                    // 只回通过校验的地址：内嵌凭据、查询或片段的 URL 一律不回显（置 null）。
                    // 保留路径而不是只回 origin，否则设置页原样保存会把 /v1 截掉。
                    .filter(|url| mink_config::validate_endpoint(url).is_ok())
                    .map(str::to_string),
                "has_api_key": profile.api_key.as_ref().is_some_and(|key| key.is_set())
                    || profile
                        .config
                        .api_key
                        .as_deref()
                        .is_some_and(|key| !key.trim().is_empty()),
                "api_key_env": profile.api_key_env,
                "auth": profile.auth,
                "image_input": profile.config.image_input,
                "openai_reasoning_effort": profile.config.openai_reasoning_effort,
                "web": {
                    "client": web.is_some_and(|w| w.client),
                    "native_search": web.is_some_and(|w| w.native_search),
                    "native_read_url": web.is_some_and(|w| w.native_read_url),
                },
                "exclude_tools": profile.tools.exclude_tools,
                "available": catalog_error.is_none()
                    && diagnostic.is_some_and(|entry| entry.available),
                "error": catalog_error
                    .clone()
                    .or_else(|| diagnostic.and_then(|entry| entry.error.clone())),
            })
        })
        .collect()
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
    let (model, base_url, api_key, fields, parse_error, mode, provider_default, providers) =
        match parsed {
            Ok(file) => {
                let mode = if file.providers.is_empty() {
                    "legacy"
                } else {
                    "named"
                };
                let providers = provider_entries(&file);
                (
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
                    mode,
                    file.provider.default.clone(),
                    providers,
                )
            }
            Err(_) => (
                None,
                None,
                None,
                None,
                Some("invalid .minkrc configuration"),
                "legacy",
                None,
                Vec::new(),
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
        // `named` = 文件声明了 `[providers.<名称>]`：顶层 `[provider]` 的端点字段
        // 不参与目录，设置页据此改用端点列表。`legacy` = 单端点旧格式。
        "mode": mode,
        "provider_default": provider_default,
        "providers": providers,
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
                "当前 .minkrc 含命名端点或检索配置，整份替换已被拒绝；请在设置的「端点」列表里逐项修改",
            );
        }
        Err(_) if path.exists() => {
            return ApiResponse::err(
                409,
                "无法确认现有端点配置，整份替换已被拒绝；请在设置的「端点」列表里逐项修改",
            );
        }
        _ => {}
    }
    if mink_config::parse_config_file(&body.text).is_ok_and(|f| {
        !f.providers.is_empty()
            || f.provider.default.is_some()
            || f.web.retrieval.is_some()
            || f.provider.web.is_some()
    }) {
        return ApiResponse::err(
            422,
            "命名端点与检索配置不能通过整份导入写入；请在设置的「端点」列表里逐项修改",
        );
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
    /// 命名端点：键是端点名，值 `null` = 删除该端点，其余按键合并。
    providers: Option<BTreeMap<String, Option<EndpointPatch>>>,
    /// `provider.default`；空串 = 清除。
    provider_default: Option<String>,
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

/// 命名端点 `[providers.<名称>]` 的字段级更新。
///
/// 顶层 `[provider]` 不接受 `web` / `api_key_env` / `auth`：那些是端点或宿主
/// 能力，写在顶层既不生效也不允许经配置接口改动。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EndpointPatch {
    /// 缺省 = 不改；空串 = 删除这一项。
    api_key: Option<String>,
    api_key_env: Option<String>,
    /// 只接受 `"none"`；空串 = 删除这一项。
    auth: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    /// `on` / `off`；空串 = 删掉这一项（回到 `vision_models` 白名单判定）。
    image_input: Option<String>,
    /// `off` 表示不发送 `reasoning_effort`（归一化规则见 `config_file`）。
    openai_reasoning_effort: Option<String>,
    /// `[providers.<名称>.web]` 的三个开关；缺省项保持原值。
    web: Option<WebPatch>,
    /// `[providers.<名称>.tools] exclude_tools`；整表替换，空数组 = 清空。
    exclude_tools: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WebPatch {
    client: Option<bool>,
    native_search: Option<bool>,
    native_read_url: Option<bool>,
}

/// 本次 PATCH 触碰到的命名端点，用于写盘前的目录级校验。
#[derive(Default)]
struct Applied {
    /// 新增或修改过的端点名。
    touched: BTreeSet<String>,
    /// 是否改动了命名端点或默认端点（用于默认端点悬空检查）。
    endpoints_changed: bool,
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
    // 项目层不得声明或选择命名端点（目录构造会直接拒绝），所以工作区作用域
    // 只能改单端点字段。
    if scope == Scope::Workspace && (body.providers.is_some() || body.provider_default.is_some()) {
        return ApiResponse::err(
            422,
            "命名端点与默认端点只能写在用户级配置里；工作区 .minkrc 不能声明或选择命名端点",
        );
    }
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
    let applied = match apply_patch(&mut doc, &body) {
        Ok(applied) => applied,
        Err(message) => return ApiResponse::err(400, message),
    };

    let patched = doc.to_string();
    if patched.len() > MAX_CONFIG_BYTES {
        return ApiResponse::err(400, "config too large (max 256 KiB)");
    }
    let file = match mink::config_file::parse_config_file(&patched) {
        Ok(file) => file,
        Err(error) => return ApiResponse::err(400, describe_parse_error(&error)),
    };
    if let Err(message) = validate_endpoints(&file, &applied) {
        return ApiResponse::err(422, message);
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

fn apply_patch(doc: &mut DocumentMut, patch: &ConfigPatch) -> Result<Applied, String> {
    let mut applied = Applied::default();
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
            write_image_input(table, image_input)?;
        }
        if let Some(effort) = &provider.openai_reasoning_effort {
            // 「关闭」必须写成 "off"：删掉这个键会回落到默认的 "max"，
            // 反而开始发送 reasoning_effort。
            write_string(table, "openai_reasoning_effort", effort);
        }
    }
    if let Some(default) = &patch.provider_default {
        let table = table_for(doc, "provider")?;
        write_string(table, "default", default);
        applied.endpoints_changed = true;
    }
    if let Some(providers) = &patch.providers {
        applied.endpoints_changed = true;
        for (name, entry) in providers {
            mink_config::ProviderId::new(name).map_err(|_| {
                format!(
                    "端点名称 {name:?} 不合法：只允许字母、数字、_ - .，最长 64 个字符，且不能是 list 或 reload"
                )
            })?;
            let Some(fields) = entry else {
                remove_endpoint(doc, name)?;
                continue;
            };
            apply_endpoint_patch(endpoint_table(doc, name)?, fields)?;
            applied.touched.insert(name.clone());
        }
    }
    Ok(applied)
}

/// `[providers.<名称>]` 表；不存在就新建。
fn endpoint_table<'a>(doc: &'a mut DocumentMut, name: &str) -> Result<&'a mut Table, String> {
    let root = doc.entry("providers").or_insert(Item::Table(Table::new()));
    let providers = root
        .as_table_mut()
        .ok_or_else(|| "`[providers]` must be a table, found an inline value".to_string())?;
    let item = providers.entry(name).or_insert(Item::Table(Table::new()));
    item.as_table_mut()
        .ok_or_else(|| format!("`[providers.{name}]` must be a table, found an inline value"))
}

/// 删除一个命名端点；`[providers]` 空了就整张删掉。
fn remove_endpoint(doc: &mut DocumentMut, name: &str) -> Result<(), String> {
    let empty = {
        let Some(root) = doc.get_mut("providers") else {
            return Ok(());
        };
        let providers = root
            .as_table_mut()
            .ok_or_else(|| "`[providers]` must be a table, found an inline value".to_string())?;
        providers.remove(name);
        providers.is_empty()
    };
    if empty {
        doc.remove("providers");
    }
    Ok(())
}

fn apply_endpoint_patch(table: &mut Table, patch: &EndpointPatch) -> Result<(), String> {
    if let Some(key) = &patch.api_key {
        let trimmed = key.trim();
        if !trimmed.is_empty() && !trimmed.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err("api_key 只能包含可见 ASCII 字符".to_string());
        }
        write_string(table, "api_key", key);
    }
    if let Some(env) = &patch.api_key_env {
        let trimmed = env.trim();
        if !trimmed.is_empty()
            && !trimmed
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err("api_key_env 只能包含字母、数字和下划线".to_string());
        }
        write_string(table, "api_key_env", env);
    }
    if let Some(auth) = &patch.auth {
        let trimmed = auth.trim();
        if !trimmed.is_empty() && trimmed != "none" {
            return Err(format!("auth 只能是 \"none\"，收到 {trimmed:?}"));
        }
        write_string(table, "auth", auth);
    }
    if let Some(url) = &patch.base_url {
        let trimmed = url.trim();
        if !trimmed.is_empty() {
            mink_config::validate_endpoint(trimmed)
                .map_err(|error| format!("接口地址无效：{error}"))?;
        }
        write_string(table, "base_url", url);
    }
    if let Some(model) = &patch.model {
        write_string(table, "model", model);
    }
    if let Some(image_input) = &patch.image_input {
        write_image_input(table, image_input)?;
    }
    if let Some(effort) = &patch.openai_reasoning_effort {
        write_string(table, "openai_reasoning_effort", effort);
    }
    if let Some(web) = &patch.web {
        write_web(table, web)?;
    }
    if let Some(tools) = &patch.exclude_tools {
        write_exclude_tools(table, tools)?;
    }
    Ok(())
}

fn write_image_input(table: &mut Table, image_input: &str) -> Result<(), String> {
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
    Ok(())
}

/// `[providers.<名称>.web]`：缺省项保持原值；三项全关等于没声明，整张表删掉。
fn write_web(table: &mut Table, patch: &WebPatch) -> Result<(), String> {
    let next = {
        let item = table.entry("web").or_insert(Item::Table(Table::new()));
        let web = item
            .as_table_mut()
            .ok_or_else(|| "`web` must be a table, found an inline value".to_string())?;
        let read = |key: &str| {
            web.get(key)
                .and_then(|item| item.as_bool())
                .unwrap_or(false)
        };
        let next = (
            patch.client.unwrap_or_else(|| read("client")),
            patch.native_search.unwrap_or_else(|| read("native_search")),
            patch
                .native_read_url
                .unwrap_or_else(|| read("native_read_url")),
        );
        if next.0 || next.1 || next.2 {
            web["client"] = value(next.0);
            web["native_search"] = value(next.1);
            web["native_read_url"] = value(next.2);
        }
        next
    };
    if !(next.0 || next.1 || next.2) {
        table.remove("web");
    }
    Ok(())
}

/// `[providers.<名称>.tools] exclude_tools`：整表替换，空数组 = 清空。
fn write_exclude_tools(table: &mut Table, tools: &[String]) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    let mut array = Array::new();
    for name in tools {
        let trimmed = name.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
            return Err("exclude_tools 不能包含空名称或重复名称".to_string());
        }
        array.push(trimmed);
    }
    if array.is_empty() {
        table.remove("tools");
        return Ok(());
    }
    let item = table.entry("tools").or_insert(Item::Table(Table::new()));
    let sub = item
        .as_table_mut()
        .ok_or_else(|| "`tools` must be a table, found an inline value".to_string())?;
    sub["exclude_tools"] = Item::Value(Value::Array(array));
    Ok(())
}

/// 写盘前校验本次改动的端点。
///
/// 只看**声明**是否自洽（地址、模型、凭据三选一），不要求环境变量此刻有值：
/// 凭据来自 `api_key_env` 时端点可能暂时不可用，但配置本身合法。未被本次
/// PATCH 触碰的端点一律不校验，否则一个既有的不可用端点会堵住所有编辑。
fn validate_endpoints(
    file: &mink::config_file::MinkConfigFile,
    applied: &Applied,
) -> Result<(), String> {
    for name in &applied.touched {
        let Some(profile) = file.providers.get(name) else {
            return Err(format!("端点 {name} 不存在"));
        };
        let url = profile.config.base_url.as_deref().unwrap_or_default();
        mink_config::validate_endpoint(url)
            .map_err(|error| format!("端点 {name} 的接口地址无效：{error}"))?;
        if profile
            .config
            .model
            .as_deref()
            .is_none_or(|model| model.trim().is_empty())
        {
            return Err(format!("端点 {name} 缺少模型"));
        }
        if profile.config.default.is_some() {
            return Err(format!("端点 {name} 不能声明 default"));
        }
        let has_key = profile.api_key.as_ref().is_some_and(|key| key.is_set())
            || profile
                .config
                .api_key
                .as_deref()
                .is_some_and(|key| !key.trim().is_empty());
        let env = profile
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|env| !env.is_empty());
        match profile.auth.as_deref().map(str::trim) {
            None | Some("") => {
                if has_key && env.is_some() {
                    return Err(format!("端点 {name}：api_key 与 api_key_env 只能二选一"));
                }
                if !has_key && env.is_none() {
                    return Err(format!(
                        "端点 {name} 缺少凭据：api_key、api_key_env 或 auth = \"none\" 三选一"
                    ));
                }
            }
            Some("none") => {
                if has_key || env.is_some() {
                    return Err(format!(
                        "端点 {name}：auth = \"none\" 不能与 api_key / api_key_env 同时出现"
                    ));
                }
            }
            Some(other) => {
                return Err(format!(
                    "端点 {name} 的 auth 只能是 \"none\"，收到 {other:?}"
                ));
            }
        }
    }
    if applied.endpoints_changed
        && let Some(default) = file
            .provider
            .default
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        && !file.providers.contains_key(default)
    {
        return Err(format!(
            "默认端点 {default} 不存在：请同时修改或清除 provider.default"
        ));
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
