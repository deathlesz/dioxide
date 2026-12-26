use std::path::PathBuf;

use dx_core::event::{AgentEvent, ProcessState};
use dx_core::tool::ToolStatus;
use dx_core::usage::{Decimal, Total};
use dx_core::{ChildStatus, TaskState, TurnFinishReason};
use dx_tui::bridge::UiControl;
use dx_tui::state::{AppState, Entry, Header};
use dx_tui::ui::{TranscriptLayout, render};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

fn state() -> AppState {
    AppState::new(Header {
        model: "openrouter/test-model".to_owned(),
        mode: dx_core::policy::Mode::Coding,
        session_id: "session-1".to_owned(),
        project_root: PathBuf::from("/work/project"),
        launch_dir: PathBuf::from("/work/project/sub"),
        version: "0.1.0".to_owned(),
        branch: Some("main".to_owned()),
    })
}

fn draw(app: &mut AppState, width: u16, height: u16) -> String {
    let mut layout = TranscriptLayout::default();

    draw_with_layout(app, &mut layout, width, height)
}

fn draw_with_layout(
    app: &mut AppState,
    layout: &mut TranscriptLayout,
    width: u16,
    height: u16,
) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");

    terminal
        .draw(|frame| render(frame, app, layout))
        .expect("draw succeeds");

    let buffer = terminal.backend().buffer();
    let mut screen = String::new();

    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            let symbol = buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" ");

            screen.push_str(symbol);
        }

        screen.push('\n');
    }

    screen
}

#[test]
fn assistant_text_starts_at_the_five_column_inset() {
    let mut app = state();
    app.transcript.entries = vec![Entry::Assistant("answer starts here".into())];
    let screen = draw(&mut app, 80, 24);
    assert!(
        screen
            .lines()
            .next()
            .unwrap()
            .starts_with("     answer starts here"),
        "{screen}"
    );
}

#[test]
fn a_full_busy_transcript_leaves_one_row_above_the_idle_chrome() {
    let mut app = state();
    app.transcript.entries = (0..30)
        .map(|i| Entry::Assistant(format!("answer {i}")))
        .collect();
    app.apply_event(AgentEvent::TurnStarted { turn: 1 });

    let screen = draw(&mut app, 80, 24);
    let rows: Vec<_> = screen.lines().collect();
    let composer = rows
        .iter()
        .position(|row| row.trim_start().starts_with('┃'))
        .unwrap();
    assert!(rows[composer - 1].trim().is_empty(), "{screen}");
    assert!(rows[composer - 2].contains("… · "), "{screen}");
}

#[test]
fn the_sidebar_and_composer_have_a_page_colored_gap() {
    let mut app = state();
    let buffer = draw_buffer_with_layout(&mut app, &mut TranscriptLayout::default(), 110, 24);
    for x in 78..80 {
        for y in 17..24 {
            assert_eq!(Some(buffer.cell((x, y)).unwrap().bg), app.theme.bg);
            assert_eq!(buffer.cell((x, y)).unwrap().symbol(), " ");
        }
    }
    assert_eq!(buffer.cell((80, 18)).unwrap().bg, app.theme.raised);
    assert_eq!(buffer.cell((77, 17)).unwrap().bg, app.theme.raised);
    assert_eq!(buffer.cell((77, 21)).unwrap().symbol(), "▀");
    assert_eq!(buffer.cell((77, 22)).unwrap().symbol(), "s");
    assert!(row_text(&buffer, 22).contains("? commands"));
    assert!(row_text(&buffer, 23).trim().is_empty());

    let narrow = draw_buffer_with_layout(&mut app, &mut TranscriptLayout::default(), 109, 24);
    assert_eq!(narrow.cell((106, 17)).unwrap().bg, app.theme.raised);
    assert_eq!(Some(narrow.cell((108, 17)).unwrap().bg), app.theme.bg);
}

#[test]
fn tool_cards_composer_footer_and_jump_share_horizontal_bounds() {
    for (width, sidebar_visible) in [(120, true), (120, false), (50, true)] {
        let mut app = state();
        app.sidebar_visible = sidebar_visible;
        app.set_input("draft text");
        app.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".into(),
            tool: "bash".into(),
            arguments: json!({ "command": "printf sample" }),
        });
        app.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".into(),
            tool: "bash".into(),
            status: ToolStatus::Ok,
            content: "sample".into(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
        });
        app.transcript
            .entries
            .extend((0..40).map(|i| Entry::Info(format!("line {i}"))));

        let mut layout = TranscriptLayout::default();
        draw_buffer_with_layout(&mut app, &mut layout, width, 24);
        app.scroll_up(app.transcript.max_scroll);
        let buffer = draw_buffer_with_layout(&mut app, &mut layout, width, 24);

        let row_with = |text: &str| {
            (0..buffer.area.height)
                .find(|&y| row_text(&buffer, y).contains(text))
                .unwrap_or_else(|| panic!("missing {text:?}:\n{}", screen_text(&buffer)))
        };
        let symbol_column = |y, symbol| {
            (0..width)
                .find(|&x| buffer.cell((x, y)).unwrap().symbol() == symbol)
                .unwrap_or_else(|| panic!("missing {symbol:?}: {}", row_text(&buffer, y)))
        };
        let card = row_with("$ printf sample");
        let draft = row_with("draft text");
        let footer = row_with("/work/project/sub (main)");
        let left = symbol_column(card, "┃");
        let context = format!("width={width}, sidebar_visible={sidebar_visible}");
        assert_eq!(symbol_column(draft, "┃"), left, "composer: {context}");
        assert_eq!(symbol_column(footer, "/"), left, "footer: {context}");

        let card_right = (left..width)
            .take_while(|&x| buffer.cell((x, card)).unwrap().bg == app.theme.raised)
            .last()
            .expect("raised card band");
        let composer_right = (left..width)
            .rfind(|&x| buffer.cell((x, footer - 1)).unwrap().symbol() == "▀")
            .expect("composer bottom edge");
        assert_eq!(composer_right, card_right, "right edge: {context}");
        assert_eq!(
            symbol_column(row_with("Jump to latest ↓"), "↓"),
            composer_right,
            "jump arrow: {context}"
        );
    }
}

#[test]
fn the_composer_keeps_draft_text_visible_on_extremely_narrow_terminals() {
    for width in 1..=7 {
        let mut app = state();
        app.set_input("x");
        let screen = draw(&mut app, width, 12);
        assert!(screen.contains('x'), "width={width}:\n{screen}");
    }
}

/// Height of the composer block, from its top rail to its bottom edge.
fn composer_block_height(screen: &str) -> usize {
    let rows = screen.lines().collect::<Vec<_>>();
    let top = rows
        .iter()
        .position(|row| row.contains('┃'))
        .expect("composer top rail");
    let bottom = rows
        .iter()
        .rposition(|row| row.contains('▀'))
        .expect("composer bottom edge");

    bottom - top + 1
}

#[test]
fn the_composer_sizes_to_every_draft_line_and_keeps_all_rows_visible() {
    let mut app = state();
    app.set_input("one\ntwo\nthree");

    let screen = draw(&mut app, 60, 24);
    assert_eq!(composer_block_height(&screen), 3 + 4, "{screen}");
    for line in ["one", "two", "three"] {
        assert!(screen.contains(line), "missing {line}:\n{screen}");
    }

    app.input.set_cursor(0);
    let screen = draw(&mut app, 60, 24);
    assert_eq!(composer_block_height(&screen), 3 + 4, "{screen}");
    for line in ["one", "two", "three"] {
        assert!(screen.contains(line), "missing {line}:\n{screen}");
    }
}

#[test]
fn a_long_wrapped_draft_caps_at_six_rows_and_scrolls_to_the_caret() {
    let mut app = state();
    app.set_input(format!("START {} END", "x".repeat(400)));

    let screen = draw(&mut app, 40, 24);
    assert_eq!(composer_block_height(&screen), 6 + 4, "{screen}");
    assert!(screen.contains("END"), "{screen}");
    assert!(!screen.contains("START"), "{screen}");

    app.input.set_cursor(0);
    let screen = draw(&mut app, 40, 24);
    assert_eq!(composer_block_height(&screen), 6 + 4, "{screen}");
    assert!(screen.contains("START"), "{screen}");
    assert!(!screen.contains("END"), "{screen}");
}

#[test]
fn hidden_reasoning_keeps_its_header_and_busy_status_stays_in_the_footer() {
    let mut app = state();
    app.apply_event(AgentEvent::TurnStarted { turn: 1 });
    app.apply_event(AgentEvent::ReasoningDelta {
        text: "private thought".into(),
    });
    let mut layout = TranscriptLayout::default();
    let screen = draw_with_layout(&mut app, &mut layout, 80, 24);
    assert!(screen.contains("Thinking"), "{screen}");
    assert!(!screen.contains("private thought"), "{screen}");
    assert!(
        screen
            .trim_end()
            .lines()
            .last()
            .unwrap()
            .contains("esc interrupt"),
        "{screen}"
    );

    let tail = layout.line_text(layout.total_lines() - 1).unwrap();
    assert!(tail.starts_with("     ") && tail.contains("… · "), "{tail}");
    let footer = screen.trim_end().lines().last().unwrap();
    assert!(!footer.contains("/work/project"), "{footer}");

    app.commit_reasoning();
    let screen = draw(&mut app, 80, 24);
    assert!(screen.contains("Thought: "), "{screen}");
    assert!(!screen.contains("private thought"), "{screen}");
}

#[test]
fn a_plan_prompt_band_is_inset_on_both_sides() {
    use dx_core::policy::Mode;

    let mut app = state();
    app.transcript.entries = vec![Entry::User("my plan request".into(), Mode::Plan)];
    let mut layout = TranscriptLayout::default();
    let buffer = draw_buffer_with_layout(&mut app, &mut layout, 80, 24);

    for y in 0..3 {
        for x in 0..80 {
            let cell = buffer.cell((x, y)).unwrap();
            let background = if (2..78).contains(&x) {
                Some(app.theme.raised)
            } else {
                app.theme.bg
            };
            assert_eq!(Some(cell.bg), background, "({x}, {y})");
        }
        let ruler = buffer.cell((2, y)).unwrap();
        assert_eq!(ruler.symbol(), "┃");
        assert_eq!(ruler.fg, app.theme.warning);
    }
    assert!(row_text(&buffer, 1).starts_with("  ┃  my plan request"));
}

#[test]
fn a_measured_inline_result_expands_at_the_label_column() {
    use std::time::Duration;

    let mut app = state();
    app.transcript.entries = vec![Entry::Tool {
        call_id: "read".into(),
        name: "read_file".into(),
        status: "ok".into(),
        title: "notes.txt".into(),
        content: "one detail".into(),
        duration: Some(Duration::from_millis(1300)),
        preview: Default::default(),
        placement: Default::default(),
        images: vec![],
        truncated: false,
    }];
    let collapsed = draw(&mut app, 80, 24);
    assert_eq!(
        collapsed.lines().next().unwrap().trim_end(),
        "     ✓ Read notes.txt · 1.3s"
    );
    assert!(!collapsed.contains("one detail"));
    app.toggle_expanded();
    assert!(
        draw(&mut app, 80, 24)
            .lines()
            .nth(1)
            .unwrap()
            .starts_with("       one detail")
    );
    app.toggle_expanded();
    if let Entry::Tool { status, .. } = &mut app.transcript.entries[0] {
        *status = "error".into();
    }
    let buffer = draw_buffer_with_layout(&mut app, &mut TranscriptLayout::default(), 80, 24);
    assert!(row_text(&buffer, 0).starts_with("     ✗ Read notes.txt"));
    assert_eq!(buffer.cell((5, 0)).unwrap().fg, app.theme.error);
    assert_eq!(buffer.cell((7, 0)).unwrap().fg, app.theme.error);
    assert!(row_text(&buffer, 1).starts_with("       one detail"));
}

#[test]
fn captured_shell_text_is_clean_and_dim() {
    let mut app = state();
    app.transcript.entries = vec![Entry::Tool {
        call_id: "shell".into(),
        name: "bash".into(),
        status: "ok".into(),
        title: "printf green".into(),
        content: "\x1b[32mgreen\x1b[0m\r\n".into(),
        duration: None,
        preview: Default::default(),
        placement: Default::default(),
        images: vec![],
        truncated: true,
    }];
    let buffer = draw_buffer_with_layout(&mut app, &mut TranscriptLayout::default(), 80, 24);
    assert!(row_text(&buffer, 1).starts_with("  ┃  $ printf green"));
    assert_eq!(row_text(&buffer, 2).trim_end(), "  ┃  green");
    assert_eq!(buffer.cell((5, 2)).unwrap().fg, app.theme.dim);
    assert!(row_text(&buffer, 3).starts_with("  ┃  (capture truncated)"));
}

#[test]
fn a_turn_summary_uses_the_friendly_model_name() {
    let mut app = state();
    app.catalog.model_route = Some("opencode-go");
    app.catalog.models = vec![
        dx_tui::bridge::ModelRow::new("deepseek-v4.1-flash", Some("opencode-go".into()))
            .with_name(Some("DeepSeek V4.1 Flash 1214".into())),
    ];
    app.header.model = "deepseek-v4.1-flash".into();
    app.apply_event(AgentEvent::TurnStarted { turn: 1 });
    app.apply_event(AgentEvent::TextCompleted {
        text: "done".into(),
    });
    app.apply_event(AgentEvent::TurnFinished {
        reason: TurnFinishReason::Stop,
        turn: 1,
    });

    let screen = draw(&mut app, 100, 24);

    assert!(
        screen.contains("Coding · DeepSeek V4.1 Flash 1214"),
        "{screen}"
    );
    assert!(!screen.contains("deepseek-v4.1-flash"), "{screen}");
}

#[test]
fn a_turn_summary_reports_duration_and_rate_only_when_available() {
    use dx_core::policy::Mode;
    use std::time::Duration;

    let mut app = state();
    app.transcript.entries = vec![
        Entry::Assistant("done".into()),
        Entry::TurnSummary {
            model: "deepseek-v4.1-flash".into(),
            mode: Mode::Plan,
            duration: Duration::from_millis(4200),
            rate: Some(63.0),
        },
    ];
    assert!(draw(&mut app, 80, 24).contains("     Plan · deepseek-v4.1-flash · 4.2s · 63 tok/s"));

    let mut app = state();
    for turn in 1..=2 {
        app.apply_event(AgentEvent::TurnStarted { turn });
        if turn == 2 {
            app.apply_event(AgentEvent::TextCompleted {
                text: "done without usage".into(),
            });
        }
        app.apply_event(AgentEvent::TurnFinished {
            reason: TurnFinishReason::Stop,
            turn,
        });
        assert!(!draw(&mut app, 80, 24).contains("tok/s"));
        assert_eq!(
            app.transcript
                .entries
                .iter()
                .filter(|entry| matches!(entry, Entry::TurnSummary { rate: None, .. }))
                .count(),
            (turn - 1) as usize
        );
    }
}

#[test]
fn sidebar_has_grouped_usage_and_footer_sheds_secondary_details() {
    use ratatui::style::Modifier;

    let mut app = state();
    app.catalog.context_limit = Some(925_000);
    app.usage.input_tokens = Total::from(35_000);
    app.usage.output_tokens = Total::from(2_040);
    app.usage.context_used = Some(37_040);
    app.usage.cache_hit_rate = Some(0.82);
    app.usage.cost_usd = Total::from(Decimal::parse("0.28").expect("decimal"));
    let buffer = draw_buffer_with_layout(&mut app, &mut TranscriptLayout::default(), 110, 24);
    for (row, expected) in [
        (1, "New session"),
        (3, "Context"),
        (4, "37,040 tokens"),
        (5, "4% used"),
        (6, "$0.28 spent"),
        (8, "Tasks (0)"),
    ] {
        assert!(row_text(&buffer, row).contains(expected));
    }
    assert_eq!(buffer.cell((80, 0)).unwrap().bg, app.theme.raised);
    assert_eq!(Some(buffer.cell((79, 0)).unwrap().bg), app.theme.bg);
    assert!(
        buffer
            .cell((81, 1))
            .unwrap()
            .modifier
            .contains(Modifier::BOLD)
    );
    assert!(row_text(&buffer, 22).contains("$0.28 · ? commands"));

    app.header.branch = Some("long-branch-name".into());
    let screen = draw(&mut app, 60, 24);
    let footer = screen.trim_end().lines().last().unwrap();
    assert!(footer.contains("37.0k (4.0%)"), "{footer}");
    assert!(
        !footer.contains("? commands") && !footer.contains("$0.28"),
        "{footer}"
    );
    assert!(screen.lines().nth_back(2).unwrap().starts_with("  ╹"));
    app.usage.cost_usd = Total::default();
    assert!(!draw(&mut app, 110, 24).contains("spent"));
}

#[test]
fn sidebar_keeps_tasks_in_the_conversation_layout_only_at_wide_and_tall_sizes() {
    let mut app = state();
    app.agents.tasks = (0..40)
        .map(|i| dx_tui::bridge::TaskView {
            id: i.to_string(),
            title: format!("Task {i} 測試"),
            state: if i == 0 {
                TaskState::Completed
            } else {
                TaskState::Pending
            },
            blocked: false,
            deps: Vec::new(),
        })
        .collect();

    for (width, height, expected) in [
        (110, 20, true),
        (109, 20, false),
        (110, 19, false),
        (1, 1, false),
        (110, 20, true),
    ] {
        let screen = draw(&mut app, width, height);
        if expected {
            assert!(screen.contains("○ 1 Task 1 測"), "{screen}");
            assert!(!screen.contains("Task 0"), "{screen}");
            assert!(screen.contains(" more"), "{screen}");
        }
        assert_eq!(
            app.transcript.area.width,
            width - if expected { 30 } else { 0 }
        );
    }

    app.sidebar_visible = false;
    for width in [110, 70, 110] {
        let screen = draw(&mut app, width, 20);
        assert_eq!(app.transcript.area.width, width);
        assert!(!screen.contains("pending · Task"), "{screen}");
    }
}

#[test]
fn the_dashboard_shows_composer_identity_and_a_one_row_footer() {
    let screen = draw(&mut state(), 120, 30);

    assert!(screen.contains("/work/project/sub (main)"), "{screen}");
    assert!(screen.contains("openrouter/test-model"), "{screen}");
    assert!(screen.contains("Coding"), "{screen}");
    assert!(screen.contains("? commands"), "{screen}");
    assert!(!screen.contains("ctrl+o expand"), "{screen}");
    assert!(!screen.contains("↑? ↓?"), "{screen}");
}

#[test]
fn the_composer_uses_friendly_model_and_provider_names() {
    let mut app = state();
    app.catalog.model_route = Some("opencode-go");
    app.catalog.models = vec![
        dx_tui::bridge::ModelRow::new("deepseek-v4.1-flash", Some("opencode-go".into()))
            .with_name(Some("DeepSeek V4.1 Flash 1214".into())),
    ];
    app.header.model = "deepseek-v4.1-flash".into();

    let screen = draw(&mut app, 120, 30);

    assert!(
        screen.contains("Coding · DeepSeek V4.1 Flash 1214 · OpenCode Go"),
        "{screen}"
    );
    assert!(!screen.contains("deepseek-v4.1-flash"), "{screen}");
    assert!(!screen.contains(" · opencode-go"), "{screen}");
}

#[test]
fn a_missing_model_is_named_in_the_composer() {
    let mut app = state();
    app.header.model.clear();
    let screen = draw(&mut app, 120, 30);

    assert!(screen.contains("no model"), "{screen}");
}

#[test]
fn a_narrow_composer_drops_provider_before_eliding_model() {
    let mut app = state();
    app.catalog.model_route = Some("openrouter");
    app.header.model = "openrouter/a-very-long-model-id".into();
    let screen = draw(&mut app, 30, 20);

    let identity = screen
        .lines()
        .find(|row| row.contains("Coding ·"))
        .expect("composer identity");
    assert!(identity.contains("openrouter/a-"), "{identity}");
    assert_eq!(identity.matches("openrouter").count(), 1);
    assert!(identity.contains('…'), "{identity}");
    assert!(!screen.contains("? commands"), "{screen}");
}

