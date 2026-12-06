//! TUI module for mink using ratatui.

mod attachments;
mod clipboard;
mod command;
mod display;
mod editor;
mod file_picker;
mod height_index;
mod inbox;
#[cfg(test)]
mod inbox_tests;
mod input;
mod markdown;
mod notify;
mod panels;
#[cfg(test)]
mod perf_tests;
#[cfg(test)]
mod regression_tests;
mod render;
mod replay;
mod sanitize;
#[cfg(test)]
mod sanitize_tests;
mod signal;
mod state;
mod stream_boundary;
mod theme;
mod trace_export;
mod turns;

pub use display::{TuiDisplay, TuiSubAgentStreamSink};
pub use signal::TuiSignal;

#[derive(Clone)]
pub struct TuiRuntime {
    pub handle: crate::runtime::AgentRuntimeHandle,
    pub goals: Option<std::sync::Arc<mink_goal::GoalEngine>>,
    pub signals: tokio::sync::mpsc::UnboundedSender<TuiSignal>,
    pub mcp_status: Option<std::sync::Arc<dyn Fn() -> String + Send + Sync>>,
}

/// Runs blocking TUI background work on Tokio's blocking pool when inside a
/// runtime, falling back to an OS thread for synchronous unit tests.
pub(crate) fn spawn_blocking_work<F>(work: F)
where
    F: FnOnce() + Send + 'static,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(work);
    } else {
        std::thread::spawn(work);
    }
}

/// Runs `work` and delivers `fallback` when it unwinds, so a panicking
/// background job can never leave a "loading" flag set for the whole session.
pub(crate) fn run_with_unwind_fallback<F, G>(work: F, fallback: G)
where
    F: FnOnce(),
    G: FnOnce(),
{
    struct Guard<G: FnOnce()> {
        fallback: Option<G>,
    }
    impl<G: FnOnce()> Drop for Guard<G> {
        fn drop(&mut self) {
            if let Some(fallback) = self.fallback.take() {
                fallback();
            }
        }
    }
    let mut guard = Guard {
        fallback: Some(fallback),
    };
    work();
    // Normal completion already reported its own result.
    guard.fallback = None;
}

fn history_state_for_session(session: &crate::runtime::SessionInfo) -> TuiState {
    let loaded = replay::load_session_history(&session.events_path);
    let mut history = TuiState {
        transcript: state::TranscriptState {
            lines: loaded.lines,
            ..Default::default()
        },
        ..Default::default()
    };
    history.transcript.sub_agents.line_by_session = loaded.sub_agent_lines;
    history.mirrors.next_turn_index = loaded.next_turn_index;
    load_persisted_state(session, &mut history);
    history
}

fn run_history_load<F>(tx: &mpsc::UnboundedSender<state::TuiUiEvent>, build: F)
where
    F: FnOnce() -> TuiState,
{
    let fallback_tx = tx.clone();
    run_with_unwind_fallback(
        || {
            let history = build();
            let _ = tx.send(state::TuiUiEvent::HistoryLoaded {
                generation: 0,
                state: Box::new(history),
            });
        },
        || {
            let _ = fallback_tx.send(state::TuiUiEvent::HistoryLoadFailed {
                generation: 0,
                error: "session history loader panicked".into(),
            });
        },
    );
}

use crate::cli::RuntimeCmd;
use crate::config::TuiMode;
use file_picker::FilePickerPolicy;
use input::handle_event_for_mode;
use notify::send_task_notification;
use render::render;
#[cfg(test)]
use replay::load_session;
#[cfg(test)]
use signal::drain_signals;
use state::{TuiState, short_cwd_label};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;

pub struct TuiLaunchConfig<'a> {
    pub mode: crate::config::TuiMode,
    pub theme: crate::config::TuiThemeMode,
    pub context_strategy: &'a str,
    pub initial_model: &'a str,
    pub sandbox: &'a crate::config::SandboxConfig,
}

