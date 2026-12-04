use crate::tui::markdown::truncate_visual;
use crate::tui::sanitize::sanitize_tui_text;
use crate::tui::state::TuiState;
use crate::tui::theme;
use crate::ui::PlanTransitionDisplay;
use crate::ui::StatsSnapshot;
use crate::util::fmt_k;
use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
};

pub(super) fn render_status(f: &mut Frame, area: Rect, state: &TuiState) {
    let line = build_status_spans(state, area.width);
    f.render_widget(Paragraph::new(line), area);
}

pub(super) fn render_top_header(f: &mut Frame, area: Rect, state: &TuiState) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let line = build_top_header_line(state, area.width);
    f.render_widget(Paragraph::new(line).style(theme::header_bar()), area);
}

pub(crate) fn build_top_header_line(state: &TuiState, width: u16) -> Line<'static> {
    let bar_style = theme::header_bar();
    let merge_bg = |s: Style| match bar_style.bg {
        Some(bg) => s.bg(bg),
        None => s,
    };
    let w = width as usize;
    let is_curator = state.mirrors.context_strategy == "fork_curator";
    let mut right_spans: Vec<Span<'static>> = Vec::new();
    if w >= 80 && !state.mirrors.cwd_label.is_empty() {
        right_spans.push(Span::styled(
            format!("@{}  ", sanitize_tui_text(&state.mirrors.cwd_label)),
            merge_bg(theme::muted()),
        ));
    }
    if is_curator {
        let badge = if w < 80 {
            "✂ curator"
        } else {
            "✂ fork_curator"
        };
        right_spans.push(Span::styled(badge, merge_bg(theme::accent_bold())));
    } else {
        right_spans.push(Span::styled(
            sanitize_tui_text(&state.mirrors.context_strategy),
            merge_bg(theme::muted()),
        ));
    }
    if state.mirrors.view_generation > 0 {
        let gen_text = if w >= 120 && state.mirrors.omitted_spans > 0 {
            format!(
                "  gen={} (-{} spans)",
                state.mirrors.view_generation, state.mirrors.omitted_spans
            )
        } else {
            format!("  gen={}", state.mirrors.view_generation)
        };
        right_spans.push(Span::styled(
            gen_text,
            merge_bg(if is_curator {
                theme::accent()
            } else {
                theme::muted()
            }),
        ));
    }
    right_spans.push(Span::styled(" ", bar_style));

    let right_width: usize = right_spans
        .iter()
        .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
        .sum();

    let mut left_spans = vec![Span::styled(" ◆ mink", merge_bg(theme::primary_bold()))];
    let mut left_width = unicode_width::UnicodeWidthStr::width(" ◆ mink");

    if w >= 80
        && let Some(title) = state
            .mirrors
            .session_title
            .as_deref()
            .filter(|t| !t.trim().is_empty())
    {
        let clean = sanitize_tui_text(title);
        let budget = w.saturating_sub(left_width + right_width + 4);
        if budget >= 6 {
            let truncated = truncate_visual(&clean, budget);
            let seg = format!(" · {truncated}");
            left_width += unicode_width::UnicodeWidthStr::width(seg.as_str());
            left_spans.push(Span::styled(seg, merge_bg(theme::text())));
        }
    }

    let gap = w.saturating_sub(left_width + right_width).max(1);
    left_spans.push(Span::styled(" ".repeat(gap), bar_style));
    left_spans.extend(right_spans);
    Line::from(left_spans)
}

pub(super) fn render_full_footer(f: &mut Frame, area: Rect, state: &TuiState) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let bar_style = theme::footer_bar();
    let row0 = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 1,
    };
    let status_line = build_full_status_spans(state, area.width);
    f.render_widget(Paragraph::new(status_line).style(bar_style), row0);

    if area.height >= 2 {
        let row1 = Rect {
            x: area.x,
            y: area.y + 1,
            width: area.width,
            height: 1,
        };
        let hint = " @ files  / cmds  Ctrl+O tools  Ctrl+T think  Ctrl+P turns  Ctrl+B sidebar";
        let truncated = truncate_visual(hint, area.width as usize);
        let used = unicode_width::UnicodeWidthStr::width(truncated.as_str());
        let pad = (area.width as usize).saturating_sub(used);
        let hint_line = Line::from(vec![
            Span::styled(truncated, theme::footer_hint()),
            Span::styled(" ".repeat(pad), bar_style),
        ]);
        f.render_widget(Paragraph::new(hint_line).style(bar_style), row1);
    }
}

