use crate::runtime::session::SessionReader;
use crate::runtime::{SessionEvent, TurnStatus};
use crate::tui::sanitize::sanitize_tui_text;
use crate::tui::state::{
    PanelKind, ReadingAnchor, TranscriptKind, TuiState, TuiUiEvent, TurnSummaryEntry, View,
    compact_user_input_for_display,
};
use crate::util::truncate_display;
use std::collections::HashMap;
use std::path::Path;

pub(crate) fn load_turn_summaries(session_dir: &Path) -> Result<Vec<TurnSummaryEntry>, String> {
    let reader = SessionReader::new(session_dir);
    // A missing log is an empty session; an unreadable one must stay visible
    // instead of being reported as "no recorded turns".
    let turns = reader
        .turns()
        .map_err(|error| format!("turns.jsonl: {error:#}"))?;
    let usage_records = reader
        .usage_records()
        .map_err(|error| format!("usage.jsonl: {error:#}"))?;
    let events = reader
        .events()
        .map_err(|error| format!("events.jsonl: {error:#}"))?;

    let mut usage_by_turn: HashMap<String, (u64, u64, u64)> = HashMap::new();
    for rec in usage_records {
        if let Some(tokens) = rec.tokens {
            let entry = usage_by_turn
                .entry(rec.billing_turn_id)
                .or_insert((0, 0, 0));
            entry.0 = entry.0.saturating_add(tokens.input_tokens);
            entry.1 = entry.1.saturating_add(tokens.cache_read_tokens);
            entry.2 = entry.2.saturating_add(tokens.cache_creation_tokens);
        }
    }

    let mut proj_by_turn: HashMap<String, u8> = HashMap::new();
    let mut current_turn_id: Option<String> = None;
    let mut pending_saved: Option<u8> = None;
    for event in events {
        match event {
            SessionEvent::RuntimeTurnStarted { turn_id } => {
                current_turn_id = Some(turn_id);
                pending_saved = None;
            }
            SessionEvent::ContextProjection {
                outcome,
                before_tokens,
                after_tokens,
                ..
            } => {
                if outcome == "committed" && before_tokens > after_tokens && before_tokens > 0 {
                    let pct = (((before_tokens - after_tokens) as f64 / before_tokens as f64)
                        * 100.0)
                        .round()
                        .clamp(0.0, 100.0) as u8;
                    pending_saved = Some(pending_saved.map_or(pct, |prev| prev.max(pct)));
                    if let Some(tid) = &current_turn_id {
                        proj_by_turn
                            .entry(tid.clone())
                            .and_modify(|prev| *prev = (*prev).max(pct))
                            .or_insert(pct);
                    }
                }
            }
            SessionEvent::TurnFinal {
                billing_turn_id, ..
            } => {
                if let Some(pct) = pending_saved.take() {
                    proj_by_turn
                        .entry(billing_turn_id)
                        .and_modify(|prev| *prev = (*prev).max(pct))
                        .or_insert(pct);
                }
                current_turn_id = None;
            }
            _ => {}
        }
    }

    Ok(turns
        .into_iter()
        .filter(|turn| !turn.internal)
        .enumerate()
        .map(|(idx, turn)| {
            let cache_hit_pct =
                usage_by_turn
                    .get(&turn.billing_turn_id)
                    .and_then(|&(input, read, create)| {
                        let total = input.saturating_add(read).saturating_add(create);
                        (total > 0).then_some((read as f64 / total as f64) * 100.0)
                    });
            let projection_saved_pct = proj_by_turn.get(&turn.billing_turn_id).copied();
            let compacted = compact_user_input_for_display(&turn.user);
            let first = compacted
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("");
            let user_preview = sanitize_tui_text(&truncate_display(first, 72));
            TurnSummaryEntry {
                turn_index: idx + 1,
                billing_turn_id: turn.billing_turn_id,
                user_preview,
                elapsed_ms: turn.elapsed_ms,
                tool_calls: turn.tool_call_count,
                tool_errors: turn.tool_error_count,
                status: turn.status,
                cache_hit_pct,
                projection_saved_pct,
            }
        })
        .collect())
}

