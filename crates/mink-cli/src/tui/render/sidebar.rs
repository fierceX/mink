use crate::runtime::TurnStatus;
use crate::tui::markdown::{truncate_visual, wrap_lines_word};
use crate::tui::sanitize::sanitize_tui_text;
use crate::tui::state::{InspectorTab, PanelKind, TuiState};
use crate::tui::theme;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};
use unicode_width::UnicodeWidthStr;

pub(crate) const SIDEBAR_MIN_WIDTH: u16 = 120;

pub(super) fn sidebar_width(total_width: u16) -> u16 {
    let preferred = ((total_width as usize * 28) / 100).clamp(34, 42);
    preferred.min(total_width.saturating_sub(80) as usize) as u16
}

fn merge_bg(style: Style, bar_style: Style) -> Style {
    match bar_style.bg {
        Some(bg) => style.bg(bg),
        None => style,
    }
}

pub(super) fn render_sidebar(f: &mut Frame, area: Rect, state: &mut TuiState) {
    state.sidebar.area = Some(area);
    state.sidebar.tab_spans.clear();
    state.sidebar.turn_rows.clear();

    let bar_style = theme::surface();
    let block = Block::default()
        .borders(Borders::LEFT)
        .border_style(theme::border())
        .style(bar_style);
    let inner = block.inner(area);
    f.render_widget(block, area);

    if inner.height < 3 || inner.width < 10 {
        state.sidebar.max_scroll = 0;
        state.sidebar.scroll = 0;
        return;
    }

    // 1. Tab bar row (` Turns | Todos | Plan | Status `)
    let mut tab_spans: Vec<Span<'static>> = Vec::new();
    let mut cursor_x = inner.x;
    let right_edge = inner.x.saturating_add(inner.width);
    for (idx, tab) in InspectorTab::ALL.iter().copied().enumerate() {
        if idx > 0 {
            if cursor_x >= right_edge {
                break;
            }
            tab_spans.push(Span::styled("|", merge_bg(theme::muted(), bar_style)));
            cursor_x = cursor_x.saturating_add(1);
        }
        let label = format!(" {} ", tab.label());
        let label_w = label.width() as u16;
        let start = cursor_x;
        let end = start.saturating_add(label_w).min(right_edge);
        if end > start {
            state.sidebar.tab_spans.push((start, end, tab));
            let shown = if start.saturating_add(label_w) > right_edge {
                truncate_visual(&label, usize::from(right_edge - start))
            } else {
                label
            };
            let style = if tab == state.sidebar.tab {
                merge_bg(
                    theme::primary_bold().add_modifier(Modifier::UNDERLINED),
                    bar_style,
                )
            } else {
                merge_bg(theme::muted(), bar_style)
            };
            tab_spans.push(Span::styled(shown, style));
            cursor_x = end;
        }
    }
    if cursor_x < right_edge {
        tab_spans.push(Span::styled(
            " ".repeat(usize::from(right_edge - cursor_x)),
            bar_style,
        ));
    }
    f.render_widget(
        Paragraph::new(Line::from(tab_spans)).style(bar_style),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );

    // 2. Horizontal rule beneath tabs
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(usize::from(inner.width)),
            merge_bg(theme::border(), bar_style),
        )))
        .style(bar_style),
        Rect::new(inner.x, inner.y + 1, inner.width, 1),
    );

    // 3. Scrollable body
    let body = Rect::new(inner.x, inner.y + 2, inner.width, inner.height - 2);
    let body_w = body.width.max(1);
    let visible_rows = usize::from(body.height);

    let tagged_lines: Vec<(Line<'static>, Option<usize>)> = match state.sidebar.tab {
        InspectorTab::Turns => build_turns_lines(state, usize::from(body_w)),
        InspectorTab::Todos => wrap_lines_word(&super::detail::todo_lines(state), body_w)
            .into_iter()
            .map(|line| (line, None))
            .collect(),
        InspectorTab::Plan => wrap_lines_word(&super::detail::plan_lines(state, body_w), body_w)
            .into_iter()
            .map(|line| (line, None))
            .collect(),
        InspectorTab::Status => wrap_lines_word(
            &crate::tui::panels::panel_lines(state, PanelKind::Status, 0),
            body_w,
        )
        .into_iter()
        .map(|line| (line, None))
        .collect(),
    };

    let max_scroll = tagged_lines.len().saturating_sub(visible_rows);
    state.sidebar.max_scroll = max_scroll;
    state.sidebar.scroll = state.sidebar.scroll.min(max_scroll);
    if state.sidebar.tab == InspectorTab::Turns
        && state.sidebar.focused
        && !state.mirrors.turns_cache.is_empty()
        && visible_rows > 0
    {
        let selected = state
            .sidebar
            .selected
            .min(state.mirrors.turns_cache.len().saturating_sub(1));
        state.sidebar.selected = selected;
        let error_rows = usize::from(state.mirrors.turns_error.is_some());
        let first_row = error_rows + selected * 2;
        let last_row = first_row + 1;
        if first_row < state.sidebar.scroll {
            state.sidebar.scroll = first_row;
        } else if last_row >= state.sidebar.scroll.saturating_add(visible_rows) {
            state.sidebar.scroll = last_row + 1 - visible_rows;
        }
        state.sidebar.scroll = state.sidebar.scroll.min(max_scroll);
    }

    let mut rendered = Vec::with_capacity(visible_rows);
    for (row_offset, (line, turn_idx)) in tagged_lines
        .into_iter()
        .skip(state.sidebar.scroll)
        .take(visible_rows)
        .enumerate()
    {
        if let Some(turn_idx) = turn_idx {
            state
                .sidebar
                .turn_rows
                .push((body.y.saturating_add(row_offset as u16), turn_idx));
        }
        rendered.push(line);
    }
    f.render_widget(Paragraph::new(rendered).style(bar_style), body);
}

