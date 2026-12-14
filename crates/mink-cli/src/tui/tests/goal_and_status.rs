use super::*;

#[test]
fn unknown_slash_command_does_not_reach_orchestrator() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "/unknown".into();
    state.input.cursor = "/unknown".len();

    let key = crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Enter,
        crossterm::event::KeyModifiers::NONE,
    );

    assert!(!handle_event(
        crossterm::event::Event::Key(key),
        &mut state,
        &tx
    ));
    assert!(rx.try_recv().is_err());
    assert_eq!(state.stream.work_state, WorkState::Idle);
    assert!(state.transcript.lines.iter().any(|line| {
        line.kind == TranscriptKind::Info && line.text.contains("Unknown command")
    }));
}

#[test]
fn mistyped_goal_subcommand_is_refused_with_a_suggestion_and_no_dispatch() {
    // `/goal cancal` used to dispatch a create, so a cancellation attempt
    // silently became a goal whose objective was the typo.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "/goal cancal".into();
    state.input.cursor = "/goal cancal".len();

    let key = crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Enter,
        crossterm::event::KeyModifiers::NONE,
    );

    assert!(!handle_event(
        crossterm::event::Event::Key(key),
        &mut state,
        &tx
    ));
    assert!(
        rx.try_recv().is_err(),
        "a typo must not reach the runtime as a command"
    );
    let line = state
        .transcript
        .lines
        .iter()
        .find(|line| line.text.contains("cancel"))
        .expect("suggestion line");
    assert_eq!(line.kind, TranscriptKind::Info);
    assert!(line.text.contains("是否") || line.text.contains("did you mean"));
}

#[test]
fn slash_command_parser_classifies_known_unknown_and_text() {
    assert_eq!(
        parse_slash_command("/provider").unwrap(),
        Some(SlashCommand::Provider(String::new()))
    );
    assert_eq!(
        parse_slash_command("/provider local pro").unwrap(),
        Some(SlashCommand::Provider("local pro".into()))
    );
    assert_eq!(
        parse_slash_command("/model").unwrap(),
        Some(SlashCommand::Model(String::new()))
    );
    assert_eq!(
        parse_slash_command("/model flash").unwrap(),
        Some(SlashCommand::Model("flash".into()))
    );
    assert_eq!(
        parse_slash_command("/model qwen3-coder-plus").unwrap(),
        Some(SlashCommand::Model("qwen3-coder-plus".into()))
    );
    assert_eq!(parse_slash_command("/q").unwrap(), Some(SlashCommand::Quit));
    assert_eq!(parse_slash_command(" /flash").unwrap(), None);
    assert!(parse_slash_command("/flash").is_err());
    assert!(parse_slash_command("/pro").is_err());
    assert!(parse_slash_command("/unknown").is_err());
}

#[test]
fn slash_command_dispatches_goal_command_to_runtime() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "/goal ship the release".into();
    state.input.cursor = state.input.buf.len();

    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    let command = rx.try_recv().expect("goal command");
    let crate::cli::RuntimeCmd::Goal(expected) = command else {
        panic!("expected a Goal command");
    };
    assert_eq!(
        expected,
        crate::local::GoalCommand::Create("ship the release".into())
    );
    assert!(state.input.buf.is_empty());
}

#[test]
fn heartbeat_status_label_extracts_elapsed_seconds() {
    assert_eq!(
        crate::tui::state::heartbeat_status_label(&mink::runtime::ui::llm_wait_heartbeat_message(
            30, 0
        ))
        .as_deref(),
        Some("·30s")
    );
    assert_eq!(
        crate::tui::state::heartbeat_status_label(&mink::runtime::ui::llm_wait_heartbeat_message(
            60, 45
        ))
        .as_deref(),
        Some("·60s")
    );
    assert_eq!(
        crate::tui::state::heartbeat_status_label("Retrying (1/3)..."),
        None
    );
    assert_eq!(crate::tui::state::heartbeat_status_label("其他信息"), None);
}

#[test]
fn status_bar_shows_transient_wait_label() {
    let mut state = TuiState {
        mirrors: state::SessionMirrors {
            cwd_label: String::new(),
            ..Default::default()
        },
        ..Default::default()
    };
    let line = build_status_line(&state, 80);
    assert!(!line.contains("·"));
    // 首事件等待阶段（未流式）的心跳同样只进状态栏，不进 transcript。
    state.apply(TuiSignal::Info(
        mink::runtime::ui::llm_wait_heartbeat_message(30, 0),
    ));
    assert_eq!(state.transcript.lines.len(), 0);
    assert_eq!(state.stream.stream_status.as_deref(), Some("·30s"));
    // 流式阶段心跳替换更新标签。
    state.apply(TuiSignal::Text("hello".into()));
    assert_eq!(state.stream.stream_status, None);
    state.apply(TuiSignal::Info(
        mink::runtime::ui::llm_wait_heartbeat_message(60, 45),
    ));
    assert_eq!(state.stream.stream_status.as_deref(), Some("·60s"));
    let line = build_status_line(&state, 80);
    assert!(line.contains("·60s"));
    assert!(line.contains("[generating]"));
    state.apply(TuiSignal::Stop);
    assert_eq!(state.stream.stream_status, None);
}

#[test]
fn status_click_width_uses_display_columns() {
    assert_eq!(status_text_width("model:flash"), 11);
    assert_eq!(status_text_width("模型"), 4);
    assert_eq!(status_text_width("🙂"), 2);
}

#[test]
fn status_line_adapts_to_terminal_width() {
    let mut state = TuiState {
        stream: state::StreamState {
            work_state: WorkState::StreamingText,
            ..Default::default()
        },
        mirrors: state::SessionMirrors {
            cwd_label: "mink-new".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    state.mirrors.stats.current_turn_count = 12;
    state.mirrors.stats.agent_request_count = 18;
    state.mirrors.stats.total_input_tokens = 14_000;
    state.mirrors.stats.total_cache_read_tokens = 2_000;
    state.mirrors.stats.total_output_tokens = 3_000;
    state.mirrors.stats.current_context_tokens = 58_000;
    state.mirrors.stats.max_context_tokens = 80_000;
    state.mirrors.stats.belief = 0.75;

    let narrow = build_status_line(&state, 40);
    let medium = build_status_line(&state, 80);
    let wide = build_status_line(&state, 120);

    assert!(unicode_width::UnicodeWidthStr::width(narrow.as_str()) <= 40);
    assert!(unicode_width::UnicodeWidthStr::width(medium.as_str()) <= 80);
    assert!(unicode_width::UnicodeWidthStr::width(wide.as_str()) <= 120);
    assert!(!narrow.contains(" T:"));
    assert!(!narrow.contains("@mink-new"));
    assert!(medium.contains(" I:"));
    assert!(medium.contains("@mink-new"));
    assert!(wide.contains(" T:12"));
    assert!(wide.contains(" R:18"));
}

#[test]
fn status_spans_style_path_and_work_state() {
    let mut state = TuiState {
        mirrors: state::SessionMirrors {
            model: "deepseek-chat".into(),
            cwd_label: "mink-new".into(),
            ..Default::default()
        },
        stream: state::StreamState {
            work_state: WorkState::RunningTool,
            ..Default::default()
        },
        ..Default::default()
    };
    state.mirrors.stats.belief = 0.75;

    let line = build_status_spans(&state, 120);

    assert_eq!(line_text(&line), build_status_line(&state, 120));
    assert_eq!(line.spans[1].style.fg, Some(Color::Blue));
    assert!(
        line.spans[1]
            .style
            .add_modifier
            .contains(ratatui::style::Modifier::BOLD)
    );
    let path_span = line
        .spans
        .iter()
        .find(|span| span.content.as_ref() == "@mink-new")
        .unwrap();
    assert_eq!(path_span.style.fg, Some(Color::DarkGray));
    let work_span = line.spans.last().unwrap();
    assert_eq!(work_span.content.as_ref(), "[tool]");
    assert_eq!(work_span.style.fg, Some(Color::Yellow));
    assert!(
        work_span
            .style
            .add_modifier
            .contains(ratatui::style::Modifier::BOLD)
    );
}

#[test]
fn status_spans_color_error_state_as_error() {
    let state = TuiState {
        stream: state::StreamState {
            work_state: WorkState::Error,
            ..Default::default()
        },
        mirrors: state::SessionMirrors {
            cwd_label: "mink-new".into(),
            ..Default::default()
        },
        ..Default::default()
    };

    let line = build_status_spans(&state, 120);
    let work_span = line.spans.last().unwrap();

    assert_eq!(work_span.content.as_ref(), "[error]");
    assert_eq!(work_span.style.fg, Some(Color::Red));
    assert!(
        work_span
            .style
            .add_modifier
            .contains(ratatui::style::Modifier::BOLD)
    );
}

#[test]
fn slash_command_keeps_pending_images_queued() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.input.buf = "/plan".into();
    state.input.cursor = state.input.buf.len();
    state.input.pending_images = vec![pending_image("a")];

    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    assert!(
        rx.try_recv().is_err(),
        "slash commands never reach the runtime"
    );
    assert!(matches!(state.view, View::Plan { .. }));
    assert_eq!(state.input.pending_images.len(), 1);
    assert!(
        state
            .transcript
            .lines
            .iter()
            .any(|line| line.text.contains("stay queued")),
        "queue notice missing"
    );
}

#[test]
fn status_bar_shows_goal_marker_with_status_and_remaining_turns() {
    let mut state = TuiState::default();
    assert!(!build_status_line(&state, 100).contains("goal:"));
    state.mirrors.goal = Some(goal_display());
    let line = build_status_line(&state, 100);
    assert!(line.contains("goal:active 12/20"), "{line}");
}

#[test]
fn status_bar_omits_hidden_goal_and_marks_completion_basis() {
    let mut state = TuiState::default();
    let mut done = goal_display();
    done.status = "completed".into();
    done.phase = "idle".into();
    done.remaining_turns = 0;
    done.completion_basis = Some("verified".into());
    state.mirrors.goal = Some(done.clone());
    assert!(
        build_status_line(&state, 100).contains("goal:completed verified"),
        "completed goals state their basis"
    );
    done.hidden = true;
    state.mirrors.goal = Some(done);
    assert!(!build_status_line(&state, 100).contains("goal:"));
}

#[test]
fn status_goal_marker_reports_its_column_range() {
    let mut state = TuiState::default();
    assert_eq!(status_goal_span(&state, 100), None);
    state.mirrors.goal = Some(goal_display());
    let (start, end) = status_goal_span(&state, 100).expect("goal marker is clickable");
    assert!(start < end, "marker must occupy a non-empty column range");
    // The reported range must line up with the rendered marker text.
    let line = build_status_line(&state, 100);
    let marker = "goal:active 12/20";
    let at = line.find(marker).expect("marker rendered");
    assert!(
        at >= usize::from(start) && at + marker.len() <= usize::from(end),
        "range {start}..{end} must cover marker at {at}..{}",
        at + marker.len()
    );
}

#[test]
fn clicking_the_goal_marker_opens_the_goal_view() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState {
        mirrors: state::SessionMirrors {
            goal: Some(goal_display()),
            status_row: 4,
            status_goal_span: Some((10, 28)),
            ..Default::default()
        },
        ..Default::default()
    };

    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 14,
        row: 4,
        modifiers: KeyModifiers::NONE,
    };
    assert!(!handle_event(Event::Mouse(click), &mut state, &tx));
    assert!(
        matches!(state.view, View::Goal { scroll: 0 }),
        "{:?}",
        state.view
    );

    // A click elsewhere on the status row must not open it.
    state.view = View::Main;
    let outside = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 40,
        row: 4,
        modifiers: KeyModifiers::NONE,
    };
    assert!(!handle_event(Event::Mouse(outside), &mut state, &tx));
    assert!(matches!(state.view, View::Main));
}