pub async fn run_tui(
    config: TuiLaunchConfig<'_>,
    sig_rx: mpsc::UnboundedReceiver<TuiSignal>,
    orch_tx: tokio::sync::mpsc::UnboundedSender<RuntimeCmd>,
    session: &crate::runtime::SessionInfo,
    runtime: TuiRuntime,
) -> anyhow::Result<()> {
    theme::set_theme_mode(config.theme);
    match config.mode {
        TuiMode::Full => run_full_tui(sig_rx, orch_tx, session, &config, runtime).await,
        TuiMode::Inline => run_inline_tui(sig_rx, orch_tx, session, &config, runtime).await,
        TuiMode::Off => anyhow::bail!("TUI mode is disabled"),
    }
}

async fn run_full_tui(
    sig_rx: mpsc::UnboundedReceiver<TuiSignal>,
    orch_tx: tokio::sync::mpsc::UnboundedSender<RuntimeCmd>,
    session: &crate::runtime::SessionInfo,
    config: &TuiLaunchConfig<'_>,
    runtime: TuiRuntime,
) -> anyhow::Result<()> {
    struct FullRestoreGuard;
    impl Drop for FullRestoreGuard {
        fn drop(&mut self) {
            restore_terminal_on_exit();
        }
    }
    let _guard = FullRestoreGuard;
    let mut terminal = ratatui::try_init()?;
    TUI_RAW_ACTIVE.store(true, Ordering::SeqCst);
    TUI_ALT_SCREEN_ACTIVE.store(true, Ordering::SeqCst);
    crossterm::execute!(
        std::io::stdout(),
        crossterm::event::EnableMouseCapture,
        crossterm::event::EnableBracketedPaste
    )?;
    TUI_MOUSE_CAPTURE_ACTIVE.store(true, Ordering::SeqCst);
    TUI_BRACKETED_PASTE_ACTIVE.store(true, Ordering::SeqCst);
    enable_keyboard_enhancement();
    tui_main_loop(
        &mut terminal,
        sig_rx,
        (orch_tx, runtime),
        TuiMode::Full,
        session,
        config,
    )
    .await
}

async fn run_inline_tui(
    sig_rx: mpsc::UnboundedReceiver<TuiSignal>,
    orch_tx: tokio::sync::mpsc::UnboundedSender<RuntimeCmd>,
    session: &crate::runtime::SessionInfo,
    config: &TuiLaunchConfig<'_>,
    runtime: TuiRuntime,
) -> anyhow::Result<()> {
    struct RestoreGuard;
    impl Drop for RestoreGuard {
        fn drop(&mut self) {
            restore_terminal_on_exit();
        }
    }
    let _guard = RestoreGuard;
    let inline_height = preferred_inline_height();
    // ratatui 的 Inline viewport 初始化依赖光标位置查询（DSR `\x1b[6n`）。
    // 部分终端（dumb terminal、某些 SSH/multiplexer 环境）不响应该查询，
    // 直接 `init_with_options` 会在 `try_init_with_options` 失败时 panic。
    // 这里改用可失败的初始化，失败时降级为全屏 TUI，保证交互可用。
    let (mut terminal, effective_mode) =
        match ratatui::try_init_with_options(ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Inline(inline_height),
        }) {
            Ok(terminal) => {
                TUI_RAW_ACTIVE.store(true, Ordering::SeqCst);
                (terminal, TuiMode::Inline)
            }
            Err(error) => {
                eprintln!("Inline TUI unavailable ({error}); falling back to fullscreen TUI.");
                let full_terminal = ratatui::try_init()?;
                TUI_RAW_ACTIVE.store(true, Ordering::SeqCst);
                TUI_ALT_SCREEN_ACTIVE.store(true, Ordering::SeqCst);
                crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture,)?;
                TUI_MOUSE_CAPTURE_ACTIVE.store(true, Ordering::SeqCst);
                (full_terminal, TuiMode::Full)
            }
        };
    crossterm::execute!(std::io::stdout(), crossterm::event::EnableBracketedPaste,)?;
    TUI_BRACKETED_PASTE_ACTIVE.store(true, Ordering::SeqCst);
    enable_keyboard_enhancement();
    tui_main_loop(
        &mut terminal,
        sig_rx,
        (orch_tx, runtime),
        effective_mode,
        session,
        config,
    )
    .await
}