#[test]
fn the_usage_line_names_totals_cache_cost_and_context() {
    let mut app = state();

    app.catalog.context_limit = Some(1_000_000);
    // The provider's prompt count already includes the cached tokens, so the
    // cache read has to be a subset of the input: the hit rate is a share of it
    // and the context is that prompt plus the output.
    app.apply_event(AgentEvent::UsageRecorded {
        request_id: "request-1".to_owned(),
        model: "openrouter/test-model".to_owned(),
        agent: "root".to_owned(),
        kind: dx_core::event::UsageKind::Turn,
        input_tokens: Some(143_000),
        output_tokens: Some(1_700),
        cost_usd: Some("0.0031".to_owned()),
        generation_id: None,
        cache_read_tokens: Some(86_400),
        cache_write_tokens: Some(13_600),
        reasoning_tokens: Some(500),
    });

    let screen = draw(&mut app, 120, 30);

    assert!(
        screen
            .trim_end()
            .lines()
            .last()
            .unwrap()
            .contains("↑143k ↓1.7k CH60.4% 144.7k (14.5%) $0.003 · ? commands"),
        "{screen}"
    );
    assert!(!screen.contains("reasoning 500"), "{screen}");
    assert!(!screen.contains("(auto)"), "{screen}");
}

fn record_usage(
    state: &mut AppState,
    index: usize,
    input: Option<u64>,
    output: Option<u64>,
    cost: Option<&str>,
) {
    state.apply_event(AgentEvent::UsageRecorded {
        request_id: format!("request-{index}"),
        model: "openrouter/test-model".to_owned(),
        agent: "root".to_owned(),
        kind: dx_core::event::UsageKind::Turn,
        input_tokens: input,
        output_tokens: output,
        cost_usd: cost.map(str::to_owned),
        generation_id: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        reasoning_tokens: None,
    });
}

#[test]
fn a_partial_usage_total_is_marked_in_the_footer() {
    // A reading the provider left out must make the total partial, never add a
    // silent zero: the footer keeps the exact known part and marks it with a
    // trailing `+`.
    type Reading = (Option<u64>, Option<u64>, Option<&'static str>);

    let cases: [(Vec<Reading>, &str, &str); 5] = [
        (
            vec![
                (Some(100), Some(10), Some("0.25")),
                (Some(50), Some(5), Some("0.5")),
            ],
            "↑150 ↓15",
            "$0.75",
        ),
        (
            vec![(Some(100), Some(10), Some("0.25")), (None, None, None)],
            "↑100+ ↓10+",
            "$0.25+",
        ),
        (vec![(Some(100), Some(10), None)], "↑100 ↓10", ""),
        (
            vec![
                (Some(100), None, Some("0.5")),
                (Some(50), Some(10), Some("0.5")),
            ],
            "↑150 ↓10+",
            "$1.00",
        ),
        (
            // A cost that is not a decimal is unknown, not a zero subtotal.
            vec![
                (Some(100), Some(10), Some("0.25")),
                (Some(50), Some(5), Some("n/a")),
            ],
            "↑150 ↓15",
            "$0.25+",
        ),
    ];

    for (readings, tokens, cost) in cases {
        let mut app = state();

        for (index, (input, output, cost_usd)) in readings.into_iter().enumerate() {
            record_usage(&mut app, index, input, output, cost_usd);
        }

        let screen = draw(&mut app, 120, 30);
        let footer = screen.trim_end().lines().last().expect("footer");
        let partial = tokens.contains('+') || cost.contains('+');

        assert!(footer.contains(tokens), "{tokens} missing from {footer}");
        assert_eq!(footer.contains('+'), partial, "{footer}");

        if cost.is_empty() {
            assert!(!footer.contains('$'), "{footer}");
        } else {
            assert!(footer.contains(cost), "{cost} missing from {footer}");
        }
    }
}

#[test]
fn the_sidebar_marks_a_partial_cost() {
    let mut app = state();

    record_usage(&mut app, 0, Some(1), Some(1), Some("0.25"));
    record_usage(&mut app, 1, Some(1), Some(1), Some("n/a"));

    let screen = draw(&mut app, 110, 24);

    assert!(screen.contains("$0.25+ spent"), "{screen}");
}

#[test]
fn agent_state_never_appears_in_the_footer() {
    let mut app = state();

    app.usage.input_tokens = Total::from(10);
    app.set_status("running Bash");
    let screen = draw(&mut app, 120, 30);

    assert!(!screen.contains("running Bash"), "{screen}");
    assert!(screen.contains("↑10"), "{screen}");
}

#[test]
fn an_unknown_context_renders_as_a_question_mark() {
    let mut app = state();

    app.catalog.context_limit = Some(1_000_000);
    app.usage.context_used = None;

    let screen = draw(&mut app, 120, 30);

    assert!(screen.contains("?/1.0M"), "{screen}");
}

#[test]
fn a_fresh_session_shows_the_banner_and_a_resumed_one_does_not() {
    let mut app = state();

    app.apply_event(UiControl::HistoryRestored {
        entries: Vec::new(),
    });

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("dx v0.1.0"), "{screen}");
    assert!(
        screen.lines().nth(1).unwrap().contains("Breathe out code."),
        "{screen}"
    );
    assert!(!screen.contains("ctrl+o expand tool output"), "{screen}");
    assert!(screen.contains("Breathe out code."), "{screen}");

    let mut resumed = state();

    resumed.apply_event(UiControl::HistoryRestored {
        entries: vec![dx_core::event::HistoryEntry {
            nested_audit: Vec::new(),
            arguments: None,
            role: dx_core::event::HistoryRole::User,
            images: Vec::new(),
            text: "RESTORED-PROMPT".to_owned(),
            tool: None,
            status: None,
            truncated: false,
            call_id: None,
            running: false,
            delivery_id: None,
        }],
    });

    let screen = draw(&mut resumed, 100, 30);

    assert!(screen.contains("RESTORED-PROMPT"), "{screen}");
    assert!(!screen.contains("Breathe out code."), "{screen}");
}

#[test]
fn the_viewport_stays_anchored_when_content_arrives_while_scrolled_up() {
    let mut app = state();
    let mut layout = TranscriptLayout::default();

    app.transcript.entries = (1..=40)
        .map(|index| Entry::Info(format!("line {index:02}")))
        .collect();

    let _ = draw_with_layout(&mut app, &mut layout, 60, 12);

    // Scroll to the top of the transcript.
    app.transcript.scroll = usize::MAX;

    let top = draw_with_layout(&mut app, &mut layout, 60, 12);

    assert!(top.contains("line 01"), "{top}");

    app.transcript
        .entries
        .push(Entry::Info("line 41".to_owned()));

    let after = draw_with_layout(&mut app, &mut layout, 60, 12);

    assert!(after.contains("line 01"), "the viewport moved: {after}");

    // Following the tail still tracks new content.
    app.transcript.scroll = 0;

    let tail = draw_with_layout(&mut app, &mut layout, 60, 12);

    assert!(tail.contains("line 41"), "{tail}");
}

#[test]
fn jump_to_latest_is_only_visible_while_detached() {
    let mut app = state();
    app.transcript
        .entries
        .extend((0..80).map(|i| Entry::Assistant(format!("Line {i}"))));
    let mut layout = TranscriptLayout::default();
    let tail = draw_with_layout(&mut app, &mut layout, 60, 20);
    assert!(!tail.contains("Jump to latest"), "{tail}");
    app.scroll_up(8);
    let detached = draw_with_layout(&mut app, &mut layout, 60, 20);
    assert!(detached.contains("Jump to latest"), "{detached}");
}

#[test]
fn toggling_reasoning_keeps_a_scrolled_viewport_anchored() {
    let mut app = state();
    let mut layout = TranscriptLayout::default();

    app.transcript.entries = (1..=24)
        .map(|index| Entry::Info(format!("line {index:02}")))
        .collect();
    app.transcript.entries.insert(
        6,
        Entry::Reasoning {
            text: "REASONING-ONE\nREASONING-TWO".to_owned(),
            duration: None,
        },
    );

    let _ = draw_with_layout(&mut app, &mut layout, 60, 20);

    let height = app.transcript.height;
    // Put the first row on a committed line *after* the reasoning block, so
    // hiding it really moves the viewport.
    let target = 24;

    app.transcript.scroll = layout
        .total_lines()
        .saturating_sub(height)
        .saturating_sub(target);

    let _ = draw_with_layout(&mut app, &mut layout, 60, 20);

    let top = layout
        .line_text(app.transcript.start)
        .expect("a top line before the toggle");

    assert!(top.contains("line 12"), "{top}");

    let hidden_total = layout.total_lines();

    app.toggle_reasoning();

    let _ = draw_with_layout(&mut app, &mut layout, 60, 20);
    let after_show = layout
        .line_text(app.transcript.start)
        .expect("a top line after showing reasoning");

    assert!(
        layout.total_lines() > hidden_total,
        "the reasoning block did not appear"
    );
    assert_eq!(
        after_show, top,
        "the viewport jumped when reasoning appeared"
    );

    app.toggle_reasoning();

    let _ = draw_with_layout(&mut app, &mut layout, 60, 20);
    let after_hide = layout
        .line_text(app.transcript.start)
        .expect("a top line after hiding reasoning");

    assert_eq!(
        layout.total_lines(),
        hidden_total,
        "the reasoning block did not disappear"
    );
    assert_eq!(
        after_hide, top,
        "the viewport jumped when reasoning disappeared"
    );
}

#[test]
fn plan_mode_is_shown_in_the_composer() {
    let mut app = state();

    app.apply_event(UiControl::ModeChanged {
        mode: dx_core::policy::Mode::Plan,
        previous: None,
    });

    let screen = draw(&mut app, 100, 30);

    assert!(
        screen.lines().nth_back(3).unwrap().contains("Plan ·"),
        "{screen}"
    );
    assert!(
        !screen.trim_end().lines().last().unwrap().contains("Plan"),
        "{screen}"
    );
    assert!(!screen.contains("plan mode"), "{screen}");
    assert!(!screen.contains("plan mode banner"), "{screen}");
}

#[test]
fn renders_streaming_text_and_finished_messages() {
    let mut app = state();

    app.apply_event(AgentEvent::TextDelta {
        text: "streaming reply".to_owned(),
    });

    let screen = draw(&mut app, 80, 24);

    assert!(screen.contains("streaming reply"), "{screen}");

    app.apply_event(AgentEvent::TextCompleted {
        text: "final reply".to_owned(),
    });

    let screen = draw(&mut app, 80, 24);

    assert!(screen.contains("final reply"), "{screen}");
}

#[test]
fn renders_tool_headers_with_status_titles_and_output() {
    let mut app = state();
    app.transcript.expanded = true;

    app.apply_event(AgentEvent::ToolCallStarted {
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "read_file".to_owned(),
        arguments: json!({ "path": "src/lib.rs" }),
    });
    app.apply_event(AgentEvent::ToolResult {
        nested_arguments: None,
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "read_file".to_owned(),
        status: ToolStatus::Ok,
        content: "file contents".to_owned(),
        truncated: true,
        process_id: None,
        images: Vec::new(),
    });

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("✓ Read src/lib.rs"), "{screen}");
    assert!(screen.contains("file contents"), "{screen}");
}

#[test]
fn a_recall_card_shows_the_query_and_no_model_wrapper() {
    let mut app = state();
    let content = "<recall scope=\"project\">\n2 matching messages from 22 sessions. Only \
                  prompts and assistant replies are searched.\n\n- abc · assistant · 4d ago · \
                  coding · /work/project\n  title: Investigate\n  Let me confirm the \
                  «steering» «recall» path.\n\nResume one with `dx --resume <id>`.\n</recall>";

    app.apply_event(AgentEvent::ToolCallStarted {
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "recall".to_owned(),
        arguments: json!({ "query": "steering recall" }),
    });
    app.apply_event(AgentEvent::ToolResult {
        nested_arguments: None,
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "recall".to_owned(),
        status: ToolStatus::Ok,
        content: content.to_owned(),
        truncated: false,
        process_id: None,
        images: Vec::new(),
    });

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("✓ Recall \"steering recall\""), "{screen}");
    assert!(!screen.contains("<recall"), "{screen}");
    assert!(!screen.contains("matching messages"), "{screen}");

    app.toggle_expanded();

    let expanded = draw(&mut app, 100, 30);

    assert!(expanded.contains("scope: project"), "{expanded}");
    assert!(expanded.contains("title: Investigate"), "{expanded}");
    assert!(expanded.contains("Resume one with"), "{expanded}");
}

#[test]
fn long_tool_output_collapses_and_ctrl_o_expands_it() {
    let mut app = state();
    let body = std::iter::once("FIRST-TOOL-LINE".to_owned())
        .chain((1..=200).map(|line| format!("tool line {line}")))
        .chain(std::iter::once("FINAL-TOOL-LINE".to_owned()))
        .collect::<Vec<_>>()
        .join("\n");

    app.apply_event(AgentEvent::ToolResult {
        nested_arguments: None,
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "bash".to_owned(),
        status: ToolStatus::Ok,
        content: body,
        truncated: false,
        process_id: None,
        images: Vec::new(),
    });

    let collapsed = draw(&mut app, 100, 30);

    assert!(collapsed.contains("FINAL-TOOL-LINE"), "{collapsed}");
    assert!(collapsed.contains("(192 earlier lines)"), "{collapsed}");
    assert!(!collapsed.contains("FIRST-TOOL-LINE"), "{collapsed}");

    app.toggle_expanded();

    let expanded_max = {
        let _ = draw(&mut app, 100, 30);

        app.transcript.max_scroll
    };

    app.transcript.scroll = usize::MAX;

    let expanded = draw(&mut app, 100, 30);

    assert!(expanded.contains("FIRST-TOOL-LINE"), "{expanded}");
    assert!(expanded_max > 0);
}

#[test]
fn a_failed_bash_result_shows_the_error_glyph_and_every_line() {
    let mut app = state();
    let body = std::iter::once("[exit code 1, 0.2s]".to_owned())
        .chain((1..=30).map(|line| format!("error line {line}")))
        .collect::<Vec<_>>()
        .join("\n");

    app.apply_event(AgentEvent::ToolResult {
        nested_arguments: None,
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "bash".to_owned(),
        status: ToolStatus::Ok,
        content: body,
        truncated: false,
        process_id: None,
        images: Vec::new(),
    });

    let screen = draw(&mut app, 100, 41);

    assert!(screen.contains("✗ Bash"), "{screen}");
    for line in 1..=30 {
        let expected = format!("error line {line}");
        assert!(
            screen
                .lines()
                .any(|row| row.trim_end().ends_with(&expected)),
            "{screen}"
        );
    }
    assert!(!screen.contains("earlier lines"), "{screen}");
}

#[test]
fn a_long_bash_command_wraps_in_the_card_header() {
    let mut app = state();
    app.transcript.expanded = true;

    app.apply_event(AgentEvent::ToolCallStarted {
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "bash".to_owned(),
        arguments: json!({
            "command": "cargo test --workspace --all-targets --all-features -- --nocapture"
        }),
    });
    app.apply_event(AgentEvent::ToolResult {
        nested_arguments: None,
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "bash".to_owned(),
        status: ToolStatus::Ok,
        content: "done".to_owned(),
        truncated: false,
        process_id: None,
        images: Vec::new(),
    });

    let screen = draw(&mut app, 60, 20);
    let squeezed = screen
        .replace('┃', "")
        .split_whitespace()
        .collect::<String>();

    assert!(screen.contains("$ cargo test"), "{screen}");
    assert!(squeezed.contains("--all-features"), "{screen}");
    assert!(squeezed.contains("--nocapture"), "{screen}");
    assert!(!screen.contains('…'), "{screen}");
}

#[test]
fn a_denied_tool_result_renders_in_full_and_is_not_collapsed() {
    let mut app = state();
    let body = (1..=50)
        .map(|line| format!("denied line {line}"))
        .collect::<Vec<_>>()
        .join("\n");

    app.apply_event(AgentEvent::ToolResult {
        nested_arguments: None,
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "edit_file".to_owned(),
        status: ToolStatus::Denied,
        content: body,
        truncated: false,
        process_id: None,
        images: Vec::new(),
    });

    app.transcript.scroll = usize::MAX;

    let screen = draw(&mut app, 100, 40);

    assert!(screen.contains("✗ Edit failed"), "{screen}");
    assert!(!screen.contains("earlier lines"), "{screen}");
}

#[test]
fn reasoning_is_hidden_by_default_and_ctrl_r_shows_it() {
    let mut app = state();

    app.transcript.entries.push(Entry::Reasoning {
        text: "PRIVATE-REASONING".to_owned(),
        duration: None,
    });

    let hidden = draw(&mut app, 100, 30);

    assert!(!hidden.contains("PRIVATE-REASONING"), "{hidden}");

    app.toggle_reasoning();

    let shown = draw(&mut app, 100, 30);

    assert!(shown.contains("PRIVATE-REASONING"), "{shown}");
}

#[test]
fn a_long_tool_result_fits_a_narrow_terminal_viewport() {
    let mut app = state();
    app.transcript.expanded = true;
    let body = (1..=300)
        .map(|line| format!("line {line}"))
        .chain(std::iter::once("NARROW-FINAL-SENTINEL".to_owned()))
        .collect::<Vec<_>>()
        .join("\n");

    app.apply_event(AgentEvent::ToolResult {
        nested_arguments: None,
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "bash".to_owned(),
        status: ToolStatus::Ok,
        content: body,
        truncated: false,
        process_id: None,
        images: Vec::new(),
    });

    let screen = draw(&mut app, 40, 18);

    assert!(screen.contains("NARROW-FINAL-SENTINEL"), "{screen}");
}

#[test]
fn resize_redraws_without_panicking() {
    let mut app = state();

    app.apply_event(AgentEvent::TextCompleted {
        text: "a fairly long answer that needs wrapping at narrow widths".to_owned(),
    });

    for (width, height) in [(120, 40), (80, 24), (40, 15), (200, 60)] {
        let screen = draw(&mut app, width, height);

        assert!(!screen.is_empty(), "no render at {width}x{height}");
    }
}

#[test]
fn error_entries_are_visible() {
    let mut app = state();

    app.apply_event(AgentEvent::Error {
        message: "provider authentication failed".to_owned(),
    });

    let screen = draw(&mut app, 90, 24);

    assert!(
        screen.contains("error: provider authentication failed"),
        "{screen}"
    );
}

#[test]
fn page_scrolling_moves_one_viewport_and_reverses_immediately() {
    let mut app = state();
    let body = (0..200)
        .map(|line| format!("page line {line}"))
        .collect::<Vec<_>>()
        .join("\n\n");

    app.transcript.entries.push(Entry::Assistant(body));

    let _ = draw(&mut app, 80, 24);

    let page = app.transcript.height;

    assert!(page > 1, "the transcript should have a usable page");
    assert_eq!(app.transcript.scroll, 0);

    app.scroll_up(page);
    assert_eq!(app.transcript.scroll, page);

    for _ in 0..100 {
        app.scroll_up(page);
    }

    assert_eq!(app.transcript.scroll, app.transcript.max_scroll);

    app.scroll_down(1);

    assert_eq!(app.transcript.scroll, app.transcript.max_scroll - 1);

    app.scroll_down(page * 100);

    assert_eq!(app.transcript.scroll, 0);
}

#[test]
fn resizing_reflows_and_clamps_a_stale_scroll_offset() {
    let mut app = state();
    let body = (0..200)
        .map(|line| format!("resize line {line}"))
        .collect::<Vec<_>>()
        .join("\n\n");

    app.transcript.entries.push(Entry::Assistant(body));
    let _ = draw(&mut app, 120, 40);
    app.transcript.scroll = app.transcript.max_scroll;

    let wide_max = app.transcript.max_scroll;
    let _ = draw(&mut app, 80, 18);

    assert!(app.transcript.scroll <= app.transcript.max_scroll);
    assert_ne!(app.transcript.max_scroll, wide_max);
}

