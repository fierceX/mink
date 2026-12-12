use super::*;

pub(super) fn accept_file_picker(state: &mut TuiState, keep_open_for_dirs: bool) {
    let Some(ActiveOverlay::FilePicker(picker)) = state.overlay.take() else {
        return;
    };
    state.async_load.picker_generation = state.async_load.picker_generation.wrapping_add(1);
    let Some(path) = picker.selected_path() else {
        return;
    };
    let start = picker.replace_start.min(state.input.buf.len());
    let end = picker.replace_end.min(state.input.buf.len());
    if start <= end
        && state.input.buf.is_char_boundary(start)
        && state.input.buf.is_char_boundary(end)
    {
        state.input.buf.replace_range(start..end, &path);
        state.input.cursor = start + path.len();
        if keep_open_for_dirs && path.ends_with('/') {
            open_file_picker(state);
        }
    }
}

pub(super) fn open_file_picker(state: &mut TuiState) {
    if state.async_load.ui_tx.is_none() {
        state.overlay = Some(ActiveOverlay::FilePicker(FilePickerState::open(
            &state.input.buf,
            state.input.cursor,
            &state.file_picker_policy,
        )));
        return;
    }
    state.overlay = Some(ActiveOverlay::FilePicker(FilePickerState::default()));
    request_file_picker(state, true);
}
fn request_file_picker(state: &mut TuiState, initial: bool) {
    let Some(tx) = state.async_load.ui_tx.clone() else {
        return;
    };
    let Some(ActiveOverlay::FilePicker(picker)) = state.overlay.as_mut() else {
        return;
    };
    let (start, end, query) =
        crate::tui::file_picker::path_query_at_cursor(&state.input.buf, state.input.cursor);
    if !initial
        && picker.query == query
        && picker.replace_start == start
        && picker.replace_end == end
    {
        return;
    }
    picker.query = query;
    picker.replace_start = start;
    picker.replace_end = end;
    // Stale candidates may not be accepted while a new query is being scanned.
    picker.items.clear();
    state.async_load.picker_generation = state.async_load.picker_generation.wrapping_add(1);
    let generation = state.async_load.picker_generation;
    let input = state.input.buf.clone();
    let cursor = state.input.cursor;
    let policy = state.file_picker_policy.clone();
    let req = crate::tui::file_picker::PickerRequest {
        generation,
        input,
        cursor,
        policy,
    };
    let worker = state
        .async_load
        .picker_worker
        .get_or_insert_with(|| crate::tui::file_picker::start_worker(tx.clone()));
    if let Err(std::sync::mpsc::SendError(req)) = worker.send(req) {
        let respawned = crate::tui::file_picker::start_worker(tx);
        let _ = respawned.send(req);
        state.async_load.picker_worker = Some(respawned);
    }
}
pub(super) fn refresh_file_picker(state: &mut TuiState) {
    if state.async_load.ui_tx.is_some() {
        request_file_picker(state, false);
    } else if let Some(ActiveOverlay::FilePicker(picker)) = state.overlay.as_mut() {
        picker.refresh_with_policy(
            &state.input.buf,
            state.input.cursor,
            &state.file_picker_policy,
        );
    }
}

pub(super) fn should_auto_open_file_picker(state: &mut TuiState, ch: char) -> bool {
    if ch != '@' || state.overlay.is_some() {
        return false;
    }
    state.input.clamp_cursor();
    state.input.cursor == 0
        || state.input.buf[..state.input.cursor]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace)
}

pub(super) fn sync_slash_menu(state: &mut TuiState) {
    if state.admission.edit_input.is_some() || !matches!(state.view, View::Main) {
        if matches!(state.overlay, Some(ActiveOverlay::SlashMenu(_))) {
            state.overlay = None;
        }
        return;
    }
    if matches!(state.overlay, Some(ActiveOverlay::FilePicker(_))) {
        return;
    }
    let buf = &state.input.buf;
    if let Some(prefix) = buf.strip_prefix("/provider ")
        && !state.input.slash_menu_suppressed
        && !state.mirrors.providers.is_empty()
    {
        let mut menu = crate::tui::state::SlashMenuState::default();
        menu.providers(&state.mirrors.providers, prefix);
        if !menu.items.is_empty() {
            state.overlay = Some(ActiveOverlay::SlashMenu(menu));
            return;
        }
    }
    let should_open =
        buf.starts_with('/') && !buf.contains('\n') && !buf.chars().any(char::is_whitespace);
    if !should_open {
        state.input.slash_menu_suppressed = false;
        if matches!(state.overlay, Some(ActiveOverlay::SlashMenu(_))) {
            state.overlay = None;
        }
        return;
    }
    if state.input.slash_menu_suppressed {
        return;
    }
    let max_rows = crate::tui::render::MAX_SLASH_MENU_ROWS;
    match state.overlay.as_mut() {
        Some(ActiveOverlay::SlashMenu(menu)) => {
            menu.refresh(buf);
            menu.clamp_scroll(max_rows);
        }
        None => {
            let mut menu = crate::tui::state::SlashMenuState::open(buf);
            menu.clamp_scroll(max_rows);
            state.overlay = Some(ActiveOverlay::SlashMenu(menu));
        }
        Some(ActiveOverlay::FilePicker(_)) => {}
    }
}
