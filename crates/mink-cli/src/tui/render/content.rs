use crate::tui::markdown::{push_msg_with_width, truncate_visual, wrap_lines_word};
use crate::tui::render::padded_content_area;
use crate::tui::sanitize::sanitize_tui_text;
use crate::tui::state::{
    ClickAction, ClickTarget, DividerKind, ToolGroupEntry, TranscriptItem, TranscriptKind, TuiState,
};
use crate::tui::theme;
use crate::ui::{
    ArtifactDisplay, PlanTransitionDisplay, TodoChangeDisplay, TodoStatusDisplay, ToolPresentation,
    ToolResultKind,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span, Text},
    widgets::Paragraph,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentMode {
    Full,
    Inline,
}

impl ContentMode {
    fn interactive(self) -> bool {
        matches!(self, Self::Full)
    }
}

pub(super) fn render_content(f: &mut Frame, area: Rect, state: &mut TuiState, mode: ContentMode) {
    let content_area = padded_content_area(area);
    state.viewport.content_y = content_area.y;
    state.viewport.content_x = content_area.x;
    state.viewport.width = content_area.width;
    state.viewport.height = content_area.height as usize;
    let start = if mode == ContentMode::Full {
        0
    } else {
        state.transcript.inline.committed
    };
    let interactive = mode.interactive();
    let inner_w = content_area.width.max(1);
    ensure_history_layout(state, start, inner_w, interactive);
    ensure_stream_cache(state, inner_w);
    let history_len = state.cache.heights.total();
    let stream_len =
        state.cache.stream_code_lines.len() + state.cache.stream_lines.as_ref().map_or(0, Vec::len);
    let viewport = content_area.height as usize;
    let max_scroll = (history_len + stream_len).saturating_sub(viewport);
    state.viewport.max_scroll = max_scroll;
    let mut scroll = state.viewport.scroll.min(max_scroll);
    if state.viewport.auto_scroll {
        scroll = max_scroll;
    } else if let Some(anchor) = &state.viewport.anchor
        && let Some(&index) = state.cache.indices.get(&anchor.id)
        && let Some(item) = state
            .transcript
            .lines
            .get(index)
            .filter(|item| item.id == anchor.id)
    {
        let row = item
            .cached_offsets
            .partition_point(|offset| *offset <= anchor.offset)
            .saturating_sub(1);
        scroll = (state.cache.heights.prefix(index) + row).min(max_scroll);
    }
    state.viewport.scroll = scroll;
    if !state.viewport.auto_scroll
        && state.cache.rebuild_next.is_none()
        && state.cache.pending.is_empty()
    {
        let index = state.cache.heights.locate(scroll);
        if let Some(item) = state.transcript.lines.get(index) {
            let row = scroll.saturating_sub(state.cache.heights.prefix(index));
            state.viewport.anchor =
                item.cached_offsets
                    .get(row)
                    .map(|offset| super::super::state::ReadingAnchor {
                        id: item.id,
                        offset: *offset,
                    });
        }
    }
    let mut visible = Vec::with_capacity(viewport);
    let first_visible = state.cache.heights.locate(scroll);
    let mut index = first_visible;
    let mut row = state.cache.heights.prefix(index);
    while index < state.transcript.lines.len() && visible.len() < viewport {
        if state.transcript.lines[index].cached_lines.is_none()
            && state.transcript.lines[index].cached_width == inner_w
            && state.transcript.lines[index].cached_collapsed
                == state.transcript.lines[index].collapsed
            && state.transcript.lines[index].cached_interactive == interactive
        {
            // Re-materialize an item whose rendered lines were evicted while off-viewport.
            rebuild_message_cache(&mut state.transcript.lines[index], inner_w, interactive);
        }
        if let Some(lines) = &state.transcript.lines[index].cached_lines {
            let partial = if !interactive && index == start {
                state.transcript.inline.row_offset
            } else {
                0
            };
            visible.extend(
                lines
                    .iter()
                    .skip(partial + scroll.saturating_sub(row))
                    .take(viewport - visible.len())
                    .cloned(),
            );
            row += lines.len().saturating_sub(partial);
        }
        index += 1;
    }
    state.viewport.click_map = if interactive {
        build_visible_click_map(state, start, scroll, viewport)
    } else {
        Vec::new()
    };
    let last_visible = index;
    // Bound Full TUI rendered-line cache memory on long transcripts by evicting
    // `cached_lines` far outside the viewport while preserving `heights` and
    // `cached_offsets` so scrolling and reading anchors stay O(log N).
    const FULL_CACHE_MARGIN: usize = 256;
    const FULL_CACHE_EVICT_THRESHOLD: usize = 512;
    if interactive && state.transcript.lines.len() > FULL_CACHE_EVICT_THRESHOLD {
        let keep_start = first_visible.saturating_sub(FULL_CACHE_MARGIN);
        let keep_end = last_visible.saturating_add(FULL_CACHE_MARGIN);
        for item in &mut state.transcript.lines[..keep_start] {
            item.cached_lines = None;
            item.cached_row_actions.clear();
        }
        if keep_end < state.transcript.lines.len() {
            for item in &mut state.transcript.lines[keep_end..] {
                item.cached_lines = None;
                item.cached_row_actions.clear();
            }
        }
    }
    if visible.len() < viewport {
        visible.extend(
            state
                .cache
                .stream_code_lines
                .iter()
                .chain(state.cache.stream_lines.iter().flatten())
                .skip(scroll.saturating_sub(history_len))
                .take(viewport - visible.len())
                .cloned(),
        );
    }
    f.render_widget(Paragraph::new(Text::from(visible)), content_area);
}

