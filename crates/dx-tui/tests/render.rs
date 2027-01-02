use std::path::PathBuf;

use dx_core::event::{AgentEvent, ProcessState};
use dx_core::metrics::{
    Coverage, Performance, SCHEMA_VERSION, UsageScope, UsageSnapshotV1, UsageTotalsV1,
};
use dx_core::tool::ToolStatus;
use dx_core::usage::{Decimal, Total};
use dx_core::{ChildStatus, TaskState, TurnFinishReason};
use dx_tui::bridge::{TuiCommand, UiControl};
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
            .nth(1)
            .unwrap()
            .starts_with("     answer starts here"),
        "{screen}"
    );
}

#[test]
fn a_full_transcript_has_a_blank_row_at_both_edges() {
    let mut app = state();
    app.apply_event(UiControl::HistoryRestored {
        entries: Vec::new(),
    });
    app.transcript.entries.push(Entry::Assistant(
        (0..40).map(|i| format!("answer {i}  \n")).collect(),
    ));
    let screen = draw(&mut app, 80, 24);
    let rows: Vec<_> = screen.lines().collect();
    let composer = rows
        .iter()
        .position(|row| row.trim_start().starts_with('┃'))
        .unwrap();
    assert!(
        rows[0].trim().is_empty() && rows[1].contains("answer"),
        "{screen}"
    );
    assert!(rows[composer - 1].trim().is_empty(), "{screen}");
    assert!(rows[composer - 2].contains("answer 39"), "{screen}");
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
fn tool_cards_composer_footer_and_jump_share_horizontal_bounds() {
    for width in [120_u16, 110, 50] {
        let mut app = state();
        app.transcript.expanded = true;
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
            facts: None,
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
        let card = row_with("✓ Ran printf sample");
        let draft = row_with("draft text");
        let footer = row_with("/work/project/sub (main)");
        let left = symbol_column(card, "┃");
        let context = format!("width={width}");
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

    for y in 1..4 {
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
    assert!(row_text(&buffer, 2).starts_with("  ┃  my plan request"));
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
        facts: None,
    }];
    let collapsed = draw(&mut app, 80, 24);
    assert_eq!(
        collapsed.lines().nth(1).unwrap().trim_end(),
        "     ✓ Read 1 file"
    );
    assert!(!collapsed.contains("one detail"));
    app.toggle_expanded();
    let expanded = draw(&mut app, 80, 24);
    assert_eq!(
        expanded.lines().nth(1).unwrap().trim_end(),
        "  ┃  ✓ Read notes.txt"
    );
    assert!(
        expanded
            .lines()
            .nth(2)
            .unwrap()
            .starts_with("  ┃    one detail")
    );
    app.toggle_expanded();
    if let Entry::Tool { status, .. } = &mut app.transcript.entries[0] {
        *status = "error".into();
    }
    let collapsed = draw(&mut app, 80, 24);
    assert_eq!(
        collapsed.lines().nth(1).unwrap().trim_end(),
        "     ✗ Read 1 file"
    );
    app.toggle_expanded();
    let buffer = draw_buffer_with_layout(&mut app, &mut TranscriptLayout::default(), 80, 24);
    assert!(row_text(&buffer, 1).starts_with("  ┃  ✗ Read notes.txt"));
    assert_eq!(buffer.cell((5, 1)).unwrap().fg, app.theme.error);
    assert!(row_text(&buffer, 2).starts_with("  ┃    one detail"));
}

#[test]
fn captured_shell_text_is_clean_and_dim() {
    let mut app = state();
    app.transcript.expanded = true;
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
        facts: None,
    }];
    let buffer = draw_buffer_with_layout(&mut app, &mut TranscriptLayout::default(), 80, 24);
    assert!(row_text(&buffer, 1).starts_with("  ┃  ✓ Ran printf green"));
    assert_eq!(row_text(&buffer, 2).trim_end(), "  ┃    green");
    assert_eq!(
        buffer.cell((7, 2)).unwrap().fg,
        ratatui::style::Color::Green
    );
    assert!(row_text(&buffer, 3).starts_with("  ┃    (capture truncated)"));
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
fn footer_sheds_secondary_details_at_compact_widths() {
    let mut app = state();
    app.catalog.context_limit = Some(925_000);
    app.usage.input_tokens = Total::from(35_000);
    app.usage.output_tokens = Total::from(2_040);
    app.usage.context_used = Some(37_040);
    app.usage.cache_hit_rate = Some(0.82);
    app.usage.cost_usd = Total::from(Decimal::parse("0.28").expect("decimal"));

    let wide = draw(&mut app, 110, 24);
    let wide_footer = wide.trim_end().lines().last().unwrap();
    assert!(wide_footer.contains("$0.28 · ? commands"), "{wide_footer}");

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
    assert!(!draw(&mut app, 110, 24).contains("$0.28"));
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
            .contains("↑43k (R86k W14k) ↓1.7k CH60.4% 144.7k (14.5%) <$0.01 · ? commands"),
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

    assert!(
        screen.lines().nth(1).unwrap().contains("dx v0.1.0"),
        "{screen}"
    );
    assert!(
        screen.lines().nth(2).unwrap().contains("Breathe out code."),
        "{screen}"
    );
    assert!(!screen.contains("ctrl+o expand tool output"), "{screen}");
    assert!(screen.contains("Breathe out code."), "{screen}");

    let mut resumed = state();

    resumed.apply_event(UiControl::HistoryRestored {
        entries: vec![dx_core::event::HistoryEntry {
            compaction: None,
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
            identity: dx_core::event::HistoryIdentity::default(),
            facts: None,
            skill: None,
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

    assert!(top.contains("Line 01"), "{top}");

    app.transcript
        .entries
        .push(Entry::Info("line 41".to_owned()));

    let after = draw_with_layout(&mut app, &mut layout, 60, 12);

    assert!(after.contains("Line 01"), "the viewport moved: {after}");

    // Following the tail still tracks new content.
    app.transcript.scroll = 0;

    let tail = draw_with_layout(&mut app, &mut layout, 60, 12);

    assert!(tail.contains("Line 41"), "{tail}");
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

    assert!(top.contains("Line 12"), "{top}");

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
        facts: None,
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
        facts: None,
    });

    let screen = draw(&mut app, 100, 30);

    assert!(
        screen.contains("✓ Searched \"steering recall\""),
        "{screen}"
    );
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
        facts: None,
    });

    let collapsed = draw(&mut app, 100, 30);

    assert!(collapsed.contains("✓ Ran 1 command"), "{collapsed}");
    assert!(!collapsed.contains("FIRST-TOOL-LINE"), "{collapsed}");
    assert!(!collapsed.contains("FINAL-TOOL-LINE"), "{collapsed}");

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
    app.transcript.expanded = true;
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
        facts: Some(dx_core::tool::ToolDisplayFacts {
            shell: Some(Box::new(dx_core::tool::ShellFacts {
                exit_code: Some(1),
                signal: None,
                timed_out: false,
                cancelled: false,
            })),
            ..dx_core::tool::ToolDisplayFacts::default()
        }),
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
        facts: None,
    });

    let screen = draw(&mut app, 60, 20);
    let squeezed = screen
        .replace('┃', "")
        .split_whitespace()
        .collect::<String>();

    assert!(screen.contains("✓ Ran cargo test"), "{screen}");
    assert!(squeezed.contains("--all-features"), "{screen}");
    assert!(squeezed.contains("--nocapture"), "{screen}");
    assert!(!screen.contains('…'), "{screen}");
}

#[test]
fn a_denied_tool_result_renders_in_full_and_is_not_collapsed() {
    let mut app = state();
    app.transcript.expanded = true;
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
        facts: None,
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
        facts: None,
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
        screen.contains("Error: Provider authentication failed"),
        "{screen}"
    );
}