pub(crate) struct TuiSessionEventSink {
    root_session_id: std::sync::Arc<std::sync::OnceLock<String>>,
    signals: mpsc::UnboundedSender<TuiSignal>,
}

impl TuiSessionEventSink {
    pub(crate) fn new(
        root_session_id: std::sync::Arc<std::sync::OnceLock<String>>,
        signals: mpsc::UnboundedSender<TuiSignal>,
    ) -> Self {
        Self {
            root_session_id,
            signals,
        }
    }
}

impl crate::runtime::SessionEventSink for TuiSessionEventSink {
    fn wants(&self, session_id: &str, event: &crate::runtime::SessionEvent) -> bool {
        if self
            .root_session_id
            .get()
            .is_some_and(|root| session_id != root)
        {
            return false;
        }
        match event {
            crate::runtime::SessionEvent::ContextProjection { outcome, .. } => {
                outcome == "committed"
            }
            crate::runtime::SessionEvent::Compact {
                trigger, result, ..
            } => {
                trigger != "startup_repair"
                    && !result.starts_with("skipped")
                    && !result.starts_with("failed")
            }
            _ => false,
        }
    }

    fn on_session_event(&self, _session_id: &str, event: &crate::runtime::SessionEvent) {
        match event {
            crate::runtime::SessionEvent::ContextProjection {
                trigger,
                outcome,
                view_generation,
                before_tokens,
                after_tokens,
                omitted_ranges,
                curator_session_id,
                duration_ms,
                detail,
            } if outcome == "committed" => {
                let omitted_spans = omitted_ranges.len();
                let omitted_messages = omitted_ranges
                    .iter()
                    .map(|[start, end]| end.saturating_sub(*start))
                    .sum();
                let _ = self.signals.send(TuiSignal::ContextProjection {
                    generation: *view_generation,
                    trigger: trigger.clone(),
                    before_tokens: *before_tokens,
                    after_tokens: *after_tokens,
                    omitted_spans,
                    omitted_messages,
                    curator_session_id: curator_session_id.clone(),
                    duration_ms: *duration_ms,
                    cache_hit_pct: None,
                    detail: detail.clone(),
                });
            }
            crate::runtime::SessionEvent::Compact {
                trigger, result, ..
            } => {
                let _ = self.signals.send(TuiSignal::Compaction {
                    trigger: trigger.clone(),
                    result: result.clone(),
                });
            }
            _ => {}
        }
    }
}