pub(crate) fn ensure_history_layout(
    state: &mut TuiState,
    start: usize,
    width: u16,
    interactive: bool,
) {
    if state.cache.width != width || state.cache.interactive != interactive {
        state.cache.width = width;
        state.cache.interactive = interactive;
        state.cache.rebuild_next = Some(start);
    }
    while state.cache.heights.len() < state.transcript.lines.len() {
        state.cache.pending.insert(state.cache.heights.len());
        state.cache.heights.push(0);
    }
    // Committed items have no active layout, regardless of the previous viewport.
    for index in state.cache.start..start {
        state.cache.heights.set(index, 0);
    }
    state.cache.start = start;
    let began = std::time::Instant::now();
    let mut count = 0;
    loop {
        let next = if let Some(index) = state.cache.rebuild_next {
            if index >= state.transcript.lines.len() {
                state.cache.rebuild_next = None;
                continue;
            }
            state.cache.rebuild_next = Some(index + 1);
            Some(index)
        } else {
            state.cache.pending.pop_first()
        };
        let Some(index) = next else { break };
        state.cache.pending.remove(&index);
        if index < start || index >= state.transcript.lines.len() {
            continue;
        }
        let item = &mut state.transcript.lines[index];
        if !interactive && index == start && state.transcript.inline.row_offset > 0 {
            prepare_inline_item(item, width, &mut state.transcript.inline.row_offset);
        }
        state.cache.visited += 1;
        if item.cached_width != width || !item.cache_valid(interactive) {
            rebuild_message_cache(item, width, interactive);
            state.cache.parsed += 1;
        }
        state.cache.heights.set(
            index,
            item.cached_lines
                .as_ref()
                .map_or(0, Vec::len)
                .saturating_sub(if !interactive && index == start {
                    state.transcript.inline.row_offset
                } else {
                    0
                }),
        );
        state.cache.indices.insert(item.id, index);
        count += 1;
        if count >= 2048 || began.elapsed() >= std::time::Duration::from_millis(4) {
            break;
        }
    }
}

struct SegmentRow {
    line: Line<'static>,
    action: Option<ClickAction>,
}

impl SegmentRow {
    fn plain(line: Line<'static>) -> Self {
        Self { line, action: None }
    }

    fn with_action(line: Line<'static>, action: Option<ClickAction>) -> Self {
        Self { line, action }
    }
}

fn wrap_segment_rows(
    rows: Vec<SegmentRow>,
    inner_w: u16,
) -> (Vec<Line<'static>>, Vec<Option<ClickAction>>) {
    let mut wrapped = Vec::with_capacity(rows.len());
    let mut actions = Vec::with_capacity(rows.len());
    for row in rows {
        let action = row.action;
        let parts = wrap_lines_word(&[row.line], inner_w);
        for part in parts {
            wrapped.push(part);
            actions.push(action.clone());
        }
    }
    (wrapped, actions)
}

fn rebuild_message_cache(item: &mut TranscriptItem, inner_w: u16, interactive: bool) {
    let mut seg = build_message_segments(item, inner_w, interactive);
    let (mut wrapped, mut row_actions) = wrap_segment_rows(seg, inner_w);
    if !item.collapsed
        && !item.collapse_overridden
        && item.collapse_policy.should_collapse_rendered(wrapped.len())
    {
        item.collapsed = true;
        seg = build_message_segments(item, inner_w, interactive);
        (wrapped, row_actions) = wrap_segment_rows(seg, inner_w);
    }
    let mut offset = 0;
    item.cached_offsets = wrapped
        .iter()
        .map(|line| {
            let start = offset;
            offset += line
                .spans
                .iter()
                .map(|span| span.content.len())
                .sum::<usize>();
            start
        })
        .collect();
    item.cached_width = inner_w;
    item.cached_lines = Some(wrapped);
    item.cached_row_actions = row_actions;
    item.cached_collapsed = item.collapsed;
    item.cached_interactive = interactive;
}

#[cfg(test)]
pub(crate) fn transcript_item_lines(item: &TranscriptItem, width: u16) -> Vec<Line<'static>> {
    let w = width.max(1);
    let segments = build_message_segments(item, w, false);
    wrap_segment_rows(segments, w).0
}

pub(crate) fn prepare_inline_item(item: &mut TranscriptItem, width: u16, row_offset: &mut usize) {
    if *row_offset > 0 && item.cached_width != width {
        let remaining = item
            .cached_lines
            .take()
            .unwrap_or_default()
            .into_iter()
            .skip(*row_offset)
            .collect::<Vec<_>>();
        item.cached_lines = Some(wrap_lines_word(&remaining, width.max(1)));
        item.cached_row_actions.clear();
        item.cached_width = width;
        *row_offset = 0;
    } else if item.cached_width != width || !item.cache_valid(false) {
        rebuild_message_cache(item, width.max(1), false);
    }
}

