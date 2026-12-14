use crate::config::TuiThemeMode;
use crate::tui::state::WorkState;
use ratatui::style::{Color, Modifier, Style};
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ThemePalette {
    pub primary: Color,
    pub accent: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,
    pub cyan: Color,
    pub text: Color,
    pub muted: Color,
    pub surface_bg: Color,
    pub canvas_bg: Color,
    pub user_bg: Color,
    pub error_bg: Color,
}

const LIGHT_PALETTE: ThemePalette = ThemePalette {
    primary: Color::Rgb(37, 99, 235),
    accent: Color::Rgb(124, 58, 237),
    success: Color::Rgb(5, 150, 105),
    warning: Color::Rgb(180, 83, 9),
    error: Color::Rgb(220, 38, 38),
    cyan: Color::Rgb(2, 132, 199),
    // Forced palettes own their backgrounds, so the foreground must not fall
    // back to the terminal default (near-white on a dark terminal would be
    // unreadable on these light surfaces).
    text: Color::Rgb(15, 23, 42),
    muted: Color::Rgb(100, 116, 139),
    surface_bg: Color::Rgb(244, 246, 250),
    canvas_bg: Color::Rgb(255, 255, 255),
    user_bg: Color::Rgb(239, 246, 255),
    error_bg: Color::Rgb(254, 242, 242),
};

const DARK_PALETTE: ThemePalette = ThemePalette {
    primary: Color::Rgb(96, 165, 250),
    accent: Color::Rgb(167, 139, 250),
    success: Color::Rgb(52, 211, 153),
    warning: Color::Rgb(251, 191, 36),
    error: Color::Rgb(248, 113, 113),
    cyan: Color::Rgb(56, 189, 248),
    text: Color::Rgb(226, 232, 240),
    muted: Color::Rgb(124, 138, 165),
    surface_bg: Color::Rgb(22, 27, 38),
    canvas_bg: Color::Rgb(13, 17, 23),
    user_bg: Color::Rgb(20, 30, 48),
    error_bg: Color::Rgb(45, 22, 26),
};

const AUTO_ANSI_PALETTE: ThemePalette = ThemePalette {
    primary: Color::Blue,
    accent: Color::Magenta,
    success: Color::Green,
    warning: Color::Yellow,
    error: Color::Red,
    cyan: Color::Cyan,
    text: Color::Reset,
    muted: Color::DarkGray,
    surface_bg: Color::Reset,
    canvas_bg: Color::Reset,
    user_bg: Color::Reset,
    error_bg: Color::Reset,
};

static ACTIVE_THEME_MODE: AtomicU8 = AtomicU8::new(0);

#[cfg(test)]
thread_local! {
    static TEST_THEME_OVERRIDE: std::cell::Cell<Option<TuiThemeMode>> = const { std::cell::Cell::new(None) };
}

fn encode_mode(mode: TuiThemeMode) -> u8 {
    match mode {
        TuiThemeMode::Auto => 0,
        TuiThemeMode::Light => 1,
        TuiThemeMode::Dark => 2,
    }
}

fn decode_mode(raw: u8) -> TuiThemeMode {
    match raw {
        1 => TuiThemeMode::Light,
        2 => TuiThemeMode::Dark,
        _ => TuiThemeMode::Auto,
    }
}

pub(crate) fn set_theme_mode(mode: TuiThemeMode) {
    // Slash commands inside a scoped test must update the same palette
    // that the renderer reads, without changing parallel tests' colors.
    #[cfg(test)]
    if TEST_THEME_OVERRIDE.get().is_some() {
        TEST_THEME_OVERRIDE.set(Some(mode));
        return;
    }
    ACTIVE_THEME_MODE.store(encode_mode(mode), Ordering::Relaxed);
}

pub(crate) fn current_theme_mode() -> TuiThemeMode {
    #[cfg(test)]
    if let Some(override_mode) = TEST_THEME_OVERRIDE.with(|cell| cell.get()) {
        return override_mode;
    }
    decode_mode(ACTIVE_THEME_MODE.load(Ordering::Relaxed))
}

#[cfg(test)]
pub(crate) fn with_test_theme<R>(mode: TuiThemeMode, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<TuiThemeMode>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_THEME_OVERRIDE.with(|cell| cell.set(self.0));
        }
    }
    let previous = TEST_THEME_OVERRIDE.with(|cell| {
        let prev = cell.get();
        cell.set(Some(mode));
        prev
    });
    let _guard = Reset(previous);
    f()
}

