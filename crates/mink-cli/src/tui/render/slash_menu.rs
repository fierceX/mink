use crate::tui::state::{ActiveOverlay, TuiState};
use crate::tui::theme;
use ratatui::{
    Frame,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(crate) const MAX_SLASH_MENU_ROWS: usize = 8;

fn truncate_to_width(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if text.width() <= max_width {
        return text.to_string();
    }
    let ellipsis = '…';
    let ellipsis_w = ellipsis.width().unwrap_or(1);
    let budget = if max_width > ellipsis_w {
        max_width - ellipsis_w
    } else {
        return String::new();
    };
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let cw = ch.width().unwrap_or(0);
        if used + cw > budget {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push(ellipsis);
    out
}

pub(super) fn render_slash_menu(f: &mut Frame, input_area: Rect, state: &mut TuiState) {
    let Some(ActiveOverlay::SlashMenu(menu)) = state.overlay.as_mut() else {
        return;
    };
    if input_area.width < 12 || input_area.y < 3 {
        return;
    }

    let desired_rows = menu.items.len().clamp(1, MAX_SLASH_MENU_ROWS);
    let height = (desired_rows as u16 + 2).min(input_area.y);
    if height < 3 {
        return;
    }
    let visible_rows = height.saturating_sub(2) as usize;
    menu.clamp_scroll(visible_rows);
    let area = Rect::new(
        input_area.x.saturating_add(1),
        input_area.y.saturating_sub(height),
        input_area.width.saturating_sub(2),
        height,
    );
    f.render_widget(Clear, area);

    let inner_width = area.width.saturating_sub(2) as usize;
    let title = truncate_to_width(
        &format!(" Commands ({}) · Tab/Enter ", menu.items.len()),
        inner_width,
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(theme::border())
        .style(theme::surface());

    let lines = if menu.items.is_empty() {
        vec![Line::from(Span::styled(
            truncate_to_width("No matching command", inner_width),
            theme::muted(),
        ))]
    } else {
        let scroll = menu.scroll;
        let col_target: usize = if inner_width >= 34 { 24 } else { 14 };
        menu.items
            .iter()
            .enumerate()
            .skip(scroll)
            .take(visible_rows)
            .map(|(idx, spec)| {
                let selected = idx == menu.selected;
                let cmd_raw = if let Some(provider) = menu.provider_commands.get(idx) {
                    provider.clone()
                } else if spec.args_hint.is_empty() {
                    spec.name.to_string()
                } else {
                    format!("{} {}", spec.name, spec.args_hint)
                };
                let prefix = if selected { "› " } else { "  " };
                let cmd_text = truncate_to_width(
                    &cmd_raw,
                    col_target
                        .saturating_sub(2)
                        .min(inner_width.saturating_sub(2)),
                );
                let used = 2 + cmd_text.width();
                let pad_len = if used < col_target {
                    col_target - used
                } else {
                    2
                };
                let desc_budget = inner_width.saturating_sub(used + pad_len);
                let cmd_style = if selected {
                    theme::primary_bold().add_modifier(Modifier::REVERSED)
                } else {
                    theme::primary_bold()
                };
                let desc_style = if selected {
                    theme::text().add_modifier(Modifier::REVERSED)
                } else {
                    theme::muted()
                };

                let mut spans = vec![
                    Span::styled(prefix, cmd_style),
                    Span::styled(cmd_text, cmd_style),
                ];
                if desc_budget >= 4 {
                    spans.push(Span::styled(" ".repeat(pad_len), desc_style));
                    spans.push(Span::styled(
                        truncate_to_width(spec.description, desc_budget),
                        desc_style,
                    ));
                }
                Line::from(spans)
            })
            .collect()
    };

    f.render_widget(Paragraph::new(lines).block(block), area);
}