fn build_message_segments(
    item: &TranscriptItem,
    inner_w: u16,
    interactive: bool,
) -> Vec<SegmentRow> {
    match item.kind {
        TranscriptKind::User => return build_user_message_segments(item),
        TranscriptKind::Tool => return build_tool_card_segments(item, inner_w, interactive),
        TranscriptKind::ToolGroup => return build_tool_group_segments(item, inner_w, interactive),
        TranscriptKind::Divider => return build_divider_segments(item, inner_w, interactive),
        TranscriptKind::Goal => return build_goal_card_segments(item, inner_w, interactive),
        _ => {}
    }

    let mut seg = Vec::new();
    if item.collapsed {
        let max_w = (inner_w as usize).saturating_sub(4).max(1);
        push_msg_with_width(
            &mut seg,
            &collapsed_summary(item, max_w),
            item.kind,
            inner_w,
            item.tool_name.as_deref(),
        );
    } else if interactive && item.is_collapsible() {
        push_msg_with_width(
            &mut seg,
            &format!("▼ {}", item.text),
            item.kind,
            inner_w,
            item.tool_name.as_deref(),
        );
    } else {
        push_msg_with_width(
            &mut seg,
            &item.text,
            item.kind,
            inner_w,
            item.tool_name.as_deref(),
        );
    }
    seg.into_iter().map(SegmentRow::plain).collect()
}

fn build_user_message_segments(item: &TranscriptItem) -> Vec<SegmentRow> {
    let body = item.text.strip_prefix("> ").unwrap_or(&item.text);
    let bubble_style = theme::user_bubble();
    let gutter_style = theme::user_gutter();
    let mut num_style = theme::primary_bold();
    if let Some(bg) = bubble_style.bg {
        num_style = num_style.bg(bg);
    }
    let mut lines = Vec::new();
    let mut raw_lines = body.split('\n');
    let first = raw_lines.next().unwrap_or("");
    let mut first_spans = vec![Span::styled("┃ ", gutter_style)];
    if let Some(turn_index) = item.turn_index {
        first_spans.push(Span::styled(format!("#{turn_index}  "), num_style));
    }
    first_spans.push(Span::styled(first.to_string(), bubble_style));
    lines.push(SegmentRow::plain(Line::from(first_spans)));
    for extra in raw_lines {
        lines.push(SegmentRow::plain(Line::from(vec![
            Span::styled("┃ ", gutter_style),
            Span::styled(format!("  {extra}"), bubble_style),
        ])));
    }
    lines
}

fn build_divider_segments(
    item: &TranscriptItem,
    inner_w: u16,
    interactive: bool,
) -> Vec<SegmentRow> {
    let Some(payload) = item.divider.as_ref() else {
        return vec![SegmentRow::plain(Line::from(Span::styled(
            item.text.clone(),
            theme::muted(),
        )))];
    };
    let is_proj = payload.kind == DividerKind::ContextProjection;
    let icon = if is_proj { "✂" } else { "⇄" };
    let arrow = if interactive {
        if item.collapsed { "▸ " } else { "▾ " }
    } else {
        ""
    };
    let core = format!("{arrow}{icon} {}", payload.headline);
    let width = inner_w as usize;
    let core_w = unicode_width::UnicodeWidthStr::width(core.as_str());
    let banner = if core_w + 8 <= width {
        let side = (width - core_w - 2) / 2;
        let left = "─".repeat(side.max(3));
        let right = "─".repeat(side.max(3));
        format!("{left} {core} {right}")
    } else {
        truncate_visual(&format!("── {core} ──"), width.max(1))
    };
    let toggle = interactive.then_some(ClickAction::ToggleCollapse);
    let mut rows = vec![SegmentRow::with_action(
        Line::from(Span::styled(banner, theme::divider_banner(is_proj))),
        toggle.clone(),
    )];
    if !item.collapsed {
        for detail in &payload.details {
            rows.push(SegmentRow::with_action(
                Line::from(Span::styled(format!("  · {detail}"), theme::muted())),
                toggle.clone(),
            ));
        }
    }
    rows
}