async fn tui_main_loop(
    terminal: &mut ratatui::DefaultTerminal,
    mut sig_rx: mpsc::UnboundedReceiver<TuiSignal>,
    runtime: (tokio::sync::mpsc::UnboundedSender<RuntimeCmd>, TuiRuntime),
    mode: TuiMode,
    session: &crate::runtime::SessionInfo,
    config: &TuiLaunchConfig<'_>,
) -> anyhow::Result<()> {
    let (orch_tx, runtime) = runtime;
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let session_dir = session
        .events_path
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .to_path_buf();
    let reader_for_limits = crate::runtime::session::SessionReader::new(&session_dir);
    let initial_image_input =
        tokio::task::spawn_blocking(move || reader_for_limits.read_image_limits())
            .await
            .ok()
            .flatten();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<state::TuiUiEvent>();
    let mut state = TuiState {
        async_load: state::AsyncLoadState {
            loading_history: true,
            ui_tx: Some(ui_tx.clone()),
            ..Default::default()
        },
        mirrors: state::SessionMirrors {
            session_dir,
            cwd_label: short_cwd_label(),
            artifacts_dir: session.artifacts_dir.clone(),
            attachments_dir: attachments_dir(session),
            image_input: initial_image_input,
            model: config.initial_model.to_string(),
            context_strategy: config.context_strategy.to_string(),
            theme_mode: config.theme,
            ..Default::default()
        },
        file_picker_policy: FilePickerPolicy::from_sandbox(cwd, config.sandbox),
        admission: state::AdmissionState {
            runtime: Some(runtime),
            ..Default::default()
        },
        ..Default::default()
    };
    let snapshot = session.clone();
    spawn_blocking_work(move || {
        run_history_load(&ui_tx, || history_state_for_session(&snapshot));
    });
    state.refresh_inputs();
    let mut events = crossterm::event::EventStream::new();
    use futures::StreamExt;
    let mut saved_inline_terminal = None;
    let mut draw_at = tokio::time::Instant::now();
    let mut signal_closed = false;
    let mut pending_signals = std::collections::VecDeque::new();
    let mut goal_driver_started = false;
    loop {
        if !state.async_load.loading_history && !goal_driver_started {
            if let Some(runtime) = &state.admission.runtime
                && let Some(goals) = &runtime.goals
            {
                // UI and input wiring are ready: enable scheduling and pick up
                // a goal the previous session left active.
                goals.start_driver_and_run()?;
            }
            goal_driver_started = true;
        }
        if mode == TuiMode::Inline {
            sync_inline_terminal_mode(terminal, &state, &mut saved_inline_terminal)?;
            if !state.async_load.loading_history
                && matches!(state.view, state::View::Main)
                && commit_ready(terminal, &mut state)?
            {
                state.dirty = true;
            }
        }
        if let Some(notification) = state.take_task_notification() {
            send_task_notification(&notification);
        }
        if state.quit {
            break;
        }
        if state.dirty && tokio::time::Instant::now() >= draw_at {
            terminal.draw(|f| render(f, &mut state, mode))?;
            state.dirty = matches!(state.view, state::View::Main)
                && (state.cache.rebuild_next.is_some() || !state.cache.pending.is_empty());
            draw_at = tokio::time::Instant::now() + Duration::from_millis(33);
        }
        tokio::select! {
            event = events.next() => {
                match event {
                    Some(Ok(event)) => {
                        if handle_event_for_mode(event, &mut state, &orch_tx, mode) { break; }
                        state.dirty = true;
                        draw_at = tokio::time::Instant::now();
                    }
                    Some(Err(error)) => return Err(error.into()),
                    None => break,
                }
            }
            first = sig_rx.recv(), if !signal_closed && pending_signals.is_empty() => {
                if let Some(first) = first {
                    let start = std::time::Instant::now();
                    pending_signals.push_back(first);
                    while pending_signals.len() < 512 && start.elapsed() < Duration::from_millis(4) {
                        match sig_rx.try_recv() { Ok(signal) => pending_signals.push_back(signal), Err(_) => break }
                    }
                } else { signal_closed = true; }
            }
            _ = tokio::task::yield_now(), if !pending_signals.is_empty() => {
                let (changed, immediate) = process_signal_batch(&mut pending_signals, &mut state, mode);
                state.dirty |= changed;
                if immediate { draw_at = tokio::time::Instant::now(); }
            }
            Some(event) = ui_rx.recv() => {
                state.apply_ui_event(event);
                state.dirty = true;
                draw_at = tokio::time::Instant::now();
            }
            _ = async {
                if let Some(subscription) = state.admission.input_subscription.as_mut() { let _ = subscription.changed().await; }
                else { std::future::pending::<()>().await; }
            } => {
                if let Some(subscription) = state.admission.input_subscription.as_mut() {
                    state.admission.inputs = subscription.borrow_and_update().as_ref().clone();
                    state.invalidate_detail_resource("panel:Inputs");
                    state.invalidate_detail_resource("panel:Status");
                    state.dirty = true;
                }
            }
            _ = tokio::time::sleep_until(draw_at), if state.dirty => {}
            _ = tokio::task::yield_now(), if mode == TuiMode::Inline && !state.async_load.loading_history && matches!(state.view, state::View::Main)
                && state.transcript.lines.get(state.transcript.inline.committed).is_some_and(|item| item.sealed)
                && (state.stream.work_state.is_working() || state.transcript.inline.committed + 1 < state.transcript.lines.len()) => {}
        }
    }
    Ok(())
}