#[test]
fn goal_updated_signal_replaces_state_goal() {
    let mut state = TuiState {
        mirrors: state::SessionMirrors {
            goal: Some(goal_display()),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut paused = goal_display();
    paused.status = "paused".into();
    paused.phase = "idle".into();
    state.apply(TuiSignal::GoalUpdated(Box::new(paused)));
    let goal = state.mirrors.goal.expect("goal retained");
    assert_eq!(goal.status, "paused");
    assert_eq!(goal.phase, "idle");
}

#[test]
fn goals_slash_command_opens_the_goal_view() {
    assert_eq!(
        parse_slash_command("/goals").unwrap(),
        Some(SlashCommand::Goals)
    );
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState {
        mirrors: state::SessionMirrors {
            goal: Some(goal_display()),
            ..Default::default()
        },
        ..Default::default()
    };
    state.input.buf = "/goals".into();
    state.input.cursor = state.input.buf.len();
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));
    assert!(
        matches!(state.view, View::Goal { scroll: 0 }),
        "{:?}",
        state.view
    );
}

#[test]
fn goal_view_derives_progress_from_current_contract_review() {
    let mut goal = goal_display();
    goal.subgoals = vec![mink_goal::GoalSubgoal {
        id: "delivery".into(),
        objective: "deliver parser".into(),
    }];
    goal.criteria = vec![mink_goal::GoalCriterion {
        id: "proof".into(),
        subgoal_id: "delivery".into(),
        outcome: "parser delivered".into(),
        required_evidence: "parser output".into(),
    }];
    goal.reviews = vec![serde_json::from_value(serde_json::json!({
        "candidate":{"goal_id":"goal-1","contract_revision":1,"iteration":1,"conversation_seq":1,"reviewer_id":"auditor"},
        "verdict":"satisfied","original_request":{"status":"pass","reason":"checked","evidence":["proof.txt"]},
        "criteria":[{"criterion_id":"proof","status":"pass","reason":"checked","evidence":["proof.txt"]}],
        "constraints":[],"summary":"reviewed","next_step":"","blocker":null
    })).unwrap()];
    for (revision, generation, passes) in [(1, 0, true), (1, 1, false), (2, 0, false)] {
        goal.contract_revision = revision;
        let mut candidate = goal.reviews[0].candidate.clone();
        candidate.generation = generation;
        goal.review_candidate = Some(candidate);
        let state = TuiState {
            mirrors: state::SessionMirrors {
                goal: Some(goal.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        let text = super::render::goal_detail_lines(&state)
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
            .collect::<String>();
        assert!(text.contains(if passes {
            "1/1 criteria reviewed as pass"
        } else {
            "0/1 criteria reviewed as pass"
        }));
        assert!(text.contains("evidence: parser output"));
    }
}

#[test]
fn goal_view_renders_objective_limits_and_reason() {
    let mut goal = goal_display();
    goal.status = "blocked".into();
    goal.reason = Some("needs a decision".into());
    let state = TuiState {
        mirrors: state::SessionMirrors {
            goal: Some(goal),
            ..Default::default()
        },
        view: View::Goal { scroll: 0 },
        ..Default::default()
    };
    let lines = super::render::goal_detail_lines(&state);
    let text = lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    for expected in [
        "blocked",
        "ship the release",
        "cut a tag",
        "no network",
        "12/20",
        "needs a decision",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
    }
}

#[test]
fn goal_view_sanitises_persisted_user_text_before_rendering() {
    let mut goal = goal_display();
    // The objective is user input persisted to goal.json and re-read on resume;
    // control sequences must never reach the terminal unfiltered.
    goal.objective = "ship \u{1b}[31mred\u{1b}[0m \u{7}bell".into();
    goal.constraints = vec!["no \u{1b}[2Jclear".into()];
    goal.reason = Some("needs \u{1b}[1minput".into());
    let state = TuiState {
        mirrors: state::SessionMirrors {
            goal: Some(goal),
            ..Default::default()
        },
        view: View::Goal { scroll: 0 },
        ..Default::default()
    };
    let text = super::render::goal_detail_lines(&state)
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!text.contains('\u{1b}'), "escape survived: {text:?}");
    assert!(!text.contains('\u{7}'), "bell survived: {text:?}");
    assert!(text.contains("ship"), "plain text was dropped: {text:?}");
}

/// The terminal parser and the web workbench are tested against one shared
/// fixture, so a command added on one surface cannot be missing on the other.
#[test]
fn slash_command_surface_matches_the_shared_contract() {
    let fixture = include_str!("../slash_commands.json");
    let cases: serde_json::Value = serde_json::from_str(fixture).expect("shared command fixture");
    for case in cases["commands"].as_array().expect("commands array") {
        let input = case["input"].as_str().expect("input");
        let parsed = super::command::parse_slash_command(input);
        if case.get("not_command").and_then(serde_json::Value::as_bool) == Some(true) {
            assert!(parsed.is_ok(), "{input} should parse as prose");
            assert!(parsed.unwrap().is_none(), "{input} is not a command");
            continue;
        }
        if case.get("error").and_then(serde_json::Value::as_bool) == Some(true) {
            assert!(parsed.is_err(), "{input} should be rejected");
            continue;
        }
        let command = parsed
            .unwrap_or_else(|e| panic!("{input} should parse: {e:?}"))
            .unwrap_or_else(|| panic!("{input} should be a command"));
        assert_eq!(
            command_name(&command),
            case["kind"].as_str().unwrap(),
            "{input}"
        );
    }
}

#[test]
fn goal_boundary_cards_render_from_the_structured_payload() {
    let mut state = TuiState::default();
    state.apply(TuiSignal::GoalCard(Box::new(goal_message(
        mink_goal::GoalMessageKind::Draft,
        0,
        Some("add evidence"),
    ))));
    state.apply(TuiSignal::GoalCard(Box::new(goal_message(
        mink_goal::GoalMessageKind::Start,
        1,
        None,
    ))));
    let cards: Vec<_> = state
        .transcript
        .lines
        .iter()
        .filter(|item| item.kind == TranscriptKind::Goal)
        .collect();
    assert_eq!(cards.len(), 2, "each boundary opens one card");

    let draft = goal_card_lines(cards[0], 60);
    assert!(draft.contains("目标草案讨论"), "{draft}");
    assert!(draft.contains("契约 r2"), "{draft}");
    assert!(draft.contains("修改意见：add evidence"), "{draft}");
    assert!(!draft.contains("第 0 轮"), "a draft has no round: {draft}");

    let start = goal_card_lines(cards[1], 60);
    assert!(start.contains("开始目标"), "{start}");
    assert!(start.contains("第 1 轮 · 契约 r2"), "{start}");
    assert!(start.contains("parses fixtures"), "{start}");
    assert!(start.contains("no network"), "{start}");
    // Inline/plain projection carries no expand affordance.
    assert!(!start.contains('▶') && !start.contains('▼'), "{start}");
}

#[test]
fn clicking_a_goal_card_opens_the_goal_view() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.apply(TuiSignal::GoalCard(Box::new(goal_message(
        mink_goal::GoalMessageKind::Start,
        1,
        None,
    ))));
    let backend = TestBackend::new(80, 20);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| render(frame, &mut state, TuiMode::Full))
        .unwrap();

    let target = state
        .viewport
        .click_map
        .iter()
        .find(|target| target.action == crate::tui::state::ClickAction::OpenGoal)
        .expect("the goal card registers a click target");
    let row = state.viewport.content_y + target.start_row as u16;
    handle_event(
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1,
            row,
            modifiers: KeyModifiers::NONE,
        }),
        &mut state,
        &tx,
    );
    assert!(
        matches!(state.view, View::Goal { scroll: 0 }),
        "{:?}",
        state.view
    );
}

