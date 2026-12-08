use super::*;

#[test]
fn tab_opens_file_picker_overlay() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "src/tui/in".into();
    state.input.cursor = state.input.buf.len();

    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    assert!(matches!(state.overlay, Some(ActiveOverlay::FilePicker(_))));
}

#[test]
fn file_picker_accept_replaces_current_path_token() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "Read @src/tui/in".into();
    state.input.cursor = state.input.buf.len();
    state.overlay = Some(ActiveOverlay::FilePicker(
        FilePickerState::open_with_candidates(
            &state.input.buf,
            state.input.cursor,
            vec![
                FilePickCandidate {
                    path: "src/tui/input.rs".into(),
                    is_dir: false,
                },
                FilePickCandidate {
                    path: "src/tui/render/input.rs".into(),
                    is_dir: false,
                },
            ],
        ),
    ));

    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    assert_eq!(state.input.buf, "Read @src/tui/input.rs");
    assert_eq!(state.input.cursor, state.input.buf.len());
    assert!(state.overlay.is_none());
}

#[test]
fn file_picker_enter_accepts_directory_and_closes_overlay() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "Read do".into();
    state.input.cursor = state.input.buf.len();
    state.overlay = Some(ActiveOverlay::FilePicker(
        FilePickerState::open_with_candidates(
            &state.input.buf,
            state.input.cursor,
            vec![FilePickCandidate {
                path: "docs".into(),
                is_dir: true,
            }],
        ),
    ));

    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    assert_eq!(state.input.buf, "Read docs/");
    assert_eq!(state.input.cursor, state.input.buf.len());
    assert!(state.overlay.is_none());
}

#[test]
fn file_picker_tab_enters_directory_and_keeps_overlay_open() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "Read do".into();
    state.input.cursor = state.input.buf.len();
    state.overlay = Some(ActiveOverlay::FilePicker(
        FilePickerState::open_with_candidates(
            &state.input.buf,
            state.input.cursor,
            vec![FilePickCandidate {
                path: "docs".into(),
                is_dir: true,
            }],
        ),
    ));

    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    assert_eq!(state.input.buf, "Read docs/");
    assert_eq!(state.input.cursor, state.input.buf.len());
    assert!(matches!(state.overlay, Some(ActiveOverlay::FilePicker(_))));
}

#[test]
fn file_picker_accept_replaces_entire_current_path_token() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "Read src/tui/in_suffix".into();
    state.input.cursor = "Read src/tui/in".len();
    state.overlay = Some(ActiveOverlay::FilePicker(
        FilePickerState::open_with_candidates(
            &state.input.buf,
            state.input.cursor,
            vec![FilePickCandidate {
                path: "src/tui/input.rs".into(),
                is_dir: false,
            }],
        ),
    ));

    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    assert_eq!(state.input.buf, "Read src/tui/input.rs");
    assert_eq!(state.input.cursor, state.input.buf.len());
}

#[test]
fn file_picker_accept_preserves_read_selector_suffix() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "Read src/tui/in:10-20".into();
    state.input.cursor = "Read src/tui/in".len();
    state.overlay = Some(ActiveOverlay::FilePicker(
        FilePickerState::open_with_candidates(
            &state.input.buf,
            state.input.cursor,
            vec![FilePickCandidate {
                path: "src/tui/input.rs".into(),
                is_dir: false,
            }],
        ),
    ));

    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    assert_eq!(state.input.buf, "Read src/tui/input.rs:10-20");
    assert_eq!(state.input.cursor, "Read src/tui/input.rs".len());
}

#[test]
fn file_picker_accept_preserves_selector_when_cursor_is_after_selector() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "Read src/tui/in:raw".into();
    state.input.cursor = state.input.buf.len();
    state.overlay = Some(ActiveOverlay::FilePicker(
        FilePickerState::open_with_candidates(
            &state.input.buf,
            state.input.cursor,
            vec![FilePickCandidate {
                path: "src/tui/input.rs".into(),
                is_dir: false,
            }],
        ),
    ));

    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    assert_eq!(state.input.buf, "Read src/tui/input.rs:raw");
    assert_eq!(state.input.cursor, "Read src/tui/input.rs".len());
}

#[test]
fn file_picker_accept_preserves_raw_range_selector() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "Read src/tui/in:raw:10-20".into();
    state.input.cursor = "Read src/tui/in".len();
    state.overlay = Some(ActiveOverlay::FilePicker(
        FilePickerState::open_with_candidates(
            &state.input.buf,
            state.input.cursor,
            vec![FilePickCandidate {
                path: "src/tui/input.rs".into(),
                is_dir: false,
            }],
        ),
    ));

    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    assert_eq!(state.input.buf, "Read src/tui/input.rs:raw:10-20");
    assert_eq!(state.input.cursor, "Read src/tui/input.rs".len());
}