#[test]
fn the_palette_shows_navigation_and_commands() {
    let mut app = state();
    app.help = true;
    let screen = draw(&mut app, 100, 36);

    assert!(screen.contains("Command palette"), "{screen}");
    assert!(screen.contains("Search:"), "{screen}");
    assert!(screen.contains("Esc close"), "{screen}");
    assert!(screen.contains("/reasoning"), "{screen}");
}

#[test]
fn queued_follow_ups_render_above_the_composer() {
    let mut app = state();

    let quiet = draw(&mut app, 100, 30);

    assert!(!quiet.contains("Follow-up"), "{quiet}");

    app.queue.items = vec!["follow up".to_owned()];
    app.queue.paused = true;

    let busy = draw(&mut app, 100, 30);

    assert!(busy.contains("Follow-up: follow up"), "{busy}");
    assert!(
        busy.contains("held · ↳ alt+up to edit pending messages"),
        "{busy}"
    );
}

#[test]
fn pending_steering_renders_as_unsent_input_above_follow_ups() {
    let mut app = state();

    app.remember_steering("check the failing test".to_owned());
    app.queue.items = vec!["after that".to_owned()];

    let screen = draw(&mut app, 100, 30);

    assert!(
        screen.contains("Steering: check the failing test"),
        "{screen}"
    );
    assert!(screen.contains("Follow-up: after that"), "{screen}");
    assert!(
        screen.contains("alt+up to edit pending messages"),
        "{screen}"
    );
    // The unsent steer is not a transcript message.
    assert!(!screen.contains("you  check"), "{screen}");

    // Delivery replaces the pending line with exactly one user entry.
    app.apply_event(AgentEvent::UserMessage {
        text: "check the failing test".to_owned(),
        source: dx_core::event::UserMessageSource::Steered,
        images: Vec::new(),
        delivery_id: None,
    });

    let delivered = draw(&mut app, 100, 30);

    assert!(!delivered.contains("Steering:"), "{delivered}");
    assert_eq!(
        delivered
            .lines()
            .take(app.transcript.area.height as usize)
            .filter(|line| line.contains("check the failing test"))
            .count(),
        1,
        "{delivered}"
    );
}

#[test]
fn a_steering_hint_is_not_shown_when_only_follow_ups_are_queued() {
    let mut app = state();

    app.queue.items = vec!["later".to_owned()];

    let screen = draw(&mut app, 100, 30);

    assert!(!screen.contains("Steering:"), "{screen}");
    assert!(screen.contains("Follow-up: later"), "{screen}");
}

#[test]
fn at_most_three_follow_ups_render_verbatim_and_the_rest_are_counted() {
    let mut app = state();

    app.queue.items = (1..=5).map(|index| format!("item {index}")).collect();

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("Follow-up: item 1"), "{screen}");
    assert!(screen.contains("Follow-up: item 3"), "{screen}");
    assert!(!screen.contains("Follow-up: item 4"), "{screen}");
    assert!(
        screen.contains("+2 more · ↳ alt+up to edit pending messages"),
        "{screen}"
    );
}

#[test]
fn a_narrow_follow_up_line_is_elided_but_keeps_its_hint() {
    let mut app = state();

    app.queue.items = vec!["a very long queued message that will not fit".to_owned()];

    let screen = draw(&mut app, 40, 20);

    assert!(screen.contains("Follow-up: a very long"), "{screen}");
    assert!(screen.contains("↳ alt+up"), "{screen}");
    assert!(!screen.contains("will not fit"), "{screen}");
}

#[test]
fn completion_popup_lists_matching_commands_above_the_composer() {
    let mut app = state();

    app.set_input("/re".to_owned());
    app.refresh_completions();

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("/reasoning"), "{screen}");
    assert!(screen.contains("/resume"), "{screen}");
    assert!(screen.contains("Tab complete"), "{screen}");
    assert!(screen.contains("Enter runs typed command"), "{screen}");
}

#[test]
fn a_rejected_command_keeps_a_visible_usage_row() {
    let mut app = state();

    app.set_status("usage: /plan".to_owned());
    let screen = draw(&mut app, 100, 30);
    assert!(screen.contains("usage: /plan"), "{screen}");
}

#[test]
fn completion_rows_show_their_argument_hint() {
    let mut app = state();

    app.set_input("/re".to_owned());
    app.refresh_completions();

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("<level>"), "{screen}");
    assert!(screen.contains("<session-id>"), "{screen}");

    app.set_input("/reasoning ".to_owned());
    app.refresh_completions();

    let levels = draw(&mut app, 100, 30);

    assert!(levels.contains("/reasoning default"), "{levels}");
    assert!(levels.contains("/reasoning high"), "{levels}");
    assert!(levels.contains("slower, more deliberation"), "{levels}");
}

#[test]
fn the_login_modal_masks_the_chatgpt_callback() {
    let mut app = state();
    app.login.modal = Some(dx_tui::state::LoginModal {
        buffer: dx_core::Secret::new("private-callback"),
        authorization_url: Some(dx_core::Secret::new("https://auth.openai.com/example")),
        ..Default::default()
    });
    let screen = draw(&mut app, 100, 30);
    assert!(
        screen.contains("https://auth.openai.com/example"),
        "{screen}"
    );
    assert!(screen.contains("Callback (hidden): •"), "{screen}");
    assert!(!screen.contains("private-callback"), "{screen}");
}

#[test]
fn the_api_key_modal_names_the_provider_and_its_credential_source() {
    let mut app = state();

    app.set_auth(dx_tui::AuthSnapshot {
        opencode_go: dx_tui::AuthKind::Environment,
        ..Default::default()
    });
    app.login.modal = Some(dx_tui::state::LoginModal {
        buffer: dx_core::Secret::new("typed-go-key"),
        api_key_provider: Some("opencode-go"),
        ..Default::default()
    });

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("Sign in to OpenCode Go"), "{screen}");
    assert!(screen.contains("Credential: environment"), "{screen}");
    assert!(screen.contains("API key (hidden): •"), "{screen}");
    assert!(!screen.contains("typed-go-key"), "{screen}");
}

#[test]
fn the_litellm_login_modal_shows_the_url_step_with_its_hint_and_error() {
    let mut app = state();
    app.set_auth(dx_tui::AuthSnapshot {
        litellm: dx_tui::AuthKind::Stored,
        litellm_endpoint: Some("http://configured.example:4000/v1".to_owned()),
        litellm_saved_url: Some("http://saved.example:4000/v1".to_owned()),
        ..Default::default()
    });
    app.login.modal = Some(dx_tui::state::LoginModal {
        api_key_provider: Some("litellm"),
        litellm_stage: Some(dx_tui::state::LitellmLoginStage::Url),
        litellm_url_input: "not a url".to_owned(),
        litellm_error: Some("invalid LiteLLM URL: enter a gateway URL".to_owned()),
        ..Default::default()
    });

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("Sign in to LiteLLM"), "{screen}");
    assert!(screen.contains("Gateway URL: not a url"), "{screen}");
    assert!(
        screen.contains("Effective URL: http://configured.example:4000/v1"),
        "{screen}"
    );
    assert!(
        screen.contains("Saved URL in auth.json: http://saved.example:4000/v1"),
        "{screen}"
    );
    assert!(screen.contains("invalid LiteLLM URL"), "{screen}");
    assert!(
        screen.contains("Leave blank to keep the current URL."),
        "{screen}"
    );
}

#[test]
fn the_litellm_login_url_step_warns_that_an_env_override_wins() {
    let mut app = state();
    app.set_auth(dx_tui::AuthSnapshot {
        litellm: dx_tui::AuthKind::Environment,
        litellm_endpoint: Some("http://env.example:4000/v1".to_owned()),
        litellm_endpoint_from_env: true,
        litellm_saved_url: Some("http://saved.example:4000/v1".to_owned()),
        ..Default::default()
    });
    app.login.modal = Some(dx_tui::state::LoginModal {
        api_key_provider: Some("litellm"),
        litellm_stage: Some(dx_tui::state::LitellmLoginStage::Url),
        litellm_url_input: "http://typed.example:4000/v1".to_owned(),
        ..Default::default()
    });

    let screen = draw(&mut app, 120, 40);

    assert!(
        screen.contains("Effective URL: http://env.example:4000/v1"),
        "{screen}"
    );
    assert!(
        screen.contains("LITELLM_BASE_URL overrides the saved or typed URL."),
        "{screen}"
    );
    assert!(
        screen.contains("keeps the active gateway at http://env.example:4000/v1"),
        "{screen}"
    );
}

#[test]
fn the_litellm_login_key_step_masks_the_key_and_names_the_gateway() {
    let mut app = state();
    app.set_auth(dx_tui::AuthSnapshot {
        litellm: dx_tui::AuthKind::Stored,
        litellm_endpoint: Some("http://configured.example:4000/v1".to_owned()),
        litellm_saved_url: Some("http://configured.example:4000/v1".to_owned()),
        ..Default::default()
    });
    app.login.modal = Some(dx_tui::state::LoginModal {
        buffer: dx_core::Secret::new("sk-litellm-secret"),
        api_key_provider: Some("litellm"),
        litellm_stage: Some(dx_tui::state::LitellmLoginStage::Key),
        litellm_url: Some("http://gateway.example:4000/v1".to_owned()),
        ..Default::default()
    });

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("Sign in to LiteLLM"), "{screen}");
    assert!(
        screen.contains("Gateway: http://gateway.example:4000/v1 (will be saved)"),
        "{screen}"
    );
    assert!(
        screen.contains("Credential: stored in auth.json"),
        "{screen}"
    );
    assert!(screen.contains("API key (hidden): •"), "{screen}");
    assert!(!screen.contains("sk-litellm-secret"), "{screen}");
}

#[test]
fn the_litellm_login_key_step_names_the_env_gateway_when_overridden() {
    let mut app = state();
    app.set_auth(dx_tui::AuthSnapshot {
        litellm: dx_tui::AuthKind::Environment,
        litellm_endpoint: Some("http://env.example:4000/v1".to_owned()),
        litellm_endpoint_from_env: true,
        ..Default::default()
    });
    app.login.modal = Some(dx_tui::state::LoginModal {
        buffer: dx_core::Secret::new("sk-litellm-secret"),
        api_key_provider: Some("litellm"),
        litellm_stage: Some(dx_tui::state::LitellmLoginStage::Key),
        litellm_url: Some("http://typed.example:4000/v1".to_owned()),
        ..Default::default()
    });

    let screen = draw(&mut app, 140, 40);

    assert!(
        screen.contains("Gateway: http://env.example:4000/v1 (LITELLM_BASE_URL;"),
        "{screen}"
    );
    assert!(
        screen.contains("LITELLM_BASE_URL overrides the saved URL."),
        "{screen}"
    );
}

#[test]
fn the_composer_appends_the_non_default_reasoning_level() {
    let mut app = state();

    app.reasoning.effort = dx_core::provider::ReasoningEffort::High;

    let screen = draw(&mut app, 120, 30);

    assert!(screen.contains(" · high"), "{screen}");
}

#[test]
fn the_reasoning_picker_lists_only_the_models_levels() {
    let mut app = state();

    // A model with reasoning that offers only low and high.
    app.reasoning.supports = Some(true);
    app.reasoning.levels = vec![
        dx_core::provider::ReasoningEffort::Default,
        dx_core::provider::ReasoningEffort::Low,
        dx_core::provider::ReasoningEffort::High,
    ];
    app.reasoning.picker = Some(1);

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("reasoning level"), "{screen}");
    assert!(screen.contains("> low"), "{screen}");
    assert!(screen.contains("high"), "{screen}");
    assert!(
        !screen.contains("minimal") && !screen.contains("xhigh"),
        "the picker offered a level the model does not have: {screen}"
    );
}

#[test]
fn the_reasoning_picker_marks_unsupported_models() {
    let mut app = state();

    app.reasoning.supports = Some(false);
    app.reasoning.levels = vec![
        dx_core::provider::ReasoningEffort::Default,
        dx_core::provider::ReasoningEffort::Off,
    ];
    app.reasoning.picker = Some(1);

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("reasoning level"), "{screen}");
    assert!(screen.contains("off"), "{screen}");
    assert!(
        !screen.contains("high"),
        "a model without reasoning offered high: {screen}"
    );
    assert!(
        screen.contains("this model does not advertise reasoning"),
        "{screen}"
    );
}

#[test]
fn a_finished_process_leaves_the_notice() {
    let mut app = state();

    app.transcript
        .entries
        .push(Entry::Info("PROCESS-RESULT-KEPT".to_owned()));
    app.apply_event(UiControl::ProcessSnapshot {
        entries: vec!["process-1 running sleep 60".to_owned()],
    });

    let running = draw(&mut app, 100, 30);

    assert!(running.contains("1 process running"), "{running}");

    app.apply_event(AgentEvent::ProcessStatus {
        process_id: "process-1".to_owned(),
        state: ProcessState::Exited,
        exit_code: Some(0),
    });

    let finished = draw(&mut app, 100, 30);

    assert!(!finished.contains("process running"), "{finished}");
    assert!(!finished.contains("1 process"), "{finished}");
    assert!(finished.contains("PROCESS-RESULT-KEPT"), "{finished}");
}

#[test]
fn the_palette_uses_command_metadata_for_descriptions_and_shortcuts() {
    let mut app = state();
    app.help = true;
    let screen = draw(&mut app, 100, 40);

    assert!(screen.contains("/show-reasoning"), "{screen}");
    assert!(screen.contains("show or hide reasoning text"), "{screen}");
    assert!(screen.contains("[Alt+E]"), "{screen}");
}

#[test]
fn the_question_panel_replaces_the_composer_and_marks_the_highlighted_row() {
    use dx_core::question::{Question, QuestionOption, QuestionRequest};
    use dx_tui::question::QuestionProgress;

    let mut app = state();

    app.overlays.question = Some(QuestionProgress::begin(QuestionRequest {
        questions: vec![Question {
            header: "Scope".to_owned(),
            question: "Which file?".to_owned(),
            options: vec![
                QuestionOption {
                    label: "a.rs".to_owned(),
                    description: "the first one".to_owned(),
                    preview: None,
                },
                QuestionOption {
                    label: "b.rs".to_owned(),
                    description: "the second one".to_owned(),
                    preview: None,
                },
            ],
            multi_select: false,
        }],
    }));

    if let Some(progress) = &mut app.overlays.question {
        progress.move_highlight(true);
    }

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("→ 2. b.rs"), "{screen}");
    assert!(screen.contains("the second one"), "{screen}");
    assert!(screen.contains("Type something."), "{screen}");
    assert!(
        screen.contains("↑↓ navigate · enter select · 1-4 select"),
        "{screen}"
    );
    assert!(!screen.contains("Review"), "{screen}");
    assert!(!screen.contains("question 1/"), "{screen}");
}

#[test]
fn question_tabs_end_on_a_review_step() {
    use dx_core::question::{Question, QuestionOption, QuestionRequest};
    use dx_tui::question::QuestionProgress;

    let mut app = state();
    let request = QuestionRequest {
        questions: vec![
            Question {
                header: "Scope".to_owned(),
                question: "Which file?".to_owned(),
                options: vec![
                    QuestionOption {
                        label: "a.rs".to_owned(),
                        description: String::new(),
                        preview: None,
                    },
                    QuestionOption {
                        label: "b.rs".to_owned(),
                        description: String::new(),
                        preview: None,
                    },
                ],
                multi_select: false,
            },
            Question {
                header: "Tests".to_owned(),
                question: "Which suite?".to_owned(),
                options: vec![
                    QuestionOption {
                        label: "Fast".to_owned(),
                        description: String::new(),
                        preview: None,
                    },
                    QuestionOption {
                        label: "Full".to_owned(),
                        description: String::new(),
                        preview: None,
                    },
                ],
                multi_select: false,
            },
        ],
    };

    app.overlays.question = Some(QuestionProgress::begin(request));

    let question = draw(&mut app, 100, 30);

    assert!(question.contains("[Scope] Tests Review"), "{question}");

    if let Some(progress) = &mut app.overlays.question {
        progress.choose(0);
        progress.choose(1);
    }

    let review = draw(&mut app, 100, 30);

    assert!(review.contains("Scope Tests [Review]"), "{review}");
    assert!(review.contains("Scope: a.rs"), "{review}");
    assert!(review.contains("Tests: Full"), "{review}");
    assert!(review.contains("enter submit"), "{review}");
}

#[test]
fn a_single_select_preview_sits_beside_the_options() {
    use dx_core::question::{Question, QuestionOption, QuestionRequest};
    use dx_tui::question::QuestionProgress;

    let mut app = state();

    app.overlays.question = Some(QuestionProgress::begin(QuestionRequest {
        questions: vec![Question {
            header: "Scope".to_owned(),
            question: "Which file?".to_owned(),
            options: vec![QuestionOption {
                label: "a.rs".to_owned(),
                description: "the first one".to_owned(),
                preview: Some("# Preview\n\nthe option details".to_owned()),
            }],
            multi_select: false,
        }],
    }));

    // The panel is as wide as the composer, so the terminal widths that put the
    // panel's inner width either side of the preview threshold are 135 and 134
    // (the sidebar takes 30 columns and the inset takes 4: CARD_GUTTER plus
    // TRANSCRIPT_RIGHT_INSET).
    let wide = draw(&mut app, 135, 30);
    let preview_row = wide.lines().find(|line| line.contains("Preview")).unwrap();
    assert!(
        preview_row
            .chars()
            .enumerate()
            .any(|(column, ch)| column >= 51 && ch == '│'),
        "{wide}"
    );
    assert!(wide.contains("Preview"), "{wide}");
    assert!(wide.contains("the option details"), "{wide}");
    assert!(wide.contains('┃'), "{wide}");

    let narrow = draw(&mut app, 134, 30);

    assert!(!narrow.contains("Preview"), "{narrow}");
    assert!(narrow.contains("┃Which file?"), "{narrow}");
}

#[test]
fn multi_select_shows_boxes_and_a_done_row_without_previews() {
    use dx_core::question::{Question, QuestionOption, QuestionRequest};
    use dx_tui::question::QuestionProgress;

    let mut app = state();

    app.overlays.question = Some(QuestionProgress::begin(QuestionRequest {
        questions: vec![Question {
            header: "Scope".to_owned(),
            question: "Which files?".to_owned(),
            options: vec![
                QuestionOption {
                    label: "a.rs".to_owned(),
                    description: String::new(),
                    preview: Some("# Hidden".to_owned()),
                },
                QuestionOption {
                    label: "b.rs".to_owned(),
                    description: String::new(),
                    preview: None,
                },
            ],
            multi_select: true,
        }],
    }));

    if let Some(progress) = &mut app.overlays.question {
        progress.toggle_option(0);
    }

    let screen = draw(&mut app, 120, 30);

    assert!(screen.contains("→ 1. [✓] a.rs"), "{screen}");
    assert!(screen.contains("2. [ ] b.rs"), "{screen}");
    assert!(screen.contains("Done"), "{screen}");
    assert!(screen.contains("enter or space toggle"), "{screen}");
    assert!(!screen.contains("Hidden"), "{screen}");
}

#[test]
fn a_custom_answer_opens_an_inline_editor() {
    use dx_core::question::{Question, QuestionOption, QuestionRequest};
    use dx_tui::question::QuestionProgress;

    let mut app = state();

    app.overlays.question = Some(QuestionProgress::begin(QuestionRequest {
        questions: vec![Question {
            header: "Scope".to_owned(),
            question: "Which file?".to_owned(),
            options: vec![QuestionOption {
                label: "a.rs".to_owned(),
                description: String::new(),
                preview: None,
            }],
            multi_select: false,
        }],
    }));

    if let Some(progress) = &mut app.overlays.question {
        progress.toggle_custom();
        progress.custom.set_text("hand written");
    }

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("Your answer:"), "{screen}");
    assert!(screen.contains("hand written"), "{screen}");
    assert!(screen.contains("Shift+Enter newline"), "{screen}");
}