#[test]
fn goal_card_keyboard_collapses_the_newest_card_and_opens_the_detail() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.apply(TuiSignal::GoalCard(Box::new(goal_message(
        mink_goal::GoalMessageKind::Start,
        1,
        None,
    ))));
    let index = state.transcript.lines.len() - 1;
    assert!(!state.transcript.lines[index].collapsed);

    let collapse = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
    assert!(!handle_event(Event::Key(collapse), &mut state, &tx));
    assert!(
        state.transcript.lines[index].collapsed,
        "Ctrl+O folds the newest card"
    );
    assert!(matches!(state.view, View::Main));

    let open = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
    assert!(!handle_event(Event::Key(open), &mut state, &tx));
    assert!(
        matches!(state.view, View::Goal { scroll: 0 }),
        "{:?}",
        state.view
    );
}

#[test]
fn inline_goal_card_output_is_stable_across_renders() {
    let mut item = TranscriptItem::goal_card(goal_message(
        mink_goal::GoalMessageKind::Continuation,
        3,
        None,
    ));
    let first = goal_card_lines(&item, 50);
    let second = goal_card_lines(&item, 50);
    assert_eq!(first, second, "repeat renders must be byte-identical");
    assert!(first.contains("继续执行目标"), "{first}");
    assert!(first.contains("第 3 轮 · 契约 r2"), "{first}");
    assert!(!first.contains('▶') && !first.contains('▼'), "{first}");

    // The Inline projection never mints a second item for the same render.
    let mut state = TuiState::default();
    state.apply(TuiSignal::GoalCard(Box::new(
        item.goal_message.take().unwrap(),
    )));
    let before = state.transcript.lines.len();
    let _ = goal_card_lines(&state.transcript.lines[0], 50);
    let _ = goal_card_lines(&state.transcript.lines[0], 50);
    assert_eq!(state.transcript.lines.len(), before);
}

#[test]
fn goal_card_fold_and_unfold_render_the_screen_marker() {
    let mut state = TuiState::default();
    state.apply(TuiSignal::GoalCard(Box::new(goal_message(
        mink_goal::GoalMessageKind::Start,
        1,
        None,
    ))));
    let backend = TestBackend::new(80, 20);
    let mut terminal = Terminal::new(backend).unwrap();
    // Buffer-wide CJK cells carry a trailing blank cell; strip spaces so the
    // assertions read the glyphs that were rendered.
    let screen = |terminal: &Terminal<TestBackend>| -> String {
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
            .replace(' ', "")
    };
    terminal
        .draw(|frame| render(frame, &mut state, TuiMode::Full))
        .unwrap();
    assert!(
        screen(&terminal).contains('▼'),
        "expanded marker missing: {:?}",
        screen(&terminal)
    );
    assert!(
        screen(&terminal).contains("开始目标"),
        "boundary label missing: {:?}",
        screen(&terminal)
    );

    let index = state.transcript.lines.len() - 1;
    state.transcript.lines[index].toggle_collapsed();
    state.invalidate_item(index);
    terminal
        .draw(|frame| render(frame, &mut state, TuiMode::Full))
        .unwrap();
    assert!(screen(&terminal).contains('▶'), "folded marker missing");
    assert!(
        !screen(&terminal).contains("parsesfixtures"),
        "folding must hide the card body: {:?}",
        screen(&terminal)
    );

    state.transcript.lines[index].toggle_collapsed();
    state.invalidate_item(index);
    terminal
        .draw(|frame| render(frame, &mut state, TuiMode::Full))
        .unwrap();
    assert!(screen(&terminal).contains('▼'), "unfolded marker missing");
    assert!(
        screen(&terminal).contains("parsesfixtures"),
        "unfolding must restore the card body: {:?}",
        screen(&terminal)
    );
}

#[test]
fn history_load_adopts_the_goal_mirror_without_overwriting_a_live_one() {
    // The background state reads goal.json; a restored session must show the
    // marker before any GoalUpdated arrives.
    let mut live = TuiState {
        async_load: state::AsyncLoadState {
            loading_history: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let history = TuiState {
        mirrors: state::SessionMirrors {
            goal: Some(goal_display()),
            ..Default::default()
        },
        ..Default::default()
    };
    live.apply_ui_event(crate::tui::state::TuiUiEvent::HistoryLoaded {
        generation: 0,
        state: Box::new(history),
    });
    assert_eq!(
        live.mirrors.goal.as_ref().map(|goal| goal.id.clone()),
        Some("goal-1".to_string())
    );

    // A mirror the runtime already published wins over the disk read.
    let mut paused = goal_display();
    paused.status = "paused".into();
    let mut live = TuiState {
        async_load: state::AsyncLoadState {
            loading_history: true,
            ..Default::default()
        },
        mirrors: state::SessionMirrors {
            goal: Some(paused),
            ..Default::default()
        },
        ..Default::default()
    };
    let history = TuiState {
        mirrors: state::SessionMirrors {
            goal: Some(goal_display()),
            ..Default::default()
        },
        ..Default::default()
    };
    live.apply_ui_event(crate::tui::state::TuiUiEvent::HistoryLoaded {
        generation: 0,
        state: Box::new(history),
    });
    assert_eq!(
        live.mirrors.goal.as_ref().map(|goal| goal.status.clone()),
        Some("paused".to_string())
    );
}

#[test]
fn live_goal_card_kinds_render_on_screen() {
    let mut state = TuiState::default();
    for (kind, iteration, feedback) in [
        (
            mink_goal::GoalMessageKind::Draft,
            0,
            Some("add the fixture"),
        ),
        (mink_goal::GoalMessageKind::Start, 1, None),
        (mink_goal::GoalMessageKind::Continuation, 2, None),
    ] {
        state.apply(TuiSignal::GoalCard(Box::new(goal_message(
            kind, iteration, feedback,
        ))));
    }
    let backend = TestBackend::new(80, 40);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| render(frame, &mut state, TuiMode::Full))
        .unwrap();
    let tight = screen_text(&terminal).replace(' ', "");
    assert!(tight.contains("目标草案讨论"), "{tight}");
    assert!(tight.contains("修改意见：addthefixture"), "{tight}");
    assert!(tight.contains("开始目标"), "{tight}");
    assert!(tight.contains("第1轮·契约r2"), "{tight}");
    assert!(tight.contains("继续执行目标"), "{tight}");
    assert!(tight.contains("第2轮·契约r2"), "{tight}");
    assert!(!tight.contains("第0轮"), "a draft has no round: {tight}");
}

#[test]
fn session_fixture_restores_goal_cards_and_never_echoes_internal_rows() {
    let directory = temp_session_dir("session");
    let rows = vec![
        serde_json::json!({"role":"user","content":"please do the thing"}),
        serde_json::json!({"role":"assistant","content":[{"type":"text","text":"working on it"}]}),
        serde_json::json!({"role":"user","content":"use the fixture","_mink":{"guidance":true,"input_id":"i1"}}),
        // Runtime-internal families, exactly as core writes them.
        serde_json::json!({
            "role":"user",
            "content":"This is a runtime-generated checkpoint replacing an earlier span of the conversation; it may be a model summary or a lossy excerpt.\n\n<compacted-summary>\nold history\n</compacted-summary>",
            "internal": true
        }),
        serde_json::json!({
            "role":"user",
            "content":"<todo-sync revision=\"3\">\nThe persisted todo state is newer than the active conversation.\n</todo-sync>\n\n<current-todos>\n- do it\n</current-todos>",
            "_mink":{"todo_revision":3,"todo_state_kind":"sync"}
        }),
        serde_json::json!({
            "role":"user",
            "content":"Plan confirmed transition",
            "internal": true,
            "_mink":{"plan_transaction_id":"tx-1"}
        }),
        goal_boundary_row(
            "draft",
            0,
            Some("add the fixture"),
            "<goal-draft>\nFeedback: add the fixture\n</goal-draft>",
        ),
        goal_boundary_row(
            "start",
            1,
            None,
            "<current-goal>\nGoal ID: goal-1\nRound: 1/20\n</current-goal>",
        ),
        goal_boundary_row(
            "continuation",
            2,
            None,
            "<current-goal>\nGoal ID: goal-1\nRound: 2/20\n</current-goal>",
        ),
        serde_json::json!({
            "role":"user",
            "content":"<goal-review>host submission prompt</goal-review>",
            "_mink":{"internal":true,"source":"goal_adjudication","candidate":{"goal_id":"goal-1"}}
        }),
        serde_json::json!({
            "role":"user",
            "content":"<current-goal>\nGoal ID: goal-1\nState: ended\n</current-goal>",
            "_mink":{"internal":true,"goal_id":"goal-1","goal_revision":9,"goal_state_kind":"ended"}
        }),
        serde_json::json!({
            "role":"user",
            "content":"<current-goal>\nGoal ID: goal-1\nState: contract\n</current-goal>",
            "_mink":{"internal":true,"goal_id":"goal-1","goal_revision":9,"goal_state_kind":"contract"}
        }),
    ];
    let conversation = rows
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(directory.join("conversation.jsonl"), conversation).unwrap();
    std::fs::write(directory.join("events.jsonl"), "").unwrap();

    let items = crate::tui::replay::load_session(&directory.join("events.jsonl"));
    let mut state = TuiState {
        transcript: state::TranscriptState {
            lines: items,
            ..Default::default()
        },
        ..Default::default()
    };
    let backend = TestBackend::new(80, 60);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| render(frame, &mut state, TuiMode::Full))
        .unwrap();
    let raw = screen_text(&terminal);
    let tight = raw.replace(' ', "");
    let _ = std::fs::remove_dir_all(&directory);

    // Internal rows are never echoed as user prose.
    for payload in [
        "<current-goal>",
        "<compacted-summary>",
        "<current-todos>",
        "<todo-sync",
        "<goal-draft>",
        "<goal-review>",
    ] {
        assert!(!raw.contains(payload), "{payload} leaked: {raw}");
    }
    // Human rows and guidance keep their distinct presentation.
    assert!(raw.contains("┃ #1  please do the thing"), "{raw}");
    assert!(raw.contains("[Added to context] use the fixture"), "{raw}");

    // All three boundary kinds render as cards from the structured payload.
    assert!(tight.contains("目标草案讨论"), "{tight}");
    assert!(tight.contains("修改意见：addthefixture"), "{tight}");
    assert!(tight.contains("开始目标"), "{tight}");
    assert!(tight.contains("第1轮·契约r3"), "{tight}");
    assert!(tight.contains("继续执行目标"), "{tight}");
    assert!(tight.contains("第2轮·契约r4"), "{tight}");
    assert!(!tight.contains("第0轮"), "a draft has no round: {tight}");
    // The terminal facts row renders with the structured identity.
    assert!(raw.contains("Goal goal-1 ended (revision 9)"), "{raw}");

    let cards: Vec<_> = state
        .transcript
        .lines
        .iter()
        .filter(|item| item.kind == TranscriptKind::Goal)
        .collect();
    assert_eq!(cards.len(), 3, "one card per boundary row");
    let kinds: Vec<_> = cards
        .iter()
        .map(|item| item.goal_message.as_ref().expect("structured payload").kind)
        .collect();
    assert_eq!(
        kinds,
        vec![
            mink_goal::GoalMessageKind::Draft,
            mink_goal::GoalMessageKind::Start,
            mink_goal::GoalMessageKind::Continuation
        ]
    );
}