#[test]
fn warning_entries_are_yellow_capitalized_and_labelled() {
    let mut app = state();
    app.apply_event(AgentEvent::Warning {
        message: "model catalog unavailable".to_owned(),
    });
    let width = 90;
    let height = 24;
    let buffer = draw_buffer(&mut app, width, height);
    let mut screen = String::new();
    for y in 0..height {
        for x in 0..width {
            screen.push_str(buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "));
        }
        screen.push('\n');
    }

    assert!(
        screen.contains("▲ Warning: Model catalog unavailable"),
        "{screen}"
    );
    let mut seen_warning = false;
    for y in 0..height {
        for x in 0..width {
            let cell = buffer.cell((x, y)).expect("cell");
            if cell.symbol() == "▲" {
                assert_eq!(cell.fg, app.theme.warning);
                seen_warning = true;
            }
        }
    }
    assert!(seen_warning, "no warning glyph was drawn: {screen}");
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

    assert!(screen.contains("Commands"), "{screen}");
    assert!(screen.contains("Search:"), "{screen}");
    assert!(screen.contains("esc"), "{screen}");
    assert!(!screen.contains("Command palette"), "{screen}");
    assert!(!screen.contains("Esc close"), "{screen}");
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
        skill: None,
        skill_truncated: false,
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
    assert!(screen.contains("Enter activate"), "{screen}");
}

#[test]
fn a_rejected_command_keeps_a_visible_usage_row() {
    let mut app = state();

    app.set_status("usage: /plan".to_owned());
    let screen = draw(&mut app, 100, 30);
    assert!(screen.contains("usage: /plan"), "{screen}");
}

#[test]
fn cleared_skill_completion_renders_unselected_and_arrows_advance() {
    use dx_tui::bridge::{SkillView, SkillsSnapshot};

    fn skill(name: &str) -> SkillView {
        SkillView {
            name: name.to_owned(),
            description: format!("{name} skill."),
            source: "user".to_owned(),
            commit: None,
            accepts_value: false,
        }
    }

    fn cleared_state() -> AppState {
        let mut app = state();
        app.apply_skills(SkillsSnapshot {
            loaded: true,
            epoch: 1,
            target: None,
            generation: 1,
            skills: vec![skill("review"), skill("alpha"), skill("release")],
        });
        app.set_input("/skill:");
        assert_eq!(
            app.selected_completion().map(|row| row.label()),
            Some("/skill:review".to_owned())
        );
        app.apply_skills(SkillsSnapshot {
            loaded: true,
            epoch: 1,
            target: None,
            generation: 2,
            skills: vec![skill("alpha"), skill("release")],
        });
        assert!(app.selected_completion().is_none());

        app
    }

    // A removed chosen skill leaves every remaining row visibly unselected,
    // matching the cleared state that blocks Enter and Tab.
    let mut app = cleared_state();
    assert!(!app.complete_selected());
    assert_eq!(app.input(), "/skill:");
    let buffer = draw_buffer(&mut app, 100, 30);
    let screen = screen_text(&buffer);
    for name in ["/skill:alpha", "/skill:release"] {
        let y = row_containing(&buffer, name);
        let row = row_text(&buffer, y);
        assert!(!row.contains('>'), "cleared row looked selected: {row:?}");
        assert!(
            !(0..buffer.area.width).any(|x| {
                buffer
                    .cell((x, y))
                    .is_some_and(|cell| cell.bg == app.theme.element)
            }),
            "cleared row kept selection background: {row:?}\n{screen}"
        );
    }

    // The first Down selects the first visible row instead of skipping it.
    let mut down = cleared_state();
    down.move_completion(true);
    assert_eq!(
        down.selected_completion().map(|row| row.label()),
        Some("/skill:alpha".to_owned())
    );

    // The first Up selects the last visible row, matching how arrow recovery
    // behaves when a palette selection disappears.
    let mut up = cleared_state();
    up.move_completion(false);
    assert_eq!(
        up.selected_completion().map(|row| row.label()),
        Some("/skill:release".to_owned())
    );
}

#[test]
fn completion_rows_show_their_argument_hint() {
    let mut app = state();

    app.set_input("/re".to_owned());
    app.refresh_completions();

    let screen = draw(&mut app, 100, 30);

    assert!(screen.contains("<level>"), "{screen}");
    assert!(screen.contains("[session-id]"), "{screen}");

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
    assert!(screen.contains("ChatGPT"), "{screen}");
    assert!(screen.contains("Callback URL"), "{screen}");
    assert!(screen.contains('•'), "{screen}");
    assert!(screen.contains("ctrl+o open browser"), "{screen}");
    assert!(!screen.contains("Callback (hidden):"), "{screen}");
    assert!(!screen.contains("Continue with"), "{screen}");
    assert!(!screen.contains("SSH:"), "{screen}");
    assert!(!screen.contains("private-callback"), "{screen}");
}

#[test]
fn the_api_key_modal_names_the_provider_without_credential_status() {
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

    assert!(screen.contains("OpenCode Go"), "{screen}");
    assert!(screen.contains("API key"), "{screen}");
    assert!(screen.contains('•'), "{screen}");
    assert!(!screen.contains("API key (hidden):"), "{screen}");
    assert!(!screen.contains("Credential:"), "{screen}");
    assert!(!screen.contains("environment"), "{screen}");
    assert!(!screen.contains("Sign in to"), "{screen}");
    assert!(!screen.contains("Enter: save"), "{screen}");
    assert!(!screen.contains("typed-go-key"), "{screen}");
}

#[test]
fn the_litellm_login_modal_shows_the_url_step_and_error() {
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

    assert!(screen.contains("LiteLLM"), "{screen}");
    assert!(screen.contains("Gateway URL"), "{screen}");
    assert!(screen.contains("not a url"), "{screen}");
    assert!(!screen.contains("Gateway URL: not a url"), "{screen}");
    assert!(!screen.contains("Sign in to"), "{screen}");
    assert!(!screen.contains("Enter: next"), "{screen}");
    assert!(!screen.contains("Effective URL:"), "{screen}");
    assert!(!screen.contains("Saved URL in auth.json:"), "{screen}");
    assert!(screen.contains("invalid LiteLLM URL"), "{screen}");
    assert!(
        !screen.contains("Leave blank to keep the current URL."),
        "the obsolete blank-URL notice came back: {screen}"
    );
}

#[test]
fn the_litellm_login_url_step_hides_env_precedence_notices() {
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

    assert!(screen.contains("http://typed.example:4000/v1"), "{screen}");
    assert!(!screen.contains("Effective URL:"), "{screen}");
    assert!(!screen.contains("Saved URL in auth.json:"), "{screen}");
    assert!(!screen.contains("LITELLM_BASE_URL"), "{screen}");
    assert!(!screen.contains("env.example"), "{screen}");
    assert!(!screen.contains("Credential:"), "{screen}");
    assert!(!screen.contains("environment"), "{screen}");
}

#[test]
fn the_litellm_login_key_step_masks_the_key_without_credential_notices() {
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

    assert!(screen.contains("LiteLLM"), "{screen}");
    assert!(screen.contains("API key"), "{screen}");
    assert!(screen.contains('•'), "{screen}");
    assert!(!screen.contains("API key (hidden):"), "{screen}");
    assert!(!screen.contains("Gateway:"), "{screen}");
    assert!(!screen.contains("gateway.example"), "{screen}");
    assert!(!screen.contains("Sign in to"), "{screen}");
    assert!(!screen.contains("Enter: save"), "{screen}");
    assert!(!screen.contains("Credential:"), "{screen}");
    assert!(!screen.contains("stored in auth.json"), "{screen}");
    assert!(!screen.contains("sk-litellm-secret"), "{screen}");
}

#[test]
fn the_litellm_login_key_step_hides_the_env_gateway_notice() {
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

    assert!(screen.contains("API key"), "{screen}");
    assert!(!screen.contains("Gateway:"), "{screen}");
    assert!(!screen.contains("env.example"), "{screen}");
    assert!(!screen.contains("typed.example"), "{screen}");
    assert!(!screen.contains("LITELLM_BASE_URL"), "{screen}");
    assert!(!screen.contains("Credential:"), "{screen}");
    assert!(!screen.contains("sk-litellm-secret"), "{screen}");
}

#[test]
fn login_layout_uses_provider_names_only_and_labels_above_fields() {
    // API key: provider title, label above the masked field, no old notices.
    let mut app = state();
    app.login.modal = Some(dx_tui::state::LoginModal {
        buffer: dx_core::Secret::new("typed-go-key"),
        api_key_provider: Some("opencode-go"),
        ..Default::default()
    });
    let screen = draw(&mut app, 80, 20);
    let lines = screen.lines().collect::<Vec<_>>();
    let label = lines
        .iter()
        .position(|line| line.contains("API key"))
        .expect("label shown");
    let field = lines
        .iter()
        .position(|line| line.contains('•'))
        .expect("masked field shown");
    assert!(label < field, "label is not above field:\n{screen}");
    for removed in [
        "Credential:",
        "environment",
        "Enter: save",
        "Sign in to",
        "SSH:",
        "API key (hidden):",
    ] {
        assert!(!screen.contains(removed), "{removed} in {screen}");
    }
    assert!(!screen.contains("typed-go-key"), "{screen}");

    // LiteLLM URL: label above the visible input, validation error kept.
    let mut app = state();
    app.login.modal = Some(dx_tui::state::LoginModal {
        api_key_provider: Some("litellm"),
        litellm_stage: Some(dx_tui::state::LitellmLoginStage::Url),
        litellm_url_input: "not-a-url".to_owned(),
        litellm_error: Some("invalid LiteLLM URL: enter a gateway URL".to_owned()),
        ..Default::default()
    });
    let screen = draw(&mut app, 80, 20);
    let lines = screen.lines().collect::<Vec<_>>();
    let label = lines
        .iter()
        .position(|line| line.contains("Gateway URL"))
        .expect("label shown");
    let input = lines
        .iter()
        .position(|line| line.contains("not-a-url"))
        .expect("input shown");
    assert!(label < input, "label is not above input:\n{screen}");
    assert!(screen.contains("invalid LiteLLM URL"), "{screen}");
    for removed in [
        "Effective URL:",
        "LITELLM_BASE_URL",
        "Credential:",
        "SSH:",
        "Enter:",
    ] {
        assert!(!screen.contains(removed), "{removed} in {screen}");
    }

    // LiteLLM key: provider title, label above masked key, no status/env.
    let mut app = state();
    app.login.modal = Some(dx_tui::state::LoginModal {
        buffer: dx_core::Secret::new("sk-litellm-secret"),
        api_key_provider: Some("litellm"),
        litellm_stage: Some(dx_tui::state::LitellmLoginStage::Key),
        litellm_url: Some("http://gateway.example/v1".to_owned()),
        ..Default::default()
    });
    let screen = draw(&mut app, 80, 20);
    let lines = screen.lines().collect::<Vec<_>>();
    let label = lines
        .iter()
        .position(|line| line.contains("API key"))
        .expect("label shown");
    let field = lines
        .iter()
        .position(|line| line.contains('•'))
        .expect("masked field shown");
    assert!(label < field, "label is not above field:\n{screen}");
    for removed in [
        "Gateway:",
        "Credential:",
        "LITELLM_BASE_URL",
        "sk-litellm-secret",
    ] {
        assert!(!screen.contains(removed), "{removed} in {screen}");
    }

    // Provider picker: the four provider names alone, without old suffixes.
    let mut app = state();
    app.open_login_picker();
    let picker = draw(&mut app, 80, 20);
    for name in ["LiteLLM", "OpenRouter", "OpenCode Go", "ChatGPT"] {
        assert!(picker.contains(name), "{name} missing from {picker}");
    }
    for removed in ["Sign in", "API key", "sign-in", "endpoint +"] {
        assert!(!picker.contains(removed), "{removed} in {picker}");
    }
}

#[test]
fn login_layout_wraps_and_scrolls_long_chatgpt_url() {
    let url = format!(
        "https://auth.openai.com/api/accounts/authorize?client_id=demo&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback&response_type=code&state={}&tail=TAILMARKER",
        "abcdefghijklmnopqrstuvwxyz0123456789".repeat(3)
    );
    let callback_secret = "private-callback-secret";
    let mut app = state();
    app.login.modal = Some(dx_tui::state::LoginModal {
        buffer: dx_core::Secret::new(callback_secret),
        authorization_url: Some(dx_core::Secret::new(url.clone())),
        ..Default::default()
    });

    // A 30x8 terminal still keeps the field, the footer action and a scrolling
    // URL region; every wrapped character is reachable.
    let first = draw(&mut app, 30, 8);
    assert!(first.contains("ChatGPT"), "{first}");
    assert!(first.contains("Callback URL"), "{first}");
    assert!(first.contains("ctrl+o open browser"), "{first}");
    assert!(first.contains('•'), "{first}");
    assert!(!first.contains(callback_secret), "{first}");
    let lines = first.lines().collect::<Vec<_>>();
    let field = lines
        .iter()
        .position(|line| line.contains('•'))
        .expect("masked callback visible");
    let footer = lines
        .iter()
        .position(|line| line.contains("ctrl+o open browser"))
        .expect("action visible");
    assert!(field < footer, "footer is below the field:\n{first}");

    let wrapped = dx_tui::ui::composer_lines(&url, 27);
    assert!(
        wrapped.len() > 2,
        "the synthetic URL must wrap: {wrapped:?}"
    );
    let mut seen = String::new();
    for (scroll, line) in wrapped.iter().enumerate() {
        if let Some(modal) = app.login.modal.as_mut() {
            modal.url_scroll = scroll;
        }
        let screen = draw(&mut app, 30, 8);
        assert!(screen.contains("Callback URL"), "{screen}");
        assert!(screen.contains("ctrl+o open browser"), "{screen}");
        assert!(screen.contains('•'), "{screen}");
        assert!(!screen.contains(callback_secret), "{screen}");
        assert!(!screen.to_ascii_lowercase().contains("ssh:"), "{screen}");
        assert!(
            screen.contains(line),
            "scroll {scroll} did not show {line:?}:\n{screen}"
        );
        seen.push_str(line);
    }
    assert_eq!(
        app.login
            .modal
            .as_ref()
            .and_then(|modal| modal.authorization_url.as_ref())
            .map(dx_core::Secret::expose),
        Some(url.as_str()),
        "wrapping must not mutate the authorization URL"
    );
    assert!(
        app.login
            .modal
            .as_ref()
            .is_some_and(|modal| modal.buffer.expose() == callback_secret),
        "scrolling must not lose the callback input"
    );
    assert_eq!(
        seen, url,
        "the scrolled URL pieces did not reproduce the full authorization URL"
    );
    assert!(
        seen.ends_with("&tail=TAILMARKER"),
        "the scrolled URL lost its exact tail: {seen:?}"
    );
    // The final scroll position reaches the tail.
    let mut modal = app.login.modal.take().unwrap();
    modal.url_scroll = wrapped.len();
    app.login.modal = Some(modal);
    let tail = draw(&mut app, 30, 8);
    let penultimate = &wrapped[wrapped.len() - 2];
    let last = wrapped.last().expect("wrapped URL lines");
    let tail_lines = tail.lines().collect::<Vec<_>>();
    let penultimate_row = tail_lines
        .iter()
        .position(|line| line.contains(penultimate.as_str()))
        .unwrap_or_else(|| panic!("tail did not reach {penultimate:?}:\n{tail}"));
    assert!(
        tail_lines
            .get(penultimate_row + 1)
            .is_some_and(|line| line.contains(last.as_str())),
        "tail did not reach the exact last URL line {last:?}:\n{tail}"
    );

    // Secrets and URLs stay out of Debug, transcript entries and prompt history.
    let debug = format!("{:?}", app.login.modal);
    for secret in [callback_secret, "TAILMARKER", "authorize"] {
        assert!(!debug.contains(secret), "{secret} leaked in {debug}");
    }
    let transcript = format!("{:?}", app.transcript.entries);
    assert!(!transcript.contains(callback_secret), "{transcript}");
    assert!(!transcript.contains("TAILMARKER"), "{transcript}");
    assert_eq!(app.history_ring_len(), 0);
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

    assert!(screen.contains("Reasoning"), "{screen}");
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

    assert!(screen.contains("Reasoning"), "{screen}");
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
    // panel's inner width either side of the preview threshold are 105 and 104
    // (the inset takes 4: CARD_GUTTER plus TRANSCRIPT_RIGHT_INSET, and the
    // panel rail takes one more column).
    let wide = draw(&mut app, 105, 30);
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

    let narrow = draw(&mut app, 104, 30);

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

    assert!(screen.lines().nth(1).unwrap().contains("codi…"), "{screen}");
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

    assert!(screen.contains("Model"), "{screen}");
    assert!(screen.contains("Search: lrg"), "{screen}");
    assert!(screen.contains("vendor/large"), "{screen}");
    assert!(!screen.contains("vendor/small"), "{screen}");
    assert!(screen.contains("esc"), "{screen}");
    assert!(!screen.contains("type to filter"), "{screen}");
    assert!(!screen.contains("Esc close"), "{screen}");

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
    let now = dx_session::state::unix_seconds();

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
    assert!(screen.contains("older work"), "{screen}");
    assert!(screen.contains("newer work"), "{screen}");
    assert!(screen.contains("just started"), "{screen}");
    assert!(screen.contains("left running"), "{screen}");
    assert!(screen.contains("just now"), "{screen}");
    assert!(screen.contains("2h"), "{screen}");
    for id in [
        "session-fresh",
        "session-stale",
        "session-recent",
        "session-older",
        "session-1",
    ] {
        assert!(!screen.contains(id), "session id {id} leaked: {screen}");
    }
    assert!(
        !screen.contains("current session"),
        "the open session is not offered: {screen}"
    );
    assert!(screen.contains("esc"), "{screen}");
    assert!(!screen.contains("Esc close"), "{screen}");
    assert!(!screen.contains("type to filter"), "{screen}");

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

    assert!(
        screen.contains("Agent · researcher") && !screen.contains("Agent a1"),
        "{screen}"
    );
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
        id: "#1".to_owned(),
        title: "schema".to_owned(),
        state: TaskState::Completed,
        blocked: false,
    });
    app.apply_event(AgentEvent::TaskChanged {
        id: "#2".to_owned(),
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
fn narrow_layout_keeps_task_titles_out_of_the_composer() {
    let mut app = state();

    app.apply_event(AgentEvent::TaskChanged {
        id: "#1".to_owned(),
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
        facts: None,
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
        facts: None,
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
        facts: None,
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
            compaction: None,
            nested_audit: vec![
                dx_core::codemode::AuditCall {
                    pending: true,
                    parent_call_id: dx_core::ids::CallId::new("call-codemode"),
                    turn: 0,
                    parent_occurrence: 0,
                    call: pending_call,
                    result: pending_result,
                },
                dx_core::codemode::AuditCall {
                    pending: false,
                    parent_call_id: dx_core::ids::CallId::new("call-codemode"),
                    turn: 0,
                    parent_occurrence: 0,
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
            identity: dx_core::event::HistoryIdentity::default(),
            facts: None,
            skill: None,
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
        screen.contains("– codemode"),
        "the unresolved call keeps its row: {screen}"
    );

    app.transcript.expanded = true;

    let expanded = draw(&mut app, 120, 30);

    assert!(
        expanded.contains("Interrupted codemode script"),
        "{expanded}"
    );
    assert!(!expanded.contains("Ran codemode script"), "{expanded}");
    assert!(
        expanded.contains("Script · JavaScript · 1 line"),
        "{expanded}"
    );
    assert!(expanded.contains("Reading a.txt"), "{expanded}");
    assert!(expanded.contains("Edited b.txt"), "{expanded}");
}

/// A journal-restored notice, as the resume path sees it.
fn resumed_notice() -> dx_core::event::HistoryEntry {
    dx_core::event::HistoryEntry {
        compaction: None,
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
        identity: dx_core::event::HistoryIdentity::default(),
        facts: None,
        skill: None,
    }
}

#[test]
fn a_resumed_notice_draws_a_card_not_an_envelope() {
    let mut app = state();

    app.apply_event(UiControl::HistoryRestored {
        entries: vec![resumed_notice()],
    });

    let screen = draw(&mut app, 120, 30);

    assert!(!screen.contains("process-1"), "{screen}");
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
                compaction: None,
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
                identity: dx_core::event::HistoryIdentity::default(),
                facts: None,
                skill: None,
            },
            resumed_notice(),
            dx_core::event::HistoryEntry {
                compaction: None,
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
                identity: dx_core::event::HistoryIdentity::default(),
                facts: None,
                skill: None,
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
        .position(|row| row.contains("cargo fmt --all"))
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
    for width in [120_u16, 60] {
        let mut app = state();
        app.set_input("draft text");
        app.queue.items = vec!["follow up".to_owned()];

        let context = format!("width={width}");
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

        // Measure the composer band from the chrome it draws, so the panel's
        // own right inset is checked instead of the terminal's.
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

    assert!(screen.contains("Commands"), "{screen}");
    assert!(screen.contains("esc"), "{screen}");
    assert!(!screen.contains("Esc close"), "{screen}");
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
fn a_live_swarm_has_no_roster_or_swarm_row_under_the_composer() {
    let mut app = state();

    swarm_state(&mut app);
    working_member(&mut app);

    let screen = draw(&mut app, 110, 24);

    // The roster and swarm rows are gone; real member progress still reaches
    // the status notice, while the posts belong to the drawer.
    assert!(!screen.contains("swarm · 2 posts · ↓ board"), "{screen}");
    assert!(!screen.contains("swarm · "), "{screen}");
    assert!(!screen.contains("↓ board"), "{screen}");
    assert!(!screen.contains("swarm audit"), "{screen}");
    assert!(!screen.contains("the parser compiles"), "{screen}");
    assert!(!screen.contains("@a1 · "), "{screen}");
    assert!(!screen.contains("@a2 · "), "{screen}");
    assert!(!screen.contains("· Bash"), "{screen}");
    assert!(!screen.contains("· thinking"), "{screen}");
    assert!(screen.contains("2 agents working"), "{screen}");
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
        !screen.contains("swarm · "),
        "the removed swarm row returned: {screen}"
    );
    assert!(!screen.contains("swarm audit"), "{screen}");
}

#[test]
fn a_narrow_terminal_keeps_the_swarm_out_of_the_status_row() {
    let mut app = state();

    swarm_state(&mut app);

    let screen = draw(&mut app, 24, 24);

    assert!(!screen.contains("swarm ·"), "{screen}");
    assert!(!screen.contains("swarm audit"), "{screen}");
    assert!(!screen.contains("↓ board"), "{screen}");
}

#[test]
fn the_transcript_needs_no_blank_row_for_a_swarm_or_banner() {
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
                compaction: None,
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
                identity: dx_core::event::HistoryIdentity::default(),
                facts: None,
                skill: None,
            })
            .collect(),

        usage: Vec::new(),
        context: Default::default(),
    });

    let screen = draw(&mut app, 80, 24);

    assert!(!screen.contains("viewing @"), "{screen}");
    assert!(
        screen.contains("Subagent ") && !screen.contains("@a1 "),
        "{screen}"
    );
    assert!(!screen.contains("swarm · "), "{screen}");
    assert!(!screen.contains("@a1 · "), "{screen}");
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
            compaction: None,
            nested_audit: vec![dx_core::codemode::AuditCall {
                pending: false,
                parent_call_id: dx_core::ids::CallId::new("call-codemode"),
                turn: 0,
                parent_occurrence: 0,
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
            identity: dx_core::event::HistoryIdentity::default(),
            facts: None,
            skill: None,
        }],
        usage: Vec::new(),
        context: Default::default(),
    });

    app.toggle_expanded();
    let screen = draw(&mut app, 120, 30);

    assert!(screen.contains("Running codemode script"), "{screen}");
    assert!(screen.contains("Script · JavaScript · 1 line"), "{screen}");
    assert!(
        screen.contains("Read a.txt"),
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
        screen.contains("swarm · live · 2 posts · $0.25 of $5.00"),
        "{screen}"
    );
    assert!(screen.contains("Subagents"), "{screen}");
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

/// Generated swarm labels stay out of the human headers and reports while the
/// structured identifier, user posts, and real branches remain intact.
#[test]
fn tui_reports_omit_generated_swarm_name() {
    let name = "audit-the-parser";
    let mut app = state();

    app.apply_event(AgentEvent::SwarmStarted {
        name: name.to_owned(),
        budget_usd: "5".to_owned(),
    });
    app.apply_event(AgentEvent::SwarmBudget {
        name: name.to_owned(),
        budget_usd: "5".to_owned(),
        spent_usd: "2.17543351".to_owned(),
        exhausted: false,
    });

    let user_post = format!("keep swarm {name} in this post");
    app.apply_event(AgentEvent::BoardPosted {
        swarm: name.to_owned(),
        id: 1,
        at_ms: 1_000,
        from: "coordinator".to_owned(),
        to: vec!["user".to_owned()],
        text: user_post.clone(),
        done: false,
    });

    assert_eq!(
        app.swarm.as_ref().expect("the swarm").name,
        name,
        "the structured identifier stays"
    );

    dx_tui::open_board(&mut app);
    let wide = draw(&mut app, 100, 30);
    let wide_header = wide
        .lines()
        .find(|line| line.contains("swarm · live"))
        .unwrap_or_else(|| panic!("no board header: {wide}"));

    assert!(wide_header.contains("live"), "{wide}");
    assert!(wide_header.contains("1 post"), "{wide}");
    assert!(wide_header.contains("$2.18 of $5.00"), "{wide}");
    assert!(
        !wide_header.contains(name),
        "header leaked generated name: {wide}"
    );
    assert!(
        wide.contains(&user_post),
        "a user post containing the name was rewritten: {wide}"
    );

    let narrow = draw(&mut app, 48, 30);
    let narrow_header = narrow
        .lines()
        .find(|line| line.contains("swarm · live"))
        .unwrap_or_else(|| panic!("no narrow board header: {narrow}"));

    assert!(
        narrow_header.contains("swarm · live · 1 post · $2.18 of $5.00"),
        "narrow header dropped status, count, or budget: {narrow}"
    );
    assert!(
        !narrow_header.contains(name),
        "narrow header leaked generated name: {narrow}"
    );

    // The final completion report preserves member handles, status, count,
    // budget, and the actual branch while no human line names the swarm.
    let branch = format!("dx/s1/swarm-{name}");
    let completion = format!(
        "@user **Swarm finished** · 1 post · $2.18 of $5.00\n\n\
         | member | state | branch |\n\
         | --- | --- | --- |\n\
         | `@worker-a` | sleeping | `dx/s1/a1` |\n\n\
         Integration branch `{branch}` at `/state/worktrees/s1/swarm-{name}`.\n\n\
         Nothing was merged into your branch and nothing was deleted; the members are removed \
         and keep what they made."
    );
    let mut finished = state();

    finished.apply_event(AgentEvent::SwarmStarted {
        name: name.to_owned(),
        budget_usd: "5".to_owned(),
    });
    finished.apply_event(AgentEvent::SwarmBudget {
        name: name.to_owned(),
        budget_usd: "5".to_owned(),
        spent_usd: "2.17543351".to_owned(),
        exhausted: false,
    });
    finished.apply_event(AgentEvent::BoardPosted {
        swarm: name.to_owned(),
        id: 2,
        at_ms: 2_000,
        from: "dx".to_owned(),
        to: vec!["user".to_owned()],
        text: completion,
        done: true,
    });

    let rendered = draw(&mut finished, 60, 40);
    let headline = rendered
        .lines()
        .find(|line| line.contains("Swarm finished"))
        .unwrap_or_else(|| panic!("no completion headline: {rendered}"));

    assert!(headline.contains("1 post"), "{rendered}");
    assert!(headline.contains("$2.18 of $5.00"), "{rendered}");
    assert!(!headline.contains(name), "{headline}");
    assert!(rendered.contains("@worker-a"), "{rendered}");
    assert!(rendered.contains("sleeping"), "{rendered}");
    assert!(
        rendered.contains(&branch),
        "actual branch was dropped: {rendered}"
    );
}

/// A resumed coordinator transcript projects the `/swarm` instruction as a
/// safe label, while user text and real branches survive; the live card shows
/// the task without the generated name and a session switch stays consistent.
#[test]
fn resumed_swarm_history_omits_generated_name() {
    let name = "audit-the-parser";
    let prompt = format!(
        "Start swarm \"{name}\" for: audit the parser\n\n\
         <swarm_start name=\"{name}\" budget_usd=\"5\">\n\
         You coordinate swarm `{name}`.\n\
         </swarm_start>"
    );
    let user_post = format!("keep swarm {name} in this post");
    let branch = format!("dx/s1/swarm-{name}");
    let history = |role: dx_core::event::HistoryRole, text: String| dx_core::event::HistoryEntry {
        compaction: None,
        nested_audit: Vec::new(),
        role,
        text,
        images: Vec::new(),
        tool: None,
        arguments: None,
        status: None,
        truncated: false,
        call_id: None,
        running: false,
        delivery_id: None,
        identity: dx_core::event::HistoryIdentity::default(),
        facts: None,
        skill: None,
    };

    let mut app = state();

    app.apply_event(UiControl::SwarmCard {
        name: name.to_owned(),
        task: "audit the parser".to_owned(),
    });
    let live = draw(&mut app, 80, 30);

    assert!(live.contains("audit the parser"), "{live}");
    assert!(
        !live.contains(name),
        "live card leaked generated name: {live}"
    );
    assert!(!live.contains("Start swarm"), "{live}");

    app.apply_event(UiControl::SessionChanged {
        session_id: "session-2".to_owned(),
    });
    app.apply_event(UiControl::HistoryRestored {
        entries: vec![
            history(dx_core::event::HistoryRole::Swarm, prompt),
            history(dx_core::event::HistoryRole::User, user_post.clone()),
            history(
                dx_core::event::HistoryRole::Assistant,
                format!("Integration branch `{branch}` at `/state/trees/s1`."),
            ),
        ],
    });

    let resumed = draw(&mut app, 80, 30);

    assert!(resumed.contains("Swarm started"), "{resumed}");
    assert!(!resumed.contains("Start swarm"), "{resumed}");
    assert!(resumed.contains(&user_post), "user post lost: {resumed}");
    assert!(resumed.contains(&branch), "actual branch lost: {resumed}");

    let without_content = resumed.replace(&user_post, "").replace(&branch, "");

    assert!(
        !without_content.contains(name),
        "generated swarm name leaked into the resumed transcript: {resumed}"
    );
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
        .position(|row| row.contains("Swarm (coding) ·"))
        .expect("composer identity row");
    let drawer = rows
        .iter()
        .position(|row| row.contains("swarm · live"))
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

    let screen = draw(&mut app, 100, 10);

    assert!(
        screen.contains("Swarm (coding) ·"),
        "the composer was clipped: {screen}"
    );
    assert!(
        screen.contains("? commands"),
        "the footer was clipped: {screen}"
    );
    assert!(
        !screen.contains("swarm · live"),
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

    assert!(screen.contains("swarm · live"), "{screen}");
    assert!(screen.contains("? commands"), "{screen}");
    assert!(
        app.transcript.area.height >= 5,
        "the drawer starved the transcript: {} rows",
        app.transcript.area.height
    );
}

#[test]
fn a_member_view_replaces_the_transcript_without_a_banner() {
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
            compaction: None,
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
            identity: dx_core::event::HistoryIdentity::default(),
            facts: None,
            skill: None,
        }],

        usage: Vec::new(),
        context: Default::default(),
    });

    let screen = draw(&mut app, 110, 24);

    assert!(!screen.contains("viewing @"), "{screen}");
    assert!(
        screen.contains("Subagent ") && !screen.contains("@a1 "),
        "{screen}"
    );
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
        context: Default::default(),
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
        context: Default::default(),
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
        route: Some("opencode-go".into()),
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
        monthly.contains("OpenCode Go")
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
fn usage_panel_shows_unavailable_provider_and_local_totals() {
    use dx_core::metrics::{ChargesBySource, ModelBreakdown, UsageTotalsV1};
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
        .expect("snapshot request");

    fn totals(reported: Option<&str>, partial: bool, requests: u64) -> UsageTotalsV1 {
        let mut charges = ChargesBySource::default();
        if let Some(value) = reported {
            charges
                .reported_usd
                .record(Some(Decimal::parse(value).expect("decimal")));
        }
        if partial {
            charges.reported_usd.record(None);
        }
        UsageTotalsV1 {
            logical_requests: requests,
            charges,
            ..UsageTotalsV1::default()
        }
    }

    let mut snapshot = empty_snapshot(scope.clone());
    snapshot.totals = totals(Some("0.51"), true, 3);
    snapshot.by_model = vec![
        ModelBreakdown {
            route: None,
            model: "zero-cost-model".to_owned(),
            totals: totals(Some("0"), false, 1),
        },
        ModelBreakdown {
            route: None,
            model: "known-cost-model".to_owned(),
            totals: totals(Some("0.51"), true, 1),
        },
        ModelBreakdown {
            route: None,
            model: "unknown-cost-model".to_owned(),
            totals: totals(None, true, 1),
        },
    ];
    app.apply_event(UiControl::UsageSnapshot {
        panel_generation,
        request_generation,
        scope,
        result: Ok(Box::new(snapshot)),
    });

    // ChatGPT renders only the unavailable line, whatever detail or stale
    // snapshot the provider lane carries, while local totals stay visible.
    for view in [
        LimitsView::Unavailable {
            reason: "ChatGPT provider usage is not available".to_owned(),
        },
        LimitsView::Unavailable {
            reason: "ChatGPT is not connected; run /login chatgpt".to_owned(),
        },
        LimitsView::Available {
            windows: vec![dx_tui::bridge::LimitWindow {
                name: "monthly".to_owned(),
                unit: dx_tui::bridge::LimitUnit::Percent,
                used_percent: Some(25),
                remaining_percent: Some(75),
                amount_used: None,
                amount_limit: None,
                status: dx_tui::bridge::LimitStatus::Ok,
                reset_at: Some(1),
                fetched_at: 0,
            }],
        },
    ] {
        app.apply_usage_limits(LimitsSnapshot {
            request_id: panel_generation,
            route: Some("chatgpt".to_owned()),
            view,
        });
        let screen = draw(&mut app, 120, 60);
        assert!(
            screen.lines().any(|line| {
                line.trim_matches(|character| character == ' ' || character == '┃')
                    == "Provider usage unavailable"
            }),
            "missing exact unavailable line: {screen}"
        );
        assert!(
            !screen.contains("Provider usage unavailable —")
                && !screen.contains("ChatGPT provider usage")
                && !screen.contains("run /login chatgpt")
                && !screen.contains("ChatGPT"),
            "ChatGPT detail leaked into the provider area: {screen}"
        );
        let reported = screen
            .lines()
            .find(|line| line.contains("Reported USD"))
            .expect("local reported total");
        assert!(reported.contains("$0.51+"), "{screen}");
    }

    // Other providers' windows still render independently of the ChatGPT
    // unavailable state.
    app.apply_usage_limits(LimitsSnapshot {
        request_id: panel_generation,
        route: Some("opencode-go".to_owned()),
        view: LimitsView::Available {
            windows: vec![dx_tui::bridge::LimitWindow {
                name: "rolling".to_owned(),
                unit: dx_tui::bridge::LimitUnit::Percent,
                used_percent: Some(30),
                remaining_percent: Some(70),
                amount_used: None,
                amount_limit: None,
                status: dx_tui::bridge::LimitStatus::Ok,
                reset_at: None,
                fetched_at: 0,
            }],
        },
    });
    let other = draw(&mut app, 120, 60);
    assert!(
        other.contains("OpenCode Go") && other.contains("30% used"),
        "{other}"
    );

    // Known zero, finite partial cost and unknown cost remain distinct in the
    // model rows.
    app.step_usage_section(true);
    let models = draw(&mut app, 140, 60);
    let row = |needle: &str| {
        models
            .lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle}: {models}"))
    };
    assert!(row("zero-cost-model").contains("$0.00"), "{models}");
    assert!(row("known-cost-model").contains("$0.51+"), "{models}");
    let unknown = row("unknown-cost-model");
    assert!(unknown.contains('—') && !unknown.contains('$'), "{models}");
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
    snapshot.trends.daily[1].totals.input_tokens = fixture_u64_total(&[Some(140)]);
    snapshot.trends.daily[1].totals.cache_read_tokens = fixture_u64_total(&[Some(64)]);
    snapshot.trends.daily[1].totals.cache_write_tokens = fixture_u64_total(&[Some(16)]);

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
    let wide_hint = draw(&mut app, 100, 16);
    assert!(
        wide_hint.contains("[ previous week")
            && wide_hint.contains("PgUp/PgDn page")
            && wide_hint.contains("Esc close"),
        "{wide_hint}"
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
                ("Input", "100", "140"),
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

/// A terminal and layout kept across frames, so a repaint is compared against
/// the same grid it actually updates instead of a fresh one.
struct ReusedScreen {
    terminal: Terminal<TestBackend>,
    layout: TranscriptLayout,
}

impl ReusedScreen {
    fn new(width: u16, height: u16) -> Self {
        Self {
            terminal: Terminal::new(TestBackend::new(width, height)).expect("test terminal"),
            layout: TranscriptLayout::default(),
        }
    }

    fn draw(&mut self, app: &mut AppState, width: u16, height: u16) -> ratatui::buffer::Buffer {
        self.terminal.backend_mut().resize(width, height);
        let layout = &mut self.layout;

        self.terminal
            .draw(|frame| render(frame, app, layout))
            .expect("draw succeeds");

        self.terminal.backend().buffer().clone()
    }
}

fn first_grid_difference(
    reused: &ratatui::buffer::Buffer,
    fresh: &ratatui::buffer::Buffer,
) -> Option<String> {
    if reused.area != fresh.area {
        return Some(format!(
            "grid area differs: reused {:?}, fresh {:?}",
            reused.area, fresh.area
        ));
    }

    for y in 0..reused.area.height {
        let mut skip_reused = 0_u16;
        let mut skip_fresh = 0_u16;

        for x in 0..reused.area.width {
            let hidden_reused = skip_reused > 0;
            let hidden_fresh = skip_fresh > 0;
            skip_reused = skip_reused.saturating_sub(1);
            skip_fresh = skip_fresh.saturating_sub(1);
            let (Some(left), Some(right)) = (reused.cell((x, y)), fresh.cell((x, y))) else {
                continue;
            };

            // A wide grapheme covers the next cell on both buffers; that cell
            // is not independently visible on the terminal.
            if hidden_reused && hidden_fresh {
                continue;
            }
            if hidden_reused != hidden_fresh {
                return Some(format!(
                    "wide-glyph extent differs at ({x}, {y})\n  reused hidden: {hidden_reused}\n  fresh hidden:  {hidden_fresh}\n  reused row: {:?}\n  fresh row:  {:?}",
                    row_text(reused, y),
                    row_text(fresh, y)
                ));
            }
            if left != right {
                return Some(format!(
                    "first differing cell ({x}, {y})\n  reused: {left:?}\n  fresh:  {right:?}\n  reused row: {:?}\n  fresh row:  {:?}",
                    row_text(reused, y),
                    row_text(fresh, y)
                ));
            }

            let width = ratatui::text::Span::raw(left.symbol()).width().clamp(1, 2) as u16;
            skip_reused = width.saturating_sub(1);
            skip_fresh = width.saturating_sub(1);
        }
    }

    None
}

fn assert_grids_match(
    reused: &ratatui::buffer::Buffer,
    fresh: &ratatui::buffer::Buffer,
    width: u16,
    height: u16,
    step: &str,
) {
    if let Some(difference) = first_grid_difference(reused, fresh) {
        panic!("{step} ({width}x{height}) left residue: {difference}");
    }
}

fn assert_reused_grid_matches_fresh(
    screen: &mut ReusedScreen,
    app: &mut AppState,
    width: u16,
    height: u16,
    step: &str,
) {
    let mut fresh_app = app.clone();
    let mut fresh_layout = TranscriptLayout::default();
    let reused = screen.draw(app, width, height);
    let fresh = draw_buffer_with_layout(&mut fresh_app, &mut fresh_layout, width, height);

    assert_grids_match(&reused, &fresh, width, height, step);
}

/// A fresh terminal layout primed at the tail and then scrolled by `scroll_up`,
/// so a mid-history frame is compared against the same scroll offset instead of
/// a fresh layout that falsely clamps it to the top.
fn fresh_scrolled_grid(
    app: &AppState,
    width: u16,
    height: u16,
    scroll_up: usize,
) -> (ratatui::buffer::Buffer, usize, usize) {
    let mut fresh_app = app.clone();
    let mut fresh_layout = TranscriptLayout::default();
    fresh_app.scroll_down(usize::MAX);
    let _ = draw_buffer_with_layout(&mut fresh_app, &mut fresh_layout, width, height);
    fresh_app.scroll_up(scroll_up);
    let target = fresh_app.transcript.scroll;
    let buffer = draw_buffer_with_layout(&mut fresh_app, &mut fresh_layout, width, height);

    (buffer, target, fresh_app.transcript.scroll)
}

fn keeps_intentional_glyphs(screen: &str) -> bool {
    screen
        .lines()
        .any(|row| row.contains("KEEP") && row.contains('寬') && row.contains("e\u{301} a"))
}

/// A transcript line in the five-column gutter whose run of `x` cells ends in
/// `a` at the content column `end`.
fn has_x_line_ending_at(buffer: &ratatui::buffer::Buffer, end: u16) -> bool {
    (0..buffer.area.height).any(|y| {
        (5..end).all(|x| buffer.cell((x, y)).is_some_and(|cell| cell.symbol() == "x"))
            && buffer
                .cell((end, y))
                .is_some_and(|cell| cell.symbol() == "a")
    })
}

#[test]
fn edge_repaint_reuses_clean_grid() {
    use dx_core::event::{HistoryEntry, HistoryRole};

    let mut app = state();
    app.transcript.entries = vec![
        // Fits the old 83-cell content column at 120 columns with the sidebar.
        Entry::Assistant(format!("{}a", "x".repeat(82))),
        // Fits the 113-cell content column once the 30-column sidebar is gone.
        Entry::Assistant(format!("{}a", "x".repeat(112))),
        // A short line ending in `a`, then CJK and a combining mark.
        Entry::Assistant(format!("{}a", "x".repeat(39))),
        Entry::Assistant("KEEP 寬 e\u{301} a".to_owned()),
    ];

    let mut reused = ReusedScreen::new(120, 30);

    // Wide frame with lines ending in `a` at the content edge. The 113-cell
    // line reaches the last content cell at column 117; the 83-cell line reaches
    // the old sidebar-threshold content edge at column 87.
    assert_reused_grid_matches_fresh(&mut reused, &mut app, 120, 30, "wide line ending in a");
    let wide_buffer = reused.terminal.backend().buffer();
    let wide = screen_text(wide_buffer);
    assert!(wide.contains(&format!("{}a", "x".repeat(39))), "{wide}");
    assert!(keeps_intentional_glyphs(&wide), "{wide}");
    assert!(
        has_x_line_ending_at(wide_buffer, 117),
        "the 113-cell line does not end in `a` at column 117:\n{wide}"
    );
    assert!(
        has_x_line_ending_at(wide_buffer, 87),
        "the 83-cell line does not end in `a` at column 87:\n{wide}"
    );

    // A short line replaces the long ones, clearing the old edge cells. Shrink
    // first so the reused layout invalidates, then append the scroll rows as a
    // genuine continuation.
    app.transcript.entries = vec![
        Entry::User("selected prompt".to_owned(), dx_core::policy::Mode::Coding),
        Entry::Assistant("short".to_owned()),
        Entry::Assistant("KEEP 寬 e\u{301} a".to_owned()),
    ];
    assert_reused_grid_matches_fresh(&mut reused, &mut app, 120, 30, "short line after long");
    let short = screen_text(reused.terminal.backend().buffer());
    assert!(
        short.lines().any(|row| row.trim() == "short"),
        "the short line was not rendered:\n{short}"
    );
    assert!(keeps_intentional_glyphs(&short), "{short}");
    app.transcript
        .entries
        .extend((0..48).map(|index| Entry::Assistant(format!("scroll row {index}"))));
    assert_reused_grid_matches_fresh(&mut reused, &mut app, 120, 30, "scroll rows appended");

    // Resize across the old sidebar width and height thresholds, and back.
    assert_reused_grid_matches_fresh(&mut reused, &mut app, 100, 30, "narrow below old width");
    assert_reused_grid_matches_fresh(&mut reused, &mut app, 120, 18, "short below old height");
    assert_reused_grid_matches_fresh(&mut reused, &mut app, 120, 30, "back across old threshold");

    app.enter_rewind();
    assert_reused_grid_matches_fresh(&mut reused, &mut app, 120, 30, "selection");
    app.exit_rewind();
    assert_reused_grid_matches_fresh(&mut reused, &mut app, 120, 30, "selection cleared");

    // Return to the tail before scrolling up, so the next frame is genuinely
    // mid-history rather than clamped at the top left by rewind selection.
    app.scroll_down(usize::MAX);
    assert_eq!(app.transcript.scroll, 0);
    assert_reused_grid_matches_fresh(&mut reused, &mut app, 120, 30, "return to tail");
    assert!(app.transcript.max_scroll > 10);

    app.scroll_up(10);
    assert_eq!(app.transcript.scroll, 10);
    let (fresh_scroll, fresh_target, fresh_scroll_after) = fresh_scrolled_grid(&app, 120, 30, 10);
    assert_eq!(fresh_target, 10);
    let reused_scroll = reused.draw(&mut app, 120, 30);
    assert_eq!(app.transcript.scroll, fresh_scroll_after);
    assert!(app.transcript.scroll > 0 && app.transcript.scroll < app.transcript.max_scroll);
    assert_grids_match(&reused_scroll, &fresh_scroll, 120, 30, "scroll");

    let max_scroll = app.transcript.max_scroll;
    app.scroll_up(usize::MAX);
    assert_eq!(app.transcript.scroll, max_scroll);
    assert_reused_grid_matches_fresh(&mut reused, &mut app, 120, 30, "scroll to top");
    assert_eq!(app.transcript.scroll, max_scroll);
    let top = screen_text(reused.terminal.backend().buffer());
    assert!(keeps_intentional_glyphs(&top), "{top}");

    app.login.modal = Some(dx_tui::state::LoginModal {
        buffer: dx_core::Secret::new("draft-secret"),
        api_key_provider: Some("openrouter"),
        ..Default::default()
    });
    assert_reused_grid_matches_fresh(&mut reused, &mut app, 120, 30, "login modal shown");
    app.login.modal = None;
    assert_reused_grid_matches_fresh(&mut reused, &mut app, 120, 30, "login modal dismissed");

    app.scroll_down(usize::MAX);
    app.apply_event(AgentEvent::AgentSpawned {
        agent: "a1".to_owned(),
        role: "worker".to_owned(),
        isolation: "shared".to_owned(),
        worktree: None,
    });
    let member = app.agents.views[0].clone();
    app.open_member(&member);
    app.apply_event(UiControl::MemberHistory {
        agent: "a1".to_owned(),
        session_id: "session-1".to_owned(),
        entries: vec![HistoryEntry {
            compaction: None,
            nested_audit: Vec::new(),
            arguments: None,
            role: HistoryRole::Assistant,
            images: Vec::new(),
            text: format!("{}a\nKEEP 寬 e\u{301} a", "m".repeat(72)),
            tool: None,
            status: None,
            truncated: false,
            call_id: None,
            running: false,
            delivery_id: None,
            identity: dx_core::event::HistoryIdentity::default(),
            facts: None,
            skill: None,
        }],
        usage: Vec::new(),
        context: Default::default(),
    });
    assert_reused_grid_matches_fresh(&mut reused, &mut app, 120, 25, "member view");
    app.close_member();
    assert_reused_grid_matches_fresh(&mut reused, &mut app, 120, 25, "back to session");
}

#[test]
fn sidebar_removed_from_layout_commands_and_suggestions() {
    use dx_core::provider::ReasoningEffort;
    use dx_tui::bridge::{TaskView, TasksSnapshot, Versioned};

    assert!(
        !dx_tui::COMMANDS.iter().any(|spec| {
            spec.name == "/sidebar" || spec.description.to_lowercase().contains("sidebar")
        }),
        "the sidebar command is still registered"
    );
    assert!(
        dx_tui::suggestions("/side", &[], &[], &[], &ReasoningEffort::ALL, 0).is_empty(),
        "the removed sidebar still completes"
    );

    let tasks = vec![
        TaskView {
            id: "#1".to_owned(),
            title: "SIDEBAR-SENTINEL-TASK".to_owned(),
            state: TaskState::InProgress,
            blocked: false,
            deps: Vec::new(),
        },
        TaskView {
            id: "#2".to_owned(),
            title: "SIDEBAR-DONE-TASK".to_owned(),
            state: TaskState::Completed,
            blocked: false,
            deps: vec!["#1".to_owned()],
        },
    ];

    for (width, height) in [(120_u16, 40_u16), (100, 30), (80, 24)] {
        let mut app = state();
        app.catalog.context_limit = Some(1_000_000);
        app.usage.context_used = Some(370_040);
        app.usage.cost_usd = Total::from(Decimal::parse("0.50").expect("decimal"));
        app.apply_tasks(Versioned::new(
            0,
            TasksSnapshot {
                tasks: tasks.clone(),
            },
        ));
        app.apply_event(AgentEvent::TaskChanged {
            id: "#3".to_owned(),
            title: "SIDEBAR-LIVE-TASK".to_owned(),
            state: TaskState::Pending,
            blocked: true,
        });

        let screen = draw(&mut app, width, height);
        for forbidden in [
            "Context",
            "Tasks (",
            "SIDEBAR-SENTINEL-TASK",
            "SIDEBAR-DONE-TASK",
            "SIDEBAR-LIVE-TASK",
            "New session",
            "% used",
        ] {
            assert!(
                !screen.contains(forbidden),
                "width={width}: {forbidden:?} appeared:\n{screen}"
            );
        }
        assert_eq!(app.transcript.area.width, width, "width={width}");

        // Task snapshots still reach the activity state.
        assert_eq!(
            app.agents
                .tasks
                .iter()
                .map(|task| task.id.as_str())
                .collect::<Vec<_>>(),
            ["#1", "#2", "#3"]
        );
        assert_eq!(app.agents.tasks[1].deps, ["#1"]);

        app.set_input("/side".to_owned());
        app.refresh_completions();
        let suggestions = draw(&mut app, width, height);
        assert!(
            !suggestions.contains("/sidebar")
                && !suggestions.contains("toggle the session sidebar"),
            "width={width}: sidebar suggestion remained:\n{suggestions}"
        );

        app.set_input(String::new());
        app.refresh_completions();
        app.help = true;
        let palette = draw(&mut app, width, height);
        assert!(
            !palette.contains("/sidebar") && !palette.contains("toggle the session sidebar"),
            "width={width}: sidebar palette entry remained:\n{palette}"
        );
    }
}

fn drawer_agent(
    id: &str,
    name: &str,
    status: ChildStatus,
    role: &str,
) -> dx_tui::bridge::AgentView {
    dx_tui::bridge::AgentView {
        id: id.to_owned(),
        name: Some(name.to_owned()),
        group: None,
        role: role.to_owned(),
        model: "drawer-model".to_owned(),
        context_limit: None,
        turns: 1,
        queued: false,
        status,
        elapsed_ms: 1_000,
        steps: 1,
        swarm: Some("audit".to_owned()),
        worktree: None,
        branch: None,
        report: None,
    }
}

fn drawer_process(
    id: &str,
    command: &str,
    state: ProcessState,
    exit_code: Option<i32>,
    total_bytes: u64,
) -> dx_tui::bridge::ProcessView {
    dx_tui::bridge::ProcessView {
        session_generation: 0,
        name: None,
        id: id.to_owned(),
        command: command.to_owned(),
        state,
        exit_code,
        signal: None,
        elapsed_ms: 1_000,
        total_bytes,
        truncated: false,
        output_incomplete: false,
        cleanup_error: None,
    }
}

fn drawer_fixture() -> AppState {
    use dx_tui::bridge::{
        AgentsSnapshot, McpActions, McpLifecycle, McpServerRow, McpSnapshot, ProcessSnapshot,
        TaskView, TasksSnapshot, Versioned,
    };

    let mut app = state();
    app.apply_agents(Versioned::new(
        0,
        AgentsSnapshot {
            agents: vec![
                drawer_agent("a1", "short", ChildStatus::Working, "agent-meta-short"),
                drawer_agent(
                    "a2",
                    "很長的代理名稱測試",
                    ChildStatus::Sleeping,
                    "agent-meta-wide",
                ),
                drawer_agent(
                    "a3",
                    "a-very-long-agent-name",
                    ChildStatus::Paused,
                    "agent-meta-long",
                ),
            ],
        },
    ));
    app.apply_tasks(Versioned::new(
        0,
        TasksSnapshot {
            tasks: vec![
                TaskView {
                    id: "#1".to_owned(),
                    title: "Short task".to_owned(),
                    state: TaskState::InProgress,
                    blocked: false,
                    deps: Vec::new(),
                },
                TaskView {
                    id: "#2".to_owned(),
                    title: "很長的任務標題測試".to_owned(),
                    state: TaskState::Pending,
                    blocked: true,
                    deps: vec!["#1".to_owned()],
                },
                TaskView {
                    id: "#3".to_owned(),
                    title: "a very long task title that must elide at narrow widths".to_owned(),
                    state: TaskState::Completed,
                    blocked: false,
                    deps: Vec::new(),
                },
                TaskView {
                    id: "#4".to_owned(),
                    title: "Cancelled task".to_owned(),
                    state: TaskState::Cancelled,
                    blocked: false,
                    deps: Vec::new(),
                },
            ],
        },
    ));
    app.apply_processes(Versioned::new(
        0,
        ProcessSnapshot::Loaded {
            processes: vec![
                drawer_process("p-a", "short command", ProcessState::Running, None, 0),
                drawer_process(
                    "p-b",
                    "很長的命令名稱測試",
                    ProcessState::Exited,
                    Some(0),
                    12_345,
                ),
                drawer_process(
                    "p-c",
                    "a-very-long-process-command",
                    ProcessState::Signalled,
                    None,
                    0,
                ),
                drawer_process("p-d", "crashed-command", ProcessState::Failed, None, 0),
            ],
        },
    ));
    app.apply_mcp(McpSnapshot::Ready {
        servers: vec![
            McpServerRow {
                name: "short-srv".to_owned(),
                state: McpLifecycle::Stopped,
                tools: Vec::new(),
                detail: "stopped by user".to_owned(),
                generation: 1,
                actions: McpActions {
                    stop: false,
                    resume: true,
                },
            },
            McpServerRow {
                name: "很長的伺服器名稱測試".to_owned(),
                state: McpLifecycle::Running,
                tools: vec!["alpha".to_owned(), "beta".to_owned()],
                detail: String::new(),
                generation: 1,
                actions: McpActions {
                    stop: true,
                    resume: false,
                },
            },
            McpServerRow {
                name: "stop-srv".to_owned(),
                state: McpLifecycle::Stopping { active_calls: 0 },
                tools: Vec::new(),
                detail: "draining".to_owned(),
                generation: 1,
                actions: McpActions::default(),
            },
            McpServerRow {
                name: "fail-srv".to_owned(),
                state: McpLifecycle::Failed,
                tools: Vec::new(),
                detail: "start timed out after 12s".to_owned(),
                generation: 1,
                actions: McpActions::default(),
            },
            McpServerRow {
                name: "skip-srv".to_owned(),
                state: McpLifecycle::Skipped,
                tools: Vec::new(),
                detail: "disabled in settings".to_owned(),
                generation: 1,
                actions: McpActions::default(),
            },
        ],
    });
    app
}

fn status_cell_column(buffer: &ratatui::buffer::Buffer, status: &str) -> usize {
    let mut matches = Vec::new();

    for y in 0..buffer.area.height {
        let text = row_text(buffer, y);
        if !text.contains('┃') {
            continue;
        }
        let Some(byte_index) = text.find(status) else {
            continue;
        };
        let mut bytes = 0;

        for x in 0..buffer.area.width {
            if bytes == byte_index {
                matches.push((y, x as usize));
                break;
            }
            let symbol = buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" ");
            bytes += symbol.len();
            if bytes > byte_index {
                break;
            }
        }
    }

    assert_eq!(
        matches.len(),
        1,
        "status {status:?} appeared {matches:?} in:\n{}",
        screen_text(buffer)
    );
    matches[0].1
}