/// Check the processing budget between reducer operations, retaining the rest
/// in order so the next select can service keys, stop, and background results.
fn process_signal_batch(
    pending: &mut std::collections::VecDeque<TuiSignal>,
    state: &mut TuiState,
    mode: TuiMode,
) -> (bool, bool) {
    let began = std::time::Instant::now();
    let mut count = 0;
    let mut changed = false;
    let mut immediate = false;
    while count < 512 {
        let Some(mut signal) = pending.pop_front() else {
            break;
        };
        count += 1;
        while count < 512 {
            match (&mut signal, pending.front()) {
                (TuiSignal::Text(text), Some(TuiSignal::Text(next)))
                | (TuiSignal::Thinking(text), Some(TuiSignal::Thinking(next))) => {
                    text.push_str(next);
                    pending.pop_front();
                    count += 1;
                }
                _ => break,
            }
        }
        immediate |= !matches!(
            signal,
            TuiSignal::Text(_) | TuiSignal::Thinking(_) | TuiSignal::SubAgentStream { .. }
        );
        changed |= signal::apply_signals(vec![signal], state, mode);
        if began.elapsed() >= Duration::from_millis(4) {
            break;
        }
    }
    (changed, immediate)
}

/// Whether this process pushed the progressive keyboard enhancement flags.
/// The panic hook and the restore guards share it so neither emits a stray pop
/// on a terminal that never enabled the protocol.
static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);
static TUI_RAW_ACTIVE: AtomicBool = AtomicBool::new(false);
static TUI_ALT_SCREEN_ACTIVE: AtomicBool = AtomicBool::new(false);
static TUI_MOUSE_CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
static TUI_BRACKETED_PASTE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Idempotently restore every terminal mode activated by the TUI.
///
/// Safe to invoke from both normal Drop guards and the global panic hook
/// (including release builds with `panic = "abort"` where Drop guards never
/// execute).
pub(crate) fn restore_terminal_on_exit() {
    disable_keyboard_enhancement();
    if TUI_BRACKETED_PASTE_ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableBracketedPaste);
    }
    if TUI_MOUSE_CAPTURE_ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
    }
    if TUI_ALT_SCREEN_ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::LeaveAlternateScreen);
    }
    if TUI_RAW_ACTIVE.swap(false, Ordering::SeqCst) {
        ratatui::restore();
    }
}

/// Push progressive keyboard enhancement flags so Shift+Enter (and Super+V)
/// arrive distinctly; most terminals send the same CR for Enter and
/// Shift+Enter without them.
fn enable_keyboard_enhancement() {
    let env_value = std::env::var("MINK_KEYBOARD_ENHANCEMENT").ok();
    let term = std::env::var("TERM").ok();
    if !keyboard_enhancement_allowed(env_value.as_deref(), term.as_deref()) {
        return;
    }
    if !crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false) {
        return;
    }
    let pushed = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::PushKeyboardEnhancementFlags(
            crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        )
    )
    .is_ok();
    if pushed {
        KEYBOARD_ENHANCED.store(true, Ordering::SeqCst);
    }
}

/// Env/TERM gate evaluated *before* the terminal probe: the probe blocks up to
/// two seconds when the terminal does not answer, so dumb or opted-out sessions
/// must not pay for it.
fn keyboard_enhancement_allowed(env_value: Option<&str>, term: Option<&str>) -> bool {
    if matches!(
        env_value
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("off" | "0" | "false" | "no")
    ) {
        return false;
    }
    !matches!(term, Some("") | Some("dumb"))
}

/// Pop the flags once, if this process pushed them. Safe to call from both the
/// restore guards and the panic hook.
pub(crate) fn disable_keyboard_enhancement() {
    if !KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst) {
        return;
    }
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::PopKeyboardEnhancementFlags
    );
}