#[test]
fn file_picker_accept_does_not_treat_colon_filename_as_selector() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "Read notes/report:2026.md".into();
    state.input.cursor = "Read notes/report".len();
    state.overlay = Some(ActiveOverlay::FilePicker(
        FilePickerState::open_with_candidates(
            &state.input.buf,
            state.input.cursor,
            vec![FilePickCandidate {
                path: "notes/report-final.md".into(),
                is_dir: false,
            }],
        ),
    ));

    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    assert_eq!(state.input.buf, "Read notes/report-final.md");
    assert_eq!(state.input.cursor, state.input.buf.len());
}

#[test]
fn file_picker_accept_does_not_treat_alphanumeric_suffix_as_selector() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "Read src/tui/in:10abc".into();
    state.input.cursor = "Read src/tui/in".len();
    state.overlay = Some(ActiveOverlay::FilePicker(
        FilePickerState::open_with_candidates(
            &state.input.buf,
            state.input.cursor,
            vec![FilePickCandidate {
                path: "src/tui/input.rs".into(),
                is_dir: false,
            }],
        ),
    ));

    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    assert_eq!(state.input.buf, "Read src/tui/input.rs");
    assert_eq!(state.input.cursor, state.input.buf.len());
}

#[test]
fn file_picker_accept_does_not_treat_zero_line_as_selector() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "Read src/tui/in:0".into();
    state.input.cursor = "Read src/tui/in".len();
    state.overlay = Some(ActiveOverlay::FilePicker(
        FilePickerState::open_with_candidates(
            &state.input.buf,
            state.input.cursor,
            vec![FilePickCandidate {
                path: "src/tui/input.rs".into(),
                is_dir: false,
            }],
        ),
    ));

    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    assert_eq!(state.input.buf, "Read src/tui/input.rs");
    assert_eq!(state.input.cursor, state.input.buf.len());
}