fn build_turns_lines(state: &TuiState, width: usize) -> Vec<(Line<'static>, Option<usize>)> {
    let mut lines: Vec<(Line<'static>, Option<usize>)> = Vec::new();
    if state.mirrors.turns_error.is_some() {
        // The narrow column keeps only the headline; the panel shows the cause.
        lines.push((
            Line::from(Span::styled("Turn history unavailable", theme::error())),
            None,
        ));
    }
    if state.mirrors.turns_cache.is_empty() {
        if state.mirrors.turns_error.is_none() {
            let msg = if state.async_load.turns_loading {
                "Loading session turns…"
            } else {
                "No recorded turns yet."
            };
            lines.push((Line::from(Span::styled(msg, theme::muted())), None));
        }
        return lines;
    }

    lines.reserve(state.mirrors.turns_cache.len() * 2);
    let selected_idx = state
        .sidebar
        .selected
        .min(state.mirrors.turns_cache.len().saturating_sub(1));
    for (idx, entry) in state.mirrors.turns_cache.iter().enumerate() {
        let is_selected = state.sidebar.focused && idx == selected_idx;
        let (icon, icon_style) = match entry.status {
            TurnStatus::Ok => ("✓", theme::success()),
            TurnStatus::Interrupted => ("⏸", theme::warning()),
            TurnStatus::Failed | TurnStatus::MaxTurnsExceeded => ("✗", theme::error()),
        };
        let marker = if is_selected { "▸ " } else { "" };
        let header_prefix = format!("{marker}{icon} #{} ", entry.turn_index);
        let prefix_w = header_prefix.width();
        let preview_budget = width.saturating_sub(prefix_w);
        let clean_preview = sanitize_tui_text(&entry.user_preview);
        let preview = if preview_budget > 0 {
            truncate_visual(&clean_preview, preview_budget)
        } else {
            String::new()
        };
        let header_style = if is_selected {
            theme::primary_bold()
        } else {
            theme::text()
        };
        lines.push((
            Line::from(vec![
                Span::styled(marker, theme::primary_bold()),
                Span::styled(format!("{icon} "), icon_style),
                Span::styled(format!("#{} ", entry.turn_index), theme::primary_bold()),
                Span::styled(preview, header_style),
            ]),
            Some(entry.turn_index),
        ));

        let dur = if entry.elapsed_ms >= 1000 {
            format!("{:.1}s", entry.elapsed_ms as f64 / 1000.0)
        } else if entry.elapsed_ms > 0 {
            format!("{}ms", entry.elapsed_ms)
        } else {
            "-".into()
        };
        let mut meta = vec![dur];
        if entry.tool_calls > 0 {
            if entry.tool_errors > 0 {
                meta.push(format!("{}t({}e)", entry.tool_calls, entry.tool_errors));
            } else {
                meta.push(format!("{}t", entry.tool_calls));
            }
        }
        if let Some(hit) = entry.cache_hit_pct {
            meta.push(format!("cache:{hit:.0}%"));
        }
        if let Some(saved) = entry.projection_saved_pct {
            meta.push(format!("proj:-{saved}%"));
        }
        let meta_line = truncate_visual(&format!("  {}", meta.join(" · ")), width);
        lines.push((
            Line::from(Span::styled(meta_line, theme::muted())),
            Some(entry.turn_index),
        ));
    }
    lines
}