#[test]
fn drawer_tables_share_columns_and_show_hints() {
    use dx_core::swarm::SwarmPhase;
    use dx_tui::DownView;

    let drawers = [
        (
            Some(DownView::Agents),
            &["working", "sleeping", "paused"][..],
            &["agent-meta-short", "agent-meta-wide", "agent-meta-long"][..],
            &["Enter open", "m steer", "Esc"][..],
        ),
        (
            Some(DownView::Processes),
            &["running", "exited", "signalled", "failed"][..],
            &["12345 B"][..],
            &["Enter details", "s stop", "Esc"][..],
        ),
        (
            Some(DownView::Tasks),
            &["in progress", "pending", "completed", "cancelled"][..],
            &["↳ #1"][..],
            &["Enter details", "Esc"][..],
        ),
        (
            Some(DownView::Mcp),
            &["stopped", "running", "stopping", "failed", "skipped"][..],
            &["2 tools"][..],
            &["Enter details", "r resume", "Esc"][..],
        ),
        (
            None,
            &["idle", "working", "sleeping", "paused"][..],
            &["drawer-model"][..],
            &["Enter open", "Tab", "Esc"][..],
        ),
    ];

    for width in [80_u16, 36] {
        let mut columns = Vec::new();
        for (view, statuses, meta, hints) in drawers {
            let mut app = drawer_fixture();
            if let Some(view) = view {
                app.open_activity(view);
            } else {
                app.apply_event(AgentEvent::SwarmStarted {
                    name: "audit".to_owned(),
                    budget_usd: "5".to_owned(),
                });
                let (commands, _rx) = dx_tui::bridge::command_channel();
                dx_tui::open_board(&mut app);
                dx_tui::Board::key(&mut app, ratatui::crossterm::event::KeyCode::Tab, &commands);
            }
            let buffer = draw_buffer(&mut app, width, 34);
            let screen = screen_text(&buffer);
            let found: Vec<_> = statuses
                .iter()
                .map(|status| status_cell_column(&buffer, status))
                .collect();
            assert!(
                found.windows(2).all(|pair| pair[0] == pair[1]),
                "status columns differ for {view:?} at {width}: {found:?}\n{screen}"
            );
            columns.push(found[0]);
            for expected in hints {
                assert!(
                    screen.contains(expected),
                    "missing hint {expected:?} at width {width}:\n{screen}"
                );
            }
            if width == 80 {
                assert!(
                    screen.contains("Esc close"),
                    "wide drawer hint lost Esc close:\n{screen}"
                );
            } else {
                assert!(
                    !screen.contains("1.0s"),
                    "elapsed time survived at width 36:\n{screen}"
                );
                match view {
                    Some(DownView::Processes) => assert!(
                        screen.contains("short command") && screen.contains("crashed-command"),
                        "narrow process drawer hid the command:\n{screen}"
                    ),
                    Some(DownView::Tasks) => assert!(
                        screen.contains("Short task") && screen.contains("Cancelled task"),
                        "narrow task drawer hid the title:\n{screen}"
                    ),
                    _ => {}
                }
            }
            for expected in meta {
                if width == 80 {
                    assert!(
                        screen.contains(expected),
                        "missing metadata {expected:?} at width 80:\n{screen}"
                    );
                } else {
                    assert!(
                        !screen.contains(expected),
                        "metadata {expected:?} survived at width 36:\n{screen}"
                    );
                }
            }
        }
        assert!(
            columns.windows(2).all(|pair| pair[0] == pair[1]),
            "drawers do not share the status column at {width}: {columns:?}"
        );
    }

    // The rail follows the composer's mode color for attached drawers.
    let theme = dx_tui::Theme::fixed();
    for (label, mode, phase, expected) in [
        ("coding", dx_core::policy::Mode::Coding, None, theme.accent),
        ("plan", dx_core::policy::Mode::Plan, None, theme.warning),
        (
            "swarm",
            dx_core::policy::Mode::Coding,
            Some(SwarmPhase::Live),
            theme.title,
        ),
    ] {
        let mut app = drawer_fixture();
        app.header.mode = mode;
        if let Some(phase) = phase {
            app.apply_event(AgentEvent::SwarmStarted {
                name: "audit".to_owned(),
                budget_usd: "5".to_owned(),
            });
            assert_eq!(phase, SwarmPhase::Live);
        }
        app.open_activity(DownView::Processes);
        let buffer = draw_buffer(&mut app, 80, 34);
        let y = row_containing(&buffer, "Processes");
        let x = (0..buffer.area.width)
            .find(|&x| buffer.cell((x, y)).is_some_and(|cell| cell.symbol() == "┃"))
            .unwrap_or_else(|| panic!("no drawer rail for {label}:\n{}", screen_text(&buffer)));
        assert_eq!(
            buffer.cell((x, y)).expect("rail").fg,
            expected,
            "{label} drawer rail"
        );
    }
}

