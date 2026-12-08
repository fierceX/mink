use super::*;

/// Result of a background clipboard read, delivered back to the TUI loop.
pub(crate) enum TuiUiEvent {
    ImageCaptured(PendingImage),
    ClipboardFailed(String),
    FilePickerReady {
        generation: u64,
        picker: FilePickerState,
    },
    ArtifactReady {
        generation: u64,
        id: String,
        result: Result<ArtifactDetail, String>,
    },
    HistoryLoaded {
        generation: u64,
        state: Box<TuiState>,
    },
    HistoryLoadFailed {
        generation: u64,
        error: String,
    },
    Admission(Box<crate::tui::inbox::AdmissionResult>),
    SubAgentReady {
        generation: u64,
        id: String,
        result: Result<SubAgentDetail, String>,
    },
    SkillsLoaded(Result<Vec<String>, String>),
    TurnsLoaded {
        generation: u64,
        turns: Vec<TurnSummaryEntry>,
    },
    TurnsLoadFailed {
        generation: u64,
        error: String,
    },
    TraceExported(Result<(PathBuf, bool), String>),
}
impl Debug for TuiUiEvent {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ImageCaptured(_) => "ImageCaptured",
            Self::ClipboardFailed(_) => "ClipboardFailed",
            Self::FilePickerReady { .. } => "FilePickerReady",
            Self::ArtifactReady { .. } => "ArtifactReady",
            Self::HistoryLoaded { .. } => "HistoryLoaded",
            Self::HistoryLoadFailed { .. } => "HistoryLoadFailed",
            Self::Admission(_) => "Admission",
            Self::SubAgentReady { .. } => "SubAgentReady",
            Self::SkillsLoaded(_) => "SkillsLoaded",
            Self::TurnsLoaded { .. } => "TurnsLoaded",
            Self::TurnsLoadFailed { .. } => "TurnsLoadFailed",
            Self::TraceExported(_) => "TraceExported",
        })
    }
}

/// Injectable clipboard reader (tests); production uses the platform impl.
pub(crate) type ClipboardReader = std::sync::Arc<
    dyn Fn(
            &std::path::Path,
            &crate::runtime::OpenAiChatImageUrlLimits,
        ) -> anyhow::Result<crate::tui::clipboard::ClipboardPng>
        + Send
        + Sync,
>;

/// Background artifact read. The result always reaches the UI, so the
/// `Loading…` placeholder is replaced even when the reader unwinds.
pub(crate) fn run_artifact_read<F>(
    tx: &tokio::sync::mpsc::UnboundedSender<TuiUiEvent>,
    generation: u64,
    id: &str,
    read: F,
) where
    F: FnOnce(&str) -> Result<ArtifactDetail, String>,
{
    let fallback_tx = tx.clone();
    crate::tui::run_with_unwind_fallback(
        move || {
            let result = read(id);
            let _ = tx.send(TuiUiEvent::ArtifactReady {
                generation,
                id: id.to_string(),
                result,
            });
        },
        move || {
            let _ = fallback_tx.send(TuiUiEvent::ArtifactReady {
                generation,
                id: id.to_string(),
                result: Err("artifact reader panicked".into()),
            });
        },
    );
}

/// Background sub-agent detail read; see [`run_artifact_read`].
pub(crate) fn run_sub_agent_read<F>(
    tx: &tokio::sync::mpsc::UnboundedSender<TuiUiEvent>,
    generation: u64,
    id: &str,
    read: F,
) where
    F: FnOnce(&str) -> Result<SubAgentDetail, String>,
{
    let fallback_tx = tx.clone();
    crate::tui::run_with_unwind_fallback(
        move || {
            let result = read(id);
            let _ = tx.send(TuiUiEvent::SubAgentReady {
                generation,
                id: id.to_string(),
                result,
            });
        },
        move || {
            let _ = fallback_tx.send(TuiUiEvent::SubAgentReady {
                generation,
                id: id.to_string(),
                result: Err("sub-agent reader panicked".into()),
            });
        },
    );
}