fn turns_loaded_event(
    generation: u64,
    loaded: Result<Vec<TurnSummaryEntry>, String>,
) -> TuiUiEvent {
    match loaded {
        Ok(turns) => TuiUiEvent::TurnsLoaded { generation, turns },
        Err(error) => TuiUiEvent::TurnsLoadFailed { generation, error },
    }
}

pub(crate) fn run_turns_load<F>(
    tx: &tokio::sync::mpsc::UnboundedSender<TuiUiEvent>,
    generation: u64,
    load: F,
) where
    F: FnOnce() -> Result<Vec<TurnSummaryEntry>, String>,
{
    let fallback_tx = tx.clone();
    crate::tui::run_with_unwind_fallback(
        move || {
            let event = turns_loaded_event(generation, load());
            let _ = tx.send(event);
        },
        move || {
            // Without this the panel would sit on "Loading session turns…"
            // for the rest of the session.
            let _ = fallback_tx.send(TuiUiEvent::TurnsLoadFailed {
                generation,
                error: "turn history loader panicked".into(),
            });
        },
    );
}

impl TuiState {
    pub(crate) fn open_turns_panel(&mut self) {
        self.close_overlay();
        let selected = self.mirrors.turns_cache.len().saturating_sub(1);
        self.view = View::Panel {
            panel: PanelKind::Turns,
            scroll: selected,
            selected,
        };
        self.refresh_turns_async();
    }

    pub(crate) fn refresh_turns_async(&mut self) {
        if self.mirrors.session_dir.as_os_str().is_empty() {
            if self.mirrors.turns_cache.is_empty() {
                let synthesized: Vec<TurnSummaryEntry> = self
                    .transcript
                    .lines
                    .iter()
                    .filter(|item| item.kind == TranscriptKind::User)
                    .enumerate()
                    .map(|(idx, item)| {
                        let turn_index = item.turn_index.unwrap_or(idx + 1);
                        let first = item.text.lines().next().unwrap_or("");
                        let first = first.strip_prefix("> ").unwrap_or(first);
                        TurnSummaryEntry {
                            turn_index,
                            billing_turn_id: format!("mem-{turn_index}"),
                            user_preview: sanitize_tui_text(&truncate_display(first, 72)),
                            elapsed_ms: 0,
                            tool_calls: 0,
                            tool_errors: 0,
                            status: TurnStatus::Ok,
                            cache_hit_pct: None,
                            projection_saved_pct: None,
                        }
                    })
                    .collect();
                if !synthesized.is_empty() {
                    let generation = self.async_load.turns_generation;
                    self.apply_ui_event(TuiUiEvent::TurnsLoaded {
                        generation,
                        turns: synthesized,
                    });
                }
            }
            return;
        }

        self.async_load.turns_generation = self.async_load.turns_generation.wrapping_add(1);
        let generation = self.async_load.turns_generation;
        let dir = self.mirrors.session_dir.clone();

        if let Some(tx) = self.async_load.ui_tx.clone() {
            self.async_load.turns_loading = true;
            crate::tui::spawn_blocking_work(move || {
                run_turns_load(&tx, generation, || load_turn_summaries(&dir));
            });
        } else {
            self.async_load.turns_loading = false;
            let event = turns_loaded_event(generation, load_turn_summaries(&dir));
            self.apply_ui_event(event);
        }
    }

    pub(crate) fn jump_to_turn(&mut self, turn_index: usize) -> bool {
        let committed = self
            .transcript
            .inline
            .committed
            .min(self.transcript.lines.len());
        let target_id = self.transcript.lines[committed..]
            .iter()
            .find(|item| item.kind == TranscriptKind::User && item.turn_index == Some(turn_index))
            .map(|item| item.id);
        self.view = View::Main;
        if let Some(id) = target_id {
            self.viewport.auto_scroll = false;
            self.viewport.anchor = Some(ReadingAnchor { id, offset: 0 });
            true
        } else {
            let preview = self
                .mirrors
                .turns_cache
                .iter()
                .find(|entry| entry.turn_index == turn_index)
                .map(|entry| entry.user_preview.as_str())
                .filter(|preview| !preview.is_empty());
            self.admission.input_notice = Some(match preview {
                Some(preview) => format!(
                    "Turn #{turn_index} ({preview}) is outside the loaded transcript window."
                ),
                None => format!("Turn #{turn_index} is outside the loaded transcript window."),
            });
            false
        }
    }
}