#[test]
fn render_tasks_and_mcp_drawer_rows() {
    use dx_tui::DownView;
    use dx_tui::bridge::{
        McpActions, McpLifecycle, McpServerRow, McpSnapshot, TaskView, TasksSnapshot, Versioned,
    };

    // Tasks render status and title in the list, and failed/skipped MCP servers
    // stay safe and non-actionable in the MCP drawer.
    let mut tasks = state();
    tasks.apply_tasks(Versioned::new(
        0,
        TasksSnapshot {
            tasks: vec![
                TaskView {
                    id: "#1".to_owned(),
                    title: "Write parser".to_owned(),
                    state: TaskState::InProgress,
                    blocked: false,
                    deps: Vec::new(),
                },
                TaskView {
                    id: "#2".to_owned(),
                    title: "Test rendering".to_owned(),
                    state: TaskState::Pending,
                    blocked: true,
                    deps: vec!["#1".to_owned()],
                },
                TaskView {
                    id: "#3".to_owned(),
                    title: "Ship it".to_owned(),
                    state: TaskState::Completed,
                    blocked: false,
                    deps: Vec::new(),
                },
                TaskView {
                    id: "#4".to_owned(),
                    title: "Drop old path".to_owned(),
                    state: TaskState::Cancelled,
                    blocked: false,
                    deps: Vec::new(),
                },
            ],
        },
    ));
    tasks.open_activity(DownView::Tasks);
    let screen = draw(&mut tasks, 80, 30);
    for expected in [
        "Tasks",
        "Write parser",
        "in progress",
        "Test rendering",
        "pending",
        "Ship it",
        "completed",
        "Drop old path",
        "cancelled",
        "#1",
        "↳ #1",
        "Enter details",
    ] {
        assert!(screen.contains(expected), "missing {expected}: {screen}");
    }
    assert!(!screen.contains("s stop") && !screen.contains("r resume"));

    let mut mcp = state();
    mcp.apply_mcp(McpSnapshot::Pending);
    mcp.open_activity(DownView::Mcp);
    let pending = draw(&mut mcp, 80, 30);
    assert!(pending.contains("starting MCP servers"), "{pending}");
    assert!(!pending.contains("s stop") && !pending.contains("r resume"));

    mcp.apply_mcp(McpSnapshot::Ready {
        servers: Vec::new(),
    });
    let empty = draw(&mut mcp, 80, 30);
    assert!(empty.contains("No MCP servers configured"), "{empty}");

    mcp.apply_mcp(McpSnapshot::Ready {
        servers: vec![
            McpServerRow {
                name: "skip-srv".to_owned(),
                state: McpLifecycle::Skipped,
                tools: Vec::new(),
                detail: "disabled in settings".to_owned(),
                generation: 1,
                actions: McpActions::default(),
            },
            McpServerRow {
                name: "fail-srv".to_owned(),
                state: McpLifecycle::Failed,
                tools: Vec::new(),
                detail: "start timed out after 12s".to_owned(),
                generation: 1,
                actions: McpActions::default(),
            },
            McpServerRow {
                name: "stop-srv".to_owned(),
                state: McpLifecycle::Stopping { active_calls: 0 },
                tools: vec!["drain".to_owned()],
                detail: "draining active calls".to_owned(),
                generation: 1,
                actions: McpActions::default(),
            },
        ],
    });
    let screen = draw(&mut mcp, 80, 30);
    for expected in ["skipped", "failed", "stopping", "1 tool"] {
        assert!(screen.contains(expected), "missing {expected}: {screen}");
    }
    for forbidden in ["s stop", "r resume"] {
        assert!(!screen.contains(forbidden), "{forbidden} in {screen}");
    }
}