fn build_tool_group_segments(
    item: &TranscriptItem,
    inner_w: u16,
    interactive: bool,
) -> Vec<SegmentRow> {
    let Some(group) = item.tool_group.as_ref() else {
        return build_tool_card_segments(item, inner_w, interactive);
    };
    let toggle = interactive.then_some(ClickAction::ToggleCollapse);
    let header_line = tool_group_header_line(item, group, interactive);
    let mut rows = vec![SegmentRow::with_action(header_line, toggle.clone())];

    if item.collapsed {
        if let Some(failed_idx) = group.first_failed_index()
            && let Some(entry) = group.entries.get(failed_idx)
        {
            let failed_total = group.failed_count();
            let extra = if failed_total > 1 {
                format!(" (+{} more)", failed_total - 1)
            } else {
                String::new()
            };
            let err_summary = if !entry.summary.is_empty() && entry.summary != entry.tool_name {
                entry.summary.clone()
            } else {
                entry
                    .output
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("failed")
                    .trim()
                    .to_string()
            };
            let exit_part = entry
                .exit_code
                .map_or_else(String::new, |code| format!(" · exit {code}"));
            let banner_text = truncate_visual(
                &format!(
                    "  ┃ ✗ {}({}){exit_part}{extra}",
                    entry.tool_name, err_summary
                ),
                inner_w.max(1) as usize,
            );
            let expand_action = interactive.then_some(ClickAction::ExpandToolGroup);
            rows.push(SegmentRow::with_action(
                Line::from(Span::styled(banner_text, theme::error_banner())),
                expand_action,
            ));
        } else if let Some(running_entry) = group.entries.iter().rev().find(|e| e.running)
            && group.entries.len() > 1
        {
            let active_text = truncate_visual(
                &format!("  ◇ {}  {}", running_entry.tool_name, running_entry.summary),
                inner_w.max(1) as usize,
            );
            rows.push(SegmentRow::with_action(
                Line::from(Span::styled(active_text, theme::muted())),
                toggle,
            ));
        }
        return rows;
    }

    for (child_idx, entry) in group.entries.iter().enumerate() {
        let child_action = if !interactive {
            None
        } else {
            match entry.presentation.as_ref() {
                Some(ToolPresentation::Plan(_)) => Some(ClickAction::OpenPlan),
                Some(ToolPresentation::Todo(_)) => Some(ClickAction::OpenTodos),
                _ => Some(ClickAction::ToggleToolGroupChild { child_idx }),
            }
        };
        rows.push(SegmentRow::with_action(
            tool_group_entry_line(entry, interactive),
            child_action,
        ));
        if entry.output_expanded {
            let body = format_tool_body_text(entry.presentation.as_ref(), &entry.output, &[]);
            if !body.is_empty() {
                let mut body_lines = Vec::new();
                push_msg_with_width(
                    &mut body_lines,
                    &body,
                    TranscriptKind::Tool,
                    inner_w.saturating_sub(4).max(1),
                    Some(&entry.tool_name),
                );
                for line in body_lines {
                    let mut spans = vec![Span::raw("    ")];
                    spans.extend(line.spans);
                    rows.push(SegmentRow::plain(Line::from(spans)));
                }
            }
            for artifact in &entry.artifacts {
                let action = interactive.then(|| ClickAction::OpenArtifact {
                    id: artifact.id.clone(),
                });
                rows.push(SegmentRow::with_action(
                    Line::from(Span::styled(
                        format!(
                            "    Full output: artifact://{} · {} bytes",
                            artifact.id, artifact.bytes
                        ),
                        theme::secondary(),
                    )),
                    action,
                ));
            }
        }
    }
    rows
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1_000.0)
    }
}

fn tool_entry_status_badge(entry: &ToolGroupEntry) -> (&'static str, Style) {
    if entry.running {
        return ("◇", theme::secondary());
    }
    match entry.status {
        Some(crate::runtime::tools::ToolStatus::Succeeded) => ("✓", theme::success()),
        Some(crate::runtime::tools::ToolStatus::Failed(_)) => ("✗", theme::error()),
        Some(crate::runtime::tools::ToolStatus::Blocked(_)) => ("⊘", theme::info()),
        Some(crate::runtime::tools::ToolStatus::Interrupted) => ("■", theme::info()),
        None => ("?", theme::muted()),
    }
}

fn tool_group_header_line(
    item: &TranscriptItem,
    group: &crate::tui::state::ToolGroupState,
    interactive: bool,
) -> Line<'static> {
    let mut spans = Vec::new();
    if interactive {
        spans.push(Span::styled(
            if item.collapsed { "▸ " } else { "▾ " },
            theme::muted(),
        ));
    }
    if group.entries.len() == 1 {
        let entry = &group.entries[0];
        let (icon, icon_style) = tool_entry_status_badge(entry);
        spans.push(Span::styled(format!("{icon} "), icon_style));
        spans.push(Span::styled(
            entry.tool_name.clone(),
            tool_kind_style_for(
                Some(&entry.tool_name),
                entry.result_kind,
                entry.presentation.as_ref(),
            )
            .add_modifier(Modifier::BOLD),
        ));
        if !entry.summary.is_empty() && entry.summary != entry.tool_name {
            spans.push(Span::styled(format!("  {}", entry.summary), theme::muted()));
        }
        if let Some(code) = entry.exit_code {
            spans.push(Span::styled(format!(" · exit {code}"), theme::muted()));
        }
        if let Some(ms) = entry.duration_ms {
            spans.push(Span::styled(
                format!("  {}", format_duration_ms(ms)),
                theme::muted(),
            ));
        }
    } else {
        let failed = group.failed_count();
        let (icon, icon_style) = if group.has_running() {
            ("◇", theme::secondary())
        } else if failed > 0 {
            ("⚠", theme::warning())
        } else {
            ("✓", theme::success())
        };
        let mut counts: Vec<(String, usize)> = Vec::new();
        for entry in &group.entries {
            if let Some((_, count)) = counts.iter_mut().find(|(name, _)| *name == entry.tool_name) {
                *count += 1;
            } else {
                counts.push((entry.tool_name.clone(), 1));
            }
        }
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let breakdown = counts
            .iter()
            .take(4)
            .map(|(name, count)| format!("{count} {name}"))
            .collect::<Vec<_>>()
            .join(", ");
        let more_types = if counts.len() > 4 { ", …" } else { "" };

        spans.push(Span::styled(format!("{icon} "), icon_style));
        spans.push(Span::styled(
            format!("{} tools", group.entries.len()),
            if failed > 0 {
                theme::warning().add_modifier(Modifier::BOLD)
            } else {
                theme::text().add_modifier(Modifier::BOLD)
            },
        ));
        spans.push(Span::styled(
            format!(" ({breakdown}{more_types})"),
            theme::muted(),
        ));
        if failed > 0 {
            spans.push(Span::styled(format!(" · {failed} failed"), theme::error()));
        }
        if let Some(ms) = group.total_duration_ms() {
            spans.push(Span::styled(
                format!("  {}", format_duration_ms(ms)),
                theme::muted(),
            ));
        }
    }

    if item.collapsed {
        let all_artifacts: Vec<&ArtifactDisplay> = group
            .entries
            .iter()
            .flat_map(|entry| entry.artifacts.iter())
            .collect();
        if let Some(first) = all_artifacts.first() {
            let extra = all_artifacts.len().saturating_sub(1);
            let suffix = if extra == 0 {
                String::new()
            } else {
                format!(" +{extra}")
            };
            spans.push(Span::styled(
                format!(" · artifact://{}{suffix}", first.id),
                theme::secondary(),
            ));
        }
    }
    Line::from(spans)
}

