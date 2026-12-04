use super::sanitize::{normalize_tui_input, sanitize_tui_stream_chunk, sanitize_tui_text};

#[test]
fn sanitize_tui_text_drops_bidi_format_controls() {
    // U+202E (RLO) visually reverses the rest of the line, so a model could
    // make "deny" read as something else entirely.
    let spoofed = "deny\u{202E}agree";
    assert_eq!(sanitize_tui_text(spoofed), "denyagree");

    for ch in [
        '\u{200E}', '\u{200F}', // LRM / RLM
        '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}', '\u{202E}', // LRE RLE PDF LRO RLO
        '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}', // LRI RLI FSI PDI
        '\u{061C}', // ALM
    ] {
        let cleaned = sanitize_tui_text(&format!("a{ch}b"));
        assert!(
            !cleaned.contains(ch),
            "U+{:04X} must not survive sanitisation: {cleaned:?}",
            ch as u32
        );
        assert_eq!(cleaned, "ab");
    }
}

#[test]
fn sanitize_keeps_zero_width_joiners_that_form_grapheme_clusters() {
    // ZWJ glues emoji into one grapheme; stripping it would break the
    // grapheme-cluster input invariants.
    let family = "👨‍👩‍👧‍👦";
    assert_eq!(sanitize_tui_text(family), family);
    assert_eq!(normalize_tui_input(family), family);
}

#[test]
fn normalize_tui_input_drops_bidi_controls_but_keeps_layout_normalization() {
    assert_eq!(normalize_tui_input("a\u{202E}b\tc\r\nd"), "ab    c\nd");
}

#[test]
fn sanitize_tui_stream_chunk_drops_bidi_controls_across_chunks() {
    let mut filter = crate::ui::sanitize::ControlSequenceFilter::default();
    assert_eq!(
        sanitize_tui_stream_chunk(&mut filter, "safe\u{202E}"),
        "safe"
    );
    assert_eq!(sanitize_tui_stream_chunk(&mut filter, "tail"), "tail");
}