#[test]
fn the_plan_hand_off_uses_the_inline_panel() {
    use dx_tui::state::PlanChoice;

    let mut app = state();

    app.overlays.plan_choice = Some(PlanChoice {
        plan: "# Ship it".to_owned(),
        highlight: 1,
    });

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("Plan ready"), "{screen}");
    assert!(
        screen.contains("→ 2. Implement in a new session  – keep this session untouched"),
        "{screen}"
    );
    assert!(screen.contains("esc stay in plan mode"), "{screen}");
}

fn draw_buffer(app: &mut AppState, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let mut layout = TranscriptLayout::default();

    draw_buffer_with_layout(app, &mut layout, width, height)
}

/// Draw with a caller-owned layout, so a test can drive the preview decodes
/// between frames.
fn draw_buffer_with_layout(
    app: &mut AppState,
    layout: &mut TranscriptLayout,
    width: u16,
    height: u16,
) -> ratatui::buffer::Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");

    terminal
        .draw(|frame| render(frame, app, layout))
        .expect("draw succeeds");

    terminal.backend().buffer().clone()
}

fn row_text(buffer: &ratatui::buffer::Buffer, y: u16) -> String {
    (0..buffer.area.width)
        .map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "))
        .collect()
}

fn row_containing(buffer: &ratatui::buffer::Buffer, text: &str) -> u16 {
    (0..buffer.area.height)
        .find(|&y| row_text(buffer, y).contains(text))
        .unwrap_or_else(|| panic!("missing {text:?}:\n{}", screen_text(buffer)))
}

fn row_is_reversed(buffer: &ratatui::buffer::Buffer, y: u16) -> bool {
    (0..buffer.area.width).any(|x| {
        buffer
            .cell((x, y))
            .is_some_and(|cell| cell.modifier.contains(ratatui::style::Modifier::REVERSED))
    })
}

fn screen_text(buffer: &ratatui::buffer::Buffer) -> String {
    (0..buffer.area.height)
        .map(|y| row_text(buffer, y))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_presented_plan_renders_as_one_marked_markdown_block() {
    let mut app = state();
    let plan = "# Ship it\n\nIntro paragraph.\n\n- first step\n- second step\n\n\
                ```rust\nfn main() {}\n```\n\nDone.\n";

    app.transcript.entries.push(Entry::Plan {
        body: plan.to_owned(),
        mode: dx_core::policy::Mode::Plan,
        placement: Default::default(),
    });

    let buffer = draw_buffer(&mut app, 100, 40);
    let theme = dx_tui::Theme::fixed();
    let screen = screen_text(&buffer);
    let mut header = None;
    let mut heading = None;
    let mut code = None;

    for y in 0..buffer.area.height {
        let row = row_text(&buffer, y);

        if row.contains("· presented") {
            header = Some(y);
        }

        if row.contains("Ship it") {
            heading = Some(y);
        }

        if row.contains("fn main") {
            code = Some(y);
        }
    }

    assert!(screen.contains("  ┃  Plan · presented"), "{screen}");
    assert!(screen.contains("· presented"), "{screen}");
    assert!(screen.contains("▌ Ship it"), "{screen}");
    assert!(!screen.contains("# Ship it"), "{screen}");
    assert!(screen.contains("• first step"), "{screen}");
    assert!(screen.contains("fn main() {}"), "{screen}");
    assert!(!screen.contains("```"), "{screen}");
    assert!(
        screen.contains("proposal · reply with changes, or tab to switch"),
        "{screen}"
    );

    let header = header.expect("plan header row");

    assert_eq!(
        buffer.cell((2, header)).map(|cell| cell.fg),
        Some(theme.warning)
    );
    assert_eq!(
        buffer.cell((2, header)).map(|cell| cell.bg),
        Some(theme.raised),
        "the plan panel should paint its band"
    );

    let heading = heading.expect("heading row");

    // The heading's first character sits after the block gutter, a space, and
    // the markdown heading marker.
    assert_eq!(
        buffer.cell((2, heading)).map(|cell| cell.fg),
        Some(theme.warning)
    );
    assert_eq!(
        buffer.cell((7, heading)).map(|cell| cell.fg),
        Some(theme.title)
    );

    let code = code.expect("code row");

    assert_eq!(
        buffer.cell((6, code)).map(|cell| cell.fg),
        Some(theme.title),
        "the `fn` keyword should be syntax highlighted"
    );
}

#[test]
fn the_plan_panel_draws_its_left_boundary() {
    let mut app = state();
    app.transcript.entries.push(Entry::Plan {
        body: "# A plan".to_owned(),
        mode: dx_core::policy::Mode::Plan,
        placement: Default::default(),
    });

    let screen = draw(&mut app, 80, 24);

    assert!(screen.contains("  ┃  Plan · presented"), "{screen}");
    assert!(
        screen.contains("proposal · reply with changes, or tab to switch"),
        "{screen}"
    );
}

#[test]
fn a_long_plan_is_never_collapsed_or_truncated() {
    let mut app = state();
    let body = std::iter::once("PLAN-START".to_owned())
        .chain((1..=60).map(|line| format!("step {line}")))
        .chain(std::iter::once("PLAN-END".to_owned()))
        .collect::<Vec<_>>()
        .join("\n\n");

    app.transcript.entries.push(Entry::Plan {
        body,
        mode: dx_core::policy::Mode::Plan,
        placement: Default::default(),
    });

    let bottom = draw(&mut app, 100, 30);

    assert!(bottom.contains("PLAN-END"), "{bottom}");
    assert!(!bottom.contains("ctrl+o to expand"), "{bottom}");
    assert!(!bottom.contains("earlier lines"), "{bottom}");
    assert!(!bottom.contains("more lines"), "{bottom}");

    app.transcript.scroll = usize::MAX;

    let top = draw(&mut app, 100, 30);

    assert!(top.contains("PLAN-START"), "{top}");
    assert!(!top.contains("PLAN-END"), "{top}");
}

#[test]
fn a_divider_narrower_than_its_label_still_renders() {
    let mut app = state();

    app.transcript.entries.push(Entry::ModeChange {
        from: dx_core::policy::Mode::Coding,
        to: dx_core::policy::Mode::Plan,
    });

    let screen = draw(&mut app, 12, 20);

    assert!(screen.lines().next().unwrap().contains("codi…"), "{screen}");
}

fn summary(id: &str, title: &str, last_message_at: u64) -> dx_tui::bridge::SessionSummary {
    dx_tui::bridge::SessionSummary {
        id: id.to_owned(),
        title: title.to_owned(),
        last_message_at,
        project: "project".to_owned(),
        resumable: true,
    }
}

#[test]
fn the_model_picker_filters_and_reports_an_empty_result() {
    let mut app = state();

    app.catalog.models = vec![
        dx_tui::bridge::ModelRow::new("vendor/large", None),
        dx_tui::bridge::ModelRow::new("vendor/small", None),
        dx_tui::bridge::ModelRow::new("other/model", None),
    ];
    app.catalog.picker = Some(0);
    app.picker_push_char('l');
    app.picker_push_char('r');
    app.picker_push_char('g');

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("model picker"), "{screen}");
    assert!(screen.contains("Search: lrg"), "{screen}");
    assert!(screen.contains("vendor/large"), "{screen}");
    assert!(!screen.contains("vendor/small"), "{screen}");
    assert!(screen.contains("type to filter"), "{screen}");
    assert!(
        screen.contains("Enter apply next turn") && screen.contains("Esc close"),
        "{screen}"
    );

    let mut empty = state();

    empty.catalog.models = vec![dx_tui::bridge::ModelRow::new("vendor/large", None)];
    empty.catalog.picker = Some(0);
    empty.picker_push_char('z');

    let screen = draw(&mut empty, 100, 30);

    assert!(screen.contains("Search: z"), "{screen}");
    assert!(screen.contains("No matches"), "{screen}");
    assert!(!screen.contains("vendor/large"), "{screen}");
}

#[test]
fn the_session_picker_lists_titles_ages_and_orders_by_recency() {
    let mut app = state();
    let now = dx_tui::now_seconds();

    // Published oldest-message-first on purpose: the picker orders by recency,
    // not by the order the snapshot happened to use.
    app.apply_sessions(dx_tui::bridge::SessionSnapshot::Loaded {
        sessions: vec![
            summary("session-stale", "older work", 10),
            summary("session-fresh", "newer work", 30),
            summary("session-1", "current session", 10),
            summary("session-recent", "just started", now - 30),
            summary("session-older", "left running", now - 2 * 3_600),
        ],
    });
    app.open_session_picker();

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("resume session"), "{screen}");
    assert!(screen.contains("Search: ▏"), "{screen}");
    assert!(screen.contains("session-fresh"), "{screen}");
    assert!(screen.contains("session-stale"), "{screen}");
    assert!(screen.contains("older work"), "{screen}");
    assert!(screen.contains("newer work"), "{screen}");
    assert!(screen.contains("just started"), "{screen}");
    assert!(screen.contains("left running"), "{screen}");
    assert!(screen.contains("just now"), "{screen}");
    assert!(screen.contains("2h"), "{screen}");
    assert!(
        !screen.contains("session-1  current session"),
        "the open session is not offered: {screen}"
    );
    assert!(
        screen.contains("type to filter · ↑↓ choose · Enter resume · Esc close"),
        "{screen}"
    );

    let ids = app
        .session_picker_rows()
        .into_iter()
        .map(|session| session.id)
        .collect::<Vec<_>>();

    assert_eq!(
        ids,
        vec![
            "session-recent",
            "session-older",
            "session-fresh",
            "session-stale"
        ]
    );
}

#[test]
fn the_session_picker_distinguishes_loading_empty_and_no_match() {
    let mut app = state();

    app.open_session_picker();

    let loading = draw(&mut app, 100, 30);

    assert!(loading.contains("loading sessions…"), "{loading}");

    app.apply_sessions(dx_tui::bridge::SessionSnapshot::Loaded {
        sessions: Vec::new(),
    });

    let empty = draw(&mut app, 100, 30);

    assert!(empty.contains("no saved sessions"), "{empty}");

    app.apply_sessions(dx_tui::bridge::SessionSnapshot::Loaded {
        sessions: vec![summary("session-alpha", "fix the picker", 30)],
    });

    for character in "zzz".chars() {
        app.session_picker_push_char(character);
    }

    let no_match = draw(&mut app, 100, 30);

    assert!(no_match.contains("Search: zzz"), "{no_match}");
    assert!(no_match.contains("No matches"), "{no_match}");
}

#[test]
fn a_working_child_agent_draws_one_card_with_its_role_and_isolation() {
    let mut app = state();

    app.apply_event(AgentEvent::AgentSpawned {
        agent: "a1".to_owned(),
        role: "researcher".to_owned(),
        isolation: "worktree".to_owned(),
        worktree: Some("/state/worktrees/a1".to_owned()),
    });

    let screen = draw(&mut app, 100, 24);

    assert!(screen.contains("Agent a1 · researcher"), "{screen}");
    assert!(screen.contains("working"), "{screen}");
    assert!(screen.contains("worktree"), "{screen}");
    assert!(
        !screen.contains("task"),
        "a child is not a task, so its card names none: {screen}"
    );
}

#[test]
fn a_finished_child_agent_draws_its_report_and_the_inspect_command() {
    let mut app = state();

    app.apply_event(AgentEvent::AgentSpawned {
        agent: "a1".to_owned(),
        role: "implementer".to_owned(),
        isolation: "worktree".to_owned(),
        worktree: Some("/state/worktrees/a1".to_owned()),
    });
    app.apply_event(AgentEvent::AgentFinished {
        agent: "a1".to_owned(),
        role: "implementer".to_owned(),
        status: ChildStatus::Sleeping,
        summary: "added the parser and its tests".to_owned(),
        steps: 7,
        worktree: Some("/state/worktrees/a1".to_owned()),
        branch: Some("dx/s1/a1".to_owned()),
        elapsed_ms: 4_200,
    });

    let compact = draw(&mut app, 110, 30);
    assert!(compact.contains("sleeping"), "{compact}");
    assert!(compact.contains("/agents"), "{compact}");
    assert!(
        !compact.contains("added the parser and its tests"),
        "{compact}"
    );

    app.toggle_expanded();
    let screen = draw(&mut app, 110, 30);
    assert!(
        screen.contains("added the parser and its tests"),
        "{screen}"
    );
    assert!(
        screen.contains("git -C /state/worktrees/a1 diff"),
        "{screen}"
    );
}

#[test]
fn the_notice_counts_running_agents() {
    let mut app = state();

    app.apply_event(AgentEvent::AgentSpawned {
        agent: "a1".to_owned(),
        role: "general".to_owned(),
        isolation: "shared".to_owned(),
        worktree: None,
    });
    app.apply_event(AgentEvent::TaskChanged {
        id: "task-1".to_owned(),
        title: "schema".to_owned(),
        state: TaskState::Completed,
        blocked: false,
    });
    app.apply_event(AgentEvent::TaskChanged {
        id: "task-2".to_owned(),
        title: "parser".to_owned(),
        state: TaskState::InProgress,
        blocked: false,
    });

    let screen = draw(&mut app, 100, 24);

    assert!(screen.contains("1 agent working"), "{screen}");
    assert!(!screen.contains("Tasks (2)"), "{screen}");
}

#[test]
fn the_notice_is_absent_when_no_agent_and_no_process_is_running() {
    let mut app = state();

    app.apply_event(AgentEvent::AgentSpawned {
        agent: "a1".to_owned(),
        role: "general".to_owned(),
        isolation: "shared".to_owned(),
        worktree: None,
    });
    app.apply_event(AgentEvent::AgentFinished {
        agent: "a1".to_owned(),
        role: "general".to_owned(),
        status: ChildStatus::Sleeping,
        summary: "done".to_owned(),
        steps: 1,
        worktree: None,
        branch: None,
        elapsed_ms: 10,
    });

    let screen = draw(&mut app, 100, 24);

    assert!(!screen.contains("agent working"), "{screen}");
}

#[test]
fn a_child_event_does_not_add_transcript_entries_to_the_parent() {
    let mut app = state();
    let before = app.transcript.entries.len();

    app.apply_event(AgentEvent::AgentSpawned {
        agent: "a1".to_owned(),
        role: "general".to_owned(),
        isolation: "shared".to_owned(),
        worktree: None,
    });

    let after_spawn = app.transcript.entries.len();

    app.apply_event(AgentEvent::AgentEvent {
        agent: "a1".to_owned(),
        event: Box::new(AgentEvent::TextDelta {
            text: "child output ".to_owned(),
        }),
    });
    app.apply_event(AgentEvent::AgentEvent {
        agent: "a1".to_owned(),
        event: Box::new(AgentEvent::TextDelta {
            text: "should not appear".to_owned(),
        }),
    });

    // One card for the child, and nothing from its own stream.
    assert_eq!(after_spawn, before + 1);
    assert_eq!(app.transcript.entries.len(), after_spawn);
    assert!(!app.streams.text.contains("child output"));

    let screen = draw(&mut app, 100, 24);

    assert!(!screen.contains("should not appear"), "{screen}");
}

#[test]
fn a_fresh_state_draws_the_mode_label_at_a_narrow_width() {
    let mut app = state();

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("Coding"), "{screen}");
}

#[test]
fn the_sidebar_lists_task_states_in_open_then_completed_order() {
    let mut app = state();

    for (id, title, task_state) in [
        ("task-1", "Set up the toolchain", TaskState::Completed),
        ("task-2", "Write the first tests", TaskState::Completed),
        ("task-3", "Generate seed data", TaskState::InProgress),
        ("task-4", "Write the reports", TaskState::Pending),
    ] {
        app.apply_event(AgentEvent::TaskChanged {
            id: id.to_owned(),
            title: title.to_owned(),
            state: task_state,
            blocked: false,
        });
    }

    let screen = draw(&mut app, 110, 34);
    let active = screen
        .find("● task-3 Generate seed data")
        .expect("active task");
    let pending = screen
        .find("○ task-4 Write the reports")
        .expect("pending task");
    let completed = screen.find("✓ task-1 Set up").expect("completed task");

    assert!(active < pending && pending < completed, "{screen}");
    assert!(
        !screen.contains("in progress") && !screen.contains("pending ·"),
        "the sidebar shows an icon instead of the state word: {screen}"
    );
}

/// Every task state has one glyph, and a blocked task says so by itself.
#[test]
fn the_sidebar_draws_one_icon_per_task_state() {
    let mut app = state();

    for (id, title, task_state, blocked) in [
        ("task-1", "Read the schema", TaskState::Pending, false),
        ("task-2", "Write the parser", TaskState::InProgress, false),
        ("task-3", "Ship it", TaskState::Completed, false),
        ("task-4", "Rewrite the lexer", TaskState::Cancelled, false),
        ("task-5", "Wait on the parser", TaskState::Pending, true),
    ] {
        app.apply_event(AgentEvent::TaskChanged {
            id: id.to_owned(),
            title: title.to_owned(),
            state: task_state,
            blocked,
        });
    }

    let screen = draw(&mut app, 110, 40);

    for expected in [
        "○ task-1 Read the schema",
        "● task-2 Write the parser",
        "✓ task-3 Ship it",
        "✗ task-4 Rewrite the lexer",
        "⊘ task-5 Wait on the parser",
    ] {
        assert!(screen.contains(expected), "{expected} missing: {screen}");
    }
}

#[test]
fn narrow_layout_keeps_task_titles_out_of_the_composer() {
    let mut app = state();

    app.apply_event(AgentEvent::TaskChanged {
        id: "task-1".to_owned(),
        title: "the only task".to_owned(),
        state: TaskState::Completed,
        blocked: false,
    });

    let screen = draw(&mut app, 100, 30);

    assert!(!screen.contains("Tasks (1)"), "{screen}");
    assert!(!screen.contains("the only task"), "{screen}");
}

#[test]
fn an_agent_tool_card_shows_the_prompt_it_was_given() {
    let mut app = state();
    app.transcript.expanded = true;

    app.apply_event(AgentEvent::ToolCallStarted {
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "spawn_agents".to_owned(),
        arguments: json!({
            "agents": [{ "prompt": "audit the mutex usage across the workspace" }]
        }),
    });
    app.apply_event(AgentEvent::ToolResult {
        nested_arguments: None,
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "spawn_agents".to_owned(),
        status: ToolStatus::Ok,
        content: "a1 started".to_owned(),
        truncated: false,
        process_id: None,
        images: Vec::new(),
    });

    let screen = draw(&mut app, 110, 30);

    assert!(
        screen.contains("audit the mutex usage"),
        "the delegated prompt is visible on the card: {screen}"
    );

    // Collapsed is the default; expanding shows the same text with room.
    app.transcript.expanded = true;

    let expanded = draw(&mut app, 110, 30);

    assert!(
        expanded.contains("audit the mutex usage"),
        "the prompt survives expansion: {expanded}"
    );
}

#[test]
fn an_image_entry_renders_its_caption_and_a_halfblock_preview() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("preview.png");
    let image = image::RgbImage::from_fn(64, 48, |x, y| {
        image::Rgb([(x * 4) as u8, (y * 5) as u8, 160])
    });

    image.save(&path).expect("write fixture");

    let bytes = std::fs::metadata(&path).expect("metadata").len();
    let mut app = state();

    app.transcript
        .entries
        .push(Entry::Images(vec![dx_core::content::ImageInput::new(
            "image/png",
            path,
            64,
            48,
            bytes,
        )]));

    let mut layout = TranscriptLayout::default();
    let first = draw_with_layout(&mut app, &mut layout, 80, 30);

    assert!(first.contains("[1] PNG · 64x48"), "{first}");

    for _ in 0..200 {
        if layout.apply_image_results() {
            break;
        }

        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let rendered = draw_with_layout(&mut app, &mut layout, 80, 30);

    assert!(rendered.contains("[1] PNG · 64x48"), "{rendered}");
    assert!(
        !rendered.contains("decoding preview"),
        "the pending placeholder was never replaced: {rendered}"
    );
    assert!(
        rendered.chars().any(|c| matches!(c, '▀' | '▄' | '█')),
        "no halfblock preview pixels were drawn: {rendered}"
    );
}

