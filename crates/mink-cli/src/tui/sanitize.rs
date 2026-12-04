// Control-sequence stripping is shared with the REPL (`ui::sanitize`); the
// TUI keeps its own layout normalization below (tab expansion, CR/LF).
pub(crate) use crate::ui::sanitize::strip_ansi;

pub(crate) fn sanitize_tui_text(input: &str) -> String {
    normalize_control_text(&strip_ansi(input))
}

pub(crate) fn sanitize_tui_stream_chunk(
    filter: &mut crate::ui::sanitize::ControlSequenceFilter,
    chunk: &str,
) -> String {
    normalize_control_text(&filter.push(chunk))
}

pub(crate) fn normalize_tui_input(input: &str) -> String {
    normalize_control_text(input)
}

/// Invisible bidi formatting controls: they carry no visible glyph, so
/// untrusted output could use them to reorder what the reader sees (U+202E RLO
/// reverses the rest of the line) while the logical text stays unchanged.
/// `char::is_control` only covers C0/C1, so they need their own arm.
///
/// Zero-width space/joiners (U+200B–U+200D) are deliberately kept: ZWJ glues
/// emoji and script clusters into one grapheme, which input editing and the
/// grapheme regression tests rely on. `normalize_tui_input` shares this filter,
/// so pasted RTL text loses its LRM/RLM/ALM marks on purpose: the TUI never
/// reorders text, and keeping them would only enable display spoofing.
fn is_bidi_format_control(ch: char) -> bool {
    matches!(
        ch as u32,
        0x061C | 0x200E..=0x200F | 0x202A..=0x202E | 0x2066..=0x2069
    )
}

fn normalize_control_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\t' => out.push_str("    "),
            '\n' => out.push('\n'),
            ch if ch.is_control() => {}
            ch if is_bidi_format_control(ch) => {}
            ch => out.push(ch),
        }
    }
    out
}