pub(crate) fn palette() -> ThemePalette {
    match current_theme_mode() {
        TuiThemeMode::Light => LIGHT_PALETTE,
        TuiThemeMode::Dark => DARK_PALETTE,
        TuiThemeMode::Auto => AUTO_ANSI_PALETTE,
    }
}

fn with_optional_bg(style: Style, bg: Color) -> Style {
    if bg == Color::Reset {
        style
    } else {
        style.bg(bg)
    }
}

pub(crate) fn text() -> Style {
    let p = palette();
    if p.text == Color::Reset {
        Style::default()
    } else {
        Style::default().fg(p.text)
    }
}

pub(crate) fn muted() -> Style {
    Style::default().fg(palette().muted)
}

pub(crate) fn border() -> Style {
    muted()
}

pub(crate) fn primary() -> Style {
    Style::default().fg(palette().primary)
}

pub(crate) fn primary_bold() -> Style {
    primary().add_modifier(Modifier::BOLD)
}

pub(crate) fn secondary() -> Style {
    Style::default().fg(palette().cyan)
}

pub(crate) fn accent() -> Style {
    Style::default().fg(palette().accent)
}

pub(crate) fn accent_bold() -> Style {
    accent().add_modifier(Modifier::BOLD)
}

pub(crate) fn warning() -> Style {
    Style::default().fg(palette().warning)
}

pub(crate) fn info() -> Style {
    warning()
}

pub(crate) fn error() -> Style {
    Style::default()
        .fg(palette().error)
        .add_modifier(Modifier::BOLD)
}

pub(crate) fn diff_remove() -> Style {
    Style::default().fg(palette().error)
}

pub(crate) fn success() -> Style {
    Style::default().fg(palette().success)
}

pub(crate) fn sub_agent() -> Style {
    accent_bold()
}

pub(crate) fn link(base: Style) -> Style {
    base.fg(palette().primary)
        .add_modifier(Modifier::UNDERLINED)
}

pub(crate) fn table_header(base: Style) -> Style {
    base.fg(palette().primary).add_modifier(Modifier::BOLD)
}

pub(crate) fn diff_header() -> Style {
    info().add_modifier(Modifier::BOLD)
}

pub(crate) fn canvas() -> Style {
    with_optional_bg(text(), palette().canvas_bg)
}

pub(crate) fn surface() -> Style {
    with_optional_bg(text(), palette().surface_bg)
}

pub(crate) fn user_bubble() -> Style {
    with_optional_bg(text(), palette().user_bg)
}

pub(crate) fn user_gutter() -> Style {
    with_optional_bg(primary_bold(), palette().user_bg)
}

pub(crate) fn error_banner() -> Style {
    with_optional_bg(Style::default().fg(palette().error), palette().error_bg)
}

pub(crate) fn divider_banner(is_projection: bool) -> Style {
    if is_projection {
        accent_bold()
    } else {
        secondary().add_modifier(Modifier::BOLD)
    }
}

pub(crate) fn cache_hit_style(pct: f64) -> Style {
    if pct >= 80.0 {
        success()
    } else if pct >= 50.0 {
        warning()
    } else {
        Style::default().fg(palette().error)
    }
}

pub(crate) fn context_bar_style(pct: f64) -> Style {
    if pct >= 80.0 {
        Style::default().fg(palette().error)
    } else if pct >= 50.0 {
        warning()
    } else {
        success()
    }
}

pub(crate) fn header_bar() -> Style {
    surface()
}

pub(crate) fn footer_bar() -> Style {
    surface()
}

pub(crate) fn footer_hint() -> Style {
    with_optional_bg(muted(), palette().surface_bg)
}

pub(crate) fn work_state(state: WorkState) -> Style {
    match state {
        WorkState::Idle => muted(),
        WorkState::WaitingModel => info(),
        WorkState::StreamingThinking => muted(),
        WorkState::StreamingText => primary_bold(),
        WorkState::RunningTool => info().add_modifier(Modifier::BOLD),
        WorkState::RunningSubAgent => sub_agent(),
        WorkState::Compacting => secondary(),
        WorkState::Error => error(),
    }
}
