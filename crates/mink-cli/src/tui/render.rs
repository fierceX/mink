use crate::config::TuiMode;
use crate::tui::render::content::{ContentMode, render_content};
use crate::tui::render::detail::{
    render_artifact_content, render_cached_detail, render_detail_bar, render_detail_content,
    render_panel_content, render_plan_content, render_todos_content,
};
use crate::tui::render::file_picker::render_file_picker;
use crate::tui::render::input::{render_chips, render_input};
pub(crate) mod status;
pub(crate) use crate::tui::render::status::status_goal_span;
use crate::tui::render::status::{
    full_status_goal_span, render_full_footer, render_status, render_top_header,
};
use crate::tui::state::{TuiState, View};
use crate::tui::theme;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    text::{Line, Span},
};

pub(super) mod content;
pub(crate) mod detail;

/// Detail body for the goal view. Read-only: the runtime owns the contract,
/// budget and lifecycle, so this view never proposes a change to them.
pub(crate) fn goal_detail_lines(state: &TuiState) -> Vec<Line<'static>> {
    let Some(goal) = state.mirrors.goal.as_ref().filter(|goal| !goal.hidden) else {
        return vec![Line::from(Span::styled(
            "No goal state is available in this session.",
            theme::muted(),
        ))];
    };
    let mut lines = vec![Line::from(Span::styled(
        format!("Goal {} · {} ({})", goal.id, goal.status, goal.phase),
        theme::primary_bold(),
    ))];
    // The objective, criteria, constraints and reason are host- or user-supplied
    // text persisted to disk and re-rendered on resume, so they pass the same
    // control-sequence sanitisation as model output.
    let field = |label: &str, value: &str| {
        Line::from(vec![
            Span::styled(
                format!("{}: ", crate::tui::sanitize::sanitize_tui_text(label)),
                theme::muted(),
            ),
            Span::raw(crate::tui::sanitize::sanitize_tui_text(value)),
        ])
    };
    if let Some(stage) = goal.review_stage {
        let label = match stage {
            mink_goal::GoalReviewStage::Screening => "判断是否需要验收",
            mink_goal::GoalReviewStage::Inspecting => "检查完成证据",
            mink_goal::GoalReviewStage::Adjudicating => "宿主提交结论",
        };
        lines.push(field("Review stage", label));
    }
    if let Some(record) = goal.continuations.last().filter(|r| {
        r.proposal.candidate.contract_revision == goal.contract_revision
            && goal
                .reviews
                .last()
                .is_none_or(|f| f.candidate.iteration < r.proposal.candidate.iteration)
    }) {
        lines.push(field(
            "Partial completion",
            &format!(
                "round {}: {}",
                record.proposal.candidate.iteration, record.proposal.summary
            ),
        ));
        lines.push(field(
            "Remaining requirements",
            &record.proposal.remaining_requirements.join(", "),
        ));
        lines.push(field("Next step", &record.proposal.next_step));
        lines.push(field("Screening report", &record.report));
        lines.push(field("Verification", "本轮未进行完整证据验收"));
    }
    lines.push(field("Objective", &goal.objective));
    lines.push(field(
        "Acceptance",
        &match goal.completion_basis.as_deref() {
            Some(basis) if !basis.is_empty() => {
                format!("{} (basis: {basis})", goal.acceptance)
            }
            _ => goal.acceptance.clone(),
        },
    ));
    lines.push(field(
        "Turns",
        &format!(
            "{}/{} used · {}/{} remaining",
            goal.iterations, goal.max_turns, goal.remaining_turns, goal.max_turns
        ),
    ));
    lines.push(field(
        "Deadline",
        &goal
            .draft_duration_secs
            .filter(|_| goal.status == "draft")
            .map(|secs| format!("starts after confirmation: {secs} seconds"))
            .unwrap_or_else(|| format!("unix {}", goal.deadline_unix_secs)),
    ));
    lines.push(field(
        "Token soft limit",
        &goal
            .soft_token_limit
            .map(|limit| limit.to_string())
            .unwrap_or_else(|| "none".into()),
    ));
    if goal.status == "draft" {
        lines.push(field(
            "Confirm exact contract",
            &format!("/goal confirm {} {}", goal.id, goal.revision),
        ));
    }
    if !goal.original_request.is_empty() {
        lines.push(field("Original request", &goal.original_request));
    }
    let historical_review = goal.reviews.last().filter(|r| {
        r.candidate.goal_id == goal.id
            && r.candidate.contract_revision == goal.contract_revision
            && goal.status != "draft"
    });
    let latest_review = historical_review.filter(|r| {
        goal.review_candidate
            .as_ref()
            .is_none_or(|c| c == &r.candidate)
    });
    for subgoal in &goal.subgoals {
        let criteria: Vec<_> = goal
            .criteria
            .iter()
            .filter(|c| c.subgoal_id == subgoal.id)
            .collect();
        if latest_review.is_some_and(|review| review.report.is_some()) {
            lines.push(field(
                &subgoal.id,
                &format!("{} (see independent review report)", subgoal.objective),
            ));
            continue;
        }
        let passed = latest_review.map_or(0, |review| {
            criteria
                .iter()
                .filter(|c| {
                    review.criteria.iter().any(|check| {
                        check.criterion_id == c.id
                            && check.status == mink_goal::GoalCriterionStatus::Pass
                    })
                })
                .count()
        });
        lines.push(field(
            &subgoal.id,
            &format!(
                "{} ({passed}/{} criteria reviewed as pass)",
                subgoal.objective,
                criteria.len()
            ),
        ));
    }
    for criterion in &goal.criteria {
        lines.push(field(
            &criterion.id,
            &format!(
                "{} · evidence: {}",
                criterion.outcome, criterion.required_evidence
            ),
        ));
    }
    if let Some(review) = historical_review {
        lines.push(field(
            "Independent review",
            &format!("round {}: {}", review.candidate.iteration, review.summary),
        ));
        if let Some(original) = &review.original_request {
            lines.push(field(
                "Original request review",
                &format!("{:?}: {}", original.status, original.reason),
            ));
        }
        if let Some(report) = &review.report {
            lines.push(field("Review report", &report.artifact));
        }
        for criterion in &review.criteria {
            lines.push(field(
                &criterion.criterion_id,
                &format!(
                    "{:?}: {} [{}]",
                    criterion.status,
                    criterion.reason,
                    criterion.evidence.join(", ")
                ),
            ));
        }
        for constraint in &review.constraints {
            lines.push(field(
                &constraint.constraint,
                &format!("{:?}: {}", constraint.status, constraint.reason),
            ));
        }
        lines.push(field("Next step", &review.next_step));
    }
    if !goal.acceptance_criteria.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "Acceptance criteria",
            theme::primary_bold(),
        )));
        for criterion in &goal.acceptance_criteria {
            lines.push(Line::from(crate::tui::sanitize::sanitize_tui_text(
                &format!("  · {criterion}"),
            )));
        }
    }
    if !goal.scope.trim().is_empty() {
        lines.push(field("Scope", &goal.scope));
    }
    if !goal.constraints.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "Constraints",
            theme::primary_bold(),
        )));
        for constraint in &goal.constraints {
            lines.push(Line::from(crate::tui::sanitize::sanitize_tui_text(
                &format!("  · {constraint}"),
            )));
        }
    }
    if let Some(reason) = goal.reason.as_deref().filter(|r| !r.trim().is_empty()) {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled("Decision", theme::primary_bold())));
        lines.push(Line::from(Span::styled(
            crate::tui::sanitize::sanitize_tui_text(reason),
            theme::muted(),
        )));
    }
    lines
}