#[test]
fn status_bar_shows_completion_basis_even_with_remaining_turns() {
    let mut state = TuiState::default();
    let mut done = goal_display();
    done.status = "completed".into();
    done.phase = "idle".into();
    done.remaining_turns = 8;
    done.completion_basis = Some("verified".into());
    state.mirrors.goal = Some(done);
    let line = build_status_line(&state, 100);
    assert!(
        line.contains("goal:completed verified"),
        "early-completed goal must display completion basis: {line}"
    );
}

#[test]
fn details_panel_includes_goal_and_labels_collapsed_goal_card() {
    let mut state = TuiState {
        mirrors: state::SessionMirrors {
            goal: Some(goal_display()),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut card = TranscriptItem::goal_card(mink_goal::GoalMessage {
        kind: mink_goal::GoalMessageKind::Start,
        goal_id: "g1".into(),
        contract_revision: 1,
        iteration: 1,
        objective: "ship".into(),
        acceptance_criteria: vec![],
        constraints: vec![],
        prior_decision: None,
        feedback: None,
    });
    card.collapsed = true;
    state.push_line(card);

    let actions = panels::detail_actions(&state);
    assert!(
        actions
            .iter()
            .any(|(label, _, action)| label == "Goal" && *action == state::ClickAction::OpenGoal),
        "Goal entry must be listed in /details: {actions:?}"
    );
    assert!(
        actions.iter().any(|(label, _, _)| label == "Expand goal"),
        "collapsed goal card must be labeled 'Expand goal', not thinking: {actions:?}"
    );
}

#[test]
fn dual_themes_and_slash_theme_command_switch_palette_and_invalidate_cache() {
    crate::tui::theme::with_test_theme(crate::config::TuiThemeMode::Light, || {
        assert_eq!(
            crate::tui::theme::palette().primary,
            Color::Rgb(37, 99, 235)
        );
        assert_eq!(crate::tui::theme::palette().error, Color::Rgb(220, 38, 38));
    });
    crate::tui::theme::with_test_theme(crate::config::TuiThemeMode::Dark, || {
        assert_eq!(
            crate::tui::theme::palette().primary,
            Color::Rgb(96, 165, 250)
        );
        assert_eq!(
            crate::tui::theme::palette().error,
            Color::Rgb(248, 113, 113)
        );
    });
    // Parallel test isolation: outside `with_test_theme`, active mode stays Auto.
    assert_eq!(crate::tui::theme::palette().primary, Color::Blue);

    // Exercise `/theme` command parsing and cache invalidation cleanly under test theme.
    crate::tui::theme::with_test_theme(crate::config::TuiThemeMode::Auto, || {
        assert_eq!(
            parse_slash_command("/theme").unwrap(),
            Some(SlashCommand::Theme(None))
        );
        assert_eq!(
            parse_slash_command("/theme light").unwrap(),
            Some(SlashCommand::Theme(Some("light".into())))
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = TuiState::default();
        state.cache.rebuild_next = None;
        state.input.buf = "/theme dark".into();
        state.input.cursor = state.input.buf.len();
        assert!(!handle_event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut state,
            &tx,
        ));
        assert!(rx.try_recv().is_err());
        assert_eq!(state.mirrors.theme_mode, crate::config::TuiThemeMode::Dark);
        assert_eq!(state.cache.rebuild_next, Some(0));
        assert!(
            state
                .admission
                .input_notice
                .as_deref()
                .is_some_and(|n| n.contains("dark"))
        );
        assert_eq!(
            crate::tui::theme::current_theme_mode(),
            crate::config::TuiThemeMode::Dark
        );
        assert_eq!(
            std::thread::spawn(crate::tui::theme::current_theme_mode)
                .join()
                .unwrap(),
            crate::config::TuiThemeMode::Auto
        );
    });
}

#[test]
fn forced_light_and_dark_themes_set_a_readable_text_colour() {
    fn relative_luminance(color: Color) -> f32 {
        let Color::Rgb(r, g, b) = color else {
            panic!("forced palettes must use explicit RGB, got {color:?}");
        };
        (0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)) / 255.0
    }

    for mode in [
        crate::config::TuiThemeMode::Light,
        crate::config::TuiThemeMode::Dark,
    ] {
        crate::tui::theme::with_test_theme(mode, || {
            let palette = crate::tui::theme::palette();
            // `Color::Reset` would hand the terminal default foreground to a
            // forced palette, which is unreadable on the opposite background.
            assert_ne!(
                crate::tui::theme::text(),
                Style::default(),
                "forced palette must set an explicit foreground"
            );
            // The body background stays the terminal's own.
            assert_eq!(crate::tui::theme::text().bg, None);
            for background in [palette.user_bg, palette.surface_bg, palette.error_bg] {
                let text_colour = palette.text;
                let contrast =
                    (relative_luminance(text_colour) - relative_luminance(background)).abs();
                assert!(
                    contrast > 0.5,
                    "text {text_colour:?} is unreadable on {background:?} (contrast {contrast})"
                );
            }
        });
    }

    // Auto keeps delegating the foreground to the terminal.
    crate::tui::theme::with_test_theme(crate::config::TuiThemeMode::Auto, || {
        assert_eq!(crate::tui::theme::text(), Style::default());
    });
}

#[test]
fn full_v2_header_footer_and_responsive_viewports_render_without_panic() {
    let mut state = TuiState {
        mirrors: state::SessionMirrors {
            model: "deepseek-flash".into(),
            cwd_label: "mink".into(),
            context_strategy: "fork_curator".into(),
            view_generation: 2,
            omitted_spans: 5,
            session_title: Some("calc-audit-check".into()),
            goal: Some(goal_display()),
            ..Default::default()
        },
        ..Default::default()
    };
    state.mirrors.stats.current_context_tokens = 57_000;
    state.mirrors.stats.max_context_tokens = 800_000;
    state.mirrors.stats.total_input_tokens = 10_000;
    state.mirrors.stats.total_cache_read_tokens = 90_000;
    state.mirrors.todos = Some(crate::ui::TodoDisplay {
        revision: 1,
        counts: crate::ui::TodoCountsDisplay {
            pending: 1,
            in_progress: 1,
            completed: 3,
        },
        items: Vec::new(),
        changes: Vec::new(),
    });
    state.push_user_message("> inspect layout".into());

    let header = line_text(&build_top_header_line(&state, 148));
    assert!(header.contains("◆ mink"), "{header}");
    assert!(header.contains("fork_curator"), "{header}");
    assert!(header.contains("gen=2"), "{header}");

    let footer = line_text(&build_full_status_spans(&state, 148));
    assert!(footer.contains("57.0k/800.0k"), "{footer}");
    assert!(footer.contains("Cache 90%"), "{footer}");
    assert!(footer.contains("todo:3/5"), "{footer}");
    assert!(footer.contains("goal:active 12/20"), "{footer}");

    for (w, h) in [(40, 12), (80, 24), (148, 42)] {
        use ratatui::backend::Backend;
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| render(f, &mut state, TuiMode::Full))
            .unwrap();
        let cur = terminal.backend_mut().get_cursor_position().unwrap();
        assert!(cur.x < w && cur.y < h, "cursor out of bounds at {w}x{h}");
    }

    // Verify goal click span on Full 2-line Footer actually opens View::Goal.
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (start, end) = state
        .mirrors
        .status_goal_span
        .expect("goal marker span recorded in Full mode");
    let row = state.mirrors.status_row;
    handle_event(
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: start,
            row,
            modifiers: KeyModifiers::NONE,
        }),
        &mut state,
        &tx,
    );
    assert!(matches!(state.view, View::Goal { scroll: 0 }));
    assert!(start < end);

    // Inline mode keeps 1-line compact bar and omits Top Header.
    state.view = View::Main;
    let mut inline_term = Terminal::with_options(
        TestBackend::new(60, 8),
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Inline(4),
        },
    )
    .unwrap();
    inline_term
        .draw(|f| render(f, &mut state, TuiMode::Inline))
        .unwrap();
    assert!(!screen_text(&inline_term).contains("fork_curator"));
}