#[test]
fn a_tool_card_that_returned_an_image_shows_its_caption_under_the_body() {
    // `read_file` over a screenshot produces a caption in the tool result and an
    // image the model sees. The card has to carry both, attached to the call.
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("shot.png");
    let image = image::RgbImage::from_fn(48, 32, |x, y| {
        image::Rgb([(x * 5) as u8, (y * 7) as u8, 90])
    });

    image.save(&path).expect("write fixture");

    let bytes = std::fs::metadata(&path).expect("metadata").len();
    let mut app = state();
    app.transcript.expanded = true;

    app.apply_event(AgentEvent::ToolCallStarted {
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "read_file".to_owned(),
        arguments: json!({ "path": "shot.png" }),
    });
    app.apply_event(AgentEvent::ToolResult {
        nested_arguments: None,
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "read_file".to_owned(),
        status: ToolStatus::Ok,
        content: "shot.png · image/png · 48x32".to_owned(),
        truncated: false,
        process_id: None,
        images: vec![dx_core::content::ImageInput::new(
            "image/png",
            path,
            48,
            32,
            bytes,
        )],
    });

    // A 48x32 preview needs more rows than a 30-line screen has, so the card
    // body would be scrolled out of view.
    let mut layout = TranscriptLayout::default();
    let first = draw_with_layout(&mut app, &mut layout, 90, 60);

    assert!(first.contains("Read shot.png"), "{first}");
    assert!(first.contains("image/png · 48x32"), "{first}");

    for _ in 0..200 {
        if layout.apply_image_results() {
            break;
        }

        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let rendered = draw_with_layout(&mut app, &mut layout, 90, 60);

    assert!(!rendered.contains("decoding preview"), "{rendered}");
    assert!(
        rendered.chars().any(|c| matches!(c, '▀' | '▄' | '█')),
        "the image the tool returned was never painted: {rendered}"
    );
    assert!(
        rendered.find("Read shot.png") < rendered.find("image/png · 48x32"),
        "the caption belongs under the header: {rendered}"
    );
}

#[test]
fn expanding_a_card_with_an_image_keeps_the_preview_attached() {
    // The expand toggle rebuilds a card. If the rebuild reserved no image rows,
    // the placements and the layout would disagree and the preview would paint
    // over unrelated lines.
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("shot.png");
    let image = image::RgbImage::from_fn(32, 24, |x, y| {
        image::Rgb([(x * 8) as u8, (y * 9) as u8, 30])
    });

    image.save(&path).expect("write fixture");

    let bytes = std::fs::metadata(&path).expect("metadata").len();
    let body = (1..=40)
        .map(|line| format!("output line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut app = state();

    app.apply_event(AgentEvent::ToolCallStarted {
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "read_file".to_owned(),
        arguments: json!({ "path": "shot.png" }),
    });
    app.apply_event(AgentEvent::ToolResult {
        nested_arguments: None,
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "read_file".to_owned(),
        status: ToolStatus::Ok,
        content: format!("shot.png · image/png · 32x24\n{body}"),
        truncated: false,
        process_id: None,
        images: vec![dx_core::content::ImageInput::new(
            "image/png",
            path,
            32,
            24,
            bytes,
        )],
    });

    let mut layout = TranscriptLayout::default();

    // Tall enough that the expanded body, its caption, and the preview all fit;
    // the point is the rebuild, not the scroll window.
    draw_with_layout(&mut app, &mut layout, 90, 120);

    app.transcript.expanded = true;
    draw_with_layout(&mut app, &mut layout, 90, 120);

    for _ in 0..200 {
        if layout.apply_image_results() {
            break;
        }

        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let expanded = draw_with_layout(&mut app, &mut layout, 90, 120);

    assert!(
        expanded.contains("image/png · 32x24"),
        "the caption survives the rebuild: {expanded}"
    );
    assert!(
        expanded.chars().any(|c| matches!(c, '▀' | '▄' | '█')),
        "the preview is still painted after the rebuild: {expanded}"
    );
    assert!(!expanded.contains("decoding preview"), "{expanded}");
}

#[test]
fn an_image_preview_fills_its_reserved_block_without_blank_edges() {
    // The screenshot that exposed the bug: a 573x152 image in a wide terminal.
    // The old sizing reserved the whole 100x24 cell box while the renderer
    // painted only 58x8 inside it, leaving a 42-column blank strip on the right
    // and 6 empty rows underneath.
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("shot.png");
    let image = image::RgbImage::from_fn(573, 152, |x, y| {
        image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
    });

    image.save(&path).expect("write fixture");

    let bytes = std::fs::metadata(&path).expect("metadata").len();
    let mut app = state();

    app.transcript
        .entries
        .push(Entry::Images(vec![dx_core::content::ImageInput::new(
            "image/png",
            path,
            573,
            152,
            bytes,
        )]));

    let mut layout = TranscriptLayout::default();

    // Wide enough that the reservation is not clamped to the terminal.
    draw_with_layout(&mut app, &mut layout, 200, 40);

    for _ in 0..200 {
        if layout.apply_image_results() {
            break;
        }

        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let buffer = draw_buffer_with_layout(&mut app, &mut layout, 200, 40);
    let mut painted_rows = 0;
    let mut last_painted_column = 0;

    for y in 0..app.transcript.area.height {
        let mut row_painted = false;

        for x in 0..buffer.area.width {
            let cell = buffer.cell((x, y)).expect("cell");

            if matches!(cell.symbol(), "▀" | "▄" | "█") {
                row_painted = true;
                last_painted_column = last_painted_column.max(x + 1);
            }
        }

        if row_painted {
            painted_rows += 1;
        }
    }

    assert!(painted_rows > 0, "the preview was never painted");

    // The transcript is one caption line plus the preview block. If the block
    // reserved more rows than the renderer painted, the difference is ghost
    // space under the image — exactly the bug this guards.
    let (columns, rows) = dx_tui::images::fit_preview(
        573,
        152,
        (10, 20),
        dx_tui::images::MAX_PREVIEW_COLUMNS,
        dx_tui::images::MAX_PREVIEW_ROWS,
    );

    assert_eq!(
        painted_rows,
        usize::from(rows),
        "the preview painted {painted_rows} of the {rows} rows it reserved"
    );
    assert_eq!(
        layout.total_lines(),
        1 + usize::from(rows),
        "the entry reserved ghost rows under the image"
    );
    assert_eq!(
        last_painted_column,
        columns + 5,
        "the preview did not fill the {columns} columns it reserved"
    );
}

#[test]
fn an_image_caption_stays_readable_on_a_narrow_terminal() {
    let mut app = state();

    app.transcript
        .entries
        .push(Entry::Images(vec![dx_core::content::ImageInput::new(
            "image/webp",
            PathBuf::from("/missing/restored.webp"),
            640,
            480,
            2048,
        )]));

    let screen = draw(&mut app, 29, 24);

    assert!(
        screen.contains("PNG") || screen.contains("WEBP"),
        "{screen}"
    );
    assert!(screen.contains("640x480"), "{screen}");
}

#[test]
fn the_picker_shows_friendly_model_and_provider_names_with_the_slug() {
    let mut app = state();

    app.catalog.models = vec![
        dx_tui::bridge::ModelRow::new("vendor/sol", Some("openrouter".to_owned()))
            .with_name(Some("Sol Pro".to_owned())),
        dx_tui::bridge::ModelRow::new("kimi-k3", Some("opencode-go".to_owned())),
    ];
    app.catalog.picker = Some(0);

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("Sol Pro (vendor/sol)"), "{screen}");
    assert!(screen.contains("[OpenRouter]"), "{screen}");
    assert!(screen.contains("kimi-k3 [OpenCode Go]"), "{screen}");
    assert!(!screen.contains("[opencode-go]"), "{screen}");
}

/// A codemode call the journal dispatched and never answered still shows its
/// row and its nested audit: the script may already have written something.
#[test]
fn a_resumed_unanswered_codemode_call_keeps_its_row_and_nested_audit() {
    let mut app = state();
    let pending_call =
        dx_core::tool::ToolCall::new("nested-read", "read_file", json!({ "path": "a.txt" }));
    let pending_result =
        dx_core::tool::ToolResult::new(&pending_call, ToolStatus::NotExecuted, "", false);
    let done_call =
        dx_core::tool::ToolCall::new("nested-edit", "edit_file", json!({ "path": "b.txt" }));
    let done_result =
        dx_core::tool::ToolResult::new(&done_call, ToolStatus::Ok, "applied\n", false);

    app.apply_event(UiControl::HistoryRestored {
        entries: vec![dx_core::event::HistoryEntry {
            nested_audit: vec![
                dx_core::codemode::AuditCall {
                    pending: true,
                    parent_call_id: dx_core::ids::CallId::new("call-codemode"),
                    call: pending_call,
                    result: pending_result,
                },
                dx_core::codemode::AuditCall {
                    pending: false,
                    parent_call_id: dx_core::ids::CallId::new("call-codemode"),
                    call: done_call,
                    result: done_result,
                },
            ],
            role: dx_core::event::HistoryRole::Tool,
            text: String::new(),
            images: Vec::new(),
            tool: Some("codemode".to_owned()),
            arguments: Some(json!({ "code": "await tools.call('edit_file', {})" })),
            status: None,
            truncated: false,
            call_id: Some("call-codemode".to_owned()),
            running: true,
            delivery_id: None,
        }],
    });

    let restored = app.transcript.entries.iter().find_map(|entry| match entry {
        Entry::Tool { name, status, .. } if name == "codemode" => Some(status.clone()),
        _ => None,
    });

    assert_eq!(
        restored.as_deref(),
        Some("indeterminate"),
        "the unresolved call reports an unknown outcome, not success"
    );

    let screen = draw(&mut app, 120, 30);

    assert!(
        screen.contains("Run JavaScript"),
        "the unresolved call keeps its row: {screen}"
    );
    assert!(
        screen.contains("Nested calls · Ctrl-O to expand"),
        "the script keeps its nested audit: {screen}"
    );

    app.transcript.expanded = true;

    let expanded = draw(&mut app, 120, 30);

    assert!(expanded.contains("read_file: pending"), "{expanded}");
    assert!(expanded.contains("edit_file: ok"), "{expanded}");
    assert!(expanded.contains("result: applied"), "{expanded}");
}

/// A journal-restored notice, as the resume path sees it.
fn resumed_notice() -> dx_core::event::HistoryEntry {
    dx_core::event::HistoryEntry {
        nested_audit: Vec::new(),
        role: dx_core::event::HistoryRole::Info,
        text: dx_core::notice::ProcessNotice {
            process_id: "process-1".to_owned(),
            command: "cd /work && cargo fmt --all 2>&1 | tail -5".to_owned(),
            state: "exited".to_owned(),
            exit_code: Some(0),
            signal: None,
            elapsed_ms: 30_500,
            total_bytes: 431,
            truncated: false,
            output_tail: "done".to_owned(),
        }
        .render(),
        images: Vec::new(),
        tool: None,
        arguments: None,
        status: None,
        truncated: false,
        call_id: None,
        running: false,
        delivery_id: None,
    }
}

#[test]
fn a_resumed_notice_draws_a_card_not_an_envelope() {
    let mut app = state();

    app.apply_event(UiControl::HistoryRestored {
        entries: vec![resumed_notice()],
    });

    let screen = draw(&mut app, 120, 30);

    assert!(screen.contains("process-1"), "{screen}");
    assert!(screen.contains("cargo fmt --all"), "{screen}");
    assert!(!screen.contains("<process_notice"), "{screen}");
    assert!(!screen.contains("</process_notice>"), "{screen}");
    assert!(!screen.contains("&amp;"), "{screen}");
    assert!(!screen.contains("&gt;"), "{screen}");
}

#[test]
fn cards_are_separated_by_exactly_one_row_after_a_resume() {
    let mut app = state();
    app.transcript.expanded = true;

    app.apply_event(UiControl::HistoryRestored {
        entries: vec![
            dx_core::event::HistoryEntry {
                nested_audit: Vec::new(),
                role: dx_core::event::HistoryRole::Tool,
                text: "before\n".to_owned(),
                images: Vec::new(),
                tool: Some("bash".to_owned()),
                arguments: Some(json!({ "command": "true" })),
                status: Some(ToolStatus::Ok),
                truncated: false,
                call_id: None,
                running: false,
                delivery_id: None,
            },
            resumed_notice(),
            dx_core::event::HistoryEntry {
                nested_audit: Vec::new(),
                role: dx_core::event::HistoryRole::Tool,
                text: "after\n".to_owned(),
                images: Vec::new(),
                tool: Some("bash".to_owned()),
                arguments: Some(json!({ "command": "true" })),
                status: Some(ToolStatus::Ok),
                truncated: false,
                call_id: None,
                running: false,
                delivery_id: None,
            },
        ],
    });

    let buffer = draw_buffer(&mut app, 109, 30);
    let rows = (0..buffer.area.height)
        .map(|y| row_text(&buffer, y))
        .collect::<Vec<_>>();
    let first = rows
        .iter()
        .position(|row| row.contains("before"))
        .expect("the first card");
    let notice = rows
        .iter()
        .position(|row| row.contains("process-1"))
        .expect("the notice card");
    let second = rows
        .iter()
        .position(|row| row.contains("after"))
        .expect("the second card");

    // Each card body ends in a newline, which used to paint a blank banded row
    // under it; only the separators between cards may be blank.
    let between = &rows[first + 1..notice];

    assert_eq!(
        between.iter().filter(|row| row.trim().is_empty()).count(),
        1,
        "{rows:#?}"
    );
    assert_eq!(
        rows[notice + 1..second]
            .iter()
            .filter(|row| row.trim().is_empty())
            .count(),
        1,
        "{rows:#?}"
    );
}

#[test]
fn the_side_panel_shares_the_composer_horizontal_bounds() {
    for (width, sidebar_visible) in [(120, true), (120, false), (60, false)] {
        let mut app = state();
        app.sidebar_visible = sidebar_visible;
        app.set_input("draft text");
        app.queue.items = vec!["follow up".to_owned()];

        let context = format!("width={width}, sidebar_visible={sidebar_visible}");
        let row_with = |buffer: &ratatui::buffer::Buffer, text: &str| {
            (0..buffer.area.height)
                .find(|&y| row_text(buffer, y).contains(text))
                .unwrap_or_else(|| panic!("missing {text:?}: {context}\n{}", screen_text(buffer)))
        };
        let symbol_column = |buffer: &ratatui::buffer::Buffer, y: u16, symbol: &str| {
            (0..width)
                .find(|&x| buffer.cell((x, y)).unwrap().symbol() == symbol)
                .unwrap_or_else(|| panic!("missing {symbol:?}: {context} {}", row_text(buffer, y)))
        };
        let id = app.open_btw("is the composer aligned?");

        // Measure the composer band from the chrome it draws, so the sidebar
        // case checks the panel's own right inset instead of the terminal's.
        let probe = draw_buffer(&mut app, width, 30);
        let draft = row_with(&probe, "draft text");
        let rail = symbol_column(&probe, draft, "┃");
        let footer = row_with(&probe, "/work/project/sub (main)");
        let band_right = (rail..width)
            .rfind(|&x| probe.cell((x, footer - 1)).unwrap().symbol() == "▀")
            .unwrap_or_else(|| panic!("missing the composer bottom edge: {context}"));
        let panel_width = band_right - rail + 1;

        // A token one column longer than the panel's inner width wraps onto a
        // second row there, but fits on one row at the terminal's full width:
        // the break row proves which width the body was built at.
        app.apply_btw(dx_tui::bridge::BtwUpdate::Finished {
            id,
            answer: "x".repeat(panel_width as usize),
        });

        let buffer = draw_buffer(&mut app, width, 30);
        let panel = row_with(&buffer, "⚑ btw");

        // The panel draws the composer's own heavy rail on the shared left
        // column, so the two bars read as one line.
        assert_eq!(
            symbol_column(&buffer, panel, "┃"),
            rail,
            "panel left rail: {context}\n{}",
            screen_text(&buffer)
        );

        let last_panel_row = row_with(&buffer, "esc closes");
        assert_eq!(
            last_panel_row - panel,
            3,
            "the answer wraps to two body rows: {context}\n{}",
            screen_text(&buffer)
        );
        assert_eq!(
            buffer.cell((band_right, panel + 1)).unwrap().symbol(),
            "x",
            "the first body row fills the band: {context}\n{}",
            screen_text(&buffer)
        );
        assert_eq!(
            buffer.cell((rail + 1, panel + 2)).unwrap().symbol(),
            "x",
            "the overflow char starts the break row: {context}\n{}",
            screen_text(&buffer)
        );
        assert_eq!(
            buffer.cell((rail + 2, panel + 2)).unwrap().symbol(),
            " ",
            "the break row holds the overflow only: {context}\n{}",
            screen_text(&buffer)
        );

        // The panel keeps the page margin and the right inset clear, and the
        // rows above it start on the composer's left column.
        for y in panel..=last_panel_row {
            for x in 0..rail {
                assert_eq!(
                    buffer.cell((x, y)).unwrap().symbol(),
                    " ",
                    "panel margin at {x},{y}: {context}\n{}",
                    screen_text(&buffer)
                );
            }

            for x in band_right + 1..=band_right + 2 {
                assert_eq!(
                    buffer.cell((x, y)).unwrap().symbol(),
                    " ",
                    "panel right inset at {x},{y}: {context}\n{}",
                    row_text(&buffer, y)
                );
            }
        }

        let follow_up = row_with(&buffer, "Follow-up:");
        let follow_up_left = (0..width)
            .find(|&x| buffer.cell((x, follow_up)).unwrap().symbol() != " ")
            .unwrap_or_else(|| panic!("missing the follow-up row: {context}"));
        assert_eq!(
            follow_up_left,
            rail,
            "follow-up left column: {context}\n{}",
            screen_text(&buffer)
        );
    }
}

#[test]
fn the_side_panel_renders_markdown_above_the_composer() {
    let mut app = state();

    let id = app.open_btw("is the sandbox still on?");
    app.apply_btw(dx_tui::bridge::BtwUpdate::Finished {
        id,
        answer: "**No** — `bash` runs unsandboxed.".to_owned(),
    });

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("btw"), "{screen}");
    assert!(screen.contains("is the sandbox still on?"), "{screen}");
    // Rendered markdown, not its source: the emphasis markers are consumed.
    assert!(screen.contains("No"), "{screen}");
    assert!(!screen.contains("**No**"), "{screen}");
    assert!(!screen.contains('`'), "{screen}");

    let panel = screen
        .lines()
        .position(|row| row.contains("No"))
        .expect("the answer row");
    let composer = screen
        .lines()
        .position(|row| row.contains("Coding ·"))
        .expect("the composer identity row");

    assert!(
        panel < composer,
        "the panel is not above the composer: {screen}"
    );
}

#[test]
fn a_long_side_answer_tail_is_shown_with_a_cut_marker() {
    let mut app = state();
    let mut answer = String::new();

    for index in 0..40 {
        answer.push_str(&format!("line-{index}\n\n"));
    }

    let id = app.open_btw("how long is it?");
    app.apply_btw(dx_tui::bridge::BtwUpdate::Finished { id, answer });

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("line-39"), "{screen}");
    assert!(!screen.contains("line-0\n"), "{screen}");
    // The cut is marked, so a reader knows the answer starts above the panel.
    assert!(screen.contains('…'), "{screen}");
}

#[test]
fn the_side_panel_streaming_hint_disappears_when_it_settles() {
    let mut app = state();

    let id = app.open_btw("is the sandbox still on?");
    app.apply_btw(dx_tui::bridge::BtwUpdate::Delta {
        id,
        answer: "checking".to_owned(),
    });

    let streaming = draw(&mut app, 100, 30);

    assert!(streaming.contains("streaming…"), "{streaming}");

    app.apply_btw(dx_tui::bridge::BtwUpdate::Finished {
        id,
        answer: "checking".to_owned(),
    });

    let settled = draw(&mut app, 100, 30);

    assert!(!settled.contains("streaming…"), "{settled}");
}

#[test]
fn a_failed_side_answer_shows_the_error_in_the_panel() {
    let mut app = state();

    let id = app.open_btw("is the sandbox still on?");
    app.apply_btw(dx_tui::bridge::BtwUpdate::Failed {
        id,
        message: "provider refused the request".to_owned(),
    });

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("provider refused the request"), "{screen}");
    assert!(!screen.contains("streaming…"), "{screen}");
}

#[test]
fn the_palette_keeps_its_closing_hint_in_short_terminals() {
    let mut app = state();
    app.help = true;
    let screen = draw(&mut app, 100, 8);

    assert!(screen.contains("Esc close"), "{screen}");
    assert!(screen.contains("/model"), "{screen}");
}

#[test]
fn a_cached_index_draws_the_same_frames_as_a_fresh_one() {
    let mut app = state();
    app.transcript.entries = vec![
        Entry::User("a first question".to_owned(), dx_core::policy::Mode::Coding),
        Entry::Assistant("a first answer\non two lines".to_owned()),
    ];
    app.apply_event(AgentEvent::ToolCallStarted {
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "bash".to_owned(),
        arguments: json!({ "command": "cargo test" }),
    });

    // A card older than ten seconds renders a whole number of seconds, so the
    // cached and fresh draws cannot straddle a tenth-of-a-second boundary.
    if let Some(run) = app.tools.runs.first_mut() {
        run.started = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(30))
            .unwrap_or_else(std::time::Instant::now);
    }

    let mut cached = TranscriptLayout::default();
    let frames = [
        (40_u16, "stream", false),
        (40, "ing text\nwith a second line", true),
        (25, " that wraps", false),
        (25, "", false),
    ];

    for (index, (width, delta, expand)) in frames.into_iter().enumerate() {
        if !delta.is_empty() {
            let event = AgentEvent::TextDelta {
                text: delta.to_owned(),
            };

            app.apply_event(event);
        }

        app.apply_event(AgentEvent::ToolProgress {
            call_id: "call-1".to_owned(),
            chunk: format!("output line {index}\n"),
            truncated: false,
        });

        if expand {
            app.toggle_expanded();
        }

        let mut cached_app = app.clone();
        let cached_buffer = draw_buffer_with_layout(&mut cached_app, &mut cached, width, 24);

        let mut fresh_app = app.clone();
        let mut fresh_layout = TranscriptLayout::default();
        let fresh_buffer = draw_buffer_with_layout(&mut fresh_app, &mut fresh_layout, width, 24);

        assert_eq!(cached_buffer, fresh_buffer, "frame {index}");
    }
}