impl TuiState {
    /// Apply one background clipboard result. Failed reads are reported once;
    /// a captured image only grows the pending list (the chip row is the
    /// visible feedback).
    pub(crate) fn apply_ui_event(&mut self, event: TuiUiEvent) {
        match event {
            TuiUiEvent::ImageCaptured(image) => {
                self.async_load.clipboard_started = None;
                // The same bytes stage to the same content-addressed path: a
                // duplicate paste would make the model receive one picture
                // twice (double vision tokens) for no benefit.
                if self
                    .input
                    .pending_images
                    .iter()
                    .any(|pending| pending.path == image.path)
                {
                    // No path in the notice: the transcript would leak the
                    // absolute session path and wrap over several rows.
                    self.push_line(TranscriptItem::new(
                        "Image already queued (same content).".into(),
                        TranscriptKind::Info,
                    ));
                } else {
                    self.input.pending_images.push(image);
                    self.input.revision = self.input.revision.wrapping_add(1);
                }
            }
            TuiUiEvent::ClipboardFailed(message) => {
                self.async_load.clipboard_started = None;
                self.push_line(TranscriptItem::new(
                    format!("Clipboard image unavailable: {message}"),
                    TranscriptKind::Error,
                ));
            }
            TuiUiEvent::FilePickerReady { generation, picker } => {
                if generation == self.async_load.picker_generation
                    && matches!(self.overlay, Some(ActiveOverlay::FilePicker(_)))
                {
                    self.overlay = Some(ActiveOverlay::FilePicker(picker));
                }
            }
            TuiUiEvent::ArtifactReady {
                generation,
                id,
                result,
            } => {
                if generation == self.async_load.artifact_generation
                    && matches!(self.view, View::Artifact { .. })
                {
                    self.invalidate_detail_resource("artifact:");
                    match result {
                        Ok(detail) => self.mirrors.artifact_detail = Some(detail),
                        Err(error) => {
                            self.mirrors.artifact_detail = Some(ArtifactDetail {
                                id,
                                content: error,
                                truncated: false,
                            });
                        }
                    }
                }
            }
            TuiUiEvent::HistoryLoaded { generation, state } => {
                if generation == self.async_load.background_generation
                    && self.async_load.loading_history
                {
                    let mut history = state.transcript.lines;
                    let hist_max_turn = history
                        .iter()
                        .filter_map(|item| item.turn_index)
                        .max()
                        .unwrap_or(0);
                    if hist_max_turn > 0 {
                        for item in &mut self.transcript.lines {
                            if let Some(turn) = item.turn_index.as_mut() {
                                *turn += hist_max_turn;
                            }
                        }
                        self.mirrors.next_turn_index = self
                            .mirrors
                            .next_turn_index
                            .saturating_add(hist_max_turn)
                            .max(state.mirrors.next_turn_index);
                    } else if state.mirrors.next_turn_index > self.mirrors.next_turn_index {
                        self.mirrors.next_turn_index = state.mirrors.next_turn_index;
                    }
                    let offset = history.len();
                    history.append(&mut self.transcript.lines);
                    self.transcript.lines = history;
                    for index in self.transcript.sub_agents.line_by_session.values_mut() {
                        *index += offset;
                    }
                    for (session_id, index) in state.transcript.sub_agents.line_by_session {
                        self.transcript
                            .sub_agents
                            .line_by_session
                            .entry(session_id)
                            .or_insert(index);
                    }
                    for slot in self.transcript.active_tools.values_mut() {
                        slot.item_idx += offset;
                    }
                    self.transcript.unsealed = self
                        .transcript
                        .unsealed
                        .iter()
                        .map(|index| *index + offset)
                        .collect();
                    if self.mirrors.plan.is_none() {
                        self.mirrors.plan = state.mirrors.plan;
                    }
                    if self.mirrors.todos.is_none() {
                        self.mirrors.todos = state.mirrors.todos;
                    }
                    // The read-only goal mirror is loaded from `goal.json` by
                    // the background state; a restored session must show its
                    // goal marker before any `GoalUpdated` arrives.
                    if self.mirrors.goal.is_none() {
                        self.mirrors.goal = state.mirrors.goal;
                    }
                    if self.mirrors.view_generation == 0 {
                        self.mirrors.view_generation = state.mirrors.view_generation;
                        self.mirrors.omitted_spans = state.mirrors.omitted_spans;
                    }
                    if self.mirrors.session_title.is_none() {
                        self.mirrors.session_title = state.mirrors.session_title;
                    }
                    self.async_load.loading_history = false;
                    self.invalidate_all_cache();
                }
            }
            TuiUiEvent::HistoryLoadFailed { generation, error } => {
                if generation == self.async_load.background_generation
                    && self.async_load.loading_history
                {
                    // A panicking loader would otherwise leave history blank,
                    // Inline never committing and a restored goal never
                    // resuming, with nothing on screen to explain it.
                    self.async_load.loading_history = false;
                    self.push_line(TranscriptItem::new(
                        format!("Session history could not be loaded: {error}"),
                        TranscriptKind::Error,
                    ));
                    self.invalidate_all_cache();
                }
            }
            TuiUiEvent::Admission(result) => self.finish_admission(*result),
            TuiUiEvent::SubAgentReady {
                generation,
                id,
                result,
            } => {
                if generation == self.async_load.sub_detail_generation
                    && matches!(&self.view, View::SubAgentDetail { session_id, .. } if session_id == &id)
                {
                    self.invalidate_detail_resource(&format!("sub:{id}"));
                    self.mirrors.restored_sub_detail = Some((
                        id,
                        result.unwrap_or_else(|error| SubAgentDetail {
                            thinking: String::new(),
                            text: sanitize_tui_text(&error),
                        }),
                    ));
                }
            }
            TuiUiEvent::SkillsLoaded(result) => {
                self.render_skills_result(result);
            }
            TuiUiEvent::TurnsLoaded { generation, turns } => {
                if generation == self.async_load.turns_generation {
                    self.async_load.turns_loading = false;
                    let was_empty = self.mirrors.turns_cache.is_empty();
                    let select_latest = was_empty || self.sidebar.select_latest_on_load;
                    self.sidebar.select_latest_on_load = false;
                    self.mirrors.turns_cache = turns;
                    self.mirrors.turns_error = None;
                    self.invalidate_detail_resource("panel:Turns");
                    let last = self.mirrors.turns_cache.len().saturating_sub(1);
                    if select_latest {
                        self.sidebar.selected = last;
                        self.sidebar.scroll = usize::MAX;
                    } else {
                        self.sidebar.selected = self.sidebar.selected.min(last);
                    }
                    if let View::Panel {
                        panel: PanelKind::Turns,
                        selected,
                        scroll,
                    } = &mut self.view
                    {
                        if was_empty {
                            *selected = last;
                            *scroll = last;
                        } else {
                            *selected = (*selected).min(last);
                            *scroll = (*scroll).min(last);
                        }
                    }
                }
            }
            TuiUiEvent::TurnsLoadFailed { generation, error } => {
                if generation == self.async_load.turns_generation {
                    self.async_load.turns_loading = false;
                    // An unreadable log is not an empty session: keep the
                    // failure on screen instead of "No recorded turns yet.".
                    self.mirrors.turns_error = Some(error);
                    self.invalidate_detail_resource("panel:Turns");
                }
            }
            TuiUiEvent::TraceExported(result) => {
                self.async_load.trace_export_running = false;
                match result {
                    Ok((path, opened)) => {
                        let clean_path = sanitize_tui_text(&path.display().to_string());
                        self.admission.input_notice = Some(format!(
                            "Trace exported{}: {}",
                            if opened { " & opened" } else { "" },
                            clean_path
                        ));
                    }
                    Err(error) => {
                        let clean_error = sanitize_tui_text(&error);
                        self.admission.input_notice =
                            Some(format!("Trace export failed: {clean_error}"));
                    }
                }
            }
        }
    }