#[test]
fn file_picker_parent_prefix_scans_parent_directory() {
    let root = unique_test_dir("parent-scan");
    let cwd = root.join("workspace");
    let shared = root.join("shared");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("lib.rs"), "fn main() {}\n").unwrap();
    let policy = FilePickerPolicy::restricted_for_tests(cwd, vec![root.clone()], 3);

    let picker = FilePickerState::open("../shared/l", "../shared/l".len(), &policy);

    assert!(
        picker
            .items
            .iter()
            .any(|item| item.path == "../shared/lib.rs")
    );
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn file_picker_parent_prefix_respects_depth_limit() {
    let root = unique_test_dir("parent-depth");
    let cwd = root.join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let policy = FilePickerPolicy::restricted_for_tests(cwd, vec![root.clone()], 1);

    let picker = FilePickerState::open("../../", "../../".len(), &policy);

    assert!(picker.items.is_empty());
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn file_picker_parent_prefix_respects_restricted_roots() {
    let root = unique_test_dir("parent-restricted");
    let cwd = root.join("workspace");
    let shared = root.join("shared");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("lib.rs"), "fn main() {}\n").unwrap();
    let policy = FilePickerPolicy::restricted_for_tests(cwd.clone(), vec![cwd], 3);

    let picker = FilePickerState::open("../shared/l", "../shared/l".len(), &policy);

    assert!(picker.items.is_empty());
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn file_picker_refresh_rescans_when_parent_root_changes() {
    let root = unique_test_dir("parent-refresh");
    let cwd = root.join("workspace");
    let shared = root.join("shared");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("lib.rs"), "fn main() {}\n").unwrap();
    let policy = FilePickerPolicy::restricted_for_tests(cwd, vec![root.clone()], 3);
    let mut picker = FilePickerState::open("", 0, &policy);

    picker.refresh_with_policy("../shared/l", "../shared/l".len(), &policy);

    assert!(
        picker
            .items
            .iter()
            .any(|item| item.path == "../shared/lib.rs")
    );
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn file_picker_parent_prefix_allows_sandbox_sibling_root() {
    let root = unique_test_dir("parent-allowed-sibling");
    let cwd = root.join("workspace");
    let shared = root.join("shared");
    let other = root.join("other");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(shared.join("lib.rs"), "fn main() {}\n").unwrap();
    std::fs::write(other.join("secret.rs"), "fn main() {}\n").unwrap();
    let policy = FilePickerPolicy::restricted_for_tests(cwd, vec![shared.clone()], 3);

    let picker = FilePickerState::open("../", "../".len(), &policy);

    assert!(picker.items.iter().any(|item| item.path == "../shared/"));
    assert!(!picker.items.iter().any(|item| item.path == "../other/"));
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn ctrl_v_and_newline_keys_are_ignored_while_the_file_picker_is_open() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) = tokio::sync::mpsc::unbounded_channel();
    let dir = unique_test_dir("clipboard-overlay");
    let mut state = TuiState {
        mirrors: state::SessionMirrors {
            image_input: Some(mink::runtime::OpenAiChatImageUrlLimits::default()),
            attachments_dir: dir.clone(),
            ..Default::default()
        },
        async_load: state::AsyncLoadState {
            ui_tx: Some(ui_tx),
            clipboard_reader: Some(fake_clipboard_reader()),
            ..Default::default()
        },
        overlay: Some(ActiveOverlay::FilePicker(
            FilePickerState::open_with_candidates("", 0, Vec::new()),
        )),
        ..Default::default()
    };

    for (code, modifiers) in [
        (KeyCode::Char('v'), KeyModifiers::CONTROL),
        (KeyCode::Enter, KeyModifiers::SHIFT),
        (KeyCode::Enter, KeyModifiers::ALT),
        (KeyCode::Char('j'), KeyModifiers::CONTROL),
    ] {
        assert!(!handle_event(
            Event::Key(KeyEvent::new(code, modifiers)),
            &mut state,
            &tx,
        ));
    }

    assert!(
        state.async_load.clipboard_started.is_none(),
        "Ctrl+V must not start a clipboard read behind the overlay"
    );
    assert!(ui_rx.try_recv().is_err());
    assert!(state.input.buf.is_empty(), "newline keys must be inert");
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn chips_are_hidden_while_the_file_picker_overlay_is_open() {
    let mut state = TuiState::default();
    state.input.pending_images = vec![pending_image("a")];
    state.overlay = Some(ActiveOverlay::FilePicker(
        FilePickerState::open_with_candidates("", 0, Vec::new()),
    ));
    let backend = TestBackend::new(100, 40);
    let mut terminal = Terminal::new(backend).unwrap();

    terminal
        .draw(|f| render(f, &mut state, TuiMode::Full))
        .unwrap();

    let buf = terminal.backend().buffer();
    let rows: Vec<String> = (0..40)
        .map(|y| {
            (0..100)
                .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                .collect()
        })
        .collect();
    assert!(
        rows.iter().all(|row| !row.contains("[image #1")),
        "chips must not be drawn under the picker overlay: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("files:")),
        "the picker must still be rendered"
    );
}

#[test]
fn slash_menu_opens_on_slash_filters_navigates_and_completes() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();

    // Typing `/` opens SlashMenu with all documented commands.
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));
    let Some(ActiveOverlay::SlashMenu(menu)) = state.overlay.as_ref() else {
        panic!("expected SlashMenu to open on '/'");
    };
    let initial_len = menu.items.len();
    assert!(initial_len >= 10);

    // Narrow query with `t` `h` -> `/theme` is first or present.
    for ch in ['t', 'h'] {
        assert!(!handle_event(
            Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
            &mut state,
            &tx,
        ));
    }
    let Some(ActiveOverlay::SlashMenu(menu)) = state.overlay.as_ref() else {
        panic!("expected SlashMenu to stay open");
    };
    assert_eq!(menu.query, "/th");
    assert_eq!(menu.selected_spec().map(|s| s.name), Some("/theme"));

    // Clear back to `/t` to test Up/Down navigation across `/turns`, `/trace`, `/theme`, `/todos`.
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));
    let first_name = match state.overlay.as_ref() {
        Some(ActiveOverlay::SlashMenu(m)) => m.selected_spec().unwrap().name,
        other => panic!("unexpected overlay: {other:?}"),
    };
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));
    let second_name = match state.overlay.as_ref() {
        Some(ActiveOverlay::SlashMenu(m)) => m.selected_spec().unwrap().name,
        other => panic!("unexpected overlay: {other:?}"),
    };
    assert_ne!(first_name, second_name);
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    // Narrow to `/them` (takes_args = true): Tab completes `/theme ` without executing.
    for ch in ['h', 'e', 'm'] {
        handle_event(
            Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
            &mut state,
            &tx,
        );
    }
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));
    assert!(state.overlay.is_none());
    assert_eq!(state.input.buf, "/theme ");
    assert_eq!(state.input.cursor, "/theme ".len());
}