#[test]
fn turns_loader_ctrl_p_panel_and_reading_anchor_jump() {
    let dir = unique_test_dir("turns-panel");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("session.json"),
        serde_json::json!({
            "id": "sess-turns",
            "created_at": "2026-12-04T10:00:00Z",
            "updated_at": "2026-12-04T10:05:00Z",
            "cwd": dir.display().to_string()
        })
        .to_string(),
    )
    .unwrap();
    let turns_jsonl = [
        serde_json::json!({
            "version": 1,
            "billing_turn_id": "turn-1",
            "started_at": "2026-12-04T10:00:00Z",
            "completed_at": "2026-12-04T10:00:02Z",
            "elapsed_ms": 1500,
            "status": "ok",
            "user": "first question",
            "assistant": "first answer",
            "tool_call_count": 2,
            "tool_error_count": 0,
            "start_seq": 0,
            "end_seq": 2
        })
        .to_string(),
        serde_json::json!({
            "version": 1,
            "billing_turn_id": "turn-internal",
            "started_at": "2026-12-04T10:00:03Z",
            "completed_at": "2026-12-04T10:00:04Z",
            "elapsed_ms": 500,
            "internal": true,
            "status": "ok",
            "user": "internal",
            "assistant": "ok",
            "tool_call_count": 0,
            "tool_error_count": 0,
            "start_seq": 2,
            "end_seq": 3
        })
        .to_string(),
        serde_json::json!({
            "version": 1,
            "billing_turn_id": "turn-2",
            "started_at": "2026-12-04T10:01:00Z",
            "completed_at": "2026-12-04T10:01:05Z",
            "elapsed_ms": 5000,
            "status": "failed",
            "user": "second task\nmore lines",
            "assistant": "boom",
            "tool_call_count": 3,
            "tool_error_count": 1,
            "start_seq": 3,
            "end_seq": 6
        })
        .to_string(),
    ]
    .join("\n")
        + "\n";
    std::fs::write(dir.join("turns.jsonl"), turns_jsonl).unwrap();

    let usage_jsonl = [serde_json::json!({
        "version": 1,
        "billing_turn_id": "turn-1",
        "request_id": "req-1",
        "kind": "agent",
        "origin_session_id": "sess-turns",
        "model": "deepseek-chat",
        "attempt_count": 1,
        "status": "reported",
        "tokens": {
            "input_tokens": 100,
            "cache_read_tokens": 900,
            "cache_creation_tokens": 0,
            "output_tokens": 50
        },
        "completed_at": "2026-12-04T10:00:02Z"
    })
    .to_string()]
    .join("\n")
        + "\n";
    std::fs::write(dir.join("usage.jsonl"), usage_jsonl).unwrap();

    let events_jsonl = [
        serde_json::json!({
            "type": "runtime_turn_started",
            "turn_id": "turn-2"
        })
        .to_string(),
        serde_json::json!({
            "type": "context_projection",
            "trigger": "tool_budget",
            "outcome": "committed",
            "view_generation": 1,
            "before_tokens": 1000,
            "after_tokens": 600
        })
        .to_string(),
        serde_json::json!({
            "type": "context_projection",
            "trigger": "tool_budget",
            "outcome": "skipped",
            "view_generation": 1,
            "before_tokens": 1000,
            "after_tokens": 100
        })
        .to_string(),
        serde_json::json!({
            "type": "turn_final",
            "billing_turn_id": "turn-2",
            "status": "failed",
            "tool_call_count": 3,
            "tool_error_count": 1,
            "elapsed_ms": 5000,
            "error": null,
            "usage": {
                "request_count": 0,
                "reported_request_count": 0,
                "unreported_request_count": 0,
                "attempt_count": 0,
                "tokens": {
                    "input_tokens": 0,
                    "cache_read_tokens": 0,
                    "cache_creation_tokens": 0,
                    "output_tokens": 0
                }
            }
        })
        .to_string(),
    ]
    .join("\n")
        + "\n";
    std::fs::write(dir.join("events.jsonl"), events_jsonl).unwrap();

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.mirrors.session_dir = dir.clone();
    let idx1 = state.push_user_message("first question".into());
    let first_id = state.transcript.lines[idx1].id;
    let _idx2 = state.push_user_message("second task".into());
    state.viewport.auto_scroll = true;

    // Ctrl+P opens PanelKind::Turns and loads non-internal turns synchronously (ui_tx is None).
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
        &mut state,
        &tx,
    ));
    assert!(matches!(
        state.view,
        View::Panel {
            panel: state::PanelKind::Turns,
            selected: 1,
            ..
        }
    ));
    assert_eq!(state.mirrors.turns_cache.len(), 2);
    assert_eq!(state.mirrors.turns_cache[0].turn_index, 1);
    assert!((state.mirrors.turns_cache[0].cache_hit_pct.unwrap() - 90.0).abs() < 0.1);
    assert_eq!(state.mirrors.turns_cache[1].turn_index, 2);
    assert_eq!(state.mirrors.turns_cache[1].user_preview, "second task");
    assert_eq!(state.mirrors.turns_cache[1].projection_saved_pct, Some(40));

    // Up selects turn #1, Enter jumps via ReadingAnchor and returns to View::Main.
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));
    assert!(matches!(state.view, View::Main));
    assert!(!state.viewport.auto_scroll);
    assert_eq!(
        state.viewport.anchor.as_ref().map(|a| (a.id, a.offset)),
        Some((first_id, 0))
    );

    // Jumping to an out-of-window turn returns cleanly with an explanatory notice.
    assert!(!state.jump_to_turn(99));
    assert!(
        state
            .admission
            .input_notice
            .as_deref()
            .is_some_and(|n| n.contains("#99"))
    );

    // Out-of-window jump for a cached turn includes its preview in input_notice.
    state.transcript.lines.clear();
    assert!(!state.jump_to_turn(2));
    assert!(
        state
            .admission
            .input_notice
            .as_deref()
            .is_some_and(|n| n.contains("#2") && n.contains("second task"))
    );

    // Inline mode must not anchor onto lines already scrolled out into terminal scrollback.
    let mut inline_state = TuiState::default();
    let idx_old = inline_state.push_user_message("old turn".into());
    inline_state.transcript.lines[idx_old].turn_index = Some(1);
    let idx_live = inline_state.push_user_message("live turn".into());
    inline_state.transcript.lines[idx_live].turn_index = Some(2);
    let live_id = inline_state.transcript.lines[idx_live].id;
    inline_state.transcript.inline.committed = idx_live;
    assert!(!inline_state.jump_to_turn(1));
    assert!(inline_state.jump_to_turn(2));
    assert_eq!(
        inline_state.viewport.anchor.as_ref().map(|a| a.id),
        Some(live_id)
    );

    // Shrinking turns_cache via TurnsLoaded clamps selected & scroll on PanelKind::Turns.
    state.view = View::Panel {
        panel: state::PanelKind::Turns,
        scroll: 4,
        selected: 4,
    };
    let generation = state.async_load.turns_generation;
    let first_only = vec![state.mirrors.turns_cache[0].clone()];
    state.apply_ui_event(TuiUiEvent::TurnsLoaded {
        generation,
        turns: first_only,
    });
    assert!(matches!(
        state.view,
        View::Panel {
            panel: state::PanelKind::Turns,
            scroll: 0,
            selected: 0,
        }
    ));

    // Empty session_dir memory fallback strips leading `> ` prefix from user preview.
    let mut mem_state = TuiState::default();
    mem_state.push_user_message("> hello memory fallback".into());
    mem_state.open_turns_panel();
    assert_eq!(mem_state.mirrors.turns_cache.len(), 1);
    assert_eq!(
        mem_state.mirrors.turns_cache[0].user_preview,
        "hello memory fallback"
    );

    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn trace_command_exports_html_and_guards_concurrency() {
    let dir = unique_test_dir("trace-export");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("session.json"),
        serde_json::json!({
            "id": "sess-trace",
            "created_at": "2026-12-04T10:00:00Z",
            "updated_at": "2026-12-04T10:01:00Z",
            "cwd": dir.display().to_string()
        })
        .to_string(),
    )
    .unwrap();

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.mirrors.session_dir = dir.clone();
    state.input.buf = "/trace".into();
    state.input.cursor = state.input.buf.len();

    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));
    assert!(state.input.buf.is_empty());
    let trace_path = dir.join("trace.html");
    assert!(trace_path.is_file(), "trace.html must be written");
    let html = std::fs::read_to_string(&trace_path).unwrap();
    assert!(html.contains("<html") || html.contains("<!DOCTYPE html"));
    assert!(
        state
            .admission
            .input_notice
            .as_deref()
            .is_some_and(|n| n.contains("Trace exported") && n.contains("trace.html"))
    );

    // Concurrent guard refuses duplicate export while in flight.
    state.async_load.trace_export_running = true;
    state.export_trace(false);
    assert_eq!(
        state.admission.input_notice.as_deref(),
        Some("Trace export already running…")
    );

    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn slash_menu_and_turns_panel_render_cleanly_at_80x24_and_40x12() {
    use ratatui::backend::Backend;
    let mut state = TuiState::default();
    state.mirrors.turns_cache.push(state::TurnSummaryEntry {
        turn_index: 1,
        billing_turn_id: "t1".into(),
        user_preview: "inspect compiler warning".into(),
        elapsed_ms: 1200,
        tool_calls: 2,
        tool_errors: 1,
        status: crate::runtime::TurnStatus::Ok,
        cache_hit_pct: Some(85.0),
        projection_saved_pct: Some(30),
    });

    // 1. SlashMenu overlay
    state.input.buf = "/t".into();
    state.input.cursor = 2;
    state.overlay = Some(ActiveOverlay::SlashMenu(state::SlashMenuState::open("/t")));
    for (w, h) in [(80, 24), (40, 12)] {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| render(f, &mut state, TuiMode::Full))
            .unwrap();
        let cur = terminal.backend_mut().get_cursor_position().unwrap();
        assert!(cur.x < w && cur.y < h);
        let text = screen_text(&terminal);
        assert!(text.contains("/turns"), "missing /turns at {w}x{h}: {text}");
    }

    // 2. Turns panel
    state.overlay = None;
    state.view = View::Panel {
        panel: state::PanelKind::Turns,
        scroll: 0,
        selected: 0,
    };
    for (w, h) in [(80, 24), (40, 12)] {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| render(f, &mut state, TuiMode::Full))
            .unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("#1"), "missing turn entry at {w}x{h}: {text}");
    }
}