    pub(crate) fn push_failed_draft(&mut self, draft: InputState) {
        const MAX_FAILED_DRAFTS: usize = 50;
        self.admission.failed_drafts.push(draft);
        if self.admission.failed_drafts.len() > MAX_FAILED_DRAFTS {
            let excess = self.admission.failed_drafts.len() - MAX_FAILED_DRAFTS;
            self.admission.failed_drafts.drain(..excess);
        }
    }

    fn render_skills_result(&mut self, result: Result<Vec<String>, String>) {
        self.push_line(TranscriptItem::new(
            "=== Skills ===".into(),
            TranscriptKind::Info,
        ));
        match result {
            Ok(lines) => {
                for line in lines {
                    self.push_line(TranscriptItem::new(line, TranscriptKind::Text));
                }
            }
            Err(error) => {
                self.push_line(TranscriptItem::new(
                    format!("Error loading skills: {error}"),
                    TranscriptKind::Error,
                ));
            }
        }
        self.push_line(TranscriptItem::new(
            crate::local::SKILL_LOAD_HINT.into(),
            TranscriptKind::Info,
        ));
    }

    pub(crate) fn arm_task_notification(&mut self) {
        self.stream.task_notification_armed = true;
        self.stream.pending_task_notification = None;
    }

    pub(crate) fn finish_task_notification(&mut self, kind: TaskNotificationKind) {
        if !self.stream.task_notification_armed {
            return;
        }
        self.stream.task_notification_armed = false;
        self.stream.pending_task_notification =
            Some(TaskNotification::new(kind, &self.mirrors.model));
    }