fn render_member_agent(
    id: &str,
    name: &str,
    status: ChildStatus,
    model: &str,
    context_limit: Option<u64>,
) -> dx_tui::bridge::AgentView {
    dx_tui::bridge::AgentView {
        id: id.to_owned(),
        name: Some(name.to_owned()),
        group: None,
        role: "worker".to_owned(),
        model: model.to_owned(),
        context_limit,
        turns: 1,
        queued: false,
        status,
        elapsed_ms: 1_000,
        steps: 1,
        swarm: None,
        worktree: None,
        branch: None,
        report: None,
    }
}

fn finish_member_history(app: &mut AppState, agent: &str) {
    app.apply_event(UiControl::MemberHistory {
        agent: agent.to_owned(),
        session_id: "session-1".to_owned(),
        entries: Vec::new(),
        usage: Vec::new(),
        context: Default::default(),
    });
}

fn member_footer_usage_event(
    agent: &str,
    request: &str,
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    cost: Option<&str>,
) -> AgentEvent {
    AgentEvent::AgentEvent {
        agent: agent.to_owned(),
        event: Box::new(AgentEvent::UsageRecorded {
            request_id: request.to_owned(),
            model: "openrouter/member-model".to_owned(),
            agent: agent.to_owned(),
            kind: dx_core::event::UsageKind::Turn,
            input_tokens: input,
            output_tokens: output,
            cost_usd: cost.map(str::to_owned),
            generation_id: None,
            cache_read_tokens: cache_read,
            cache_write_tokens: None,
            reasoning_tokens: None,
        }),
    }
}

fn footer_text_from_screen(screen: &str) -> String {
    screen
        .trim_end()
        .lines()
        .last()
        .expect("the footer row")
        .to_owned()
}

fn first_cell_column(buffer: &ratatui::buffer::Buffer, y: u16, symbol: &str) -> Option<u16> {
    (0..buffer.area.width).find(|&x| {
        buffer
            .cell((x, y))
            .is_some_and(|cell| cell.symbol() == symbol)
    })
}

#[test]
fn member_footer_uses_member_limits_and_totals() {
    let mut app = state();
    app.catalog.context_limit = Some(1_000_000);
    app.apply_event(AgentEvent::UsageRecorded {
        request_id: "root-1".to_owned(),
        model: "openrouter/test-model".to_owned(),
        agent: "root".to_owned(),
        kind: dx_core::event::UsageKind::Turn,
        input_tokens: Some(143_000),
        output_tokens: Some(1_700),
        cost_usd: Some("0.0031".to_owned()),
        generation_id: None,
        cache_read_tokens: Some(86_400),
        cache_write_tokens: Some(13_600),
        reasoning_tokens: None,
    });
    let member = render_member_agent(
        "a-ui",
        "ui",
        ChildStatus::Sleeping,
        "openrouter/member-model",
        Some(400_000),
    );
    app.agents.views = vec![member.clone()];

    let root_footer = footer_text_from_screen(&draw(&mut app, 110, 24));
    assert!(root_footer.contains("14.5%"), "{root_footer}");
    assert!(root_footer.contains("CH60.4%"), "{root_footer}");
    assert!(root_footer.contains("<\u{24}0.01"), "{root_footer}");
    let root_compact = footer_text_from_screen(&draw(&mut app, 36, 24));
    assert!(root_compact.contains("14.5%/1.0M"), "{root_compact}");
    assert!(!root_compact.contains("$0.0031"), "{root_compact}");

    app.open_member(&member);
    finish_member_history(&mut app, "a-ui");
    app.apply_event(member_footer_usage_event(
        "a-ui",
        "m1",
        Some(8_000),
        Some(10),
        Some(4_000),
        Some("0.20"),
    ));
    app.apply_event(member_footer_usage_event(
        "a-ui",
        "m2",
        Some(8_000),
        Some(10),
        Some(4_000),
        None,
    ));

    let member_footer = footer_text_from_screen(&draw(&mut app, 110, 24));
    assert!(member_footer.contains("2.0%"), "{member_footer}");
    assert!(member_footer.contains("8.0k (2.0%)"), "{member_footer}");
    assert!(
        member_footer.contains("\u{2191}8.0k (R8.0k)"),
        "{member_footer}"
    );
    assert!(member_footer.contains("\u{2193}20"), "{member_footer}");
    assert!(member_footer.contains("CH50.0%"), "{member_footer}");
    assert!(member_footer.contains("$0.20+"), "{member_footer}");
    assert!(!member_footer.contains("14.5%"), "{member_footer}");
    assert!(!member_footer.contains("143k"), "{member_footer}");
    assert!(!member_footer.contains("CH60.4%"), "{member_footer}");
    assert!(!member_footer.contains("<\u{24}0.01"), "{member_footer}");
    let member_compact = footer_text_from_screen(&draw(&mut app, 36, 24));
    assert!(member_compact.contains("2.0%/400k"), "{member_compact}");
    assert!(!member_compact.contains("14.5%/1.0M"), "{member_compact}");

    // Returning to the root restores its own footer byte for byte.
    app.close_member();
    let root_back = footer_text_from_screen(&draw(&mut app, 110, 24));
    assert_eq!(root_back, root_footer);

    // Reproject the member's own totals and prove a root update stays out.
    app.open_member(&member);
    finish_member_history(&mut app, "a-ui");
    app.apply_event(member_footer_usage_event(
        "a-ui",
        "m1",
        Some(8_000),
        Some(10),
        Some(4_000),
        Some("0.20"),
    ));
    app.apply_event(member_footer_usage_event(
        "a-ui",
        "m2",
        Some(8_000),
        Some(10),
        Some(4_000),
        None,
    ));
    let reopened_footer = footer_text_from_screen(&draw(&mut app, 110, 24));
    assert_eq!(reopened_footer, member_footer);
    app.apply_event(AgentEvent::UsageRecorded {
        request_id: "root-2".to_owned(),
        model: "openrouter/test-model".to_owned(),
        agent: "root".to_owned(),
        kind: dx_core::event::UsageKind::Turn,
        input_tokens: Some(1_000_000),
        output_tokens: Some(0),
        cost_usd: Some("9.99".to_owned()),
        generation_id: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        reasoning_tokens: None,
    });
    let after_root = footer_text_from_screen(&draw(&mut app, 110, 24));
    assert_eq!(after_root, member_footer);
    app.close_member();
    let root_changed = footer_text_from_screen(&draw(&mut app, 110, 24));
    assert!(root_changed.contains("100.0%"), "{root_changed}");
    assert!(!root_changed.contains("2.0%"), "{root_changed}");
    assert!(!root_changed.contains("$0.20+"), "{root_changed}");

    // An unknown member limit never borrows the root percentage or window.
    let unknown = render_member_agent(
        "a-ui",
        "ui",
        ChildStatus::Sleeping,
        "openrouter/member-model",
        None,
    );
    app.agents.views = vec![unknown.clone()];
    app.open_member(&unknown);
    finish_member_history(&mut app, "a-ui");
    app.apply_event(member_footer_usage_event(
        "a-ui",
        "m1",
        Some(8_000),
        Some(10),
        Some(4_000),
        Some("0.20"),
    ));
    let unknown_footer = footer_text_from_screen(&draw(&mut app, 110, 24));
    assert!(unknown_footer.contains("8.0k"), "{unknown_footer}");
    assert!(unknown_footer.contains("CH50.0%"), "{unknown_footer}");
    assert!(!unknown_footer.contains("0.8%"), "{unknown_footer}");
    assert!(!unknown_footer.contains("2.0%"), "{unknown_footer}");
    assert!(!unknown_footer.contains("14.5%"), "{unknown_footer}");
    assert!(!unknown_footer.contains("/1.0M"), "{unknown_footer}");
    assert!(!unknown_footer.contains("400k"), "{unknown_footer}");
    let unknown_compact = footer_text_from_screen(&draw(&mut app, 36, 24));
    assert!(!unknown_compact.contains('%'), "{unknown_compact}");
    assert!(!unknown_compact.contains("1.0M"), "{unknown_compact}");
    assert!(!unknown_compact.contains("400k"), "{unknown_compact}");
}