#[test]
fn sidebar_ctrl_b_toggles_on_wide_screen_auto_hides_narrow_and_preserves_reading_anchor() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    let idx1 = state.push_user_message("anchor turn".into());
    let anchor_id = state.transcript.lines[idx1].id;
    for i in 0..30 {
        state.push_line(TranscriptItem::new(
            format!("response filler line {i} with enough words to reflow cleanly"),
            TranscriptKind::Text,
        ));
    }
    state.viewport.auto_scroll = false;
    state.viewport.anchor = Some(state::ReadingAnchor {
        id: anchor_id,
        offset: 0,
    });

    // Wide screen (148x42), sidebar initially closed.
    let mut wide = Terminal::new(TestBackend::new(148, 42)).unwrap();
    wide.draw(|f| render(f, &mut state, TuiMode::Full)).unwrap();
    let full_width = state.viewport.width;
    assert!(state.sidebar.area.is_none());

    // Ctrl+B opens sidebar and shrinks main viewport width while preserving ReadingAnchor.
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        &mut state,
        &tx,
    ));
    assert!(state.sidebar.open);
    wide.draw(|f| render(f, &mut state, TuiMode::Full)).unwrap();
    let sidebar_area = state.sidebar.area.expect("sidebar visible at 148x42");
    assert!((34..=42).contains(&sidebar_area.width));
    assert!(state.viewport.width < full_width);
    assert!(state.viewport.width >= 78);
    assert_eq!(
        state.viewport.anchor.as_ref().map(|a| a.id),
        Some(anchor_id)
    );

    // Inline mode never renders the sidebar even when wide and sidebar.open == true.
    let mut inline_wide = Terminal::with_options(
        TestBackend::new(148, 42),
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Inline(10),
        },
    )
    .unwrap();
    inline_wide
        .draw(|f| render(f, &mut state, TuiMode::Inline))
        .unwrap();
    assert!(state.sidebar.area.is_none());

    // Shrinking below 120 cols auto-hides the sidebar without clearing sidebar.open.
    let mut medium = Terminal::new(TestBackend::new(100, 30)).unwrap();
    medium
        .draw(|f| render(f, &mut state, TuiMode::Full))
        .unwrap();
    assert!(state.sidebar.area.is_none());
    assert!(state.sidebar.open);

    // Widening back >= 120 restores it automatically.
    wide.draw(|f| render(f, &mut state, TuiMode::Full)).unwrap();
    assert!(state.sidebar.area.is_some());

    // Pressing Ctrl+B at width < 120 sets an explanatory notice without flipping open.
    let mut narrow = Terminal::new(TestBackend::new(80, 24)).unwrap();
    narrow
        .draw(|f| render(f, &mut state, TuiMode::Full))
        .unwrap();
    handle_event(
        Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        &mut state,
        &tx,
    );
    assert!(
        state
            .admission
            .input_notice
            .as_deref()
            .is_some_and(|n| n.contains("120"))
    );
    assert!(state.sidebar.open);

    // Wide-screen Inline mode: Ctrl+B refuses with notice and keeps sidebar closed;
    // Ctrl+P falls back to full-screen PanelKind::Turns rather than silently opening hidden sidebar.
    let mut inline_state = TuiState::default();
    inline_state.push_user_message("inline turn".into());
    inline_wide
        .draw(|f| render(f, &mut inline_state, TuiMode::Inline))
        .unwrap();
    assert_eq!(inline_state.viewport.terminal_width, 148);
    crate::tui::input::handle_event_for_mode(
        Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        &mut inline_state,
        &tx,
        TuiMode::Inline,
    );
    assert!(!inline_state.sidebar.open);
    assert!(
        inline_state
            .admission
            .input_notice
            .as_deref()
            .is_some_and(|n| n.contains("full TUI mode"))
    );
    crate::tui::input::handle_event_for_mode(
        Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
        &mut inline_state,
        &tx,
        TuiMode::Inline,
    );
    assert!(!inline_state.sidebar.open);
    assert!(matches!(
        inline_state.view,
        View::Panel {
            panel: state::PanelKind::Turns,
            ..
        }
    ));
}

#[test]
fn sidebar_tab_clicks_wheel_scroll_and_turn_jump() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.mirrors.plan = Some(crate::ui::PlanDisplay {
        transition: crate::ui::PlanTransitionDisplay::Confirmed,
        content: Some("1. Verify sidebar plan rendering".into()),
    });
    state.mirrors.todos = Some(crate::ui::TodoDisplay {
        revision: 2,
        counts: crate::ui::TodoCountsDisplay {
            pending: 1,
            in_progress: 1,
            completed: 0,
        },
        items: vec![crate::ui::TodoItemDisplay {
            id: "t1".into(),
            content: "Render todos tab".into(),
            status: crate::ui::TodoStatusDisplay::InProgress,
        }],
        changes: Vec::new(),
    });
    let mut last_id = 0;
    for i in 1..=25usize {
        let idx = state.push_user_message(format!("turn message {i}"));
        if i == 25 {
            last_id = state.transcript.lines[idx].id;
        }
        state.mirrors.turns_cache.push(state::TurnSummaryEntry {
            turn_index: i,
            billing_turn_id: format!("turn-{i}"),
            user_preview: format!("turn message {i}"),
            elapsed_ms: 500,
            tool_calls: 1,
            tool_errors: 0,
            status: crate::runtime::TurnStatus::Ok,
            cache_hit_pct: Some(92.0),
            projection_saved_pct: None,
        });
    }

    let mut term = Terminal::new(TestBackend::new(148, 42)).unwrap();
    term.draw(|f| render(f, &mut state, TuiMode::Full)).unwrap();
    assert!(state.sidebar.area.is_none());

    // Ctrl+P on wide screen opens sidebar Turns tab directly and scrolls to the latest turn.
    handle_event(
        Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
        &mut state,
        &tx,
    );
    assert!(matches!(state.view, View::Main));
    assert!(state.sidebar.open);
    assert_eq!(state.sidebar.tab, state::InspectorTab::Turns);

    term.draw(|f| render(f, &mut state, TuiMode::Full)).unwrap();
    let sidebar_area = state.sidebar.area.expect("sidebar rendered");
    assert_eq!(state.sidebar.tab_spans.len(), 4);
    assert!(!state.sidebar.turn_rows.is_empty());
    assert!(state.sidebar.max_scroll > 0);
    assert_eq!(state.sidebar.scroll, state.sidebar.max_scroll);
    assert_eq!(
        state.sidebar.turn_rows.last().map(|&(_, idx)| idx),
        Some(25)
    );

    // Wheel scroll up inside sidebar moves sidebar.scroll up without disturbing auto_scroll.
    assert!(state.viewport.auto_scroll);
    let initial_scroll = state.sidebar.scroll;
    handle_event(
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: sidebar_area.x + 2,
            row: sidebar_area.y + 4,
            modifiers: KeyModifiers::NONE,
        }),
        &mut state,
        &tx,
    );
    assert!(state.sidebar.scroll < initial_scroll);
    assert!(state.viewport.auto_scroll);

    handle_event(
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: sidebar_area.x + 2,
            row: sidebar_area.y + 4,
            modifiers: KeyModifiers::NONE,
        }),
        &mut state,
        &tx,
    );
    assert_eq!(state.sidebar.scroll, initial_scroll);

    // Click latest turn row (#25) -> jumps main viewport via ReadingAnchor to turn #25.
    let &(row_y, clicked_turn) = state.sidebar.turn_rows.last().unwrap();
    assert_eq!(clicked_turn, 25);
    handle_event(
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: sidebar_area.x + 2,
            row: row_y,
            modifiers: KeyModifiers::NONE,
        }),
        &mut state,
        &tx,
    );
    assert!(!state.viewport.auto_scroll);
    assert_eq!(
        state.viewport.anchor.as_ref().map(|a| (a.id, a.offset)),
        Some((last_id, 0))
    );

    // Click Todos, Plan, Status tabs and verify content switches.
    for (expected_tab, needle) in [
        (state::InspectorTab::Todos, "Render todos tab"),
        (state::InspectorTab::Plan, "Verify sidebar plan rendering"),
        (state::InspectorTab::Status, "Model:"),
    ] {
        let (start, _end, _) = state
            .sidebar
            .tab_spans
            .iter()
            .copied()
            .find(|(_, _, tab)| *tab == expected_tab)
            .expect("tab span");
        handle_event(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: start,
                row: sidebar_area.y,
                modifiers: KeyModifiers::NONE,
            }),
            &mut state,
            &tx,
        );
        assert_eq!(state.sidebar.tab, expected_tab);
        term.draw(|f| render(f, &mut state, TuiMode::Full)).unwrap();
        assert!(screen_text(&term).contains(needle), "missing {needle}");
    }

    // BackTab cycles back to Turns.
    handle_event(
        Event::Key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)),
        &mut state,
        &tx,
    );
    assert_eq!(state.sidebar.tab, state::InspectorTab::Turns);
}