#[test]
fn slash_menu_enter_runs_parameterless_and_completes_args_command() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();

    // Selecting `/turns` (`takes_args = false`) and pressing Enter opens Turns immediately.
    for ch in ['/', 't', 'u', 'r'] {
        handle_event(
            Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
            &mut state,
            &tx,
        );
    }
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));
    assert!(state.overlay.is_none());
    assert!(state.input.buf.is_empty());
    assert!(matches!(
        state.view,
        View::Panel {
            panel: state::PanelKind::Turns,
            ..
        }
    ));

    // Selecting `/theme` (`takes_args = true`) and pressing Enter completes `/theme `.
    state.view = View::Main;
    for ch in ['/', 't', 'h', 'e'] {
        handle_event(
            Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
            &mut state,
            &tx,
        );
    }
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));
    assert!(state.overlay.is_none());
    assert_eq!(state.input.buf, "/theme ");
}

#[test]
fn slash_menu_enter_runs_exact_optional_arg_command() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();

    for ch in ['/', 't', 'h', 'e', 'm', 'e'] {
        handle_event(
            Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
            &mut state,
            &tx,
        );
    }
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));
    assert!(state.overlay.is_none());
    assert!(state.input.buf.is_empty());
    assert!(
        state
            .admission
            .input_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("TUI theme:"))
    );
}

#[test]
fn slash_menu_esc_dismisses_and_stays_mutually_exclusive_with_file_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();

    for ch in ['/', 'h', 'e'] {
        handle_event(
            Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
            &mut state,
            &tx,
        );
    }
    assert!(matches!(state.overlay, Some(ActiveOverlay::SlashMenu(_))));
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));
    assert!(
        state.overlay.is_none(),
        "Esc must dismiss SlashMenu without sync re-opening it"
    );

    // When FilePicker is active (e.g. `@src/`), typing `/` inside the path never opens SlashMenu.
    let mut state = TuiState::default();
    let dir = unique_test_dir("slash-picker-excl");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    state.file_picker_policy =
        FilePickerPolicy::restricted_for_tests(dir.clone(), vec![dir.clone()], 3);
    for ch in ['@', 's', 'r', 'c', '/'] {
        handle_event(
            Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
            &mut state,
            &tx,
        );
    }
    assert!(matches!(state.overlay, Some(ActiveOverlay::FilePicker(_))));
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn at_auto_opens_file_picker_only_at_word_boundary() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let dir = unique_test_dir("at-auto");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();

    // 1. At cursor 0 -> opens FilePicker
    let mut state = TuiState {
        file_picker_policy: FilePickerPolicy::restricted_for_tests(
            dir.clone(),
            vec![dir.clone()],
            2,
        ),
        ..Default::default()
    };
    handle_event(
        Event::Key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE)),
        &mut state,
        &tx,
    );
    assert!(matches!(state.overlay, Some(ActiveOverlay::FilePicker(_))));

    // 2. After whitespace -> opens FilePicker
    let mut state = TuiState {
        file_picker_policy: FilePickerPolicy::restricted_for_tests(
            dir.clone(),
            vec![dir.clone()],
            2,
        ),
        ..Default::default()
    };
    for ch in ['r', 'e', 'a', 'd', ' ', '@'] {
        handle_event(
            Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
            &mut state,
            &tx,
        );
    }
    assert!(matches!(state.overlay, Some(ActiveOverlay::FilePicker(_))));

    // 3. After newline -> opens FilePicker
    let mut state = TuiState {
        file_picker_policy: FilePickerPolicy::restricted_for_tests(
            dir.clone(),
            vec![dir.clone()],
            2,
        ),
        ..Default::default()
    };
    state.input.buf = "line1\n".into();
    state.input.cursor = state.input.buf.len();
    handle_event(
        Event::Key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE)),
        &mut state,
        &tx,
    );
    assert!(matches!(state.overlay, Some(ActiveOverlay::FilePicker(_))));

    // 4. Mid-word (`foo@`) -> does NOT auto-open FilePicker
    let mut state = TuiState {
        file_picker_policy: FilePickerPolicy::restricted_for_tests(
            dir.clone(),
            vec![dir.clone()],
            2,
        ),
        ..Default::default()
    };
    for ch in ['f', 'o', 'o', '@'] {
        handle_event(
            Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
            &mut state,
            &tx,
        );
    }
    assert!(state.overlay.is_none());

    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn slash_menu_suppressed_in_edit_mode_and_stays_dismissed_across_arrows_while_tab_records_undo() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();

    // 1. Typing `/` opens SlashMenu, Esc suppresses it, and Left/Right cursor
    // movement keeps it dismissed until the text itself is edited.
    handle_event(
        Event::Key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)),
        &mut state,
        &tx,
    );
    for ch in ['h', 'e'] {
        handle_event(
            Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
            &mut state,
            &tx,
        );
    }
    assert!(matches!(state.overlay, Some(ActiveOverlay::SlashMenu(_))));

    handle_event(
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        &mut state,
        &tx,
    );
    assert!(state.overlay.is_none());
    assert!(state.input.slash_menu_suppressed);

    handle_event(
        Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        &mut state,
        &tx,
    );
    handle_event(
        Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        &mut state,
        &tx,
    );
    assert!(
        state.overlay.is_none(),
        "arrow navigation after Esc must not re-open SlashMenu"
    );

    // Editing the text clears suppression and re-opens SlashMenu.
    handle_event(
        Event::Key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE)),
        &mut state,
        &tx,
    );
    assert!(matches!(state.overlay, Some(ActiveOverlay::SlashMenu(_))));

    // 2. Tab completion updates input revision and pushes an undo entry.
    let rev_before = state.input.revision;
    let undo_before = state.input.undo.len();
    handle_event(
        Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        &mut state,
        &tx,
    );
    assert!(state.overlay.is_none());
    assert_eq!(state.input.buf, "/help");
    assert_eq!(state.input.revision, rev_before + 1);
    assert_eq!(state.input.undo.len(), undo_before + 1);

    handle_event(
        Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
        &mut state,
        &tx,
    );
    assert_eq!(state.input.buf, "/hel");

    // 3. In /inputs edit mode, SlashMenu must stay suppressed.
    state.admission.edit_input = Some(("input-1".into(), 1));
    state.input.buf.clear();
    state.input.cursor = 0;
    handle_event(
        Event::Key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)),
        &mut state,
        &tx,
    );
    assert!(
        state.overlay.is_none(),
        "SlashMenu must not auto-open while editing a queued /inputs item"
    );
}