pub(super) fn render_goal_content(f: &mut Frame, area: Rect, scroll: usize, state: &mut TuiState) {
    render_cached_detail(f, area, scroll, state, "goal".into(), |state, _w| {
        goal_detail_lines(state)
    });
}
mod file_picker;
mod input;
mod sidebar;
mod slash_menu;

#[cfg(test)]
pub(crate) use content::transcript_item_lines;
#[cfg(test)]
pub(crate) use content::{collapsed_summary, content_viewport_height, visible_lines};
#[cfg(test)]
pub(crate) use detail::{detail_lines_for_session, detail_viewport_height};
pub(crate) use input::{chip_lines, clamp_input_scroll, split_at_visual_width};
pub(crate) use sidebar::SIDEBAR_MIN_WIDTH;
pub(crate) use slash_menu::MAX_SLASH_MENU_ROWS;
#[cfg(test)]
pub(crate) use status::{
    build_full_status_spans, build_status_line, build_status_spans, build_top_header_line,
};

pub(crate) fn render(f: &mut Frame, state: &mut TuiState, mode: TuiMode) {
    let area = f.area();
    if area.height < 5 || area.width < 20 {
        return;
    }
    if theme::palette().canvas_bg != ratatui::style::Color::Reset {
        f.buffer_mut().set_style(area, theme::canvas());
    }
    state.viewport.terminal_width = area.width;
    state.sidebar.area = None;
    state.sidebar.tab_spans.clear();
    state.sidebar.turn_rows.clear();
    state.mirrors.status_goal_span = None;

    let view = state.view.clone();
    match &view {
        View::Main => {
            state.input.clamp_cursor();
            let is_full = mode == TuiMode::Full;
            let header_height: u16 = if is_full && area.height >= 10 { 1 } else { 0 };
            let footer_height: u16 = if is_full && area.height >= 12 { 2 } else { 1 };
            let sidebar_w: u16 =
                if is_full && state.sidebar.open && area.width >= sidebar::SIDEBAR_MIN_WIDTH {
                    sidebar::sidebar_width(area.width)
                } else {
                    0
                };
            let main_width = area.width.saturating_sub(sidebar_w);
            let inner_w = main_width.saturating_sub(2).max(1) as usize;
            let input_layout = state.input.layout(inner_w);
            let vis_lines = &input_layout.lines;
            let cursor = input_layout.cursor(state.input.clamped_cursor());
            let cursor_row = cursor.row;
            let reserved_rows = header_height + footer_height + 2;
            // 待发送的剪贴板图片占输入框上方一行 chip（最多 2 行）；空间不足时
            // 直接不显示。文件选择器浮层紧贴输入框上沿绘制，重叠时会花屏，
            // 因此浮层打开期间隐藏 chip（关闭后恢复显示）。
            let chip_rows = if state.overlay.is_some() {
                0
            } else {
                usize::from(area.height.saturating_sub(reserved_rows + 2)).min(2)
            };
            let mut chips = Vec::new();
            if let Some(notice) = &state.admission.input_notice {
                chips.push(crate::util::truncate_visual(
                    &super::sanitize::sanitize_tui_text(notice),
                    inner_w,
                ));
            }
            if let Some(input) = state.admission.inputs.first() {
                let label = format!(
                    "Inputs {} · {} (/inputs)",
                    state.admission.inputs.len(),
                    super::inbox::input_status(input.status)
                );
                chips.extend(split_at_visual_width(&label, inner_w));
            }
            chips.extend(chip_lines(&state.input.pending_images, inner_w, chip_rows));
            chips.truncate(chip_rows);
            let chips_height = chips.len();
            // 输入框正文最大行数受视口高度约束：正文行 + 2 行边框之外，
            // 布局还需要至少 1 行内容区、header/chip/footer 行。
            let max_content_lines = usize::from(area.height)
                .saturating_sub(usize::from(reserved_rows) + 1 + chips_height)
                .clamp(1, 5);
            let content_lines = vis_lines.len().clamp(1, max_content_lines);
            state.input.scroll_row = clamp_input_scroll(
                vis_lines.len(),
                cursor_row,
                content_lines,
                state.input.scroll_row,
            );
            let visible_input_lines: Vec<String> = vis_lines
                .iter()
                .skip(state.input.scroll_row)
                .take(content_lines)
                .cloned()
                .collect();
            let input_height = content_lines + 2;

            let mut outer_constraints = Vec::new();
            if header_height > 0 {
                outer_constraints.push(Constraint::Length(header_height));
            }
            outer_constraints.push(Constraint::Min(1));
            outer_constraints.push(Constraint::Length(footer_height));
            let outer_chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints(outer_constraints)
                .split(area);
            let mut outer_idx = 0usize;
            if header_height > 0 {
                render_top_header(f, outer_chunks[outer_idx], state);
                outer_idx += 1;
            }
            let middle_area = outer_chunks[outer_idx];
            let status_area = outer_chunks[outer_idx + 1];

            let (main_area, sidebar_area) = if sidebar_w > 0 {
                let cols = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Min(80), Constraint::Length(sidebar_w)])
                    .split(middle_area);
                (cols[0], Some(cols[1]))
            } else {
                (middle_area, None)
            };

            let mut main_constraints = vec![Constraint::Min(1)];
            if chips_height > 0 {
                main_constraints.push(Constraint::Length(chips_height as u16));
            }
            main_constraints.push(Constraint::Length(input_height as u16));
            let main_chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints(main_constraints)
                .split(main_area);
            let content_chunk = main_chunks[0];
            let chips_chunk = if chips_height > 0 {
                Some(main_chunks[1])
            } else {
                None
            };
            let input_area = main_chunks[if chips_height > 0 { 2 } else { 1 }];

            render_content(
                f,
                content_chunk,
                state,
                if is_full {
                    ContentMode::Full
                } else {
                    ContentMode::Inline
                },
            );
            if let Some(chips_area) = chips_chunk {
                render_chips(f, chips_area, &chips);
            }
            let label = if state.admission.admission_pending {
                "Accepting input · draft editable"
            } else if state.admission.edit_input.is_some() {
                "Enter: save input edit"
            } else if state.stream.stopping {
                "Stopping · draft kept"
            } else if state.stream.active_turn_id.is_some() {
                "Enter: submit guidance"
            } else {
                "Enter: send task"
            };
            render_input(f, input_area, &visible_input_lines, label);
            render_file_picker(f, input_area, state);
            slash_menu::render_slash_menu(f, input_area, state);

            let row = cursor_row.saturating_sub(state.input.scroll_row);
            let col = cursor.col;
            let cursor_x =
                (input_area.x + 1 + col as u16).min(input_area.right().saturating_sub(2));
            let cursor_y =
                (input_area.y + 1 + row as u16).min(input_area.bottom().saturating_sub(2));
            f.set_cursor_position((cursor_x, cursor_y));

            if let Some(sidebar_rect) = sidebar_area {
                sidebar::render_sidebar(f, sidebar_rect, state);
            }

            if is_full {
                render_full_footer(f, status_area, state);
                state.mirrors.status_row = status_area.y;
                state.mirrors.status_goal_span = full_status_goal_span(state, status_area.width);
            } else {
                render_status(f, status_area, state);
                state.mirrors.status_row = status_area.y;
                state.mirrors.status_goal_span = status_goal_span(state, status_area.width);
            }
        }
        View::Panel {
            panel,
            scroll,
            selected,
        } => {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(1), Constraint::Length(1)])
                .split(area);
            render_panel_content(f, chunks[0], state, *panel, *scroll, *selected);
            render_detail_bar(f, chunks[1]);
        }
        View::SubAgentDetail { session_id, scroll } => {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(1), Constraint::Length(1)])
                .split(area);
            render_detail_content(f, chunks[0], session_id, *scroll, state);
            render_detail_bar(f, chunks[1]);
        }
        View::Plan { scroll } => {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(1), Constraint::Length(1)])
                .split(area);
            render_plan_content(f, chunks[0], *scroll, state);
            render_detail_bar(f, chunks[1]);
        }
        View::Goal { scroll } => {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(1), Constraint::Length(1)])
                .split(area);
            render_goal_content(f, chunks[0], *scroll, state);
            render_detail_bar(f, chunks[1]);
        }
        View::Todos { scroll } => {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(1), Constraint::Length(1)])
                .split(area);
            render_todos_content(f, chunks[0], *scroll, state);
            render_detail_bar(f, chunks[1]);
        }
        View::Artifact { scroll } => {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(1), Constraint::Length(1)])
                .split(area);
            render_artifact_content(f, chunks[0], *scroll, state);
            render_detail_bar(f, chunks[1]);
        }
    }
}

pub(super) fn padded_content_area(area: Rect) -> Rect {
    let horizontal = if area.width > 2 { 1 } else { 0 };
    let bottom = if area.height > 1 { 1 } else { 0 };
    Rect {
        x: area.x.saturating_add(horizontal),
        y: area.y,
        width: area.width.saturating_sub(horizontal * 2),
        height: area.height.saturating_sub(bottom),
    }
}