fn swarm_state(app: &mut AppState) {
    app.apply_event(AgentEvent::SwarmStarted {
        name: "audit".to_owned(),
        budget_usd: "5".to_owned(),
    });
    app.apply_event(AgentEvent::BoardPosted {
        swarm: "audit".to_owned(),
        id: 1,
        at_ms: 1_000,
        from: "coordinator".to_owned(),
        to: vec!["parser".to_owned()],
        text: "own the parser".to_owned(),
        done: false,
    });
    app.apply_event(AgentEvent::BoardPosted {
        swarm: "audit".to_owned(),
        id: 2,
        at_ms: 1_000,
        from: "parser".to_owned(),
        to: vec!["coordinator".to_owned()],
        text: "the parser compiles\nand the tests pass".to_owned(),
        done: false,
    });
    app.apply_event(AgentEvent::SwarmBudget {
        name: "audit".to_owned(),
        budget_usd: "5".to_owned(),
        spent_usd: "0.25".to_owned(),
        exhausted: false,
    });
}

fn working_member(app: &mut AppState) {
    app.apply_event(AgentEvent::AgentSpawned {
        agent: "a1".to_owned(),
        role: "worker".to_owned(),
        isolation: "shared".to_owned(),
        worktree: None,
    });
    app.apply_event(AgentEvent::AgentEvent {
        agent: "a1".to_owned(),
        event: Box::new(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: json!({ "command": "cargo test" }),
        }),
    });
    app.apply_event(AgentEvent::AgentSpawned {
        agent: "a2".to_owned(),
        role: "worker".to_owned(),
        isolation: "shared".to_owned(),
        worktree: None,
    });
}

#[test]
fn a_live_swarm_takes_the_row_under_the_composer() {
    let mut app = state();

    swarm_state(&mut app);
    working_member(&mut app);

    let screen = draw(&mut app, 110, 24);

    // The row names the swarm and counts its posts; the posts themselves belong
    // to the drawer the row points at.
    assert!(
        screen.contains("swarm audit · 2 posts · ↓ board"),
        "{screen}"
    );
    assert!(!screen.contains("the parser compiles"), "{screen}");
    assert!(screen.contains("@a1 · "), "{screen}");
    assert!(screen.contains("· Bash"), "{screen}");
    // One row per working member, and a member with no call yet is thinking.
    assert!(screen.contains("@a2 · "), "{screen}");
    assert!(screen.contains("· thinking"), "{screen}");
    assert!(!screen.contains("agent working"), "{screen}");
}

#[test]
fn a_usage_error_stays_visible_during_a_live_swarm() {
    let mut app = state();

    swarm_state(&mut app);
    // `/agents foo` rejects its argument: that rejection is the only feedback
    // the command gives, so a live swarm must not swallow it.
    app.set_status("usage: /agents");

    let screen = draw(&mut app, 110, 24);

    assert!(screen.contains("usage: /agents"), "{screen}");
    assert!(
        screen.contains("swarm audit · "),
        "the swarm row was dropped: {screen}"
    );
}

#[test]
fn a_narrow_status_row_is_elided() {
    let mut app = state();

    swarm_state(&mut app);

    let screen = draw(&mut app, 24, 24);

    assert!(
        screen
            .lines()
            .any(|row| row.contains("swarm aud… · ↓ board")),
        "the status row must retain both the swarm label and the board key: {screen}"
    );
}

/// The transcript's last line is the conversation; the sorted rows under it are
/// chrome, so exactly one blank row separates them.
fn assert_one_blank_row_above(screen: &str, marker: &str) {
    let rows: Vec<_> = screen.lines().collect();
    let row = rows
        .iter()
        .position(|row| row.contains(marker))
        .unwrap_or_else(|| panic!("no {marker:?} row: {screen}"));

    assert!(row > 0, "{marker:?} is the first row: {screen}");
    assert!(
        rows[row - 1].trim().is_empty(),
        "no blank row above {marker:?}: {screen}"
    );
    assert!(
        !rows[row - 2].trim().is_empty(),
        "two blank rows above {marker:?}: {screen}"
    );
}

#[test]
fn one_blank_row_separates_the_transcript_from_the_swarm_row() {
    for busy in [false, true] {
        let mut app = state();

        app.transcript.entries = (0..30)
            .map(|i| Entry::Assistant(format!("answer {i}")))
            .collect();
        swarm_state(&mut app);
        working_member(&mut app);

        if busy {
            app.apply_event(AgentEvent::TurnStarted { turn: 1 });
        }

        let screen = draw(&mut app, 80, 24);

        assert_one_blank_row_above(&screen, "swarm audit ·");
    }
}

#[test]
fn one_blank_row_separates_the_transcript_from_the_member_banner() {
    let mut app = state();

    swarm_state(&mut app);
    working_member(&mut app);

    let view = app.agents.views[0].clone();

    app.open_member(&view);
    app.apply_event(UiControl::MemberHistory {
        agent: "a1".to_owned(),
        session_id: "session-1".to_owned(),
        entries: (0..30)
            .map(|i| dx_core::event::HistoryEntry {
                nested_audit: Vec::new(),
                role: dx_core::event::HistoryRole::Assistant,
                text: format!("member answer {i}"),
                images: Vec::new(),
                tool: None,
                arguments: None,
                status: None,
                truncated: false,
                call_id: None,
                running: false,
                delivery_id: None,
            })
            .collect(),

        usage: Vec::new(),
    });

    let screen = draw(&mut app, 80, 24);

    assert_one_blank_row_above(&screen, "viewing @a1");
}

/// A member opened mid-call draws the running call as a live card and seeds its
/// nested audit from the journal. This guards that `seed_nested` path; the root
/// restore branch is covered by the test above.
#[test]
fn a_member_view_keeps_a_running_codemode_calls_nested_audit() {
    let mut app = state();

    swarm_state(&mut app);
    working_member(&mut app);

    let view = app.agents.views[0].clone();
    app.open_member(&view);

    let read = dx_core::tool::ToolCall::new("nested-read", "read_file", json!({ "path": "a.txt" }));
    let read_result = dx_core::tool::ToolResult::new(&read, ToolStatus::Ok, "alpha\n", false);

    app.apply_event(UiControl::MemberHistory {
        agent: "a1".to_owned(),
        session_id: "session-1".to_owned(),
        entries: vec![dx_core::event::HistoryEntry {
            nested_audit: vec![dx_core::codemode::AuditCall {
                pending: false,
                parent_call_id: dx_core::ids::CallId::new("call-codemode"),
                call: read,
                result: read_result,
            }],
            role: dx_core::event::HistoryRole::Tool,
            text: String::new(),
            images: Vec::new(),
            tool: Some("codemode".to_owned()),
            arguments: Some(json!({ "code": "return 1" })),
            status: None,
            truncated: false,
            call_id: Some("call-codemode".to_owned()),
            running: true,
            delivery_id: None,
        }],
        usage: Vec::new(),
    });

    let screen = draw(&mut app, 120, 30);

    assert!(screen.contains("Run JavaScript"), "{screen}");
    assert!(
        screen.contains("Nested calls · Ctrl-O to expand"),
        "the seeded audit reached the live member card: {screen}"
    );
}

#[test]
fn board_tabs_show_header_and_posts_first() {
    let mut app = state();

    swarm_state(&mut app);
    working_member(&mut app);
    dx_tui::open_board(&mut app);

    let screen = draw(&mut app, 110, 30);

    assert!(
        screen.contains("swarm audit · live · 2 posts · $0.25 / $5"),
        "{screen}"
    );
    assert!(screen.contains("Members"), "{screen}");
    assert!(!screen.contains("◆ @coordinator"), "{screen}");
    // A post's row is its sender and its time: every member reads every post,
    // so a route would name the whole swarm.
    assert!(
        screen
            .lines()
            .any(|line| line.contains("#2 @parser") && line.contains("00:00:01")),
        "{screen}"
    );
    assert!(screen.contains("the parser compiles"), "{screen}");
}

#[test]
fn the_board_drawer_sits_under_the_composer_above_the_footer() {
    let mut app = state();

    swarm_state(&mut app);
    working_member(&mut app);
    dx_tui::open_board(&mut app);

    let screen = draw(&mut app, 110, 30);
    let rows = screen.lines().collect::<Vec<_>>();
    let composer = rows
        .iter()
        .position(|row| row.contains("Coding ·"))
        .expect("composer identity row");
    let drawer = rows
        .iter()
        .position(|row| row.contains("swarm audit · live"))
        .expect("drawer header row");
    let footer = rows
        .iter()
        .position(|row| row.contains("? commands"))
        .expect("footer row");

    assert!(
        composer < drawer,
        "the drawer is not under the composer: {screen}"
    );
    assert!(
        drawer < footer,
        "the drawer is not above the footer: {screen}"
    );
}

#[test]
fn a_short_terminal_clips_the_drawer_before_the_composer_and_footer() {
    let mut app = state();

    swarm_state(&mut app);
    working_member(&mut app);
    dx_tui::open_board(&mut app);

    let screen = draw(&mut app, 100, 11);

    assert!(
        screen.contains("Coding ·"),
        "the composer was clipped: {screen}"
    );
    assert!(
        screen.contains("? commands"),
        "the footer was clipped: {screen}"
    );
    assert!(
        !screen.contains("swarm audit · live"),
        "the drawer took a row from the composer or the footer: {screen}"
    );
}

#[test]
fn the_drawer_takes_a_third_of_the_screen_and_leaves_the_transcript_readable() {
    let mut app = state();

    swarm_state(&mut app);
    working_member(&mut app);
    dx_tui::open_board(&mut app);

    let screen = draw(&mut app, 100, 24);

    assert!(screen.contains("swarm audit · live"), "{screen}");
    assert!(screen.contains("? commands"), "{screen}");
    assert!(
        app.transcript.area.height >= 5,
        "the drawer starved the transcript: {} rows",
        app.transcript.area.height
    );
}

#[test]
fn a_member_view_replaces_the_transcript_behind_a_banner() {
    let mut app = state();

    app.push_info("the session's own line");
    app.apply_event(AgentEvent::AgentSpawned {
        agent: "a1".to_owned(),
        role: "worker".to_owned(),
        isolation: "shared".to_owned(),
        worktree: None,
    });
    let view = app.agents.views[0].clone();
    app.open_member(&view);
    app.apply_event(UiControl::MemberHistory {
        agent: "a1".to_owned(),
        session_id: "session-1".to_owned(),
        entries: vec![dx_core::event::HistoryEntry {
            nested_audit: Vec::new(),
            role: dx_core::event::HistoryRole::Assistant,
            text: "the member's own answer".to_owned(),
            images: Vec::new(),
            tool: None,
            arguments: None,
            status: None,
            truncated: false,
            call_id: None,
            running: false,
            delivery_id: None,
        }],

        usage: Vec::new(),
    });

    let screen = draw(&mut app, 110, 24);

    assert!(screen.contains("viewing @a1 · working"), "{screen}");
    assert!(screen.contains("esc back"), "{screen}");
    assert!(screen.contains("the member's own answer"), "{screen}");
    assert!(
        !screen.contains("the session's own line"),
        "the session transcript stayed on screen: {screen}"
    );
}

#[test]
fn a_member_message_draws_a_card_in_the_transcript() {
    let mut app = state();

    app.apply_event(UiControl::MemberMessage {
        target: "verifier".to_owned(),
        text: "check the parser next".to_owned(),
    });

    let screen = draw(&mut app, 110, 24);

    assert!(screen.contains("→ @verifier"), "{screen}");
    assert!(screen.contains("check the parser next"), "{screen}");
}

/// One member usage record as the journal stores it and the view receives it.
fn member_usage_record(
    request: &str,
    cost: Option<&str>,
    input: Option<u64>,
    output: Option<u64>,
) -> dx_core::journal::UsageRecord {
    dx_core::journal::UsageRecord {
        request_id: request.to_owned(),
        model: "openrouter/test-model".to_owned(),
        agent: "a1".to_owned(),
        kind: "turn".to_owned(),
        usage: dx_core::usage::Usage {
            input_tokens: input,
            output_tokens: output,
            cost_usd: cost.map(str::to_owned),
            ..dx_core::usage::Usage::default()
        },
    }
}

/// One usage event as the member's nested stream carries it.
fn member_usage_event(
    request: &str,
    cost: Option<&str>,
    input: Option<u64>,
    output: Option<u64>,
) -> AgentEvent {
    AgentEvent::AgentEvent {
        agent: "a1".to_owned(),
        event: Box::new(AgentEvent::UsageRecorded {
            request_id: request.to_owned(),
            model: "openrouter/test-model".to_owned(),
            agent: "a1".to_owned(),
            kind: dx_core::event::UsageKind::Turn,
            input_tokens: input,
            output_tokens: output,
            cost_usd: cost.map(str::to_owned),
            generation_id: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
        }),
    }
}

/// The footer follows the conversation on screen: a member's spend is its own,
/// a live event and the journal record for one request count once, and neither
/// a reopen nor a session switch leaks a total into the other conversation.
#[test]
fn member_usage_merges_history_and_live_once_and_never_uses_root_totals() {
    let mut app = state();

    app.apply_event(AgentEvent::UsageRecorded {
        request_id: "root-1".to_owned(),
        model: "openrouter/test-model".to_owned(),
        agent: "root".to_owned(),
        kind: dx_core::event::UsageKind::Turn,
        input_tokens: Some(1_000),
        output_tokens: Some(100),
        cost_usd: Some("1.25".to_owned()),
        generation_id: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        reasoning_tokens: None,
    });
    app.apply_event(AgentEvent::AgentSpawned {
        agent: "a1".to_owned(),
        role: "worker".to_owned(),
        isolation: "shared".to_owned(),
        worktree: None,
    });

    let view = app.agents.views[0].clone();

    app.open_member(&view);

    // The live event for the request the journal is about to answer arrives
    // while that read is in flight.
    app.apply_event(member_usage_event(
        "member-1",
        Some("0.20"),
        Some(10),
        Some(2),
    ));
    app.apply_event(UiControl::MemberHistory {
        agent: "a1".to_owned(),
        session_id: "session-1".to_owned(),
        entries: Vec::new(),
        usage: vec![member_usage_record(
            "member-1",
            Some("0.20"),
            Some(10),
            Some(2),
        )],
    });

    // One new request whose provider reported no token counts. Its cost is
    // exact; its missing context is unknown, not inherited from the coordinator.
    app.apply_event(member_usage_event("member-2", Some("0.05"), None, None));

    let member = app.active_usage();

    assert_eq!(
        member.cost_usd.value().map(Decimal::render),
        Some("0.25".to_owned()),
        "the overlapping request was counted twice or the new one was missed"
    );
    assert!(!member.cost_usd.is_partial());
    assert_eq!(member.input_tokens.value(), Some(10));
    assert!(member.input_tokens.is_partial());
    assert_eq!(member.output_tokens.value(), Some(2));
    assert!(member.output_tokens.is_partial());
    assert_eq!(
        member.context_used, None,
        "the member inherited the coordinator's context measurement"
    );
    assert_eq!(
        app.usage.cost_usd.value().map(Decimal::render),
        Some("1.25".to_owned()),
        "the member's spend changed the coordinator's total"
    );

    let screen = draw(&mut app, 110, 24);

    assert!(screen.contains("$0.25"), "{screen}");
    assert!(
        !screen.contains("$1.25"),
        "the footer used the coordinator's spend: {screen}"
    );
    assert!(
        !screen.contains("1.1k"),
        "the footer used the coordinator's context: {screen}"
    );

    // Returning to the coordinator restores its figures.
    app.close_member();

    let root = draw(&mut app, 110, 24);

    assert!(root.contains("$1.25"), "{root}");
    assert!(!root.contains("$0.25"), "{root}");

    // Reopening reads the journal again; both requests are in it now and each
    // still counts once.
    app.open_member(&view);
    app.apply_event(UiControl::MemberHistory {
        agent: "a1".to_owned(),
        session_id: "session-1".to_owned(),
        entries: Vec::new(),
        usage: vec![
            member_usage_record("member-1", Some("0.20"), Some(10), Some(2)),
            member_usage_record("member-2", Some("0.05"), None, None),
        ],
    });

    assert_eq!(
        app.active_usage().cost_usd.value().map(Decimal::render),
        Some("0.25".to_owned()),
        "reopening counted the journal's requests a second time"
    );
    assert!(draw(&mut app, 110, 24).contains("$0.25"));

    // A session switch drops the member and the totals that belonged to it.
    app.apply_event(UiControl::SessionChanged {
        session_id: "session-2".to_owned(),
    });

    assert!(app.member.is_none(), "the member survived the switch");
    assert_eq!(app.active_usage().cost_usd.value(), None);
    assert!(!draw(&mut app, 110, 24).contains("$0.25"));
}

// ---------------------------------------------------------------------------
// `/usage` panel fixtures and tests
// ---------------------------------------------------------------------------

fn fixture_u64_total(values: &[Option<u64>]) -> Total<u64> {
    let mut total = Total::default();
    for value in values {
        total.record(*value);
    }
    total
}