#[test]
fn member_destination_prefix_and_suggestion_alignment() {
    use dx_core::policy::Mode;
    use dx_tui::edit::Edit;

    // A wide, non-ASCII member name: the `@name ` destination stays beside the
    // draft as chrome, with no arrow and no padding inside the editable text.
    let mut app = state();
    let member = render_member_agent(
        "a-test",
        "\u{6d4b}\u{8bd5}",
        ChildStatus::Sleeping,
        "openrouter/member-model",
        Some(400_000),
    );
    app.agents.views = vec![member.clone()];
    app.open_member(&member);
    finish_member_history(&mut app, "a-test");
    app.set_input("hello");

    let buffer = draw_buffer(&mut app, 80, 24);
    let screen = screen_text(&buffer);
    assert!(!screen.contains("\u{2192} @"), "{screen}");
    assert!(!screen.contains("viewing @"), "{screen}");
    assert_eq!(app.input(), "hello");
    assert_eq!(
        app.member.as_ref().expect("member view").destination(),
        "@\u{6d4b}\u{8bd5} "
    );
    let composer_y = row_containing(&buffer, "hello");
    let muted = (4..10)
        .filter(|&x| {
            buffer
                .cell((x, composer_y))
                .is_some_and(|cell| cell.symbol() != " ")
        })
        .all(|x| {
            buffer
                .cell((x, composer_y))
                .is_some_and(|cell| cell.fg == app.theme.dim)
        });
    assert!(muted, "the implied destination glyphs are muted");
    assert_eq!(
        buffer.cell((9, composer_y)).map(|cell| cell.fg),
        Some(app.theme.dim),
        "the destination's trailing space is muted"
    );
    assert_eq!(first_cell_column(&buffer, composer_y, "@"), Some(4));
    assert_eq!(first_cell_column(&buffer, composer_y, "\u{6d4b}"), Some(5));
    assert_eq!(first_cell_column(&buffer, composer_y, "h"), Some(10));

    // Wrapping and line motion use the same measured column after the prefix.
    app.set_input("a".repeat(30));
    let buffer = draw_buffer(&mut app, 40, 24);
    let first_y = row_containing(&buffer, "a");
    assert_eq!(row_text(&buffer, first_y).matches('a').count(), 27);
    assert_eq!(first_cell_column(&buffer, first_y, "a"), Some(10));
    assert_eq!(row_text(&buffer, first_y + 1).matches('a').count(), 3);
    assert_eq!(first_cell_column(&buffer, first_y + 1, "a"), Some(10));
    app.edit_input(Edit::LineStart);
    assert_eq!(app.input_editor().cursor(), 27);
    app.edit_input(Edit::LineEnd);
    assert_eq!(app.input_editor().cursor(), 30);

    // Pasted wide text lands after the same prefix and wraps by cells.
    app.clear_input();
    app.paste_input(&"\u{6d4b}".repeat(15));
    assert_eq!(app.input(), "\u{6d4b}".repeat(15));
    let buffer = draw_buffer(&mut app, 40, 24);
    let rows: Vec<u16> = (0..buffer.area.height)
        .filter(|&y| {
            buffer
                .cell((10, y))
                .is_some_and(|cell| cell.symbol() == "\u{6d4b}")
        })
        .collect();
    assert_eq!(rows.len(), 2, "{}", screen_text(&buffer));
    let pasted_in_row = |y: u16| {
        (10..buffer.area.width)
            .filter(|&x| {
                buffer
                    .cell((x, y))
                    .is_some_and(|cell| cell.symbol() == "\u{6d4b}")
            })
            .count()
    };
    assert_eq!(pasted_in_row(rows[0]), 13);
    assert_eq!(pasted_in_row(rows[1]), 2);

    // Suggestions share the draft's measured origin, including wide glyphs.
    app.set_input("/pl");
    app.refresh_completions();
    let buffer = draw_buffer(&mut app, 60, 24);
    let composer = (0..buffer.area.height)
        .find(|&y| {
            let row = row_text(&buffer, y);
            row.contains("/pl") && !row.contains("/plan")
        })
        .expect("composer row");
    let suggestion = row_containing(&buffer, "/plan");
    let draft_col = first_cell_column(&buffer, composer, "/").expect("draft slash");
    let label_col = first_cell_column(&buffer, suggestion, "/").expect("suggestion slash");
    assert_eq!(draft_col, label_col, "{}", screen_text(&buffer));
    assert!(first_cell_column(&buffer, composer, "@").is_some_and(|at| at < draft_col));

    // Mention completion rows share the same measured text column after the
    // non-ASCII destination.
    app.apply_files(dx_tui::bridge::ProjectFilesSnapshot {
        loaded: true,
        files: vec!["src/main.rs".to_owned()],
    });
    app.set_input("look at @src/ma");
    app.refresh_completions();
    let buffer = draw_buffer(&mut app, 80, 24);
    let screen = screen_text(&buffer);
    let mention_composer = row_containing(&buffer, "look at @src/ma");
    let mention_row = row_containing(&buffer, "src/main.rs");
    let draft_col = first_cell_column(&buffer, mention_composer, "l").expect("draft start");
    let mention_col = first_cell_column(&buffer, mention_row, "s").expect("mention label");
    assert_eq!(draft_col, 10, "{screen}");
    assert_eq!(mention_col, draft_col, "{screen}");
    assert!(
        screen.contains("Tab complete · Enter accept · Esc dismiss"),
        "{screen}"
    );

    // Both swarm modes show the purple swarm title on root and member views.
    let theme = app.theme;
    let mut swarm_app = state();
    swarm_app.apply_event(AgentEvent::SwarmStarted {
        name: "audit".to_owned(),
        budget_usd: "5".to_owned(),
    });
    let swarm_member = render_member_agent(
        "a-ui",
        "ui",
        ChildStatus::Sleeping,
        "openrouter/member-model",
        Some(400_000),
    );
    swarm_app.agents.views = vec![swarm_member.clone()];
    for (label, mode, expected) in [
        ("coding", Mode::Coding, "Swarm (coding)"),
        ("plan", Mode::Plan, "Swarm (plan)"),
    ] {
        swarm_app.header.mode = mode;
        swarm_app.close_member();
        let buffer = draw_buffer(&mut swarm_app, 100, 30);
        let y = row_containing(&buffer, expected);
        let x = first_cell_column(&buffer, y, "S").expect("swarm title");
        assert_eq!(buffer.cell((x, y)).unwrap().fg, theme.title, "{label}");
        let rail = first_cell_column(&buffer, y, "\u{2503}").expect("composer rail");
        assert_eq!(buffer.cell((rail, y)).unwrap().fg, theme.title, "{label}");

        swarm_app.open_member(&swarm_member);
        finish_member_history(&mut swarm_app, "a-ui");
        let buffer = draw_buffer(&mut swarm_app, 100, 30);
        let y = row_containing(&buffer, expected);
        let x = first_cell_column(&buffer, y, "S").expect("member swarm title");
        assert_eq!(
            buffer.cell((x, y)).unwrap().fg,
            theme.title,
            "member {label}"
        );
    }

    // Footer hints: idle path, busy interrupt, member back, and no stale nav
    // when there is no destination. Narrow screens shed the nav hint before
    // the required action.
    let mut root = state();
    let roster_agent = render_member_agent(
        "a-ui",
        "ui",
        ChildStatus::Sleeping,
        "openrouter/member-model",
        Some(400_000),
    );
    root.agents.views = vec![roster_agent.clone()];
    let idle = footer_text_from_screen(&draw(&mut root, 110, 24));
    assert!(
        idle.contains("/work/project/sub (main) \u{00b7} \u{2193} activity"),
        "{idle}"
    );
    root.apply_event(AgentEvent::TurnStarted { turn: 1 });
    let busy = footer_text_from_screen(&draw(&mut root, 110, 24));
    assert!(
        busy.contains("esc interrupt \u{00b7} \u{2193} activity"),
        "{busy}"
    );
    assert!(!busy.contains("/work/project/sub"), "{busy}");
    root.open_member(&roster_agent);
    finish_member_history(&mut root, "a-ui");
    let member_hint = footer_text_from_screen(&draw(&mut root, 110, 24));
    assert!(
        member_hint.contains("esc back \u{00b7} \u{2193} activity"),
        "{member_hint}"
    );
    assert!(!member_hint.contains("esc interrupt"), "{member_hint}");

    let mut empty = state();
    let empty_idle = footer_text_from_screen(&draw(&mut empty, 110, 24));
    assert!(!empty_idle.contains("\u{2193} activity"), "{empty_idle}");
    assert!(
        empty_idle.contains("/work/project/sub (main)"),
        "{empty_idle}"
    );
    empty.apply_event(AgentEvent::TurnStarted { turn: 1 });
    let empty_busy = footer_text_from_screen(&draw(&mut empty, 110, 24));
    assert!(!empty_busy.contains("\u{2193} activity"), "{empty_busy}");
    assert!(empty_busy.contains("esc interrupt"), "{empty_busy}");

    // A process notice without a managed-process snapshot is not a selectable row.
    let mut process_only = state();
    process_only.apply_event(UiControl::ProcessSnapshot {
        entries: vec!["process-1 running watch".to_owned()],
    });
    assert!(process_only.down_view().is_none());
    let process_footer = footer_text_from_screen(&draw(&mut process_only, 110, 24));
    assert!(
        !process_footer.contains("\u{2193} activity"),
        "{process_footer}"
    );
    process_only.agents.views = vec![roster_agent.clone()];
    assert!(process_only.down_view().is_some());
    let agent_footer = footer_text_from_screen(&draw(&mut process_only, 110, 24));
    assert!(agent_footer.contains("\u{2193} activity"), "{agent_footer}");

    let mut member_only = state();
    member_only.open_member(&roster_agent);
    assert!(member_only.down_view().is_none());
    let member_only_footer = footer_text_from_screen(&draw(&mut member_only, 110, 24));
    assert!(
        member_only_footer.contains("esc back"),
        "{member_only_footer}"
    );
    assert!(
        !member_only_footer.contains("\u{2193} activity"),
        "{member_only_footer}"
    );

    let mut narrow = state();
    narrow.catalog.context_limit = Some(400_000);
    narrow.usage.context_used = Some(8_000);
    narrow.agents.views = vec![roster_agent.clone()];
    narrow.apply_event(AgentEvent::TurnStarted { turn: 1 });
    let narrow_busy = footer_text_from_screen(&draw(&mut narrow, 28, 24));
    assert!(narrow_busy.contains("esc interrupt"), "{narrow_busy}");
    assert!(!narrow_busy.contains("\u{2193} activity"), "{narrow_busy}");
    assert!(narrow_busy.contains("2.0%/400k"), "{narrow_busy}");
    narrow.open_member(&roster_agent);
    finish_member_history(&mut narrow, "a-ui");
    narrow.apply_event(member_footer_usage_event(
        "a-ui",
        "n1",
        Some(8_000),
        Some(0),
        None,
        Some("0.20"),
    ));
    let narrow_member = footer_text_from_screen(&draw(&mut narrow, 28, 24));
    assert!(narrow_member.contains("esc back"), "{narrow_member}");
    assert!(
        !narrow_member.contains("\u{2193} activity"),
        "{narrow_member}"
    );
    assert!(narrow_member.contains("2.0%/400k"), "{narrow_member}");

    // No roster, swarm line, viewing banner, or the blank rows they reserved.
    let mut plain = state();
    plain.transcript.entries = (0..40)
        .map(|index| Entry::Assistant(format!("answer {index}")))
        .collect();
    let _ = draw(&mut plain, 80, 24);
    let plain_height = plain.transcript.area.height;

    let mut member_app = plain.clone();
    member_app.agents.views = vec![roster_agent.clone()];
    member_app.open_member(&roster_agent);
    member_app.apply_event(UiControl::MemberHistory {
        agent: "a-ui".to_owned(),
        session_id: "session-1".to_owned(),
        entries: (0..40)
            .map(|index| dx_core::event::HistoryEntry {
                compaction: None,
                nested_audit: Vec::new(),
                role: dx_core::event::HistoryRole::Assistant,
                text: format!("member answer {index}"),
                images: Vec::new(),
                tool: None,
                arguments: None,
                status: None,
                truncated: false,
                call_id: None,
                running: false,
                delivery_id: None,
                identity: dx_core::event::HistoryIdentity::default(),
                facts: None,
                skill: None,
            })
            .collect(),
        usage: Vec::new(),
        context: Default::default(),
    });
    let member_screen = draw(&mut member_app, 80, 24);
    assert!(!member_screen.contains("viewing @"), "{member_screen}");
    assert!(!member_screen.contains("swarm \u{00b7}"), "{member_screen}");
    assert!(!member_screen.contains("@ui \u{00b7} "), "{member_screen}");
    assert_eq!(
        member_app.member.as_ref().unwrap().transcript.area.height,
        plain_height,
        "the member view reserved banner or status rows"
    );

    let mut swarm_app = plain.clone();
    swarm_state(&mut swarm_app);
    swarm_app.agents.views = vec![roster_agent.clone()];
    let swarm_screen = draw(&mut swarm_app, 80, 24);
    assert!(!swarm_screen.contains("swarm \u{00b7} "), "{swarm_screen}");
    assert!(!swarm_screen.contains("\u{2193} board"), "{swarm_screen}");
    assert!(!swarm_screen.contains("@ui \u{00b7} "), "{swarm_screen}");
    assert_eq!(
        swarm_app.transcript.area.height, plain_height,
        "the swarm row reserved a blank row"
    );

    let mut progress_app = plain.clone();
    swarm_state(&mut progress_app);
    progress_app.apply_event(AgentEvent::AgentSpawned {
        agent: "a1".to_owned(),
        role: "worker".to_owned(),
        isolation: "shared".to_owned(),
        worktree: None,
    });
    let progress_screen = draw(&mut progress_app, 90, 24);
    assert!(
        !progress_screen.contains("swarm \u{00b7} "),
        "{progress_screen}"
    );
    assert!(
        !progress_screen.contains("@a1 \u{00b7} "),
        "{progress_screen}"
    );
    assert!(
        progress_screen.contains("1 agent working"),
        "real turn progress was removed: {progress_screen}"
    );
}