fn tool_group_entry_line(entry: &ToolGroupEntry, interactive: bool) -> Line<'static> {
    let (icon, icon_style) = tool_entry_status_badge(entry);
    let mut spans = vec![Span::raw("  ")];
    if interactive {
        spans.push(Span::styled(
            if entry.output_expanded {
                "▾ "
            } else {
                "▸ "
            },
            theme::muted(),
        ));
    }
    spans.push(Span::styled(format!("{icon} "), icon_style));
    spans.push(Span::styled(
        entry.tool_name.clone(),
        tool_kind_style_for(
            Some(&entry.tool_name),
            entry.result_kind,
            entry.presentation.as_ref(),
        )
        .add_modifier(Modifier::BOLD),
    ));
    if !entry.summary.is_empty() && entry.summary != entry.tool_name {
        spans.push(Span::styled(format!("  {}", entry.summary), theme::muted()));
    }
    if let Some(code) = entry.exit_code {
        spans.push(Span::styled(format!(" · exit {code}"), theme::muted()));
    }
    if let Some(ms) = entry.duration_ms {
        spans.push(Span::styled(
            format!("  {}", format_duration_ms(ms)),
            theme::muted(),
        ));
    }
    if !entry.output_expanded
        && let Some(first) = entry.artifacts.first()
    {
        let extra = entry.artifacts.len().saturating_sub(1);
        let suffix = if extra == 0 {
            String::new()
        } else {
            format!(" +{extra}")
        };
        spans.push(Span::styled(
            format!(" · artifact://{}{suffix}", first.id),
            theme::secondary(),
        ));
    }
    Line::from(spans)
}

/// Goal boundary card rendered from `_mink.goal_message` alone.
///
/// The header names the boundary kind; the body carries exactly the fields the
/// runtime published (round, contract revision, feedback, prior decision,
/// criteria, constraints). Nothing is re-parsed from the model-visible prose.
fn build_goal_card_segments(
    item: &TranscriptItem,
    inner_w: u16,
    interactive: bool,
) -> Vec<SegmentRow> {
    use mink_goal::GoalMessageKind;
    let Some(message) = item.goal_message.as_ref() else {
        let mut fallback = Vec::new();
        push_msg_with_width(
            &mut fallback,
            &item.text,
            TranscriptKind::Info,
            inner_w,
            None,
        );
        return fallback.into_iter().map(SegmentRow::plain).collect();
    };
    let (label, style) = match message.kind {
        GoalMessageKind::Draft => ("目标草案讨论", theme::info()),
        GoalMessageKind::Start => ("开始目标", theme::primary_bold()),
        GoalMessageKind::Continuation => ("继续执行目标", theme::primary()),
    };
    let mut header = Vec::new();
    if interactive && item.is_collapsible() {
        header.push(Span::styled(
            if item.collapsed { "▶ " } else { "▼ " },
            theme::muted(),
        ));
    } else {
        header.push(Span::styled("◆ ", theme::muted()));
    }
    header.push(Span::styled(
        label.to_string(),
        style.add_modifier(Modifier::BOLD),
    ));
    header.push(Span::styled(
        format!("  {}", sanitize_tui_text(&message.objective)),
        theme::text(),
    ));
    let mut lines = vec![Line::from(header)];
    if item.collapsed {
        return lines.into_iter().map(SegmentRow::plain).collect();
    }
    let meta = match message.kind {
        GoalMessageKind::Draft => format!("契约 r{}", message.contract_revision),
        GoalMessageKind::Start | GoalMessageKind::Continuation => {
            format!(
                "第 {} 轮 · 契约 r{}",
                message.iteration, message.contract_revision
            )
        }
    };
    lines.push(Line::from(Span::styled(
        format!("  {meta}"),
        theme::muted(),
    )));
    if message.kind == GoalMessageKind::Draft
        && let Some(feedback) = message
            .feedback
            .as_deref()
            .filter(|feedback| !feedback.trim().is_empty())
    {
        lines.push(Line::from(Span::styled(
            format!("  修改意见：{}", sanitize_tui_text(feedback)),
            theme::secondary(),
        )));
    }
    if let Some(decision) = message
        .prior_decision
        .as_deref()
        .filter(|decision| !decision.trim().is_empty())
    {
        lines.push(Line::from(Span::styled(
            format!("  上一轮结论：{}", sanitize_tui_text(decision)),
            theme::muted(),
        )));
    }
    for criterion in &message.acceptance_criteria {
        lines.push(Line::from(Span::styled(
            format!("  · {}", sanitize_tui_text(criterion)),
            theme::muted(),
        )));
    }
    for constraint in &message.constraints {
        lines.push(Line::from(Span::styled(
            format!("  ⊘ {}", sanitize_tui_text(constraint)),
            theme::muted(),
        )));
    }
    lines.into_iter().map(SegmentRow::plain).collect()
}