    pub(crate) fn take_task_notification(&mut self) -> Option<TaskNotification> {
        self.stream.pending_task_notification.take()
    }

    pub(crate) fn add_help(&mut self) {
        self.view = View::Panel {
            panel: PanelKind::Help,
            scroll: 0,
            selected: 0,
        };
    }
    pub(crate) fn show_skills(&mut self) {
        if let Some(tx) = self.async_load.ui_tx.clone() {
            crate::tui::spawn_blocking_work(move || {
                let result =
                    crate::local::discoverable_skill_lines().map_err(|error| error.to_string());
                let _ = tx.send(TuiUiEvent::SkillsLoaded(result));
            });
            return;
        }
        let result = crate::local::discoverable_skill_lines().map_err(|error| error.to_string());
        self.render_skills_result(result);
    }

    pub(crate) fn show_mcp(&mut self) {
        let report = self
            .admission
            .runtime
            .as_ref()
            .and_then(|rt| rt.mcp_status.as_ref())
            .map(|cb| cb())
            .unwrap_or_else(|| "No MCP servers configured.".to_string());
        self.push_line(TranscriptItem::new(
            "=== MCP ===".into(),
            TranscriptKind::Info,
        ));
        for line in report.lines() {
            self.push_line(TranscriptItem::new(
                sanitize_tui_text(line),
                TranscriptKind::Text,
            ));
        }
    }