#[test]
fn rewind_footer_hint_never_clipped_across_widths() {
    use dx_core::policy::Mode;

    for with_usage in [false, true] {
        // The footer shares the composer's two-column gutters, so terminal
        // widths 44 and 64 give the footer content widths 40 and 60.
        for width in [44_u16, 64] {
            let mut app = state();
            app.transcript.entries = vec![
                Entry::User("first prompt".to_owned(), Mode::Coding),
                Entry::Assistant("first reply".to_owned()),
                Entry::User("second prompt".to_owned(), Mode::Coding),
                Entry::Assistant("second reply".to_owned()),
            ];
            if with_usage {
                app.catalog.context_limit = Some(1_000_000);
                app.usage.input_tokens = Total::from(143_000);
                app.usage.output_tokens = Total::from(1_700);
                app.usage.cache_hit_rate = Some(0.604);
                app.usage.context_used = Some(144_700);
                app.usage.cost_usd = Total::from(Decimal::parse("0.31").expect("decimal"));
            }
            app.enter_rewind();

            let footer = footer_text_from_screen(&draw(&mut app, width, 24));
            assert!(
                footer.contains("↑↓ choose · Enter rewind · Esc cancel"),
                "width={width} usage={with_usage}: {footer}"
            );
        }
    }
}

#[test]
fn drawer_accents_follow_composer_tint() {
    use dx_core::metrics::UsageScope;
    use dx_tui::DownView;
    use dx_tui::bridge::{CatalogSnapshot, TuiCommand, UiControl};
    use ratatui::style::Modifier;

    let theme = dx_tui::Theme::fixed();
    let row_col_of = |buffer: &ratatui::buffer::Buffer, y: u16, needle: &str| -> u16 {
        let row = row_text(buffer, y);
        let byte = row
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle:?}: {row}"));
        ratatui::text::Span::raw(&row[..byte]).width() as u16
    };
    let find_row = |buffer: &ratatui::buffer::Buffer, needle: &str| -> u16 {
        (0..buffer.area.height)
            .find(|&y| row_text(buffer, y).contains(needle))
            .unwrap_or_else(|| panic!("no row for {needle:?}:\n{}", screen_text(buffer)))
    };
    let row_meter_colors =
        |buffer: &ratatui::buffer::Buffer, y: u16| -> Vec<ratatui::style::Color> {
            (0..buffer.area.width)
                .filter_map(|x| {
                    buffer
                        .cell((x, y))
                        .filter(|cell| ["█", "▓", "▒", "░"].contains(&cell.symbol()))
                        .map(|cell| cell.fg)
                })
                .collect()
        };

    for (label, mode, swarm, expected) in [
        ("coding", dx_core::policy::Mode::Coding, false, theme.accent),
        ("plan", dx_core::policy::Mode::Plan, false, theme.warning),
        ("swarm", dx_core::policy::Mode::Coding, true, theme.title),
    ] {
        let mut app = state();
        app.header.mode = mode;
        if swarm {
            app.apply_event(AgentEvent::SwarmStarted {
                name: "audit".to_owned(),
                budget_usd: "5".to_owned(),
            });
        }

        // /usage: scope tabs, section tabs, table meters, context accent,
        // history today column.
        let (commands, mut rx) = dx_tui::bridge::command_channel();
        app.open_usage_panel(&commands);
        let mut panel_generation = 0;
        let mut request_generation = 0;
        let mut scope = None;
        while let Ok(command) = rx.try_recv() {
            if let TuiCommand::UsageSnapshot {
                panel_generation: panel,
                request_generation: request,
                scope: requested,
            } = command
            {
                panel_generation = panel;
                request_generation = request;
                scope = Some(requested);
            }
        }
        let scope = scope.expect("usage snapshot request");
        app.apply_event(UiControl::UsageSnapshot {
            panel_generation,
            request_generation,
            scope,
            result: Ok(Box::new(fixture_snapshot(
                UsageScope::Session {
                    session_id: "session-1".to_owned(),
                },
                14,
                42_000,
                "0.18",
            ))),
        });
        let buffer = draw_buffer(&mut app, 160, 80);
        let header = find_row(&buffer, "Usage");
        let session = buffer
            .cell((row_col_of(&buffer, header, "Session"), header))
            .expect("session tab");
        assert_eq!(session.fg, expected, "{label}: Session tab");
        assert_eq!(session.bg, theme.element, "{label}: Session tab bg");
        assert!(
            session.modifier.contains(Modifier::BOLD),
            "{label}: Session tab bold"
        );
        let all = buffer
            .cell((row_col_of(&buffer, header, "All time"), header))
            .expect("all time tab");
        assert_eq!(all.fg, theme.dim, "{label}: All time inactive");
        assert_eq!(all.bg, theme.raised, "{label}: All time bg");

        let sections = find_row(&buffer, "Overview");
        let active = buffer
            .cell((row_col_of(&buffer, sections, "Overview"), sections))
            .expect("overview tab");
        assert_eq!(active.fg, expected, "{label}: Overview tab");
        assert_eq!(active.bg, theme.element, "{label}: Overview bg");
        assert!(
            active.modifier.contains(Modifier::BOLD),
            "{label}: Overview bold"
        );
        assert_eq!(
            buffer
                .cell((row_col_of(&buffer, sections, "Models"), sections))
                .expect("models tab")
                .fg,
            theme.dim,
            "{label}: Models inactive"
        );

        // Models and Agents tables carry their meter in the mode accent.
        app.step_usage_section(true);
        let models = draw_buffer(&mut app, 160, 80);
        let models_tabs = find_row(&models, "Overview");
        assert_eq!(
            models
                .cell((row_col_of(&models, models_tabs, "Models"), models_tabs))
                .expect("models active")
                .fg,
            expected,
            "{label}: Models tab"
        );
        let model_row = find_row(&models, "vendor/model-a");
        let model_meter = row_meter_colors(&models, model_row);
        assert!(
            !model_meter.is_empty() && model_meter.iter().all(|&fg| fg == expected),
            "{label}: Models meter accent on row {model_row}: {model_meter:?}\n{}",
            screen_text(&models)
        );
        app.step_usage_section(true);
        let agents = draw_buffer(&mut app, 160, 80);
        let agents_row = find_row(&agents, "Root");
        let agents_meter = row_meter_colors(&agents, agents_row);
        assert!(
            !agents_meter.is_empty() && agents_meter.iter().all(|&fg| fg == expected),
            "{label}: Agents meter accent on row {agents_row}: {agents_meter:?}\n{}",
            screen_text(&agents)
        );

        // Performance context bar starts with the mode accent.
        app.step_usage_section(true); // Tools
        app.step_usage_section(true); // Performance
        let performance = draw_buffer(&mut app, 160, 80);
        assert_eq!(
            app.usage_panel_section().map(|section| section.label()),
            Some("Performance")
        );
        let heading = find_row(&performance, "Context estimates");
        let bar_row = ((heading + 1)..performance.area.height)
            .find(|&y| {
                row_text(&performance, y)
                    .chars()
                    .any(|character| ['█', '▓', '▒', '░'].contains(&character))
            })
            .unwrap_or_else(|| {
                panic!(
                    "{label}: no context bar row:\n{}",
                    screen_text(&performance)
                )
            });
        let (bar_column, bar_cell) = (0..performance.area.width)
            .find_map(|x| {
                performance.cell((x, bar_row)).and_then(|cell| {
                    (cell.symbol() == "█" || cell.symbol() == "▓").then_some((x, cell.clone()))
                })
            })
            .unwrap_or_else(|| panic!("{label}: no leading context bar segment"));
        assert_eq!(
            bar_cell.fg, expected,
            "{label}: context bar first segment at ({bar_column},{bar_row})"
        );

        // History today labels/bars use the mode accent in All-time.
        app.step_usage_section(true); // History
        app.toggle_usage_scope(&commands);
        let mut all_generation = 0;
        let mut all_scope = None;
        while let Ok(command) = rx.try_recv() {
            if let TuiCommand::UsageSnapshot {
                request_generation: request,
                scope: requested,
                ..
            } = command
            {
                all_generation = request;
                all_scope = Some(requested);
            }
        }
        let all_scope = all_scope.expect("all-time request");
        app.apply_event(UiControl::UsageSnapshot {
            panel_generation,
            request_generation: all_generation,
            scope: all_scope.clone(),
            result: Ok(Box::new(fixture_snapshot(all_scope, 2, 200, "0.10"))),
        });
        let history = draw_buffer(&mut app, 160, 80);
        let requests = find_row(&history, "Requests");
        let today_accent = (0..history.area.width).any(|x| {
            history
                .cell((x, requests))
                .is_some_and(|cell| cell.fg == expected && cell.modifier.contains(Modifier::BOLD))
        });
        assert!(
            today_accent,
            "{label}: history today accent\n{}",
            screen_text(&history)
        );

        // Activity drawers: the selected row follows the tint.
        let mut drawer = drawer_fixture();
        drawer.header.mode = mode;
        if swarm {
            drawer.apply_event(AgentEvent::SwarmStarted {
                name: "audit".to_owned(),
                budget_usd: "5".to_owned(),
            });
        }
        for view in [
            DownView::Agents,
            DownView::Processes,
            DownView::Tasks,
            DownView::Mcp,
        ] {
            drawer.open_activity(view);
            let buffer = draw_buffer(&mut drawer, 120, 34);
            let marker = (0..buffer.area.height).find_map(|y| {
                (0..buffer.area.width).find_map(|x| {
                    buffer
                        .cell((x, y))
                        .and_then(|cell| (cell.symbol() == "›").then_some((x, y, cell.clone())))
                })
            });
            let (x, y, cell) = marker.unwrap_or_else(|| {
                panic!(
                    "{label}: no selected row in {view:?}:\n{}",
                    screen_text(&buffer)
                )
            });
            assert_eq!(
                cell.fg, expected,
                "{label}: {view:?} selected row at ({x},{y})"
            );
            assert_eq!(cell.bg, theme.element, "{label}: {view:?} selected row bg");
            assert!(
                cell.modifier.contains(Modifier::BOLD),
                "{label}: {view:?} selected row bold"
            );
        }
    }

    // Board/Subagents tabs use the swarm tint in both swarm modes.
    for mode in [dx_core::policy::Mode::Coding, dx_core::policy::Mode::Plan] {
        let mut app = state();
        app.header.mode = mode;
        app.apply_event(AgentEvent::SwarmStarted {
            name: "audit".to_owned(),
            budget_usd: "5".to_owned(),
        });
        app.apply_event(AgentEvent::BoardPosted {
            swarm: "audit".to_owned(),
            id: 1,
            at_ms: 1,
            from: "coordinator".to_owned(),
            to: vec!["user".to_owned()],
            text: "inspect the board".to_owned(),
            done: false,
        });
        dx_tui::open_board(&mut app);
        let buffer = draw_buffer(&mut app, 120, 40);
        let tabs = find_row(&buffer, "Subagents");
        let posts = buffer
            .cell((row_col_of(&buffer, tabs, "Board"), tabs))
            .expect("posts tab");
        assert_eq!(posts.fg, theme.title, "{mode:?}: Board active");
        assert_eq!(posts.bg, theme.element, "{mode:?}: Board bg");
        assert!(
            posts.modifier.contains(Modifier::BOLD),
            "{mode:?}: Board bold"
        );
        let members = buffer
            .cell((row_col_of(&buffer, tabs, "Subagents"), tabs))
            .expect("members tab");
        assert_eq!(members.fg, theme.dim, "{mode:?}: Subagents inactive");
        assert_eq!(members.bg, theme.raised, "{mode:?}: Subagents bg");
    }

    // `/model ` suggestions follow catalog updates without a keystroke.
    let mut app = state();
    let models = vec![
        dx_tui::bridge::ModelRow::new("vendor/alpha", Some("litellm".to_owned()))
            .with_name(Some("Alpha Model".to_owned())),
        dx_tui::bridge::ModelRow::new("vendor/beta", Some("openrouter".to_owned())),
    ];
    app.set_input("/model ");
    app.apply_catalog(CatalogSnapshot::Pending);
    assert!(!app.completion_visible(), "loading catalog offered models");
    app.apply_catalog(CatalogSnapshot::Loaded {
        models: models.clone(),
    });
    assert!(
        app.completion_visible(),
        "loaded catalog did not refresh an open /model completion"
    );
    assert_eq!(
        app.selected_completion()
            .map(|row| row.completed_input())
            .as_deref(),
        Some("/model vendor/alpha")
    );

    app.set_input("/model openrouter");
    app.refresh_completions();
    let screen = draw(&mut app, 100, 30);
    assert!(screen.contains("vendor/beta"), "{screen}");
    assert!(!screen.contains("vendor/alpha"), "{screen}");
    assert_eq!(
        screen.matches("vendor/").count(),
        1,
        "stale row survived:\n{screen}"
    );

    // A later catalog snapshot replaces rows even while the popup is visible.
    app.apply_catalog(CatalogSnapshot::Loaded {
        models: vec![dx_tui::bridge::ModelRow::new(
            "vendor/gamma",
            Some("openrouter".to_owned()),
        )],
    });
    assert_eq!(
        app.selected_completion()
            .map(|row| row.completed_input())
            .as_deref(),
        Some("/model vendor/gamma")
    );
    let screen = draw(&mut app, 100, 30);
    assert!(screen.contains("vendor/gamma"), "{screen}");
    assert!(!screen.contains("vendor/beta"), "{screen}");

    // Removing the selected model falls back to the visibly selected first row.
    app.set_input("/model ");
    app.refresh_completions();
    assert_eq!(
        app.selected_completion()
            .map(|row| row.completed_input())
            .as_deref(),
        Some("/model vendor/gamma")
    );
    app.apply_catalog(CatalogSnapshot::Loaded {
        models: vec![dx_tui::bridge::ModelRow::new(
            "vendor/delta",
            Some("litellm".to_owned()),
        )],
    });
    let selected = app
        .selected_completion()
        .expect("refreshed model selection");
    assert_eq!(selected.completed_input(), "/model vendor/delta");
    let screen = draw(&mut app, 100, 30);
    let row = screen
        .lines()
        .find(|line| line.contains("vendor/delta"))
        .unwrap_or_else(|| panic!("no delta row:\n{screen}"));
    assert!(
        row.contains('>'),
        "selected row was not visibly marked: {row:?}"
    );
    assert!(!screen.contains("vendor/gamma"), "{screen}");
}