pub(crate) fn build_full_status_spans(state: &TuiState, width: u16) -> Line<'static> {
    let bar_style = theme::footer_bar();
    let merge_bg = |s: Style| match bar_style.bg {
        Some(bg) => s.bg(bg),
        None => s,
    };
    let items = visible_full_status_items(state, width);
    let mut spans = Vec::new();
    let mut used = 0usize;
    for item in items {
        spans.push(Span::styled(" ", bar_style));
        used += 1;
        used += status_text_width(&item.text) as usize;
        spans.push(Span::styled(item.text, merge_bg(item.style)));
    }
    let pad = (width as usize).saturating_sub(used);
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), bar_style));
    }
    Line::from(spans)
}

pub(crate) fn full_status_goal_span(state: &TuiState, width: u16) -> Option<(u16, u16)> {
    let mut column = 1u16;
    for item in visible_full_status_items(state, width) {
        let len = status_text_width(&item.text);
        if item.click == Some(StatusClick::Goal) {
            return Some((column, column.saturating_add(len)));
        }
        column = column.saturating_add(1 + len);
    }
    None
}

fn visible_full_status_items(state: &TuiState, width: u16) -> Vec<StatusItem> {
    let mut items = build_full_status_items(state);
    prune_status_items(&mut items, state, width);
    items
}

fn build_full_status_items(state: &TuiState) -> Vec<StatusItem> {
    let s = &state.mirrors.stats;
    let ti = s
        .total_input_tokens
        .saturating_add(s.total_cache_read_tokens)
        .saturating_add(s.total_cache_creation_tokens);
    let ctx_pct_num = if s.max_context_tokens > 0 {
        (s.current_context_tokens as f64 * 100.0) / s.max_context_tokens as f64
    } else {
        0.0
    };
    let bar = if s.max_context_tokens > 0 {
        let filled = ((ctx_pct_num / 100.0) * 7.0).round().clamp(0.0, 7.0) as usize;
        format!(
            "[{}{}] {}/{} ({})",
            "█".repeat(filled),
            "░".repeat(7 - filled),
            fmt_k(s.current_context_tokens),
            fmt_k(s.max_context_tokens),
            s.ctx_pct()
        )
    } else {
        format!("ctx:{}", fmt_k(s.current_context_tokens))
    };

    let mut items = vec![StatusItem {
        text: bar,
        style: theme::context_bar_style(ctx_pct_num),
        priority: 2,
        click: None,
    }];

    if ti > 0 {
        let cache_pct_num = (s.total_cache_read_tokens as f64 * 100.0) / ti as f64;
        items.push(StatusItem {
            text: format!("Cache {}", s.cache_pct()),
            style: theme::cache_hit_style(cache_pct_num),
            priority: 4,
            click: None,
        });
    }

    items.push(StatusItem {
        text: sanitize_tui_text(&state.mirrors.model),
        style: theme::primary_bold(),
        priority: 1,
        click: None,
    });

    if let Some(label) = goal_status_label(state.mirrors.goal.as_ref()) {
        items.push(StatusItem {
            text: sanitize_tui_text(&label),
            style: if state
                .mirrors
                .goal
                .as_ref()
                .is_some_and(|goal| goal.status == "active")
            {
                theme::info()
            } else {
                theme::muted()
            },
            priority: 5,
            click: Some(StatusClick::Goal),
        });
    }
    if let Some(plan) = state.mirrors.plan.as_ref() {
        let label = match plan.transition {
            PlanTransitionDisplay::DraftSaved => "plan:draft",
            PlanTransitionDisplay::Confirmed => "plan:ok",
            PlanTransitionDisplay::DraftCancelled | PlanTransitionDisplay::Cleared => "plan:none",
        };
        items.push(StatusItem {
            text: label.to_string(),
            style: theme::info(),
            priority: 6,
            click: None,
        });
    }
    if let Some(todos) = state.mirrors.todos.as_ref()
        && todos.counts.in_progress + todos.counts.pending > 0
    {
        items.push(StatusItem {
            text: format!(
                "todo:{}/{}",
                todos.counts.completed,
                todos.counts.in_progress + todos.counts.pending + todos.counts.completed
            ),
            style: theme::info(),
            priority: 6,
            click: None,
        });
    }
    if let Some(status) = state.stream.stream_status.as_deref() {
        items.push(StatusItem {
            text: status.to_string(),
            style: theme::info(),
            priority: 7,
            click: None,
        });
    }
    items.push(StatusItem {
        text: format!("[{}]", state.stream.work_state.label()),
        style: theme::work_state(state.stream.work_state),
        priority: 0,
        click: None,
    });
    items
}

