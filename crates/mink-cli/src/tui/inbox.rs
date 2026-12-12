//! TUI admission uses the same durable runtime inbox as the Web surface.
use super::command::SlashCommand;
use super::state::{
    TranscriptItem, TranscriptKind, TuiState, WorkState, compact_user_input_for_display,
    display_user_input, submitted_user_input,
};
use crate::cli::RuntimeCmd;
use crate::runtime::{HumanInput, InputReceipt, InputStatus};

impl TuiState {
    pub(crate) fn input_rejected(&mut self, message: String) {
        self.invalidate_detail_resource("panel:Inputs");
        self.admission.input_notice = Some(super::sanitize::sanitize_tui_text(&message));
        if self.stream.streaming {
            self.transcript.pending_infos.push(message);
        } else {
            self.push_line(TranscriptItem::new(message, TranscriptKind::Error));
        }
    }
    pub(crate) fn refresh_inputs(&mut self) {
        let Some(runtime) = &self.admission.runtime else {
            return;
        };
        let source = runtime.handle.input_inbox();
        if self
            .admission
            .inbox_source
            .as_ref()
            .is_none_or(|old| !std::sync::Arc::ptr_eq(old, source))
        {
            self.admission.inbox_source = Some(source.clone());
            let mut subscription = source.subscribe();
            self.admission.inputs = subscription.borrow_and_update().as_ref().clone();
            self.admission.input_subscription = Some(subscription);
            self.invalidate_detail_resource("panel:Inputs");
            self.invalidate_detail_resource("panel:Status");
            self.dirty = true;
        } else if let Some(subscription) = self.admission.input_subscription.as_mut()
            && subscription.has_changed().unwrap_or(false)
        {
            self.admission.inputs = subscription.borrow_and_update().as_ref().clone();
            self.invalidate_detail_resource("panel:Inputs");
            self.invalidate_detail_resource("panel:Status");
            self.dirty = true;
        }
    }