#[test]
fn resume_and_model_suggestions_align_without_session_ids() {
    use dx_tui::bridge::ModelRow;

    fn cell_starting(buffer: &ratatui::buffer::Buffer, y: u16, starts: &[&str]) -> u16 {
        (0..buffer.area.width)
            .find(|&x| {
                buffer.cell((x, y)).is_some_and(|cell| {
                    starts.iter().any(|start| {
                        start
                            .chars()
                            .next()
                            .is_some_and(|first| cell.symbol().starts_with(first))
                    })
                })
            })
            .unwrap_or_else(|| {
                panic!(
                    "no cell starting {starts:?} on row {y}: {}",
                    row_text(buffer, y)
                )
            })
    }

    let squash = |text: &str| -> String {
        text.chars()
            .filter(|character| !character.is_whitespace())
            .collect()
    };
    let now = dx_session::state::unix_seconds();
    let mut app = state();
    app.apply_sessions(dx_tui::bridge::SessionSnapshot::Loaded {
        sessions: vec![
            summary("session-secret-one", "Fix picker", now - 10),
            summary("session-secret-two", "很長的標題與寬字元", now - 3 * 86_400),
        ],
    });
    app.set_input("/resume ");
    app.refresh_completions();
    let buffer = draw_buffer(&mut app, 100, 30);
    let screen = screen_text(&buffer);
    assert!(screen.contains("Fix picker"), "{screen}");
    assert!(squash(&screen).contains("很長的標題與寬字元"), "{screen}");
    assert!(!screen.contains("session-secret"), "{screen}");
    let resume_rows: Vec<u16> = (0..buffer.area.height)
        .filter(|&y| {
            let row = row_text(&buffer, y);
            row.contains("Fix picker") || squash(&row).contains("很長的標題與寬字元")
        })
        .collect();
    assert_eq!(resume_rows.len(), 2, "{screen}");
    let description_cols: Vec<u16> = resume_rows
        .iter()
        .map(|&y| {
            if row_text(&buffer, y).contains("just now") {
                cell_starting(&buffer, y, &["just"])
            } else {
                cell_starting(&buffer, y, &["3d"])
            }
        })
        .collect();
    assert_eq!(
        description_cols[0], description_cols[1],
        "resume description columns:\n{screen}"
    );

    // /model suggestions filter by id/name/provider, align columns and keep
    // the model id as the completed invocation.
    app.catalog.models = vec![
        ModelRow::new("vendor/alpha", Some("litellm".to_owned()))
            .with_name(Some("Alpha Model".to_owned())),
        ModelRow::new("vendor/非常長模型", Some("openrouter".to_owned()))
            .with_name(Some("很長的顯示名稱".to_owned())),
    ];
    app.set_input("/model ");
    app.refresh_completions();
    let buffer = draw_buffer(&mut app, 110, 30);
    let screen = screen_text(&buffer);
    assert!(screen.contains("vendor/alpha"), "{screen}");
    assert!(squash(&screen).contains("vendor/非常長模型"), "{screen}");
    let model_rows: Vec<u16> = (0..buffer.area.height)
        .filter(|&y| {
            let row = row_text(&buffer, y);
            row.contains("vendor/alpha") || squash(&row).contains("vendor/非常長模型")
        })
        .collect();
    assert_eq!(model_rows.len(), 2, "{screen}");
    let model_description_cols: Vec<u16> = model_rows
        .iter()
        .map(|&y| {
            if row_text(&buffer, y).contains("Alpha Model") {
                cell_starting(&buffer, y, &["Alpha"])
            } else {
                cell_starting(&buffer, y, &["很"])
            }
        })
        .collect();
    assert_eq!(
        model_description_cols[0], model_description_cols[1],
        "model description columns:\n{screen}"
    );

    app.set_input("/model openrouter");
    app.refresh_completions();
    let screen = draw(&mut app, 110, 30);
    assert!(squash(&screen).contains("vendor/非常長模型"), "{screen}");
    assert!(!screen.contains("vendor/alpha"), "{screen}");

    app.set_input("/model 很長");
    app.refresh_completions();
    let screen = draw(&mut app, 110, 30);
    assert!(squash(&screen).contains("vendor/非常長模型"), "{screen}");
    assert!(!screen.contains("vendor/alpha"), "{screen}");

    app.set_input("/model zzz");
    app.refresh_completions();
    assert!(
        !app.completion_visible(),
        "no-match model list stayed visible"
    );

    // A selected model row resolves to the canonical /model <id> command.
    app.set_input("/model ");
    app.refresh_completions();
    let selected = app.selected_completion().expect("model row");
    assert_eq!(selected.completed_input(), "/model vendor/alpha");

    // Session picker rows likewise show only human fields and align ages.
    app.set_input(String::new());
    app.open_session_picker();
    let buffer = draw_buffer(&mut app, 100, 30);
    let screen = screen_text(&buffer);
    assert!(screen.contains("Fix picker"), "{screen}");
    assert!(squash(&screen).contains("很長的標題與寬字元"), "{screen}");
    assert!(!screen.contains("session-secret"), "{screen}");
    let picker_rows: Vec<u16> = (0..buffer.area.height)
        .filter(|&y| {
            let row = row_text(&buffer, y);
            row.contains("Fix picker") || squash(&row).contains("很長的標題與寬字元")
        })
        .collect();
    assert_eq!(picker_rows.len(), 2, "{screen}");
    let picker_age_ends: Vec<u16> = picker_rows
        .iter()
        .map(|&y| {
            if row_text(&buffer, y).contains("just now") {
                cell_starting(&buffer, y, &["just"]) + 8
            } else {
                cell_starting(&buffer, y, &["3d"]) + 2
            }
        })
        .collect();
    assert_eq!(
        picker_age_ends[0], picker_age_ends[1],
        "picker age right edge:\n{screen}"
    );
}

#[test]
fn narrow_composer_suggestions_keep_command_labels_readable() {
    for (input, labels) in [
        ("/s", &["/show-reasoning", "/swarm"][..]),
        ("/", &["/help", "/model"][..]),
    ] {
        let mut app = state();
        app.set_input(input);
        app.refresh_completions();
        let buffer = draw_buffer(&mut app, 36, 12);
        let screen = screen_text(&buffer);
        let description_column = |label: &str| -> u16 {
            assert!(
                screen.contains(label),
                "{input}: label {label:?} was truncated:\n{screen}"
            );
            let y = row_containing(&buffer, label);
            let row = row_text(&buffer, y);
            let start = row.find(label).expect("label on its row");
            let end = start + label.len();
            let offset = row[end..]
                .find(|character: char| !character.is_whitespace())
                .unwrap_or_else(|| panic!("{input}: no description after {label}:\n{screen}"));
            row[..end + offset].chars().count() as u16
        };
        let columns: Vec<_> = labels
            .iter()
            .map(|label| description_column(label))
            .collect();
        assert!(
            columns.windows(2).all(|pair| pair[0] == pair[1]),
            "{input}: descriptions are not aligned: {columns:?}\n{screen}"
        );
        assert!(
            !screen.contains("/sh\u{2026}") && !screen.contains("/sw\u{2026}"),
            "{input}: command labels were crushed:\n{screen}"
        );
    }
}

#[test]
fn usage_panel_hint_names_sections_and_page_keys() {
    let mut app = state();
    let (commands, _received) = dx_tui::bridge::command_channel();
    app.open_usage_panel(&commands);
    let screen = draw(&mut app, 140, 40);
    assert!(
        screen.contains("Tab/\u{2190}\u{2192} section")
            && screen.contains("PgUp/PgDn page")
            && screen.contains("Esc close"),
        "{screen}"
    );
}

#[test]
fn member_composer_identity_uses_the_member_model() {
    use dx_core::provider::ReasoningEffort;
    use dx_tui::bridge::ModelRow;

    let mut app = state();
    app.catalog.model_route = Some("litellm");
    app.reasoning.effort = ReasoningEffort::High;
    app.catalog.models = vec![
        ModelRow::new("openrouter/test-model", Some("litellm".into()))
            .with_name(Some("Root Friendly".into())),
        ModelRow::new("openrouter/member-model", Some("openrouter".into()))
            .with_name(Some("Member Friendly".into())),
    ];
    let member = render_member_agent(
        "a-member",
        "alpha",
        ChildStatus::Working,
        "openrouter/member-model",
        Some(400_000),
    );
    app.agents.views = vec![member.clone()];
    app.open_member(&member);
    finish_member_history(&mut app, "a-member");

    let screen = draw(&mut app, 120, 30);
    let identity = screen
        .lines()
        .find(|row| row.contains("Coding ·"))
        .expect("member composer identity");
    assert!(identity.contains("Member Friendly"), "{screen}");
    for absent in ["test-model", "Root Friendly", "LiteLLM", "High"] {
        assert!(!identity.contains(absent), "{absent} leaked: {identity}");
    }

    // A member model missing from the catalog still names itself and never
    // borrows the coordinator's provider or reasoning effort.
    app.catalog.models = vec![
        ModelRow::new("openrouter/test-model", Some("litellm".into()))
            .with_name(Some("Root Friendly".into())),
    ];
    let screen = draw(&mut app, 120, 30);
    let identity = screen
        .lines()
        .find(|row| row.contains("Coding ·"))
        .expect("member composer identity");
    assert!(identity.contains("openrouter/member-model"), "{screen}");
    for absent in ["test-model", "Root Friendly", "LiteLLM", "High"] {
        assert!(!identity.contains(absent), "{absent} leaked: {identity}");
    }
}

fn record_cache_usage(
    app: &mut AppState,
    request_id: &str,
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    cost: Option<&str>,
) {
    app.apply_event(AgentEvent::UsageRecorded {
        request_id: request_id.to_owned(),
        model: "chatgpt/gpt-5-mini".to_owned(),
        agent: "root".to_owned(),
        kind: dx_core::event::UsageKind::Turn,
        input_tokens: input,
        output_tokens: output,
        cost_usd: cost.map(str::to_owned),
        generation_id: None,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        reasoning_tokens: None,
    });
}

fn cache_stats_footer(app: &mut AppState, width: u16) -> String {
    draw(app, width, 24)
        .trim_end()
        .lines()
        .last()
        .expect("footer")
        .to_owned()
}

#[test]
fn cache_stats_footer_shows_uncached_input_and_separate_read_write() {
    let mut app = state();

    app.catalog.context_limit = Some(8_000_000);
    record_cache_usage(
        &mut app,
        "r1",
        Some(3_000_000),
        Some(1_000_000),
        Some(2_500_000),
        Some(500_000),
        Some("0.31"),
    );

    let footer = cache_stats_footer(&mut app, 180);

    assert!(
        footer.contains("↑0 (R2.5M W500k) ↓1.0M CH83.3%"),
        "{footer}"
    );
    assert_eq!(app.usage.context_used, Some(4_000_000));
}

#[test]
fn cache_stats_footer_marks_partial_and_omits_unknown_or_zero_fields() {
    let mut app = state();

    app.catalog.context_limit = Some(1_000_000);
    record_cache_usage(
        &mut app,
        "r1",
        Some(100),
        Some(10),
        Some(60),
        Some(20),
        None,
    );
    record_cache_usage(&mut app, "r2", Some(100), Some(10), None, None, None);
    let partial = cache_stats_footer(&mut app, 180);

    assert!(partial.contains("↑120 (R60+ W20+) ↓20"), "{partial}");

    // Unknown cache totals stay absent; they never render as zero or `?`.
    let mut unknown = state();

    unknown.catalog.context_limit = Some(1_000_000);
    record_cache_usage(
        &mut unknown,
        "r1",
        Some(1_500_000),
        Some(1_000),
        None,
        None,
        None,
    );
    let unknown_footer = cache_stats_footer(&mut unknown, 180);

    assert!(unknown.active_usage().cache_hit_rate.is_none());
    assert!(unknown_footer.contains("↑1.5M"), "{unknown_footer}");
    assert!(!unknown_footer.contains("(R"), "{unknown_footer}");
    assert!(!unknown_footer.contains(" W"), "{unknown_footer}");
    assert!(!unknown_footer.contains("R0"), "{unknown_footer}");
    assert!(!unknown_footer.contains("W0"), "{unknown_footer}");
    assert!(!unknown_footer.contains("R?"), "{unknown_footer}");
    assert!(!unknown_footer.contains("W?"), "{unknown_footer}");

    // Known zero cache readings are not positive fields and stay hidden.
    let mut zero = state();

    zero.catalog.context_limit = Some(1_000_000);
    record_cache_usage(&mut zero, "r1", Some(100), Some(10), Some(0), Some(0), None);
    let zero_footer = cache_stats_footer(&mut zero, 180);

    assert!(zero_footer.contains("↑100"), "{zero_footer}");
    assert!(!zero_footer.contains("(R"), "{zero_footer}");
    assert!(!zero_footer.contains(" W"), "{zero_footer}");
}

#[test]
fn cache_stats_footer_drops_details_before_context_and_required_hint() {
    let mut app = state();

    app.catalog.context_limit = Some(1_000_000);
    app.busy = true;
    record_cache_usage(
        &mut app,
        "r1",
        Some(143_000),
        Some(1_700),
        Some(86_400),
        Some(13_600),
        Some("0.31"),
    );

    let wide = cache_stats_footer(&mut app, 120);

    assert!(wide.contains("(R86k W14k)"), "{wide}");
    assert!(wide.contains("CH60.4%"), "{wide}");

    let narrow = cache_stats_footer(&mut app, 56);

    assert!(narrow.contains("esc interrupt"), "{narrow}");
    assert!(narrow.contains("144.7k (14.5%)"), "{narrow}");
    assert!(!narrow.contains("(R"), "{narrow}");

    let compact = cache_stats_footer(&mut app, 36);

    assert!(compact.contains("esc interrupt"), "{compact}");
    assert!(compact.contains("14.5%/1.0M"), "{compact}");
    assert!(!compact.contains("(R"), "{compact}");
}

fn usage_snapshot(
    cache_read: Option<Vec<Option<u64>>>,
    cache_write: Option<Vec<Option<u64>>>,
) -> UsageSnapshotV1 {
    let mut totals = UsageTotalsV1 {
        logical_requests: 2,
        input_tokens: Total::from(120),
        output_tokens: Total::from(30),
        ..UsageTotalsV1::default()
    };

    for value in cache_read.unwrap_or_default() {
        totals.cache_read_tokens.record(value);
    }
    for value in cache_write.unwrap_or_default() {
        totals.cache_write_tokens.record(value);
    }

    UsageSnapshotV1 {
        schema_version: SCHEMA_VERSION,
        scope: UsageScope::Session {
            session_id: "session-1".to_owned(),
        },
        coverage: Coverage::default(),
        totals,
        by_model: Vec::new(),
        by_agent: Vec::new(),
        by_role: Default::default(),
        by_purpose: Vec::new(),
        tools: Vec::new(),
        performance: Performance::default(),
        context_estimates: Default::default(),
        trends: Default::default(),
    }
}

#[test]
fn cache_stats_panel_shows_read_and_write_rows_consistently() {
    let mut app = state();
    let (commands, mut received) = dx_tui::bridge::command_channel();

    app.open_usage_panel(&commands);
    let mut generations = None;

    while let Ok(command) = received.try_recv() {
        if let TuiCommand::UsageSnapshot {
            panel_generation,
            request_generation,
            scope,
        } = command
            && matches!(scope, UsageScope::Session { .. })
        {
            generations = Some((panel_generation, request_generation));
        }
    }

    let (panel_generation, request_generation) = generations.expect("snapshot request");
    let snapshot = usage_snapshot(Some(vec![Some(5_000_000), None]), Some(vec![Some(500_000)]));

    app.apply_event(UiControl::UsageSnapshot {
        panel_generation,
        request_generation,
        scope: UsageScope::Session {
            session_id: "session-1".to_owned(),
        },
        result: Ok(Box::new(snapshot)),
    });

    let screen = draw(&mut app, 180, 80);

    assert!(screen.contains("Cache read"), "{screen}");
    assert!(screen.contains("5M+"), "{screen}");
    assert!(screen.contains("Cache write"), "{screen}");
    assert!(screen.contains("500K"), "{screen}");

    // Unknown readings use the panel's unknown marker rather than zero.
    let (commands, mut received) = dx_tui::bridge::command_channel();

    app.close_usage_panel(&commands);
    app.open_usage_panel(&commands);
    let mut generations = None;

    while let Ok(command) = received.try_recv() {
        if let TuiCommand::UsageSnapshot {
            panel_generation,
            request_generation,
            scope,
        } = command
            && matches!(scope, UsageScope::Session { .. })
        {
            generations = Some((panel_generation, request_generation));
        }
    }

    let (panel_generation, request_generation) = generations.expect("snapshot request");
    let snapshot = usage_snapshot(Some(vec![None]), Some(vec![None]));

    app.apply_event(UiControl::UsageSnapshot {
        panel_generation,
        request_generation,
        scope: UsageScope::Session {
            session_id: "session-1".to_owned(),
        },
        result: Ok(Box::new(snapshot)),
    });

    let screen = draw(&mut app, 180, 80);
    let cache_read_row = screen
        .lines()
        .find(|row| row.contains("Cache read"))
        .expect("cache read row");
    let cache_write_row = screen
        .lines()
        .find(|row| row.contains("Cache write"))
        .expect("cache write row");

    assert!(cache_read_row.contains('—'), "{screen}");
    assert!(cache_write_row.contains('—'), "{screen}");
    assert!(!cache_read_row.contains(" 0"), "{screen}");
    assert!(!cache_write_row.contains(" 0"), "{screen}");
}