/// Session paste staging directory (`<session_dir>/attachments`).
fn attachments_dir(session: &crate::runtime::SessionInfo) -> std::path::PathBuf {
    session
        .events_path
        .parent()
        .map(|dir| dir.join("attachments"))
        .unwrap_or_default()
}

fn preferred_inline_height() -> u16 {
    crossterm::terminal::size()
        .map(|(_, height)| height.saturating_sub(4).clamp(8, 12))
        .unwrap_or(10)
}

fn sync_inline_terminal_mode(
    terminal: &mut ratatui::DefaultTerminal,
    state: &TuiState,
    saved_inline_terminal: &mut Option<ratatui::DefaultTerminal>,
) -> anyhow::Result<()> {
    use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
    use ratatui::backend::CrosstermBackend;

    let wants_detail = !matches!(state.view, state::View::Main);
    if wants_detail == saved_inline_terminal.is_some() {
        return Ok(());
    }
    if wants_detail {
        crossterm::execute!(
            std::io::stdout(),
            EnterAlternateScreen,
            crossterm::event::EnableMouseCapture,
        )?;
        TUI_ALT_SCREEN_ACTIVE.store(true, Ordering::SeqCst);
        TUI_MOUSE_CAPTURE_ACTIVE.store(true, Ordering::SeqCst);
        let detail_terminal = ratatui::Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
        *saved_inline_terminal = Some(std::mem::replace(terminal, detail_terminal));
    } else {
        crossterm::execute!(
            std::io::stdout(),
            crossterm::event::DisableMouseCapture,
            LeaveAlternateScreen,
        )?;
        TUI_MOUSE_CAPTURE_ACTIVE.store(false, Ordering::SeqCst);
        TUI_ALT_SCREEN_ACTIVE.store(false, Ordering::SeqCst);
        let inline_terminal = saved_inline_terminal
            .take()
            .ok_or_else(|| anyhow::anyhow!("inline terminal state is unavailable"))?;
        *terminal = inline_terminal;
    }
    terminal.clear()?;
    Ok(())
}

fn load_persisted_state(session: &crate::runtime::SessionInfo, state: &mut TuiState) {
    use crate::session::todo::TodoStatus;
    use crate::ui::{
        PlanDisplay, PlanTransitionDisplay, TodoCountsDisplay, TodoDisplay, TodoItemDisplay,
        TodoStatusDisplay,
    };

    let Some(dir) = session.events_path.parent() else {
        return;
    };
    let snapshot = crate::runtime::session::SessionReader::new(dir).read_ui_snapshot();
    state.mirrors.view_generation = snapshot.view_generation;
    state.mirrors.omitted_spans = snapshot.omitted_spans;
    state.mirrors.session_title = snapshot.session_title;
    state.mirrors.plan = snapshot
        .plan_draft
        .map(|content| PlanDisplay {
            transition: PlanTransitionDisplay::DraftSaved,
            content: Some(content),
        })
        .or_else(|| {
            snapshot.plan_active.map(|content| PlanDisplay {
                transition: PlanTransitionDisplay::Confirmed,
                content: Some(content),
            })
        });

    // Read-only goal mirror: a resumed session must show its unfinished goal
    // in the status bar before the driver emits anything.
    state.mirrors.goal = mink_goal::read_goal_snapshot(&mink_goal::goal_path(dir))
        .as_ref()
        .map(crate::ui::GoalDisplay::from)
        .filter(|goal| !goal.hidden);

    let Some(todos) = snapshot.todos else {
        state.mirrors.todos = None;
        return;
    };
    let (pending, in_progress, completed) =
        todos
            .items
            .iter()
            .fold((0, 0, 0), |counts, item| match item.status {
                TodoStatus::Pending => (counts.0 + 1, counts.1, counts.2),
                TodoStatus::InProgress => (counts.0, counts.1 + 1, counts.2),
                TodoStatus::Completed => (counts.0, counts.1, counts.2 + 1),
            });
    state.mirrors.todos = Some(TodoDisplay {
        revision: todos.revision,
        counts: TodoCountsDisplay {
            pending,
            in_progress,
            completed,
        },
        items: todos
            .items
            .into_iter()
            .map(|item| TodoItemDisplay {
                id: item.id,
                content: item.content,
                status: match item.status {
                    TodoStatus::Pending => TodoStatusDisplay::Pending,
                    TodoStatus::InProgress => TodoStatusDisplay::InProgress,
                    TodoStatus::Completed => TodoStatusDisplay::Completed,
                },
            })
            .collect(),
        changes: Vec::new(),
    });
}