fn fixture_totals(requests: u64, input: u64, reported: &str) -> dx_core::metrics::UsageTotalsV1 {
    use dx_core::metrics::{ChargesBySource, UsageTotalsV1};

    let mut charges = ChargesBySource::default();
    charges
        .reported_usd
        .record(Some(Decimal::parse(reported).unwrap()));
    charges.reported_usd.record(None);
    charges
        .go_allowance
        .record(Some(Decimal::parse("1.25").unwrap()));
    charges.go_list_cost_fallback.record(None);
    charges
        .legacy_unknown
        .record(Some(Decimal::parse("0.05").unwrap()));
    charges.unavailable.record(None);

    UsageTotalsV1 {
        logical_requests: requests,
        physical_attempts: fixture_u64_total(&[Some(requests + 2)]),
        retries: fixture_u64_total(&[Some(2)]),
        failures: fixture_u64_total(&[Some(2)]),
        billable_generations: fixture_u64_total(&[Some(requests)]),
        input_tokens: fixture_u64_total(&[Some(input), None]),
        output_tokens: fixture_u64_total(&[Some(3100)]),
        cache_read_tokens: fixture_u64_total(&[Some(28000)]),
        cache_write_tokens: fixture_u64_total(&[None]),
        reasoning_tokens: fixture_u64_total(&[Some(900)]),
        charges,
    }
}

fn small_totals(requests: u64) -> dx_core::metrics::UsageTotalsV1 {
    use dx_core::metrics::{ChargesBySource, UsageTotalsV1};

    let mut charges = ChargesBySource::default();
    charges
        .reported_usd
        .record(Some(Decimal::parse("0.01").unwrap()));

    UsageTotalsV1 {
        logical_requests: requests,
        input_tokens: fixture_u64_total(&[Some(100)]),
        output_tokens: fixture_u64_total(&[Some(20)]),
        charges,
        ..UsageTotalsV1::default()
    }
}

fn fixture_snapshot(
    scope: dx_core::metrics::UsageScope,
    requests: u64,
    input: u64,
    reported: &str,
) -> dx_core::metrics::UsageSnapshotV1 {
    use dx_core::metrics::{
        AgentBreakdown, ContextBucket, ContextEstimate, ContextShare, Coverage, CoverageMetric,
        DurationStats, ModelBreakdown, Performance, Purpose, PurposeBreakdown, ToolBreakdown,
        TrendBucket, Trends, UsageSnapshotV1,
    };
    use std::collections::BTreeMap;

    let totals = fixture_totals(requests, input, reported);
    let shares = [
        (ContextBucket::Instructions, 400, Some(40.0)),
        (ContextBucket::ToolDefinitions, 200, Some(20.0)),
        (ContextBucket::Conversation, 150, Some(15.0)),
        (ContextBucket::ToolCalls, 100, Some(10.0)),
        (ContextBucket::ToolResults, 80, Some(8.0)),
        (ContextBucket::Summary, 40, Some(4.0)),
        (ContextBucket::Other, 30, Some(3.0)),
        (ContextBucket::Excluded, 120, None),
    ]
    .into_iter()
    .map(|(bucket, bytes, percent)| ContextShare {
        bucket,
        bytes,
        percent,
    })
    .collect();

    let tools = vec![
        ToolBreakdown {
            name: "read_file".to_owned(),
            direct: 4,
            nested: 3,
            blocked: 1,
            ok: 6,
            error: 1,
            cancelled: 0,
            denied: 0,
            unresolved: 0,
            not_executed: 0,
            other: 0,
            duration: DurationStats {
                p50_ms: Some(8.0),
                p95_ms: Some(15.0),
                samples: 7,
            },
            argument_bytes: fixture_u64_total(&[Some(310)]),
            result_bytes: fixture_u64_total(&[Some(12800)]),
            truncated_results: 1,
        },
        ToolBreakdown {
            name: "mcp__alpha_server_with_a_long_name__fetch_repository_issue_list".to_owned(),
            direct: 1,
            nested: 1,
            blocked: 0,
            ok: 1,
            error: 0,
            cancelled: 1,
            denied: 0,
            unresolved: 0,
            not_executed: 1,
            other: 0,
            duration: DurationStats {
                p50_ms: Some(42.0),
                p95_ms: None,
                samples: 2,
            },
            argument_bytes: fixture_u64_total(&[Some(580)]),
            result_bytes: fixture_u64_total(&[Some(1200)]),
            truncated_results: 0,
        },
    ];

    UsageSnapshotV1 {
        schema_version: 1,
        scope,
        coverage: Coverage {
            generated_at: 1_795_273_200,
            sessions: 2,
            earliest_at: Some(1_795_000_000),
            latest_at: Some(1_795_273_200),
            complete: false,
            gap_reasons: BTreeMap::new(),
            unknown_timestamps: 1,
            unknown_agents: 1,
            metrics: BTreeMap::from([
                (
                    "requests".to_owned(),
                    CoverageMetric {
                        known: 13,
                        eligible: 14,
                        gaps: 1,
                    },
                ),
                (
                    "tools".to_owned(),
                    CoverageMetric {
                        known: 5,
                        eligible: 5,
                        gaps: 0,
                    },
                ),
            ]),
        },
        totals,
        by_model: vec![ModelBreakdown {
            route: Some("openrouter".to_owned()),
            model: "vendor/model-a".to_owned(),
            totals: fixture_totals(requests, input, reported),
        }],
        by_role: [
            ("general".into(), small_totals(3)),
            ("reviewer".into(), small_totals(2)),
        ]
        .into(),
        by_agent: vec![
            AgentBreakdown {
                agent: Some("root".into()),
                totals: small_totals(requests),
            },
            AgentBreakdown {
                agent: Some("a1".into()),
                totals: small_totals(3),
            },
            AgentBreakdown {
                agent: Some("a2".into()),
                totals: small_totals(2),
            },
            AgentBreakdown {
                agent: None,
                totals: small_totals(1),
            },
        ],
        by_purpose: Purpose::ALL
            .iter()
            .map(|purpose| PurposeBreakdown {
                purpose: *purpose,
                totals: small_totals(1),
            })
            .collect(),
        tools,
        performance: Performance {
            request_duration: DurationStats {
                p50_ms: Some(120.0),
                p95_ms: Some(340.0),
                samples: 4,
            },
            tool_duration: DurationStats {
                p50_ms: Some(9.0),
                p95_ms: Some(42.0),
                samples: 7,
            },
            time_to_first_delta: DurationStats {
                p50_ms: Some(45.0),
                p95_ms: Some(80.0),
                samples: 4,
            },
            output_tokens_per_second: Some(38.5),
            output_speed_samples: 3,
            failure_rate: Some(0.25),
            terminal_requests: 4,
            cache_read_fraction: Some(0.35),
            cache_samples: 2,
        },
        context_estimates: ContextEstimate {
            method: "serialized_utf8_bytes_v1".to_owned(),
            version: 1,
            shares,
            covered_requests: 3,
            eligible_requests: 4,
        },
        trends: Trends {
            timezone: "UTC".to_owned(),
            coverage_start: Some(1_795_000_000),
            daily: vec![
                TrendBucket {
                    bucket: "2026-12-13".to_owned(),
                    starts_at: 1_795_000_000,
                    totals: small_totals(1),
                },
                TrendBucket {
                    bucket: "2026-12-14".to_owned(),
                    starts_at: 1_795_100_000,
                    totals: small_totals(2),
                },
            ],
            weekly: vec![TrendBucket {
                bucket: "2026-W51".to_owned(),
                starts_at: 1_795_000_000,
                totals: small_totals(3),
            }],
        },
    }
}

fn empty_snapshot(scope: dx_core::metrics::UsageScope) -> dx_core::metrics::UsageSnapshotV1 {
    use dx_core::metrics::{Coverage, UsageSnapshotV1};

    UsageSnapshotV1 {
        schema_version: 1,
        scope,
        coverage: Coverage {
            generated_at: 1_795_273_200,
            sessions: 0,
            complete: true,
            ..Coverage::default()
        },
        totals: dx_core::metrics::UsageTotalsV1::default(),
        by_model: Vec::new(),
        by_agent: Vec::new(),
        by_role: Default::default(),
        by_purpose: Vec::new(),
        tools: Vec::new(),
        performance: dx_core::metrics::Performance::default(),
        context_estimates: dx_core::metrics::ContextEstimate::default(),
        trends: dx_core::metrics::Trends::default(),
    }
}

fn drain_commands(
    received: &mut tokio::sync::mpsc::Receiver<dx_tui::bridge::TuiCommand>,
) -> Vec<dx_tui::bridge::TuiCommand> {
    let mut commands = Vec::new();
    while let Ok(command) = received.try_recv() {
        commands.push(command);
    }
    commands
}

#[test]
fn usage_tabs_render_each_scope() {
    use dx_core::metrics::UsageScope;
    use dx_tui::bridge::{LimitsSnapshot, LimitsView, TuiCommand};
    use dx_tui::state::UsagePanelScope;

    let mut app = state();
    app.set_input("keep this draft");
    let (commands, mut received) = dx_tui::bridge::command_channel();
    let before_entries = app.transcript.entries.clone();
    let before_usage = app.active_usage().clone();
    let before_footer = draw(&mut app, 180, 80).lines().last().unwrap().to_owned();

    app.open_usage_panel(&commands);
    assert!(app.usage_panel_open());
    assert_eq!(app.usage_panel_scope(), Some(UsagePanelScope::Session));

    let opened = drain_commands(&mut received);
    assert_eq!(
        opened.len(),
        2,
        "opening must request local usage and limits only: {opened:?}"
    );
    let panel_generation = opened
        .iter()
        .find_map(|command| match command {
            TuiCommand::UsageLimits { panel_generation } => Some(*panel_generation),
            _ => None,
        })
        .expect("the limits request");
    let (session_generation, session_scope) = opened
        .iter()
        .find_map(|command| match command {
            TuiCommand::UsageSnapshot {
                panel_generation: generation,
                request_generation,
                scope,
            } if *generation == panel_generation => Some((*request_generation, scope.clone())),
            _ => None,
        })
        .expect("the snapshot request");
    assert_eq!(
        session_scope,
        UsageScope::Session {
            session_id: "session-1".to_owned()
        }
    );
    assert!(opened.iter().all(|command| matches!(
        command,
        TuiCommand::UsageLimits { .. } | TuiCommand::UsageSnapshot { .. }
    )));

    // Session is the default and local data loads independently of limits.
    let loading = draw(&mut app, 100, 30);
    assert!(loading.contains("Usage"), "{loading}");
    assert!(loading.contains("Session"), "{loading}");
    assert!(loading.contains("All time"), "{loading}");
    assert!(
        loading.contains("Active provider limits: refreshing"),
        "{loading}"
    );
    assert!(loading.contains("Loading local usage"), "{loading}");
    assert!(loading.contains("keep this draft"), "{loading}");
    assert_eq!(
        app.transcript.entries, before_entries,
        "opening changed the transcript"
    );
    assert_eq!(
        *app.active_usage(),
        before_usage,
        "opening changed the footer totals"
    );

    let mut session_snapshot = fixture_snapshot(session_scope.clone(), 14, 42_000, "0.18");
    for row in &mut session_snapshot.by_agent {
        row.totals.charges.reported_usd = Default::default();
    }
    for totals in session_snapshot.by_role.values_mut() {
        totals.charges.reported_usd = Default::default();
    }
    let mut short = session_snapshot.by_model[0].clone();
    short.model = "界".into();
    session_snapshot.by_model.push(short);
    app.apply_event(UiControl::UsageSnapshot {
        panel_generation,
        request_generation: session_generation,
        scope: session_scope.clone(),
        result: Ok(Box::new(session_snapshot.clone())),
    });

    // A failed quota fetch never hides local measurements.
    app.apply_usage_limits(LimitsSnapshot {
        request_id: panel_generation,
        route: Some("opencode-go".to_owned()),
        view: LimitsView::Failed {
            message: "provider refused the limits request".to_owned(),
        },
    });

    let screen = draw(&mut app, 180, 80);
    for expected in [
        "Active provider limits: failed",
        "provider refused the limits request",
        "Requests",
        "14",
        "Input",
        "42K+",
        "Output",
        "3.1K",
        "Reported USD",
        "$0.18+",
        "Cache read",
        "28K",
        "Cache write",
        "—",
        "Reasoning",
        "900",
    ] {
        assert!(screen.contains(expected), "missing {expected}: {screen}");
    }
    let top = screen.lines().find(|row| row.contains("Requests")).unwrap();
    let bottom = screen
        .lines()
        .find(|row| row.contains("Cache write"))
        .unwrap();
    for (a, b) in [("Input", "Cache write"), ("Output", "Reasoning")] {
        let column = |row: &str, label: &str| {
            ratatui::text::Span::raw(row.split_once(label).unwrap().0).width()
        };
        assert_eq!(column(top, a), column(bottom, b), "{screen}");
    }
    for field in ["Go allowance", "Go list cost", "Legacy cost", "Unavailable"] {
        assert!(!screen.contains(field), "{screen}");
    }
    assert!(!screen.contains("OpenRouter · vendor/model-a"));
    assert!(!screen.contains("Snapshot ") && !screen.contains("Coverage details"));
    app.catalog.models = vec![
        dx_tui::bridge::ModelRow::new("vendor/model-a", Some("openrouter".into()))
            .with_name(Some("Vendor Model A".into())),
    ];
    app.step_usage_section(true);
    let models = draw(&mut app, 180, 80);
    assert!(
        models.contains("OpenRouter · Vendor Model A") && !models.contains("reviewer"),
        "{models}"
    );
    let positions: Vec<_> = models
        .lines()
        .filter(|l| l.contains("OpenRouter ·"))
        // draw emits one symbol per cell, including the continuation of 界.
        .map(|l| l.split_once("42K+").unwrap().0.chars().count())
        .collect();
    assert_eq!(positions.len(), 2);
    assert_eq!(positions[0], positions[1]);
    assert!(models.contains('█'));
    assert!(draw(&mut app, 32, 40).contains("42K+"));
    app.step_usage_section(true);
    let agents = draw(&mut app, 180, 80);
    assert!(!agents.contains("read_file"));
    for expected in [
        "Purpose",
        "Root",
        "Subagents",
        "unknown agent",
        "normal work",
        "compaction",
        "warming",
        "/btw",
        "unknown legacy purpose",
    ] {
        assert!(agents.contains(expected), "missing {expected}: {agents}");
    }
    assert_eq!(agents.matches("Subagents").count(), 1);
    let mut group = agents
        .lines()
        .skip_while(|line| !line.contains("Subagents"));
    let parent = group.next().unwrap();
    let indent = parent.find("Subagents").unwrap() + 2;
    for (role, requests) in [("General", "3"), ("Reviewer", "2")] {
        let row = group.next().unwrap();
        assert_eq!(row.find(role), Some(indent), "{agents}");
        assert_eq!(
            row.split_once(role).unwrap().1.split_whitespace().next(),
            Some(requests)
        );
    }
    assert!(parent.contains("████████░░░░░░░░"), "{parent}");
    assert!(
        agents
            .lines()
            .any(|l| l.contains("Subagents") && l.split_whitespace().any(|s| s == "5")),
        "{agents}"
    );
    assert!(
        !agents
            .lines()
            .any(|l| l.contains("Agent ") && l.contains("USD"))
    );
    app.step_usage_section(true);
    let tools = draw(&mut app, 180, 80);
    assert!(!tools.contains("Output speed"));
    for expected in [
        "read_file",
        "mcp__alpha_server_with_a_long_name__fetch_repository_issue_list",
        "Direct",
        "Nested",
        "OK",
        "Error",
        "Other",
        "p50",
        "In / Out",
        "blocked 1",
        "cancelled",
        "not executed",
        "truncated",
    ] {
        assert!(tools.contains(expected), "missing {expected}: {tools}");
    }
    app.step_usage_section(true);
    let performance = draw(&mut app, 180, 80);
    assert!(!performance.contains("read_file"));
    app.step_usage_section(true);
    app.step_usage_section(true);
    for expected in [
        "Output speed",
        "38.5 tok/s",
        "Failure rate",
        "25.0%",
        "Cache read fraction",
        "35.0%",
        "p50",
        "p95",
        "First delta",
        "Context estimates",
        "Instructions",
        "400 B",
        "40.0%",
        "██",
    ] {
        assert!(
            performance.contains(expected),
            "missing {expected}: {performance}"
        );
    }
    assert!(screen.contains("keep this draft"), "{screen}");
    for hidden in [
        "Attempts",
        "Retries",
        "Failures",
        "Billable generations",
        "samples",
        "terminal requests",
    ] {
        assert!(!performance.contains(hidden), "{performance}");
    }
    let end = |label: &str, value: &str| {
        let row = performance
            .lines()
            .find(|line| line.contains(label) && line.contains(value))
            .unwrap();
        row.find(value).unwrap() + value.len()
    };
    assert_eq!(
        end("Output speed", "38.5 tok/s"),
        end("Failure rate", "25.0%")
    );
    assert_eq!(
        end("Failure rate", "25.0%"),
        end("Cache read fraction", "35.0%")
    );
    assert_eq!(end("Request", "120ms"), end("Tool", "9ms"));
    assert_eq!(end("First delta", "80ms"), end("Tool", "42ms"));
    assert_eq!(
        draw(&mut app, 180, 80).lines().last().unwrap(),
        before_footer,
        "the footer scope changed"
    );

    // Limits that arrive later are shown beside the local data.
    app.apply_usage_limits(LimitsSnapshot {
        request_id: panel_generation,
        route: Some("opencode-go".to_owned()),
        view: LimitsView::Available {
            windows: vec![
                dx_tui::bridge::LimitWindow {
                    name: "rolling".to_owned(),
                    unit: dx_tui::bridge::LimitUnit::Percent,
                    used_percent: Some(30),
                    remaining_percent: Some(70),
                    amount_used: None,
                    amount_limit: None,
                    status: dx_tui::bridge::LimitStatus::Ok,
                    reset_at: Some(1_795_273_200),
                    fetched_at: 1_795_270_000,
                },
                dx_tui::bridge::LimitWindow {
                    name: "weekly".to_owned(),
                    unit: dx_tui::bridge::LimitUnit::Percent,
                    used_percent: Some(100),
                    remaining_percent: Some(0),
                    amount_used: None,
                    amount_limit: None,
                    status: dx_tui::bridge::LimitStatus::RateLimited,
                    reset_at: None,
                    fetched_at: 1_795_270_000,
                },
            ],
        },
    });
    let limits = draw(&mut app, 140, 40);
    assert!(
        limits.contains("OpenCode Go")
            && limits.lines().any(|l| l.contains("5h")
                && l.contains("30%")
                && l.contains("██")
                && l.contains("░")),
        "{limits}"
    );
    assert!(
        limits.contains("Weekly") && limits.contains("100%") && limits.contains("rate limited"),
        "{limits}"
    );

    // Compact terminals keep the scope controls, local header, and close hint.
    let compact = draw(&mut app, 48, 14);
    assert!(compact.contains("Usage"), "{compact}");
    assert!(compact.contains("Session"), "{compact}");
    assert!(compact.contains("OpenCode Go"), "{compact}");
    app.apply_usage_limits(LimitsSnapshot {
        request_id: panel_generation,
        route: Some("chatgpt".into()),
        view: LimitsView::Available {
            windows: vec![dx_tui::bridge::LimitWindow {
                name: "monthly".into(),
                unit: dx_tui::bridge::LimitUnit::Percent,
                used_percent: None,
                remaining_percent: Some(75),
                amount_used: None,
                amount_limit: None,
                status: dx_tui::bridge::LimitStatus::Ok,
                reset_at: Some(1),
                fetched_at: 0,
            }],
        },
    });
    let monthly = draw(&mut app, 100, 40);
    assert!(
        monthly.contains("ChatGPT")
            && monthly.lines().any(|l| l.contains("Monthly")
                && l.contains("████░")
                && l.contains("25% used")
                && l.contains("reset due")),
        "{monthly}"
    );
    assert!(!monthly.contains("Weekly"), "{monthly}");
    let narrow = draw(&mut app, 32, 40);
    assert!(
        narrow.contains("Monthly") && narrow.contains("25% used"),
        "{narrow}"
    );
    assert!(compact.contains("Esc close"), "{compact}");

    // A LiteLLM key budget renders one "Budget" window with a bar and exact
    // amounts; an uncapped key shows spend alone and no bar.
    app.apply_usage_limits(LimitsSnapshot {
        request_id: panel_generation,
        route: Some("litellm".into()),
        view: LimitsView::Available {
            windows: vec![dx_tui::bridge::LimitWindow {
                name: "Budget".into(),
                unit: dx_tui::bridge::LimitUnit::Usd,
                used_percent: Some(12),
                remaining_percent: Some(88),
                amount_used: Some("1.23".into()),
                amount_limit: Some("10.00".into()),
                status: dx_tui::bridge::LimitStatus::Ok,
                reset_at: Some(1_795_273_200),
                fetched_at: 1_795_270_000,
            }],
        },
    });
    let budget = draw(&mut app, 140, 40);
    assert!(
        budget.contains("LiteLLM")
            && budget.lines().any(|l| l.contains("Budget")
                && l.contains("$1.23 / $10.00")
                && l.contains("█")
                && l.contains("░"))
            && !budget.contains("Monthly"),
        "{budget}"
    );
    app.apply_usage_limits(LimitsSnapshot {
        request_id: panel_generation,
        route: Some("litellm".into()),
        view: LimitsView::Available {
            windows: vec![dx_tui::bridge::LimitWindow {
                name: "Budget".into(),
                unit: dx_tui::bridge::LimitUnit::Usd,
                used_percent: None,
                remaining_percent: None,
                amount_used: Some("4.50".into()),
                amount_limit: None,
                status: dx_tui::bridge::LimitStatus::Ok,
                reset_at: None,
                fetched_at: 1_795_270_000,
            }],
        },
    });
    let uncapped = draw(&mut app, 140, 40);
    assert!(
        uncapped.contains("LiteLLM")
            && uncapped.lines().any(|l| l.contains("Budget")
                && l.contains("$4.50 spent (uncapped)")
                && !l.contains("█")
                && !l.contains("░")),
        "{uncapped}"
    );

    app.step_usage_section(false);
    app.step_usage_section(false);
    let narrow = draw(&mut app, 48, 100);
    for screen in [&narrow, &performance] {
        assert!(
            !screen.contains("serialized")
                && !screen.contains("covered ")
                && !screen.contains("excluded"),
            "{screen}"
        );
        assert!(
            screen.lines().any(|row| row.contains("Instructions")
                && row.contains("400 B")
                && row.contains("40.0%")),
            "{screen}"
        );
        assert!(
            screen
                .lines()
                .any(|row| row.contains("██") && row.contains("▓▓") && row.contains("▒▒")),
            "{screen}"
        );
    }

    // A long MCP name elides in the narrow tool row and keeps its outcomes in
    // the row detail below.
    app.step_usage_section(false);
    let compact_tools = draw(&mut app, 48, 50);
    app.step_usage_section(true);
    app.step_usage_section(true);
    app.step_usage_section(true);
    assert!(
        compact_tools.contains("mcp__alpha_server"),
        "{compact_tools}"
    );
    assert!(compact_tools.contains("Direct 1"), "{compact_tools}");
    assert!(compact_tools.contains("Nested 1"), "{compact_tools}");
    assert!(compact_tools.contains("cancelled 1"), "{compact_tools}");
    assert!(compact_tools.contains("not executed 1"), "{compact_tools}");

    // Session -> All time while a response is still loading.
    app.toggle_usage_scope(&commands);
    let toggled = drain_commands(&mut received);
    assert_eq!(
        toggled.len(),
        1,
        "scope switch must not refetch limits: {toggled:?}"
    );
    let (all_generation, all_scope) = match &toggled[0] {
        TuiCommand::UsageSnapshot {
            panel_generation: generation,
            request_generation,
            scope,
        } => {
            assert_eq!(*generation, panel_generation);
            assert!(*request_generation > session_generation);
            (*request_generation, scope.clone())
        }
        other => panic!("unexpected command {other:?}"),
    };
    assert_eq!(all_scope, UsageScope::AllTime);
    assert_eq!(app.usage_panel_scope(), Some(UsagePanelScope::AllTime));

    let loading_all = draw(&mut app, 100, 30);
    assert!(loading_all.contains("All time"), "{loading_all}");
    assert!(loading_all.contains("Loading local usage"), "{loading_all}");
    assert!(
        !loading_all.contains("42K") && !loading_all.contains("$0.18+"),
        "session data leaked into the all-time view: {loading_all}"
    );

    // A late session response must not replace the loading all-time view.
    app.apply_event(UiControl::UsageSnapshot {
        panel_generation,
        request_generation: session_generation,
        scope: session_scope.clone(),
        result: Ok(Box::new(session_snapshot.clone())),
    });
    let still_all = draw(&mut app, 100, 30);
    assert!(still_all.contains("Loading local usage"), "{still_all}");
    assert!(!still_all.contains("42K"), "{still_all}");

    let all_snapshot = fixture_snapshot(all_scope.clone(), 99, 99_000, "2.50");
    app.apply_event(UiControl::UsageSnapshot {
        panel_generation,
        request_generation: all_generation,
        scope: all_scope.clone(),
        result: Ok(Box::new(all_snapshot.clone())),
    });
    let all_screen = draw(&mut app, 140, 60);
    assert!(all_screen.contains("99K+"), "{all_screen}");
    assert!(all_screen.contains("$2.50+"), "{all_screen}");

    // All time -> Session while the all-time response is still on its way.
    app.toggle_usage_scope(&commands);
    let back = drain_commands(&mut received);
    let (back_generation, back_scope) = match &back[0] {
        TuiCommand::UsageSnapshot {
            panel_generation: generation,
            request_generation,
            scope,
        } => {
            assert_eq!(*generation, panel_generation);
            assert!(*request_generation > all_generation);
            (*request_generation, scope.clone())
        }
        other => panic!("unexpected command {other:?}"),
    };
    assert_eq!(back_scope, session_scope);
    assert_eq!(app.usage_panel_scope(), Some(UsagePanelScope::Session));

    // A stale all-time response cannot overwrite the session view.
    app.apply_event(UiControl::UsageSnapshot {
        panel_generation,
        request_generation: all_generation,
        scope: all_scope,
        result: Ok(Box::new(all_snapshot)),
    });
    let still_loading_session = draw(&mut app, 100, 30);
    assert!(
        still_loading_session.contains("Session"),
        "{still_loading_session}"
    );
    assert!(
        still_loading_session.contains("Loading local usage"),
        "{still_loading_session}"
    );
    assert!(
        !still_loading_session.contains("99K"),
        "a stale all-time response overwrote the session view: {still_loading_session}"
    );

    app.apply_event(UiControl::UsageSnapshot {
        panel_generation,
        request_generation: back_generation,
        scope: back_scope,
        result: Ok(Box::new(session_snapshot)),
    });
    let session_again = draw(&mut app, 140, 60);
    assert!(session_again.contains("42K+"), "{session_again}");
    assert!(session_again.contains("$0.18+"), "{session_again}");
    assert!(!session_again.contains("99K"), "{session_again}");

    // Escape/close returns to the unchanged composer and sends only the
    // limits-close command.
    app.close_usage_panel(&commands);
    assert!(!app.usage_panel_open());
    let closed = drain_commands(&mut received);
    assert_eq!(
        closed,
        vec![TuiCommand::UsageLimitsClosed { panel_generation }]
    );
    assert_eq!(app.input(), "keep this draft");
    assert_eq!(app.transcript.entries, before_entries);
    assert_eq!(*app.active_usage(), before_usage);
    let after = draw(&mut app, 180, 80);
    assert!(!after.contains("Loading local usage"), "{after}");
    assert!(after.contains("keep this draft"), "{after}");
    assert_eq!(after.lines().last().unwrap(), before_footer);
}