#[test]
fn status_panel_and_sidebar_status_tab_render_readable_plan_and_todo_summaries() {
    let mut state = TuiState::default();
    state.mirrors.plan = Some(crate::ui::PlanDisplay {
        transition: crate::ui::PlanTransitionDisplay::DraftSaved,
        content: Some("1. verify status panel".into()),
    });
    state.mirrors.todos = Some(crate::ui::TodoDisplay {
        revision: 3,
        counts: crate::ui::TodoCountsDisplay {
            pending: 1,
            in_progress: 1,
            completed: 2,
        },
        items: Vec::new(),
        changes: Vec::new(),
    });

    let text = panels::panel_lines(&state, state::PanelKind::Status, 0)
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    for leak in [
        "Some(",
        "TodoCountsDisplay",
        "PlanTransitionDisplay",
        "DraftSaved",
    ] {
        assert!(!text.contains(leak), "status panel leaked {leak}: {text}");
    }
    assert!(
        text.contains("Plan: Plan draft · awaiting confirmation"),
        "{text}"
    );
    assert!(
        text.contains("Todos: r3 · 1 active · 1 pending · 2 completed"),
        "{text}"
    );

    // The narrow sidebar Status tab reuses the same lines.
    state.sidebar.open = true;
    state.sidebar.tab = state::InspectorTab::Status;
    let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
    terminal
        .draw(|f| render(f, &mut state, TuiMode::Full))
        .unwrap();
    let screen = screen_text(&terminal);
    for leak in ["Some(", "TodoCountsDisplay", "PlanTransitionDisplay"] {
        assert!(!screen.contains(leak), "sidebar leaked {leak}: {screen}");
    }
    assert!(screen.contains("Plan draft"), "{screen}");
    assert!(screen.contains("1 active"), "{screen}");
}

#[test]
fn inputs_panel_clamps_selection_when_an_input_is_consumed() {
    fn receipt(id: &str) -> crate::runtime::InputReceipt {
        let input = serde_json::json!({
            "request_id": id,
            "text": format!("do {id}"),
            "target_turn_id": null,
            "attachment_ids": [],
        });
        serde_json::from_value(serde_json::json!({
            "input_id": id,
            "revision": 1,
            "turn_id": "turn-1",
            "status": "pending",
            "guidance": false,
            "input": input,
            "original": input,
        }))
        .expect("input receipt")
    }

    let mut state = TuiState::default();
    state.admission.inputs = vec![receipt("a"), receipt("b")];
    state.view = View::Panel {
        panel: state::PanelKind::Inputs,
        scroll: 1,
        selected: 1,
    };
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| render(f, &mut state, TuiMode::Full))
        .unwrap();
    assert!(
        matches!(state.view, View::Panel { selected: 1, .. }),
        "the second input starts selected: {:?}",
        state.view
    );

    // The runtime applies input "b": the list shrinks under the selection.
    state.admission.inputs.pop();
    state.invalidate_detail_resource("panel:Inputs");
    terminal
        .draw(|f| render(f, &mut state, TuiMode::Full))
        .unwrap();
    assert!(
        matches!(
            state.view,
            View::Panel {
                selected: 0,
                scroll: 0,
                ..
            }
        ),
        "selection must stay inside the list: {:?}",
        state.view
    );
    // The surviving row is the selected one, not a silently empty detail.
    let screen = screen_text(&terminal);
    assert!(screen.contains("> a · r1"), "{screen}");
}

#[test]
fn turns_panel_reports_an_unreadable_turn_log_instead_of_an_empty_list() {
    // Invalid UTF-8 makes the turn projection unreadable; line-level JSON
    // damage is skipped by the reader and is not an error.
    let dir = unique_test_dir("turns-corrupt");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("turns.jsonl"), [0xffu8, 0xfe, b'\n']).unwrap();

    let mut state = TuiState::default();
    state.mirrors.session_dir = dir.clone();
    state.open_turns_panel();
    assert!(state.mirrors.turns_cache.is_empty());
    let text = panels::panel_lines(&state, state::PanelKind::Turns, 0)
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Turn history unavailable"), "{text}");
    assert!(!text.contains("No recorded turns yet."), "{text}");

    // The sidebar Turns tab must not claim the session has no turns either.
    state.sidebar.open = true;
    state.sidebar.tab = state::InspectorTab::Turns;
    let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
    terminal
        .draw(|f| render(f, &mut state, TuiMode::Full))
        .unwrap();
    let screen = screen_text(&terminal);
    assert!(screen.contains("Turn history unavailable"), "{screen}");
    assert!(!screen.contains("No recorded turns yet."), "{screen}");

    // A session that really has no turns still reads as empty.
    let empty = unique_test_dir("turns-empty");
    std::fs::create_dir_all(&empty).unwrap();
    let mut fresh = TuiState::default();
    fresh.mirrors.session_dir = empty.clone();
    fresh.open_turns_panel();
    let fresh_text = panels::panel_lines(&fresh, state::PanelKind::Turns, 0)
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        fresh_text.contains("No recorded turns yet."),
        "{fresh_text}"
    );

    std::fs::remove_dir_all(dir).ok();
    std::fs::remove_dir_all(empty).ok();
}

#[test]
fn slash_menu_resets_selection_when_the_query_changes() {
    let rows = crate::tui::render::MAX_SLASH_MENU_ROWS;
    let mut menu = state::SlashMenuState::open("/tu");
    menu.move_selection(1, rows);
    assert_eq!(menu.selected, 1);

    // Re-filtering the same query keeps the user's position.
    menu.refresh("/tu");
    assert_eq!(menu.selected, 1);

    // A different query starts from the best match again.
    menu.refresh("/");
    assert_eq!(menu.selected, 0);
    assert_eq!(menu.scroll, 0);

    menu.move_selection(2, rows);
    menu.refresh("/turns");
    assert_eq!(menu.selected, 0);
    assert_eq!(menu.scroll, 0);
    assert_eq!(menu.selected_spec().map(|spec| spec.name), Some("/turns"));
}

#[test]
fn history_load_panic_still_clears_the_loading_flag() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState {
        async_load: state::AsyncLoadState {
            loading_history: true,
            ui_tx: Some(tx.clone()),
            ..Default::default()
        },
        ..Default::default()
    };

    crate::tui::spawn_blocking_work(move || {
        crate::tui::run_history_load(&tx, || panic!("injected history loader panic"));
    });
    let event = recv_ui_event_timeout(&mut rx, std::time::Duration::from_secs(10))
        .expect("a panicking loader must still report back");
    assert!(
        matches!(event, TuiUiEvent::HistoryLoadFailed { .. }),
        "unexpected fallback: {event:?}"
    );
    state.apply_ui_event(event);
    assert!(!state.async_load.loading_history);
    let texts: Vec<&str> = state
        .transcript
        .lines
        .iter()
        .map(|item| item.text.as_str())
        .collect();
    assert!(
        state
            .transcript
            .lines
            .iter()
            .any(|item| item.kind == TranscriptKind::Error
                && item.text.contains("history could not be loaded")),
        "the failure must be visible: {texts:?}"
    );
}

#[test]
fn history_load_success_reports_once_without_a_fallback() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut history = TuiState::default();
    history.push_user_message("restored".into());

    crate::tui::spawn_blocking_work(move || crate::tui::run_history_load(&tx, move || history));
    let event = recv_ui_event_timeout(&mut rx, std::time::Duration::from_secs(10))
        .expect("the loader must report back");
    assert!(
        matches!(event, TuiUiEvent::HistoryLoaded { .. }),
        "unexpected event: {event:?}"
    );
    assert!(
        recv_ui_event_timeout(&mut rx, std::time::Duration::from_millis(100)).is_none(),
        "the unwind fallback must stay disarmed on the normal path"
    );
}

#[test]
fn trace_export_panic_still_clears_the_running_flag() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.async_load.ui_tx = Some(tx.clone());
    state.async_load.trace_export_running = true;

    crate::tui::spawn_blocking_work(move || {
        crate::tui::trace_export::run_trace_export(&tx, || panic!("injected trace export panic"))
    });
    let event = recv_ui_event_timeout(&mut rx, std::time::Duration::from_secs(10))
        .expect("a panicking export must still report back");
    state.apply_ui_event(event);
    assert!(!state.async_load.trace_export_running);
    assert!(
        state
            .admission
            .input_notice
            .as_deref()
            .is_some_and(|notice| notice.contains("Trace export failed")),
        "{:?}",
        state.admission.input_notice
    );
    // The guard is cleared, so a later /trace is accepted again.
    state.mirrors.session_dir = std::path::PathBuf::new();
    state.export_trace(false);
    assert_ne!(
        state.admission.input_notice.as_deref(),
        Some("Trace export already running…")
    );
}