#[test]
fn widescreen_ctrl_p_focuses_latest_turn_and_allows_keyboard_navigation() {
    use crate::runtime::TurnStatus;
    use crate::tui::input::handle_event_for_mode;
    use crate::tui::state::{InspectorTab, TuiUiEvent, TurnSummaryEntry};

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (ui_tx, _ui_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.viewport.terminal_width = crate::tui::render::SIDEBAR_MIN_WIDTH + 10;
    state.mirrors.session_dir = std::path::PathBuf::from("/tmp/mink-widescreen-turns-test");
    state.async_load.ui_tx = Some(ui_tx);
    state.push_user_message("> first".into());
    state.push_user_message("> second".into());

    handle_event_for_mode(
        Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
        &mut state,
        &tx,
        TuiMode::Full,
    );
    assert!(state.sidebar.open);
    assert_eq!(state.sidebar.tab, InspectorTab::Turns);
    assert!(state.sidebar.focused);
    assert!(state.sidebar.select_latest_on_load);

    let generation = state.async_load.turns_generation;
    state.apply_ui_event(TuiUiEvent::TurnsLoaded {
        generation,
        turns: vec![
            TurnSummaryEntry {
                turn_index: 1,
                billing_turn_id: "b1".into(),
                user_preview: "first".into(),
                elapsed_ms: 10,
                tool_calls: 0,
                tool_errors: 0,
                status: TurnStatus::Ok,
                cache_hit_pct: None,
                projection_saved_pct: None,
            },
            TurnSummaryEntry {
                turn_index: 2,
                billing_turn_id: "b2".into(),
                user_preview: "second".into(),
                elapsed_ms: 10,
                tool_calls: 0,
                tool_errors: 0,
                status: TurnStatus::Ok,
                cache_hit_pct: None,
                projection_saved_pct: None,
            },
        ],
    });
    assert_eq!(state.sidebar.selected, 1);
    assert!(!state.sidebar.select_latest_on_load);

    // Move up to turn #1 and press Enter to jump.
    handle_event_for_mode(
        Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
        &mut state,
        &tx,
        TuiMode::Full,
    );
    assert_eq!(state.sidebar.selected, 0);
    handle_event_for_mode(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
        TuiMode::Full,
    );
    assert!(!state.sidebar.focused);
    assert!(!state.viewport.auto_scroll);
    assert_eq!(
        state.viewport.anchor.as_ref().map(|a| a.id),
        Some(state.transcript.lines[0].id)
    );
}