#[test]
fn usage_panel_empty_history_and_quota_unavailable() {
    use dx_core::metrics::UsageScope;
    use dx_tui::bridge::{LimitsSnapshot, LimitsView, TuiCommand};

    let mut app = state();
    let (commands, mut received) = dx_tui::bridge::command_channel();

    app.open_usage_panel(&commands);
    let opened = drain_commands(&mut received);
    let (panel_generation, request_generation, scope) = opened
        .iter()
        .find_map(|command| match command {
            TuiCommand::UsageSnapshot {
                panel_generation,
                request_generation,
                scope,
            } => Some((*panel_generation, *request_generation, scope.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        scope,
        UsageScope::Session {
            session_id: "session-1".to_owned()
        }
    );

    app.apply_usage_limits(LimitsSnapshot {
        request_id: panel_generation,
        route: Some("openrouter".to_owned()),
        view: LimitsView::Unavailable {
            reason: "not a subscription".to_owned(),
        },
    });
    app.apply_event(UiControl::UsageSnapshot {
        panel_generation,
        request_generation,
        scope,
        result: Ok(Box::new(empty_snapshot(UsageScope::Session {
            session_id: "session-1".to_owned(),
        }))),
    });

    let screen = draw(&mut app, 100, 40);
    assert!(
        screen.contains("No usage recorded in this scope yet."),
        "{screen}"
    );
    assert!(
        !screen.contains("not a subscription")
            && !screen.contains("Provider usage")
            && !screen.contains("Active provider limits"),
        "{screen}"
    );
    assert!(!screen.contains("Reported USD"));
    app.step_usage_section(false);
    app.step_usage_section(false);
    let empty = draw(&mut app, 100, 60);
    assert!(
        empty.contains("No usage recorded")
            && !empty.contains("Output speed")
            && !empty.contains("Context estimates"),
        "{empty}"
    );
    assert!(
        !screen.contains("$0.00"),
        "empty history fabricated a cost: {screen}"
    );
    assert!(app.active_usage().cost_usd.value().is_none());
}

#[test]
fn usage_panel_failed_snapshot_renders_error_controls_and_limits() {
    use dx_core::metrics::UsageScope;
    use dx_tui::bridge::{LimitsSnapshot, LimitsView, TuiCommand};

    let mut app = state();
    app.set_input("draft stays");
    let (commands, mut received) = dx_tui::bridge::command_channel();

    app.open_usage_panel(&commands);
    let opened = drain_commands(&mut received);
    let (panel_generation, request_generation, scope) = opened
        .iter()
        .find_map(|command| match command {
            TuiCommand::UsageSnapshot {
                panel_generation,
                request_generation,
                scope,
            } => Some((*panel_generation, *request_generation, scope.clone())),
            _ => None,
        })
        .expect("snapshot request");
    assert_eq!(
        scope,
        UsageScope::Session {
            session_id: "session-1".to_owned()
        }
    );

    app.apply_usage_limits(LimitsSnapshot {
        request_id: panel_generation,
        route: Some("opencode-go".to_owned()),
        view: LimitsView::Unavailable {
            reason: "account changed; reopen usage for current limits".to_owned(),
        },
    });
    app.apply_event(UiControl::UsageSnapshot {
        panel_generation,
        request_generation,
        scope,
        result: Err("state directory is unreadable".to_owned()),
    });

    let screen = draw(&mut app, 100, 30);
    assert!(screen.contains("Usage"), "{screen}");
    assert!(screen.contains("Session"), "{screen}");
    assert!(
        screen.contains("Cannot load local usage: state directory is unreadable"),
        "{screen}"
    );
    assert!(
        screen.contains("Provider usage unavailable")
            && screen.contains("account changed; reopen usage"),
        "{screen}"
    );
    assert!(screen.contains("Esc close"), "{screen}");
    assert!(screen.contains("draft stays"), "{screen}");
}

#[test]
fn usage_context_without_performance_samples() {
    use dx_tui::bridge::TuiCommand;

    let mut app = state();
    let (commands, mut received) = dx_tui::bridge::command_channel();
    app.open_usage_panel(&commands);
    let opened = drain_commands(&mut received);
    let (panel_generation, request_generation, scope) = opened
        .iter()
        .find_map(|command| match command {
            TuiCommand::UsageSnapshot {
                panel_generation,
                request_generation,
                scope,
            } => Some((*panel_generation, *request_generation, scope.clone())),
            _ => None,
        })
        .expect("snapshot request");

    let mut snapshot = empty_snapshot(scope.clone());
    snapshot.context_estimates = fixture_snapshot(scope.clone(), 2, 200, "0.10").context_estimates;
    for share in &mut snapshot.context_estimates.shares {
        share.bytes *= 10_000;
    }
    app.apply_event(UiControl::UsageSnapshot {
        panel_generation,
        request_generation,
        scope,
        result: Ok(Box::new(snapshot)),
    });
    app.step_usage_section(false);
    app.step_usage_section(false);
    let screen = draw(&mut app, 120, 60);
    assert!(
        screen.contains("Context estimates")
            && screen.contains("4 MB")
            && screen.contains("800 KB")
            && screen.contains("▓▓")
            && !screen.contains("No usage recorded")
            && !screen.contains("Output speed"),
        "{screen}"
    );
}

#[test]
fn usage_history_shows_daily_metrics_on_a_shared_week_scale() {
    use dx_core::metrics::UsageScope;
    use dx_tui::bridge::TuiCommand;

    let mut app = state();
    let (commands, mut received) = dx_tui::bridge::command_channel();
    app.open_usage_panel(&commands);
    drain_commands(&mut received);
    app.toggle_usage_scope(&commands);
    let opened = drain_commands(&mut received);
    let (panel_generation, request_generation, scope) = opened
        .iter()
        .find_map(|command| match command {
            TuiCommand::UsageSnapshot {
                panel_generation,
                request_generation,
                scope,
            } => Some((*panel_generation, *request_generation, scope.clone())),
            _ => None,
        })
        .expect("snapshot request");

    let mut snapshot = empty_snapshot(scope.clone());
    snapshot.trends = fixture_snapshot(UsageScope::AllTime, 2, 200, "0.10").trends;
    snapshot.scope = scope.clone();
    let monday = 1_797_206_400;
    snapshot.coverage.generated_at = monday + 3 * 86_400;
    snapshot.trends.daily[0].starts_at = monday;
    snapshot.trends.daily[1].starts_at = monday + 2 * 86_400;
    snapshot.trends.daily[1].totals.input_tokens = fixture_u64_total(&[Some(220)]);

    app.apply_event(UiControl::UsageSnapshot {
        panel_generation,
        request_generation,
        scope,
        result: Ok(Box::new(snapshot)),
    });

    app.step_usage_section(false);
    let short = draw(&mut app, 48, 16);
    assert!(
        short.contains("[ ] week") && short.contains("t today"),
        "{short}"
    );
    for width in [100, 48, 32] {
        let screen = draw(&mut app, width, 60);
        for label in [
            "Mon",
            "Tue",
            "Wed",
            "Thu",
            "Fri",
            "Sat",
            "Sun",
            "360 tokens",
            "UTC",
            "█",
        ] {
            assert!(screen.contains(label), "missing {label}: {screen}");
        }
        if width >= 48 {
            for (name, first, third) in [
                ("Requests", "1", "2"),
                ("Input", "100", "220"),
                ("Output", "20", "20"),
            ] {
                let row = screen.lines().find(|row| row.contains(name)).unwrap();
                let values = row
                    .split_once(name)
                    .unwrap()
                    .1
                    .split_whitespace()
                    .collect::<Vec<_>>();
                assert_eq!(&values[..3], &[first, "0", third], "{screen}");
            }
        }
    }
}

#[test]
fn rewind_selection_highlights_the_selected_prompt_and_shows_its_footer_hint() {
    use dx_core::policy::Mode;

    let mut app = state();
    app.transcript.entries = vec![
        Entry::User("first prompt".to_owned(), Mode::Coding),
        Entry::Assistant("first reply".to_owned()),
        Entry::User("second prompt".to_owned(), Mode::Coding),
        Entry::Assistant("second reply".to_owned()),
    ];
    app.enter_rewind();

    let buffer = draw_buffer(&mut app, 100, 24);
    let screen = screen_text(&buffer);
    let footer = screen.trim_end().lines().last().unwrap();
    assert!(
        footer.contains("↑↓ choose · Enter rewind · Esc cancel"),
        "{footer}"
    );
    assert!(screen.contains('▸'), "{screen}");

    let marker = row_containing(&buffer, "▸");
    let second = row_containing(&buffer, "second prompt");
    assert!(row_is_reversed(&buffer, second), "{screen}");
    assert!(marker <= second && second - marker <= 2, "{screen}");
    assert!(
        !row_is_reversed(&buffer, row_containing(&buffer, "first prompt")),
        "{screen}"
    );

    app.rewind_older();
    let buffer = draw_buffer(&mut app, 100, 24);
    let screen = screen_text(&buffer);
    assert!(
        row_is_reversed(&buffer, row_containing(&buffer, "first prompt")),
        "{screen}"
    );
    assert!(
        !row_is_reversed(&buffer, row_containing(&buffer, "second prompt")),
        "{screen}"
    );
}

#[test]
fn rewind_selection_scrolls_an_older_prompt_into_view() {
    use dx_core::policy::Mode;

    let mut app = state();
    let mut entries = vec![Entry::User("OLDEST-PROMPT".to_owned(), Mode::Coding)];
    for index in 0..30 {
        entries.push(Entry::Assistant(format!("filler answer {index}")));
    }
    entries.push(Entry::User("LATEST-PROMPT".to_owned(), Mode::Coding));
    entries.push(Entry::Assistant("latest reply".to_owned()));
    app.transcript.entries = entries;
    app.enter_rewind();

    let mut layout = TranscriptLayout::default();
    let newest = screen_text(&draw_buffer_with_layout(&mut app, &mut layout, 80, 24));
    assert!(newest.contains("LATEST-PROMPT"), "{newest}");
    assert!(!newest.contains("OLDEST-PROMPT"), "{newest}");

    app.rewind_older();
    let oldest = screen_text(&draw_buffer_with_layout(&mut app, &mut layout, 80, 24));
    assert!(oldest.contains("OLDEST-PROMPT"), "{oldest}");
    assert!(oldest.contains('▸'), "{oldest}");
    assert!(app.transcript.scroll > 0);

    app.rewind_newer();
    let newest = screen_text(&draw_buffer_with_layout(&mut app, &mut layout, 80, 24));
    assert!(newest.contains("LATEST-PROMPT"), "{newest}");
    assert!(!newest.contains("OLDEST-PROMPT"), "{newest}");
}

#[test]
fn rewind_highlight_does_not_leak_into_a_member_view() {
    use dx_core::policy::Mode;

    let mut app = state();
    app.transcript.entries = vec![
        Entry::User("session prompt".to_owned(), Mode::Coding),
        Entry::Assistant("session answer".to_owned()),
    ];
    app.enter_rewind();
    assert!(app.rewind_active());

    working_member(&mut app);
    let view = app.agents.views[0].clone();
    app.open_member(&view);

    let screen = draw(&mut app, 80, 24);
    assert!(
        !screen.contains('▸'),
        "the member view drew the session rewind marker: {screen}"
    );
    assert!(app.rewind_active());
    assert_eq!(app.rewind_highlight(), Some(0));
}

#[test]
fn a_question_overlay_draws_over_an_active_rewind_selection() {
    use dx_core::policy::Mode;
    use dx_core::question::{Question, QuestionOption, QuestionRequest};
    use dx_tui::question::QuestionProgress;

    let mut app = state();
    app.transcript.entries = vec![
        Entry::User("first prompt".to_owned(), Mode::Coding),
        Entry::Assistant("first reply".to_owned()),
    ];
    app.enter_rewind();
    app.overlays.question = Some(QuestionProgress::begin(QuestionRequest {
        questions: vec![Question {
            header: "Scope".to_owned(),
            question: "Which file?".to_owned(),
            options: vec![QuestionOption {
                label: "a.rs".to_owned(),
                description: "the first one".to_owned(),
                preview: None,
            }],
            multi_select: false,
        }],
    }));

    let screen = draw(&mut app, 100, 30);
    assert!(screen.contains("Which file?"), "{screen}");
    assert!(app.rewind_active());
    assert_eq!(app.rewind_highlight(), Some(0));
}