fn build_tool_card_segments(
    item: &TranscriptItem,
    inner_w: u16,
    interactive: bool,
) -> Vec<SegmentRow> {
    let mut lines = vec![tool_header_line(item, interactive)];
    if item.collapsed {
        return lines.into_iter().map(SegmentRow::plain).collect();
    }

    let body = tool_body_text(item);
    if !body.is_empty() {
        push_msg_with_width(
            &mut lines,
            &body,
            TranscriptKind::Tool,
            inner_w,
            item.tool_name.as_deref(),
        );
    }
    lines.into_iter().map(SegmentRow::plain).collect()
}

fn tool_header_line(item: &TranscriptItem, interactive: bool) -> Line<'static> {
    let (status, status_style) = match item.tool_status {
        Some(crate::runtime::tools::ToolStatus::Succeeded) => ("✓", theme::success()),
        Some(crate::runtime::tools::ToolStatus::Failed(_)) => ("✗ failed", theme::error()),
        Some(crate::runtime::tools::ToolStatus::Blocked(_)) => ("⊘ blocked", theme::info()),
        Some(crate::runtime::tools::ToolStatus::Interrupted) => ("■ interrupted", theme::info()),
        None if item.sealed => ("? 状态未记录", theme::muted()),
        None => ("◇", theme::info()),
    };
    let name = sanitize_tui_text(item.tool_name.as_deref().unwrap_or("Tool"));
    let summary = sanitize_tui_text(item.tool_summary.as_deref().unwrap_or(""));
    let mut spans = Vec::new();
    if interactive && item.is_collapsible() {
        spans.push(Span::styled(
            if item.collapsed { "▶ " } else { "▼ " },
            theme::muted(),
        ));
    }
    spans.push(Span::styled(format!("{status} "), status_style));
    spans.push(Span::styled(
        name.to_string(),
        tool_kind_style(item).add_modifier(Modifier::BOLD),
    ));
    if !summary.is_empty() && summary != name {
        spans.push(Span::styled(format!("  {summary}"), theme::muted()));
    }
    if let Some(code) = item.tool_exit_code {
        spans.push(Span::styled(format!(" · exit {code}"), theme::muted()));
    }
    if item.collapsed
        && let Some(first) = item.artifacts.first()
    {
        let additional = item.artifacts.len().saturating_sub(1);
        let suffix = if additional == 0 {
            String::new()
        } else {
            format!(" +{additional}")
        };
        spans.push(Span::styled(
            format!(" · artifact://{}{suffix}", first.id),
            theme::secondary(),
        ));
    }
    Line::from(spans)
}

fn tool_kind_style(item: &TranscriptItem) -> Style {
    tool_kind_style_for(
        item.tool_name.as_deref(),
        item.tool_result_kind,
        item.presentation.as_ref(),
    )
}

fn tool_kind_style_for(
    tool_name: Option<&str>,
    result_kind: Option<ToolResultKind>,
    presentation: Option<&ToolPresentation>,
) -> Style {
    if matches!(
        presentation,
        Some(ToolPresentation::Plan(_) | ToolPresentation::Todo(_))
    ) {
        return theme::primary_bold();
    }
    let kind = result_kind.unwrap_or_else(|| match tool_name.unwrap_or_default() {
        "Read" => ToolResultKind::FileRead,
        "Glob" | "Grep" => ToolResultKind::Search,
        "Write" => ToolResultKind::FileWrite,
        "Edit" => ToolResultKind::Edit,
        "Bash" | "Python" | "PythonSandbox" | "RunCode" => ToolResultKind::Command,
        "PlanDraft" | "PlanConfirm" | "PlanClear" | "TodoWrite" | "TodoRead" | "TodoAdvance" => {
            ToolResultKind::Control
        }
        "SubAgent" => ToolResultKind::SubAgent,
        _ => ToolResultKind::Text,
    });
    match kind {
        ToolResultKind::FileRead => theme::secondary(),
        ToolResultKind::Search => theme::primary(),
        ToolResultKind::FileWrite | ToolResultKind::Edit => theme::info(),
        ToolResultKind::Command => theme::sub_agent(),
        ToolResultKind::Control => theme::primary_bold(),
        ToolResultKind::SubAgent => theme::sub_agent(),
        ToolResultKind::Text => theme::text(),
    }
}

fn tool_body_text(item: &TranscriptItem) -> String {
    format_tool_body_text(item.presentation.as_ref(), &item.text, &item.artifacts)
}

