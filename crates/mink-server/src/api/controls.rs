use super::*;

#[derive(Deserialize)]
pub(super) struct StopTarget {
    generation: String,
    target_turn_id: String,
}

pub(super) async fn interrupt_session(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
    Json(stop): Json<StopTarget>,
) -> ApiResponse {
    match state.registry.interrupt_inner(
        &id,
        query.project.as_deref(),
        Some((&stop.generation, &stop.target_turn_id)),
    ) {
        Ok(_) => ApiResponse::ok(json!({ "id": id, "interrupted": true })),
        Err(error) => registry_error(error),
    }
}

#[derive(Deserialize)]
pub(super) struct ModelBody {
    /// An alias such as `flash`/`pro` or any real model name.
    model: String,
}

/// Switch the session's active model, mirroring the terminal's `/model`.
/// The session's model vocabulary plus the configured model.
///
/// The label a UI shows comes from the title-update path (and from this route's
/// POST companion after a switch), because a switch is owned by the running
/// orchestrator rather than by the configuration these fields describe.
pub(super) async fn get_session_model(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
) -> ApiResponse {
    let runtime = match state.registry.active_runtime(&id, query.project.as_deref()) {
        Ok(Some(runtime)) => runtime,
        Ok(None) => return ApiResponse::err(409, "session is not open"),
        Err(error) => return registry_error(error),
    };
    let Some(handle) = runtime.handle() else {
        return ApiResponse::err(409, "session runtime is shutting down");
    };
    let choices = handle
        .model_choices()
        .into_iter()
        .map(|(alias, model)| json!({ "alias": alias, "model": model }))
        .collect::<Vec<_>>();
    ApiResponse::ok(json!({
        "model": handle.current_model(),
        "resolved": handle.resolved_model(),
        "choices": choices,
        "provider": handle.provider_name().unwrap_or("default"),
        "generation":runtime.generation(),
        "warnings":handle.warnings(),"excluded_tools":handle.excluded_tools(),"capabilities":{"web":handle.effective_web(),"web_commands":handle.web_commands()},
        "providers":state.registry.providers().ok().filter(|c|c.is_named()).map(|c|c.diagnostics()).unwrap_or_default(),
    }))
}

pub(super) async fn set_session_model(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
    Json(body): Json<ModelBody>,
) -> ApiResponse {
    let model = body.model.trim().to_string();
    if model.is_empty() {
        return ApiResponse::err(400, "model is required");
    }
    let runtime = match state.registry.active_runtime(&id, query.project.as_deref()) {
        Ok(Some(runtime)) => runtime,
        Ok(None) => return ApiResponse::err(404, "session is not open"),
        Err(error) => return registry_error(error),
    };
    let Some(handle) = runtime.handle() else {
        return ApiResponse::err(409, "session runtime is shutting down");
    };
    let Some(_op) = runtime.begin_operation() else {
        return ApiResponse::err(409, "session is switching or closed");
    };
    match handle.set_model_with_outcome(model.clone()).await {
        Ok(outcome) => {
            runtime.refresh_subscribers();
            ApiResponse::ok(json!({
                "model": model,
                "label": outcome.label,
                "stats": outcome.stats,
                "generation": runtime.generation(),
                "warnings": handle.warnings(),
            }))
        }
        Err(error) => ApiResponse::err(409, control_error(&error)),
    }
}

/// Manual context compaction, mirroring the terminal's `/compact`.
pub(super) async fn compact_session(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
) -> ApiResponse {
    let runtime = match state.registry.active_runtime(&id, query.project.as_deref()) {
        Ok(Some(runtime)) => runtime,
        Ok(None) => return ApiResponse::err(404, "session is not open"),
        Err(error) => return registry_error(error),
    };
    let Some(handle) = runtime.handle() else {
        return ApiResponse::err(409, "session runtime is shutting down");
    };
    let Some(_op) = runtime.begin_operation() else {
        return ApiResponse::err(409, "session is switching or closed");
    };
    match handle.compact().await {
        Ok(outcome) => ApiResponse::ok(json!({ "compacted": true, "outcome": outcome })),
        Err(error) => ApiResponse::err(409, control_error(&error)),
    }
}