    pub(crate) fn open_sub_agent(&mut self, id: &str) {
        self.close_overlay();
        self.invalidate_detail_resource(&format!("sub:{id}"));
        self.view = View::SubAgentDetail {
            session_id: id.to_string(),
            scroll: 0,
        };
        self.async_load.sub_detail_generation =
            self.async_load.sub_detail_generation.wrapping_add(1);
        let available = self
            .transcript
            .sub_agents
            .line_by_session
            .get(id)
            .and_then(|index| self.transcript.lines.get(*index))
            .is_some_and(|item| item.sub_detail.is_some());
        if available {
            return;
        }
        let Some(tx) = self.async_load.ui_tx.clone() else {
            return;
        };
        let reader = crate::runtime::session::SessionReader::new(&self.mirrors.session_dir);
        let id = id.to_string();
        let generation = self.async_load.sub_detail_generation;
        self.mirrors.restored_sub_detail = Some((
            id.clone(),
            SubAgentDetail {
                thinking: String::new(),
                text: "Loading…".into(),
            },
        ));
        crate::tui::spawn_blocking_work(move || {
            run_sub_agent_read(&tx, generation, &id, |id| {
                (|| -> anyhow::Result<SubAgentDetail> {
                    let rows = reader.sub_agent(id)?.conversation_turns(1, 1, true, None)?;
                    let mut detail = SubAgentDetail {
                        thinking: String::new(),
                        text: String::new(),
                    };
                    for row in rows {
                        let (row_thinking, row_text) =
                            crate::runtime::session::SessionReader::decode_subagent_assistant_output(
                                &row,
                            );
                        detail.thinking.push_str(&row_thinking);
                        detail.text.push_str(&row_text);
                    }
                    detail.text = sanitize_tui_text(&detail.text);
                    detail.thinking = sanitize_tui_text(&detail.thinking);
                    Ok(detail)
                })()
                .map_err(|error| format!("Cannot load sub-agent {id}: {error}"))
            });
        });
    }

    pub(crate) fn open_artifact(&mut self, id: &str) {
        self.close_overlay();
        self.invalidate_detail_resource("artifact:");
        const MAX_ARTIFACT_DETAIL_BYTES: usize = 256 * 1024;
        let manager =
            crate::session::artifacts::ArtifactManager::new(self.mirrors.artifacts_dir.clone());
        if let Some(tx) = self.async_load.ui_tx.clone() {
            self.async_load.artifact_generation =
                self.async_load.artifact_generation.wrapping_add(1);
            let generation = self.async_load.artifact_generation;
            let id = id.to_string();
            self.mirrors.artifact_detail = Some(ArtifactDetail {
                id: id.clone(),
                content: "Loading…".into(),
                truncated: false,
            });
            self.view = View::Artifact { scroll: 0 };
            crate::tui::spawn_blocking_work(move || {
                run_artifact_read(&tx, generation, &id, |id| {
                    manager
                        .read_text_prefix(id, MAX_ARTIFACT_DETAIL_BYTES)
                        .map(|(content, truncated)| ArtifactDetail {
                            id: id.to_string(),
                            content: sanitize_tui_text(&content),
                            truncated,
                        })
                        .map_err(|error| {
                            sanitize_tui_text(&format!("Cannot open artifact://{id}: {error}"))
                        })
                });
            });
            return;
        }
        match manager.read_text_prefix(id, MAX_ARTIFACT_DETAIL_BYTES) {
            Ok((content, truncated)) => {
                self.mirrors.artifact_detail = Some(ArtifactDetail {
                    id: id.to_string(),
                    content: sanitize_tui_text(&content),
                    truncated,
                });
                self.view = View::Artifact { scroll: 0 };
            }
            Err(error) => {
                self.push_line(TranscriptItem::new(
                    format!("Cannot open artifact://{id}: {error}"),
                    TranscriptKind::Error,
                ));
            }
        }
    }
}

/// 识别 LLM 等待心跳消息并提取精简状态标签（如 `·30s`）。
/// 消息格式由 mink-core 统一（`mink::runtime::ui::llm_wait_heartbeat_message`）；
/// 非心跳消息返回 None（按普通告警处理）。
pub(crate) fn heartbeat_status_label(msg: &str) -> Option<String> {
    let elapsed = mink::runtime::ui::parse_llm_wait_heartbeat_elapsed(msg)?;
    Some(format!("·{elapsed}s"))
}

pub(super) fn upsert_todo(
    items: &mut Vec<crate::ui::TodoItemDisplay>,
    update: crate::ui::TodoItemDisplay,
) {
    if let Some(item) = items.iter_mut().find(|item| item.id == update.id) {
        *item = update;
    } else {
        items.push(update);
    }
}

pub(super) fn set_todo_status(
    items: &mut [crate::ui::TodoItemDisplay],
    id: &str,
    status: TodoStatusDisplay,
) {
    if let Some(item) = items.iter_mut().find(|item| item.id == id) {
        item.status = status;
    }
}