fn format_tool_body_text(
    presentation: Option<&ToolPresentation>,
    raw_text: &str,
    artifacts: &[ArtifactDisplay],
) -> String {
    let mut out = String::new();
    match presentation {
        Some(ToolPresentation::Plan(plan)) => {
            let label = match plan.transition {
                PlanTransitionDisplay::DraftSaved => "Plan draft saved · awaiting confirmation",
                PlanTransitionDisplay::DraftCancelled => "Plan draft cancelled",
                PlanTransitionDisplay::Confirmed => "Plan confirmed",
                PlanTransitionDisplay::Cleared => "Plan cleared",
            };
            out.push_str(label);
            if let Some(content) = plan.content.as_deref() {
                out.push_str("\n\n");
                out.push_str(content);
            }
        }
        Some(ToolPresentation::Todo(todo)) => {
            out.push_str(&format!(
                "Todos r{} · {} active · {} pending · {} completed",
                todo.revision, todo.counts.in_progress, todo.counts.pending, todo.counts.completed
            ));
            for change in &todo.changes {
                let line = match change {
                    TodoChangeDisplay::Added { item } => {
                        format!("+ added {}: {}", item.id, item.content)
                    }
                    TodoChangeDisplay::Updated { id, content } => {
                        format!("~ updated {id}: {content}")
                    }
                    TodoChangeDisplay::Removed { id } => format!("- removed {id}"),
                    TodoChangeDisplay::Completed { id } => format!("✓ completed {id}"),
                    TodoChangeDisplay::Activated { id } => format!("◉ activated {id}"),
                    TodoChangeDisplay::Paused { id } => format!("○ paused {id}"),
                    TodoChangeDisplay::Reopened { id } => format!("↻ reopened {id}"),
                };
                out.push('\n');
                out.push_str(&line);
            }
            for todo_item in &todo.items {
                let marker = match todo_item.status {
                    TodoStatusDisplay::Pending => "○",
                    TodoStatusDisplay::InProgress => "◉",
                    TodoStatusDisplay::Completed => "✓",
                };
                out.push_str(&format!(
                    "\n{marker} {}  {}",
                    todo_item.id, todo_item.content
                ));
            }
        }
        Some(ToolPresentation::PtcRun(ptc)) => {
            out.push_str(&format!(
                "{} · {} sub-call(s){}",
                ptc.description,
                ptc.sub_calls.len(),
                if ptc.output_truncated {
                    " · output truncated"
                } else {
                    ""
                }
            ));
            for sub in &ptc.sub_calls {
                out.push_str(&format!(
                    "\n  {} ({}) · {:?} · {}ms",
                    sub.tool_name, sub.sub_call_id, sub.status, sub.duration_ms
                ));
            }
            if !raw_text.is_empty() {
                out.push_str("\n\n");
                out.push_str(raw_text);
            }
        }
        None => out.push_str(raw_text),
    }
    for artifact in artifacts {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!(
            "Full output: artifact://{} · {} bytes",
            artifact.id, artifact.bytes
        ));
    }
    out
}

fn click_action_for_message(
    state: &TuiState,
    line_idx: usize,
    item: &TranscriptItem,
) -> Option<ClickAction> {
    match item.presentation.as_ref() {
        Some(ToolPresentation::Plan(_)) => return Some(ClickAction::OpenPlan),
        Some(ToolPresentation::Todo(_)) => return Some(ClickAction::OpenTodos),
        Some(ToolPresentation::PtcRun(_)) | None => {}
    }
    // A goal boundary card opens the read-only goal view, the same one the
    // status-bar marker and `/goals` open.
    if item.kind == TranscriptKind::Goal {
        return Some(ClickAction::OpenGoal);
    }
    if let Some(artifact) = item.artifacts.first() {
        return Some(ClickAction::OpenArtifact {
            id: artifact.id.clone(),
        });
    }
    if item.kind == TranscriptKind::SubAgent {
        return state
            .transcript
            .sub_agents
            .session_for_line(line_idx)
            .map(|session_id| ClickAction::OpenSubAgent {
                session_id: session_id.to_string(),
            });
    }
    item.is_collapsible().then_some(ClickAction::ToggleCollapse)
}

pub(crate) fn build_visible_click_map(
    state: &TuiState,
    start_index: usize,
    scroll: usize,
    viewport: usize,
) -> Vec<ClickTarget> {
    if viewport == 0 {
        return Vec::new();
    }
    let visible_end = scroll.saturating_add(viewport).saturating_sub(1);
    let mut out = Vec::new();
    let mut idx = state.cache.heights.locate(scroll).max(start_index);
    let mut current_row = state.cache.heights.prefix(idx);
    while let Some(item) = state.transcript.lines.get(idx) {
        let len = item.cached_lines.as_ref().map_or(0, Vec::len);
        if current_row > visible_end {
            break;
        }
        let end = current_row + len.saturating_sub(1);
        if len > 0 && end >= scroll {
            if item.cached_row_actions.len() == len
                && item.cached_row_actions.iter().any(Option::is_some)
            {
                let mut local = scroll.saturating_sub(current_row);
                let local_end = end.min(visible_end).saturating_sub(current_row);
                while local <= local_end {
                    let Some(action) = item.cached_row_actions[local].clone() else {
                        local += 1;
                        continue;
                    };
                    let span_start = local;
                    while local < local_end
                        && item.cached_row_actions[local + 1].as_ref() == Some(&action)
                    {
                        local += 1;
                    }
                    out.push(ClickTarget {
                        line_idx: idx,
                        start_row: (current_row + span_start).saturating_sub(scroll),
                        end_row: (current_row + local).saturating_sub(scroll),
                        action,
                    });
                    local += 1;
                }
            } else if let Some(action) = click_action_for_message(state, idx, item) {
                out.push(ClickTarget {
                    line_idx: idx,
                    start_row: current_row.saturating_sub(scroll),
                    end_row: end.min(visible_end).saturating_sub(scroll),
                    action,
                });
            }
        }
        current_row += len;
        idx += 1;
    }
    out
}