    fn accept_stream(
        &mut self,
        receipt: &InputReceipt,
        stream: Option<crate::runtime::AgentEventStream>,
        tx: &tokio::sync::mpsc::UnboundedSender<RuntimeCmd>,
    ) -> anyhow::Result<()> {
        if let Some(stream) = stream {
            let signals = self
                .admission
                .runtime
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("TUI runtime unavailable"))?
                .signals
                .clone();
            tx.send(RuntimeCmd::RenderTuiStream { stream, signals })
                .map_err(|_| {
                    anyhow::anyhow!("Runtime channel closed; input retained in /inputs.")
                })?;
            self.stream.active_turn_id = Some(receipt.turn_id.clone());
            self.stream.stopping = false;
            self.stream.work_state = WorkState::WaitingModel;
            self.arm_task_notification();
        }
        self.refresh_inputs();
        Ok(())
    }

    pub(crate) fn submit_human_input(
        &mut self,
        tx: &tokio::sync::mpsc::UnboundedSender<RuntimeCmd>,
    ) -> anyhow::Result<()> {
        if self.admission.admission_pending {
            return Ok(());
        }
        if self.admission.edit_input.is_some() {
            return self.save_input_edit(tx);
        }
        if self.stream.stopping {
            anyhow::bail!("Turn is stopping; draft kept.")
        }
        if self.input.buf.is_empty() && self.input.pending_images.is_empty() {
            return Ok(());
        }
        if tx.is_closed() {
            anyhow::bail!("Runtime channel closed; draft kept.")
        }
        let runtime = self
            .admission
            .runtime
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("TUI runtime unavailable"))?
            .handle
            .clone();
        let request_id = format!(
            "tui-{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        if !self.input.pending_images.is_empty()
            && runtime.current_image_input().limits().is_none_or(|limits| {
                self.input.pending_images.len() > limits.max_images_per_request
            })
        {
            anyhow::bail!("Current model cannot accept these images. Draft kept.")
        }
        let web_command = mink::runtime::is_web_retrieval_command(&self.input.buf);
        let images = if web_command {
            &[][..]
        } else {
            &self.input.pending_images[..]
        };
        let input = HumanInput {
            request_id,
            text: submitted_user_input(&self.input.buf, images),
            target_turn_id: self.stream.active_turn_id.clone(),
            attachment_ids: images
                .iter()
                .filter_map(|image| {
                    image
                        .path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_owned)
                })
                .collect(),
        };
        let draft = self.input.draft_snapshot();
        if let Some(ui_tx) = self.async_load.ui_tx.clone() {
            self.admission.admission_pending = true;
            self.admission.admission_cancelled = false;
            if self.stream.active_turn_id.is_none() {
                self.stream.work_state = WorkState::WaitingModel;
            }
            self.viewport.auto_scroll = true;
            self.viewport.anchor = None;
            let tx = tx.clone();
            spawn_admission(&ui_tx, draft, tx, AdmissionAction::Submit, move || {
                runtime
                    .stream_input(input)
                    .map_err(|e| format!("Input rejected: {e}"))
            });
            return Ok(());
        }
        let result = runtime.stream_input(input)?;
        self.finish_admission(AdmissionResult {
            draft,
            result: Ok(result),
            tx: tx.clone(),
            action: AdmissionAction::Submit,
        });
        self.viewport.auto_scroll = true;
        self.viewport.anchor = None;
        Ok(())
    }

    pub(crate) fn finish_admission(&mut self, completion: AdmissionResult) {
        self.admission.admission_pending = false;
        let same_draft = self.input.revision == completion.draft.revision
            && self.input.buf == completion.draft.buf
            && self.input.pending_images == completion.draft.pending_images;
        match completion.result {
            Ok((receipt, stream)) => {
                let consumes_text = matches!(
                    completion.action,
                    AdmissionAction::Submit | AdmissionAction::Edit
                ) || super::command::parse_slash_command(&completion.draft.buf)
                    .ok()
                    .flatten()
                    .is_some_and(|command| match (&completion.action, command) {
                        (AdmissionAction::Resume, SlashCommand::Resume(id))
                        | (AdmissionAction::Update, SlashCommand::Withdraw(id)) => {
                            id == receipt.input_id
                        }
                        _ => false,
                    });
                if matches!(
                    completion.action,
                    AdmissionAction::Update | AdmissionAction::Edit
                ) {
                    self.refresh_inputs();
                    if matches!(completion.action, AdmissionAction::Edit) {
                        self.admission.edit_input = None;
                    }
                } else if let Err(error) = self.accept_stream(&receipt, stream, &completion.tx) {
                    self.input_rejected(error.to_string());
                    return;
                }
                if self.admission.admission_cancelled {
                    if let Some(runtime) = &self.admission.runtime {
                        runtime.handle.interrupt_current_turn();
                    }
                    self.stream.stopping = self.stream.active_turn_id.is_some();
                    self.admission.admission_cancelled = false;
                }
                if !receipt.guidance && matches!(completion.action, AdmissionAction::Submit) {
                    let shown = if mink::runtime::is_web_retrieval_command(&completion.draft.buf) {
                        completion.draft.buf.clone()
                    } else {
                        display_user_input(&completion.draft.buf, &completion.draft.pending_images)
                    };
                    self.push_user_message(format!("> {shown}"));
                }
                if matches!(completion.action, AdmissionAction::Resume) {
                    self.push_user_message(format!(
                        "> {}",
                        compact_user_input_for_display(&receipt.input.text)
                    ));
                }
                if matches!(completion.action, AdmissionAction::Submit)
                    && !completion.draft.buf.is_empty()
                {
                    self.input.push_history(completion.draft.buf.clone());
                } else if matches!(completion.action, AdmissionAction::Resume) {
                    self.input
                        .push_history(compact_user_input_for_display(&receipt.input.text));
                }
                if same_draft && consumes_text {
                    self.input.buf.clear();
                    self.input.cursor = 0;
                    if matches!(completion.action, AdmissionAction::Submit)
                        && !mink::runtime::is_web_retrieval_command(&completion.draft.buf)
                    {
                        self.input.pending_images.clear();
                    }
                    self.input.undo.clear();
                    self.input.redo.clear();
                    self.input.revision = self.input.revision.wrapping_add(1);
                }
                if consumes_text {
                    self.input.history_idx = None;
                }
                self.admission.input_notice = None;
            }
            Err(error) => {
                if self.stream.active_turn_id.is_none() {
                    self.stream.work_state = WorkState::Idle;
                    self.stream.stopping = false;
                }
                self.admission.admission_cancelled = false;
                if !same_draft && matches!(completion.action, AdmissionAction::Submit) {
                    self.push_failed_draft(completion.draft);
                }
                self.input_rejected(error);
            }
        }
    }

    fn save_input_edit(
        &mut self,
        tx: &tokio::sync::mpsc::UnboundedSender<RuntimeCmd>,
    ) -> anyhow::Result<()> {
        let (id, revision) = self
            .admission
            .edit_input
            .clone()
            .ok_or_else(|| anyhow::anyhow!("no input selected for editing"))?;
        let runtime = self
            .admission
            .runtime
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("TUI runtime unavailable"))?
            .handle
            .clone();
        let draft = self.input.draft_snapshot();
        if let Some(ui_tx) = self.async_load.ui_tx.clone() {
            self.admission.admission_pending = true;
            let tx = tx.clone();
            let buf = draft.buf.clone();
            spawn_admission(&ui_tx, draft, tx, AdmissionAction::Edit, move || {
                runtime
                    .input_inbox()
                    .update(&id, revision, Some(buf))
                    .map(|receipt| (receipt, None))
                    .map_err(|error| error.to_string())
            });
        } else {
            let receipt = runtime
                .input_inbox()
                .update(&id, revision, Some(draft.buf.clone()))?;
            self.finish_admission(AdmissionResult {
                draft,
                result: Ok((receipt, None)),
                tx: tx.clone(),
                action: AdmissionAction::Edit,
            });
        }
        Ok(())
    }

    pub(crate) fn inbox_command(
        &mut self,
        command: &SlashCommand,
        tx: &tokio::sync::mpsc::UnboundedSender<RuntimeCmd>,
    ) -> anyhow::Result<()> {
        self.refresh_inputs();
        let runtime = self
            .admission
            .runtime
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("TUI runtime unavailable"))?
            .handle
            .clone();
        // `/inputs` never reaches here: the panel whitelist in `handle_enter`
        // opens the panel and returns before any inbox command is dispatched.
        match command {
            SlashCommand::Resume(id) | SlashCommand::Withdraw(id) => {
                let receipt = self
                    .admission
                    .inputs
                    .iter()
                    .find(|i| &i.input_id == id)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("Outstanding input not found; use /inputs."))?;
                if self.admission.admission_pending {
                    return Ok(());
                }
                if let Some(ui_tx) = self.async_load.ui_tx.clone() {
                    let resume = matches!(command, SlashCommand::Resume(_));
                    if resume
                        && (self.stream.active_turn_id.is_some()
                            || self.stream.work_state.is_working()
                            || tx.is_closed())
                    {
                        anyhow::bail!("Cannot resume while working or disconnected.");
                    }
                    self.admission.admission_pending = true;
                    if resume {
                        self.viewport.auto_scroll = true;
                        self.viewport.anchor = None;
                    }
                    let tx = tx.clone();
                    let draft = self.input.draft_snapshot();
                    let id = id.clone();
                    spawn_admission(
                        &ui_tx,
                        draft,
                        tx,
                        if resume {
                            AdmissionAction::Resume
                        } else {
                            AdmissionAction::Update
                        },
                        move || {
                            if resume {
                                runtime
                                    .resume_input(&id, receipt.revision)
                                    .map_err(|e| e.to_string())
                            } else {
                                runtime
                                    .input_inbox()
                                    .update(&id, receipt.revision, None)
                                    .map(|receipt| (receipt, None))
                                    .map_err(|e| e.to_string())
                            }
                        },
                    );
                    return Ok(());
                }
                let draft = self.input.draft_snapshot();
                if matches!(command, SlashCommand::Resume(_)) {
                    if self.stream.active_turn_id.is_some()
                        || self.stream.work_state.is_working()
                        || tx.is_closed()
                    {
                        anyhow::bail!("Cannot resume while working or disconnected.")
                    }
                    let result = runtime.resume_input(id, receipt.revision)?;
                    self.finish_admission(AdmissionResult {
                        draft,
                        result: Ok(result),
                        tx: tx.clone(),
                        action: AdmissionAction::Resume,
                    });
                    self.viewport.auto_scroll = true;
                    self.viewport.anchor = None;
                } else {
                    let receipt = runtime.input_inbox().update(id, receipt.revision, None)?;
                    self.finish_admission(AdmissionResult {
                        draft,
                        result: Ok((receipt, None)),
                        tx: tx.clone(),
                        action: AdmissionAction::Update,
                    });
                }
            }
            _ => unreachable!("inbox command"),
        }
        if super::command::parse_slash_command(&self.input.buf)
            .ok()
            .flatten()
            .as_ref()
            == Some(command)
        {
            self.input.buf.clear();
            self.input.cursor = 0;
        }
        self.admission.input_notice = None;
        Ok(())
    }
}