fn render_inline_batch(
    batch: Vec<ratatui::text::Line<'static>>,
    buf: &mut ratatui::buffer::Buffer,
) {
    use ratatui::text::Text;
    use ratatui::widgets::{Paragraph, Widget};

    Paragraph::new(Text::from(batch))
        .style(theme::canvas())
        .render(buf.area, buf);
}

fn commit_ready<B: ratatui::backend::Backend>(
    terminal: &mut ratatui::Terminal<B>,
    state: &mut TuiState,
) -> Result<bool, B::Error> {
    let end = if !state.stream.work_state.is_working() {
        state.transcript.lines.len().saturating_sub(1)
    } else {
        state.transcript.lines.len()
    };
    let width = terminal.size()?.width.saturating_sub(2).max(1);
    let mut batch = Vec::new();
    let mut consumed = Vec::new();
    let mut index = state.transcript.inline.committed;
    let mut offset = state.transcript.inline.row_offset;
    while index < end && batch.len() < 256 {
        let item = &mut state.transcript.lines[index];
        if !item.sealed {
            break;
        }
        render::content::prepare_inline_item(item, width, &mut offset);
        let lines = item.cached_lines.as_deref().unwrap_or(&[]);
        let count = (256 - batch.len()).min(lines.len().saturating_sub(offset));
        batch.extend(lines.iter().skip(offset).take(count).cloned());
        offset += count;
        if offset >= lines.len() {
            consumed.push(index);
            index += 1;
            offset = 0;
        } else {
            break;
        }
    }
    if batch.is_empty() && consumed.is_empty() {
        return Ok(false);
    }
    if !batch.is_empty() {
        terminal.insert_before(batch.len() as u16, move |buf| {
            render_inline_batch(batch, buf);
        })?;
    }
    // Advance only after terminal insertion succeeds; never retry partial writes.
    state.transcript.inline.committed = index;
    state.transcript.inline.row_offset = offset;
    if index < state.transcript.lines.len() {
        state.cache.pending.insert(index);
    }
    for index in consumed {
        let item = &mut state.transcript.lines[index];
        if item.kind != state::TranscriptKind::SubAgent {
            item.text.clear();
            item.text.shrink_to_fit();
        }
        item.cached_lines = None;
        item.cached_offsets.clear();
        item.cached_offsets.shrink_to_fit();
        item.cached_row_actions.clear();
        item.cached_row_actions.shrink_to_fit();
        item.tool_input = None;
        item.tool_summary = None;
        item.goal_message = None;
        item.tool_group = None;
        item.divider = None;
        item.artifacts.clear();
        item.artifacts.shrink_to_fit();
        item.presentation = None;
        item.sub_detail = None;
        state.cache.pending.remove(&index);
        if index < state.cache.heights.len() {
            state.cache.heights.set(index, 0);
        }
    }
    // Partial rows remain in the active viewport until the next bounded batch.
    Ok(true)
}

#[cfg(test)]
fn sealed_prefix_end(state: &TuiState) -> usize {
    let mut end = state.transcript.inline.committed;
    while state
        .transcript
        .lines
        .get(end)
        .is_some_and(|item| item.sealed)
    {
        end += 1;
    }
    end
}

#[cfg(test)]
fn committable_prefix_end(state: &TuiState) -> usize {
    let end = sealed_prefix_end(state);
    if !state.stream.work_state.is_working()
        && end == state.transcript.lines.len()
        && end > state.transcript.inline.committed
    {
        end - 1
    } else {
        end
    }
}

#[cfg(test)]
#[path = "tests/mod.rs"]
mod tests;