pub(crate) fn collapsed_summary(item: &TranscriptItem, max_w: usize) -> String {
    let line_count = item.text.lines().count();
    let first = item
        .text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    let prefix = match item.kind {
        TranscriptKind::Tool => tool_result_summary_prefix(item, line_count),
        TranscriptKind::StreamThinking => "► thinking | ".to_string(),
        TranscriptKind::Goal => "◆ ".to_string(),
        _ => "► ".to_string(),
    };
    let available = max_w.saturating_sub(unicode_width::UnicodeWidthStr::width(prefix.as_str()));
    format!("{prefix}{}", truncate_visual(first, available))
}

fn tool_result_summary_prefix(item: &TranscriptItem, line_count: usize) -> String {
    let tool = item.tool_name.as_deref().unwrap_or("tool");
    let bytes = item.text.len();
    let truncated = if item.text.contains("[... truncated:") {
        ", truncated"
    } else {
        ""
    };
    format!("► {tool}: {line_count} lines, {bytes} bytes{truncated} | ")
}

fn ensure_stream_cache(state: &mut TuiState, inner_w: u16) {
    if !state.stream.streaming || state.stream.stream_line.is_empty() {
        state.invalidate_stream_cache();
        return;
    }
    let cache_valid = state.cache.stream_lines.is_some()
        && state.cache.stream_width == inner_w
        && state.cache.stream_kind == state.stream.stream_kind
        && state.cache.stream_revision == state.stream.stream_revision;
    if cache_valid {
        return;
    }
    if state.stream.stream_kind == TranscriptKind::StreamText
        && let Some(end) = state.stream.stream_line.find('\n')
        && let Some((fence, info)) =
            crate::tui::stream_boundary::Fence::opening(&state.stream.stream_line[..end])
    {
        let key = (fence.marker, fence.len, inner_w);
        if state.cache.stream_code_key != Some(key) {
            state.cache.stream_code_lines.clear();
            state.cache.stream_code_bytes = end + 1;
            state.cache.stream_code_key = Some(key);
            state.cache.stream_code_closed = false;
            if !info.is_empty() {
                state.cache.stream_code_lines.extend(wrap_lines_word(
                    &[Line::from(Span::styled(
                        format!("-- {info} --"),
                        theme::muted(),
                    ))],
                    inner_w,
                ));
            }
        }
        if !state.cache.stream_code_closed {
            let start = state.cache.stream_code_bytes;
            let mut complete = start;
            let mut tail = Vec::new();
            for raw in state.stream.stream_line[start..].split_inclusive('\n') {
                if raw.ends_with('\n') && fence.closes(raw) {
                    state.cache.stream_code_closed = true;
                    break;
                }
                let lines = wrap_lines_word(
                    &[Line::from(Span::styled(
                        raw.trim_end_matches('\n').to_string(),
                        theme::muted(),
                    ))],
                    inner_w,
                );
                state.cache.stream_parses += 1;
                if raw.ends_with('\n') {
                    complete += raw.len();
                    state.cache.stream_code_lines.extend(lines);
                } else {
                    tail = lines;
                }
            }
            state.cache.stream_code_bytes = complete;
            if !state.cache.stream_code_closed {
                state.cache.stream_lines = Some(tail);
                state.cache.stream_width = inner_w;
                state.cache.stream_kind = state.stream.stream_kind;
                state.cache.stream_revision = state.stream.stream_revision;
                return;
            }
        }
        state.cache.stream_code_lines.clear();
    } else {
        state.cache.stream_code_key = None;
        state.cache.stream_code_lines.clear();
    }
    state.cache.stream_parses += 1;
    let mut seg = Vec::new();
    push_msg_with_width(
        &mut seg,
        &state.stream.stream_line,
        state.stream.stream_kind,
        inner_w,
        None,
    );
    state.cache.stream_lines = Some(wrap_lines_word(&seg, inner_w));
    state.cache.stream_width = inner_w;
    state.cache.stream_kind = state.stream.stream_kind;
    state.cache.stream_revision = state.stream.stream_revision;
}

#[cfg(test)]
pub(crate) fn visible_lines(
    history: &[Line<'static>],
    stream: &[Line<'static>],
    scroll: usize,
    viewport: usize,
) -> Vec<Line<'static>> {
    let mut visible = Vec::with_capacity(viewport.min(history.len() + stream.len()));
    if viewport == 0 {
        return visible;
    }
    if scroll < history.len() {
        let take = viewport.min(history.len() - scroll);
        visible.extend(history.iter().skip(scroll).take(take).cloned());
    }
    if visible.len() < viewport {
        let stream_skip = scroll.saturating_sub(history.len());
        let remaining = viewport - visible.len();
        visible.extend(stream.iter().skip(stream_skip).take(remaining).cloned());
    }
    visible
}

#[cfg(test)]
pub(crate) fn content_viewport_height(area_height: u16) -> usize {
    padded_content_area(Rect {
        x: 0,
        y: 0,
        width: 1,
        height: area_height,
    })
    .height as usize
}