pub(crate) fn input_status(status: InputStatus) -> &'static str {
    match status {
        InputStatus::Pending => "Accepted; waiting for safe boundary",
        InputStatus::Applying => "Adding to context",
        InputStatus::Unapplied => "Unapplied; /resume ID",
        InputStatus::Applied => "Added to this turn's context",
        InputStatus::Withdrawn => "Withdrawn",
    }
}

/// Runs one admission step on a worker and reports exactly one completion.
///
/// `admission_pending` gates Enter, `/resume`, `/withdraw`, the `/inputs`
/// keys and Ctrl+D, and only `finish_admission` clears it, so a worker that
/// never reports would disable input for the rest of the session.
pub(super) fn spawn_admission<F>(
    ui_tx: &tokio::sync::mpsc::UnboundedSender<super::state::TuiUiEvent>,
    draft: super::state::InputState,
    tx: tokio::sync::mpsc::UnboundedSender<RuntimeCmd>,
    action: AdmissionAction,
    work: F,
) where
    F: FnOnce() -> Result<(InputReceipt, Option<crate::runtime::AgentEventStream>), String>
        + Send
        + 'static,
{
    let ui_tx = ui_tx.clone();
    let fallback_ui_tx = ui_tx.clone();
    let fallback_draft = draft.clone();
    let fallback_tx = tx.clone();
    crate::tui::spawn_blocking_work(move || {
        crate::tui::run_with_unwind_fallback(
            move || {
                let result = work();
                let _ = ui_tx.send(super::state::TuiUiEvent::Admission(Box::new(
                    AdmissionResult {
                        draft,
                        result,
                        tx,
                        action,
                    },
                )));
            },
            move || {
                // `finish_admission` takes the failure branch: the flag is
                // reset, the draft stays with the user and the reason shows.
                let _ = fallback_ui_tx.send(super::state::TuiUiEvent::Admission(Box::new(
                    AdmissionResult {
                        draft: fallback_draft,
                        result: Err("admission worker panicked".into()),
                        tx: fallback_tx,
                        action,
                    },
                )));
            },
        );
    });
}

pub(crate) struct AdmissionResult {
    pub action: AdmissionAction,
    pub draft: super::state::InputState,
    pub result: Result<(InputReceipt, Option<crate::runtime::AgentEventStream>), String>,
    pub tx: tokio::sync::mpsc::UnboundedSender<RuntimeCmd>,
}

#[derive(Clone, Copy)]
pub(crate) enum AdmissionAction {
    Submit,
    Resume,
    Update,
    Edit,
}