#[test]
fn status_panel_keeps_its_free_scroll_position_across_draws() {
    // Status/Help have no selectable rows: their scroll is a plain line scroll
    // driven by ↑↓/PgUp/PgDn, so a draw must not tie it to `selected`.
    let mut state = TuiState::default();
    state.view = View::Panel {
        panel: state::PanelKind::Status,
        scroll: 3,
        selected: 0,
    };
    let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
    terminal
        .draw(|f| render(f, &mut state, TuiMode::Full))
        .unwrap();
    assert!(
        matches!(
            state.view,
            View::Panel {
                scroll: 3,
                selected: 0,
                ..
            }
        ),
        "status panel scroll must survive a draw: {:?}",
        state.view
    );
}

#[test]
fn selectable_panel_page_down_and_wheel_scroll_survive_the_next_draw() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    for index in 1..=60 {
        state.mirrors.turns_cache.push(state::TurnSummaryEntry {
            turn_index: index,
            billing_turn_id: format!("t{index}"),
            user_preview: format!("task {index}"),
            elapsed_ms: 0,
            tool_calls: 0,
            tool_errors: 0,
            status: crate::runtime::TurnStatus::Ok,
            cache_hit_pct: None,
            projection_saved_pct: None,
        });
    }
    state.view = View::Panel {
        panel: state::PanelKind::Turns,
        scroll: 0,
        selected: 0,
    };
    let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
    terminal
        .draw(|f| render(f, &mut state, TuiMode::Full))
        .unwrap();
    let page = state.mirrors.detail_height.max(1);
    let panel_scroll = |state: &TuiState| match state.view {
        View::Panel { scroll, .. } => scroll,
        _ => panic!("panel view expected: {:?}", state.view),
    };
    assert_eq!(panel_scroll(&state), 0);

    // PgDn pages the panel body independently of the highlighted row.
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));
    assert_eq!(panel_scroll(&state), page);
    terminal
        .draw(|f| render(f, &mut state, TuiMode::Full))
        .unwrap();
    assert_eq!(
        panel_scroll(&state),
        page,
        "a draw must not snap the page scroll back to the selection: {:?}",
        state.view
    );

    // The mouse wheel pages it too.
    assert!(!handle_event(
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 10,
            row: 3,
            modifiers: KeyModifiers::NONE,
        }),
        &mut state,
        &tx,
    ));
    assert_eq!(panel_scroll(&state), page + 3);
    terminal
        .draw(|f| render(f, &mut state, TuiMode::Full))
        .unwrap();
    assert_eq!(
        panel_scroll(&state),
        page + 3,
        "a draw must not snap the wheel scroll back to the selection: {:?}",
        state.view
    );
}

#[test]
fn turns_refresh_panic_reports_a_failure_instead_of_loading_forever() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.async_load.turns_generation = 7;
    state.mirrors.session_dir = unique_test_dir("turns-panic");

    crate::tui::spawn_blocking_work(move || {
        crate::tui::turns::run_turns_load(&tx, 7, || panic!("injected turns loader panic"));
    });
    let event = recv_ui_event_timeout(&mut rx, std::time::Duration::from_secs(5))
        .expect("a panicking turns loader must still report back");
    assert!(
        matches!(event, TuiUiEvent::TurnsLoadFailed { generation: 7, .. }),
        "unexpected fallback: {event:?}"
    );
    state.apply_ui_event(event);
    let text = panels::panel_lines(&state, state::PanelKind::Turns, 0)
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Turn history unavailable"), "{text}");
    assert!(!text.contains("Loading session turns…"), "{text}");
}

#[test]
fn artifact_and_sub_agent_readers_replace_loading_on_panic() {
    // Artifact detail: the `Loading…` placeholder must be replaced.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.async_load.artifact_generation = 3;
    state.view = View::Artifact { scroll: 0 };
    state.mirrors.artifact_detail = Some(state::ArtifactDetail {
        id: "a1".into(),
        content: "Loading…".into(),
        truncated: false,
    });
    crate::tui::spawn_blocking_work(move || {
        state::run_artifact_read(&tx, 3, "a1", |_| panic!("injected artifact reader panic"));
    });
    let event = recv_ui_event_timeout(&mut rx, std::time::Duration::from_secs(5))
        .expect("a panicking artifact reader must still report back");
    state.apply_ui_event(event);
    let detail = state
        .mirrors
        .artifact_detail
        .as_ref()
        .expect("artifact detail");
    assert!(detail.content.contains("panicked"), "{}", detail.content);

    // Sub-agent detail: same contract.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.async_load.sub_detail_generation = 5;
    state.view = View::SubAgentDetail {
        session_id: "s1".into(),
        scroll: 0,
    };
    crate::tui::spawn_blocking_work(move || {
        state::run_sub_agent_read(&tx, 5, "s1", |_| panic!("injected sub-agent reader panic"));
    });
    let event = recv_ui_event_timeout(&mut rx, std::time::Duration::from_secs(5))
        .expect("a panicking sub-agent reader must still report back");
    state.apply_ui_event(event);
    let (_, detail) = state
        .mirrors
        .restored_sub_detail
        .as_ref()
        .expect("sub-agent detail");
    assert!(detail.text.contains("panicked"), "{}", detail.text);
}

#[test]
fn background_readers_report_once_on_the_normal_path() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    crate::tui::spawn_blocking_work(move || {
        state::run_artifact_read(&tx, 1, "a1", |id| {
            Ok(state::ArtifactDetail {
                id: id.to_string(),
                content: "body".into(),
                truncated: false,
            })
        });
        state::run_sub_agent_read(&tx, 2, "s1", |_| {
            Ok(state::SubAgentDetail {
                thinking: String::new(),
                text: "done".into(),
            })
        });
        crate::tui::turns::run_turns_load(&tx, 3, || Ok(Vec::new()));
    });
    let mut seen = Vec::new();
    for _ in 0..3 {
        let event = recv_ui_event_timeout(&mut rx, std::time::Duration::from_secs(5))
            .expect("every reader must report back");
        seen.push(format!("{event:?}"));
    }
    assert_eq!(
        seen,
        vec!["ArtifactReady", "SubAgentReady", "TurnsLoaded"],
        "unexpected events: {seen:?}"
    );
    assert!(
        recv_ui_event_timeout(&mut rx, std::time::Duration::from_millis(100)).is_none(),
        "the unwind fallback must stay disarmed on the normal path"
    );
}

#[test]
fn theme_switch_clears_transcript_cached_lines_and_sets_surface_fg_canvas_bg() {
    crate::tui::theme::with_test_theme(crate::config::TuiThemeMode::Light, || {
        let surface = crate::tui::theme::surface();
        let canvas = crate::tui::theme::canvas();
        assert_eq!(surface.fg, Some(crate::tui::theme::palette().text));
        assert_eq!(surface.bg, Some(crate::tui::theme::palette().surface_bg));
        assert_eq!(canvas.fg, Some(crate::tui::theme::palette().text));
        assert_eq!(canvas.bg, Some(crate::tui::theme::palette().canvas_bg));
    });

    crate::tui::theme::with_test_theme(crate::config::TuiThemeMode::Auto, || {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = TuiState::default();
        state.push_line(TranscriptItem::new(
            "hello".into(),
            TranscriptKind::StreamText,
        ));
        state.transcript.lines[0].cached_lines = Some(vec![Line::from("stale")]);
        state.transcript.lines[0].cached_width = 80;
        state.input.buf = "/theme light".into();
        state.input.cursor = state.input.buf.len();
        assert!(!handle_event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut state,
            &tx,
        ));
        assert!(state.transcript.lines[0].cached_lines.is_none());
        assert_eq!(state.transcript.lines[0].cached_width, 0);
        assert_eq!(
            crate::tui::theme::current_theme_mode(),
            crate::config::TuiThemeMode::Light
        );
    });
}

#[test]
fn slash_menu_ranks_exact_match_first_and_ignores_stale_overlay_or_picker() {
    let matches = crate::tui::command::filter_slash_commands("/goal");
    assert_eq!(matches.first().map(|s| s.name), Some("/goal"));

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.async_load.picker_generation = 4;
    state.overlay = Some(state::ActiveOverlay::SlashMenu(
        state::SlashMenuState::open("/goal"),
    ));
    state.apply_ui_event(TuiUiEvent::FilePickerReady {
        generation: 4,
        picker: crate::tui::file_picker::FilePickerState::open_with_candidates("", 0, Vec::new()),
    });
    assert!(matches!(
        state.overlay,
        Some(state::ActiveOverlay::SlashMenu(_))
    ));

    state.view = View::Panel {
        panel: state::PanelKind::Help,
        scroll: 0,
        selected: 0,
    };
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
        &mut state,
        &tx,
    ));

    state.apply_ui_event(TuiUiEvent::TraceExported(Ok((
        std::path::PathBuf::from("/tmp/bad\x1b[31m.html"),
        false,
    ))));
    let notice = state.admission.input_notice.as_deref().unwrap();
    assert!(!notice.contains('\x1b'));
    assert!(notice.contains("/tmp/bad.html"));
}

#[test]
fn turns_loading_flag_distinguishes_loading_from_empty_session() {
    let mut state = TuiState::default();
    state.async_load.turns_loading = true;
    let loading_text = panels::panel_lines(&state, state::PanelKind::Turns, 0)
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(loading_text.contains("Loading session turns…"));

    state.apply_ui_event(TuiUiEvent::TurnsLoaded {
        generation: 0,
        turns: Vec::new(),
    });
    assert!(!state.async_load.turns_loading);
    let empty_text = panels::panel_lines(&state, state::PanelKind::Turns, 0)
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(empty_text.contains("No recorded turns yet."));
    assert!(!empty_text.contains("Loading session turns…"));
}