/// Report why a runtime control was refused in language the workbench can show.
///
/// A raw core error surfaces English identifiers in an otherwise Chinese
/// interface, and the actionable ones need to say what to do next.
pub(super) fn control_error(error: &mink::runtime::RuntimeError) -> String {
    match error {
        mink::runtime::RuntimeError::ExternallyControlled { .. } => {
            "当前目标执行中，先暂停目标再操作".to_string()
        }
        mink::runtime::RuntimeError::Busy { .. } => "本轮尚未结束，请稍后重试".to_string(),
        _ => error.to_string(),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SwitchBody {
    provider: String,
    model: Option<String>,
    expected_generation: String,
}

pub(super) async fn providers(State(state): State<Arc<ApiState>>) -> ApiResponse {
    match state.registry.providers() {
        Ok(catalog) => {
            // 目录诊断之外再带上每个端点的模型别名：会话尚未创建时（首次对话）
            // 也要能列出可选模型。别名只是名称映射，不含任何凭据或地址。
            let providers: Vec<serde_json::Value> = catalog
                .diagnostics()
                .into_iter()
                .map(|diagnostic| {
                    let aliases = catalog
                        .resolve(&diagnostic.provider)
                        .ok()
                        .and_then(|resolved| resolved.config.model_aliases)
                        .unwrap_or_default();
                    let mut entry = serde_json::to_value(&diagnostic)
                        .expect("ConfigDiagnostic serializes to JSON");
                    if let Some(object) = entry.as_object_mut() {
                        object.insert("aliases".to_string(), json!(aliases));
                    }
                    entry
                })
                .collect();
            ApiResponse::ok(json!({"providers":providers,"default":catalog.preferred()}))
        }
        Err(e) => ApiResponse::err(422, e.to_string()),
    }
}
fn provider_response(
    rt: &crate::session::runtime::SessionRuntime,
    providers: Vec<mink_config::ConfigDiagnostic>,
) -> ApiResponse {
    let Some(h) = rt.handle() else {
        return ApiResponse::err(409, "session switching");
    };
    ApiResponse::ok(
        json!({"provider":h.provider_name().unwrap_or("default"),"providers":providers,"model":h.current_model(),"resolved":h.resolved_model(),"generation":rt.generation(),"warnings":h.warnings(),"max_context":h.context_window(),"excluded_tools":h.excluded_tools(),"capabilities":{"image_input":h.current_image_input(),"web":h.effective_web(),"web_commands":h.web_commands()}}),
    )
}

pub(super) async fn session_provider(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
) -> ApiResponse {
    let catalog = match state.registry.providers() {
        Ok(c) => c,
        Err(e) => return ApiResponse::err(422, e.to_string()),
    };
    match state.registry.active_runtime(&id, query.project.as_deref()) {
        Ok(Some(rt)) => provider_response(&rt, catalog.diagnostics()),
        Ok(None) => {
            let path = match state
                .registry
                .session_dir(&id, query.project.as_deref())
                .await
            {
                Ok(p) => p,
                Err(e) => return registry_error(e),
            };
            let provider = tokio::fs::read(path.join("session.json"))
                .await
                .ok()
                .and_then(|bytes| {
                    serde_json::from_slice::<mink::runtime::session::SessionMetadata>(&bytes).ok()
                })
                .and_then(|m| m.provider_selection.map(|s| s.provider));
            ApiResponse::ok(
                json!({"provider":provider,"generation":"offline","providers":catalog.diagnostics()}),
            )
        }
        Err(e) => registry_error(e),
    }
}

pub(super) async fn switch_provider(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
    Json(body): Json<SwitchBody>,
) -> ApiResponse {
    match state
        .registry
        .switch_provider(
            &id,
            query.project.as_deref(),
            &body.provider,
            body.model.as_deref(),
            &body.expected_generation,
        )
        .await
    {
        Ok(rt) => provider_response(
            &rt,
            state
                .registry
                .providers()
                .map(|c| c.diagnostics())
                .unwrap_or_default(),
        ),
        Err((code, message)) => ApiResponse::err(code, message),
    }
}