pub(crate) fn build_status_spans(state: &TuiState, width: u16) -> Line<'static> {
    let items = visible_status_items(state, width);
    let mut spans = Vec::new();
    for item in items {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(item.text, item.style));
    }
    Line::from(spans)
}

#[cfg(test)]
pub(crate) fn build_status_line(state: &TuiState, width: u16) -> String {
    let mut out = String::new();
    for item in visible_status_items(state, width) {
        out.push(' ');
        out.push_str(&item.text);
    }
    truncate_visual(&out, width as usize)
}

#[derive(Clone)]
struct StatusItem {
    text: String,
    style: Style,
    priority: u8,
    /// Marker that opens a detail view when clicked. Only one is clickable in
    /// the status bar today; the rest of the line stays inert.
    click: Option<StatusClick>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusClick {
    Goal,
}

/// Column range `(start, end)` the goal marker occupies for `width`.
///
/// Returns `None` when the session has no goal, when the goal was cleared by
/// the user, or when the marker was dropped to fit a narrow terminal — in that
/// last case nothing is clickable, because nothing is drawn.
pub(crate) fn status_goal_span(state: &TuiState, width: u16) -> Option<(u16, u16)> {
    // `build_status_line` emits one leading space before every item, so the
    // first item's text starts at column 1, not 0.
    let mut column = 1u16;
    for item in visible_status_items(state, width) {
        let len = status_text_width(&item.text);
        if item.click == Some(StatusClick::Goal) {
            return Some((column, column.saturating_add(len)));
        }
        column = column.saturating_add(1 + len);
    }
    None
}

fn visible_status_items(state: &TuiState, width: u16) -> Vec<StatusItem> {
    let mut items = build_status_items(state);
    prune_status_items(&mut items, state, width);
    items
}

fn prune_status_items(items: &mut Vec<StatusItem>, state: &TuiState, width: u16) {
    while status_width(items) > width as usize {
        let Some((idx, _)) = items
            .iter()
            .enumerate()
            .max_by_key(|(_, item)| item.priority)
        else {
            break;
        };
        if items[idx].priority <= 1 {
            break;
        }
        items.remove(idx);
    }
    if status_width(items) > width as usize
        && let Some(item) = items.iter_mut().find(|item| item.priority == 1)
    {
        let work_width = state.stream.work_state.label().len() + 3;
        item.text = truncate_visual(&item.text, (width as usize).saturating_sub(work_width + 1));
    }
    items.retain(|item| !item.text.is_empty());
}

fn build_status_items(state: &TuiState) -> Vec<StatusItem> {
    let s = &state.mirrors.stats;
    let ti = s
        .total_input_tokens
        .saturating_add(s.total_cache_read_tokens)
        .saturating_add(s.total_cache_creation_tokens);
    let mut items = vec![StatusItem {
        text: super::super::sanitize::sanitize_tui_text(&state.mirrors.model),
        style: theme::primary_bold(),
        priority: 1,
        click: None,
    }];
    if !state.mirrors.cwd_label.is_empty() {
        items.push(StatusItem {
            text: format!("@{}", state.mirrors.cwd_label),
            style: theme::muted(),
            priority: 4,
            click: None,
        });
    }
    if let Some(label) = goal_status_label(state.mirrors.goal.as_ref()) {
        items.push(StatusItem {
            text: super::super::sanitize::sanitize_tui_text(&label),
            style: if state
                .mirrors
                .goal
                .as_ref()
                .is_some_and(|goal| goal.status == "active")
            {
                theme::info()
            } else {
                theme::muted()
            },
            priority: 6,
            click: Some(StatusClick::Goal),
        });
    }
    if s.belief > 0.0 {
        items.push(StatusItem {
            text: format!("B:{:.2}", s.belief),
            style: theme::muted(),
            priority: 7,
            click: None,
        });
    }
    if let Some(plan) = state.mirrors.plan.as_ref() {
        let label = match plan.transition {
            PlanTransitionDisplay::DraftSaved => "plan:draft",
            PlanTransitionDisplay::Confirmed => "plan:confirmed",
            PlanTransitionDisplay::DraftCancelled | PlanTransitionDisplay::Cleared => "plan:none",
        };
        items.push(StatusItem {
            text: label.to_string(),
            style: theme::info(),
            priority: 6,
            click: None,
        });
    }
    if let Some(todos) = state.mirrors.todos.as_ref()
        && todos.counts.in_progress + todos.counts.pending > 0
    {
        items.push(StatusItem {
            text: format!("todo:{}/{}", todos.counts.in_progress, todos.counts.pending),
            style: theme::info(),
            priority: 6,
            click: None,
        });
    }
    items.push(StatusItem {
        text: format!("T:{}", StatsSnapshot::fmt_num(s.current_turn_count)),
        style: theme::muted(),
        priority: 8,
        click: None,
    });
    items.push(StatusItem {
        text: format!("R:{}", StatsSnapshot::fmt_num(s.agent_request_count)),
        style: theme::muted(),
        priority: 8,
        click: None,
    });
    items.push(StatusItem {
        text: format!("I:{}({})", fmt_k(ti), s.cache_pct()),
        style: theme::muted(),
        priority: 5,
        click: None,
    });
    items.push(StatusItem {
        text: format!("O:{}", fmt_k(s.total_output_tokens)),
        style: theme::muted(),
        priority: 5,
        click: None,
    });
    items.push(StatusItem {
        text: format!("C:{}({})", fmt_k(s.current_context_tokens), s.ctx_pct()),
        style: theme::muted(),
        priority: 2,
        click: None,
    });
    // 流式等待心跳的精简状态标签（如 `·30s`），渲染宽度不足时优先被裁剪。
    if let Some(status) = state.stream.stream_status.as_deref() {
        items.push(StatusItem {
            text: status.to_string(),
            style: theme::info(),
            priority: 9,
            click: None,
        });
    }
    items.push(StatusItem {
        text: format!("[{}]", state.stream.work_state.label()),
        style: theme::work_state(state.stream.work_state),
        priority: 0,
        click: None,
    });
    items
}

/// Status-bar marker for the active goal, or `None` when nothing should be
/// shown. Cleared goals never appear: the user asked to stop seeing them.
fn goal_status_label(goal: Option<&crate::ui::GoalDisplay>) -> Option<String> {
    let goal = goal.filter(|goal| !goal.hidden)?;
    // Non-terminal goals show their remaining turn budget; terminal goals
    // (completed/cancelled/failed) show status plus any completion basis,
    // even when they finished with turns remaining.
    if matches!(
        goal.status.as_str(),
        "active" | "draft" | "paused" | "blocked"
    ) {
        return Some(format!(
            "goal:{} {}/{}",
            goal.status, goal.remaining_turns, goal.max_turns
        ));
    }
    let mut label = format!("goal:{}", goal.status);
    if let Some(basis) = goal.completion_basis.as_deref().filter(|b| !b.is_empty()) {
        label.push(' ');
        label.push_str(basis);
    }
    Some(label)
}

fn status_width(items: &[StatusItem]) -> usize {
    items
        .iter()
        .map(|item| 1 + status_text_width(&item.text) as usize)
        .sum()
}

/// Display columns of one status item. The click span and the painted line must
/// agree; `chars().count()` under-counts CJK/emoji and shifts the goal marker.
pub(crate) fn status_text_width(text: &str) -> u16 {
    unicode_width::UnicodeWidthStr::width(text).min(u16::MAX as usize) as u16
}
