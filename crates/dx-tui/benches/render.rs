//! Micro-benchmarks for the transcript, streaming markdown, and composer paths.
//!
//! Four shapes worth watching: a streamed delta on a 20 KB message, an appended
//! 256 KB tool body, a mention keypress over a large tree, and an 8 KB prompt.
//! Together they cover the paths where a small change turns into visible
//! latency — re-rendering a whole message per delta, re-wrapping a growing body,
//! scanning a hot completion list, and laying out a large composer.
//!
//! A second group covers a running swarm on a long transcript: one structural
//! event followed by a frame, a burst of nested member events drained the way
//! the run loop drains them, and a frame with the board drawer open.

use divan::{Bencher, black_box};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use dx_core::event::AgentEvent;
use dx_core::subagent::ChildStatus;
use dx_core::swarm::SwarmPhase;
use dx_core::tool::ToolStatus;
use dx_tui::bridge::AgentView;
use dx_tui::commands::suggestions;
use dx_tui::markdown::{StreamingRenderer, render};
use dx_tui::notify::{Attention, RecordingNotifier};
use dx_tui::state::{AppState, Entry, Header, PostView, SwarmView, ToolPreview};
use dx_tui::theme::Theme;
use dx_tui::ui::{TranscriptLayout, WrapCache, composer_lines, wrap_ranges};
use dx_tui::{Board, open_board};
use tokio::sync::mpsc;

fn main() {
    divan::main();
}

/// Terminal width of the performance baselines.
const WIDTH: usize = 78;

/// A markdown document of roughly `target` bytes with one of every block kind.
fn document(target: usize) -> String {
    let block = "## A heading\n\nA paragraph with `inline code`, **bold**, \
and a [link](https://example.test/reference) that wraps across a few lines.\n\n\
- first item\n- second item with a longer tail\n  - nested item\n\n\
> quoted remark\n\n| alpha | beta |\n|---|---|\n| 1 | 2 |\n\n\
```rust\nfn main() {\n    let answer = 42;\n}\n```\n\n";
    let mut out = String::with_capacity(target + block.len());

    while out.len() < target {
        out.push_str(block);
    }

    out
}

/// Tool output of roughly `target` bytes, one short line at a time.
fn body(target: usize) -> String {
    let mut out = String::with_capacity(target + 80);
    let mut line = 0;

    while out.len() < target {
        out.push_str(&format!("line {line:06} of the command output\n"));
        line += 1;
    }

    out
}

/// Synthetic project paths, one of every shape a real tree offers.
fn paths(count: usize) -> Vec<String> {
    (0..count)
        .map(|index| match index % 4 {
            0 => format!("src/fuzzy_{index:05}.rs"),
            1 => format!("crates/module{}/src/main_{index:05}.rs", index % 97),
            2 => format!("docs/notes/{index:05}-matching.md"),
            _ => format!("vendor/deep/tree/path_{index:05}/file.rs"),
        })
        .collect()
}

#[divan::bench]
fn markdown_render_2kb(bencher: Bencher) {
    let document = document(2 * 1024);
    let theme = Theme::fixed();

    bencher.bench(|| render(black_box(&document), WIDTH, &theme));
}

/// One restored history entry: 50 lines of plain text, no markup.
#[divan::bench]
fn markdown_render_plain_2500(bencher: Bencher) {
    let mut entry = String::new();

    for row in 0..50 {
        entry.push_str(&format!(
            "ROW{row:06} synthetic terminal transcript line......\n"
        ));
    }

    let theme = Theme::fixed();

    bencher.bench(|| render(black_box(&entry), WIDTH, &theme).len());
}

#[divan::bench]
fn markdown_render_20kb(bencher: Bencher) {
    let document = document(20 * 1024);
    let theme = Theme::fixed();

    bencher.bench(|| render(black_box(&document), WIDTH, &theme));
}

/// One streamed delta: a warm renderer takes a 20 KB message from 99 % to
/// complete. This is the paint cost per delta the budget covers.
#[divan::bench]
fn streaming_delta_20kb(bencher: Bencher) {
    let document = document(20 * 1024) + "and one more line of streamed prose.\n";
    let theme = Theme::fixed();
    let cut = document.len() - 64;

    bencher
        .with_inputs(|| {
            let mut renderer = StreamingRenderer::new(WIDTH, theme);

            renderer.render(&document[..cut]);

            renderer
        })
        .bench_local_values(|mut renderer| {
            renderer.render(black_box(&document));
            black_box(renderer.rows().len())
        });
}

/// The same delta when it closes a fenced code block: the tail is re-rendered
/// once more with syntax highlighting.
#[divan::bench]
fn streaming_delta_20kb_closing_fence(bencher: Bencher) {
    let document = document(20 * 1024);
    let theme = Theme::fixed();
    let cut = document.len() - 64;

    bencher
        .with_inputs(|| {
            let mut renderer = StreamingRenderer::new(WIDTH, theme);

            renderer.render(&document[..cut]);

            renderer
        })
        .bench_local_values(|mut renderer| {
            renderer.render(black_box(&document));
            black_box(renderer.rows().len())
        });
}

/// The previous paint path: re-render the whole message for every delta.
#[divan::bench]
fn streaming_delta_20kb_before(bencher: Bencher) {
    let document = document(20 * 1024);
    let theme = Theme::fixed();

    bencher.bench(|| render(black_box(&document), WIDTH, &theme).len());
}

/// A whole 20 KB message streamed in 64-byte appends.
#[divan::bench]
fn streaming_whole_20kb(bencher: Bencher) {
    let document = document(20 * 1024);
    let theme = Theme::fixed();

    bencher.bench_local(|| {
        let mut renderer = StreamingRenderer::new(WIDTH, theme);
        let mut end = 0;

        while end < document.len() {
            end = (end + 64).min(document.len());

            if !document.is_char_boundary(end) {
                continue;
            }

            renderer.render(&document[..end]);
        }

        black_box(renderer.rows().len())
    });
}

#[divan::bench]
fn wrap_ranges_256kb(bencher: Bencher) {
    let body = body(256 * 1024);

    bencher.bench(|| wrap_ranges(black_box(&body), WIDTH).len());
}

/// One progress chunk on a running tool card, before the wrap cache: re-wrap
/// and re-materialize the whole accumulated body, then drop all but its tail.
#[divan::bench]
fn tool_body_chunk_256kb_before(bencher: Bencher) {
    let body = body(256 * 1024);

    bencher.bench(|| {
        let ranges = wrap_ranges(&body, WIDTH);
        let skip = ranges.len().saturating_sub(4);
        let rows = ranges[skip..]
            .iter()
            .map(|(start, end)| body[*start..*end].to_owned())
            .collect::<Vec<_>>();

        black_box(rows.len())
    });
}

/// The same chunk with the wrap cache warm and only the tail materialized.
#[divan::bench]
fn tool_body_chunk_256kb(bencher: Bencher) {
    let body = body(256 * 1024);
    let cut = body.len() - 128;

    bencher
        .with_inputs(|| {
            let mut cache = WrapCache::new(WIDTH);

            cache.page(&body[..cut], Some(4));

            cache
        })
        .bench_local_values(|mut cache| {
            let (_, rows) = cache.page(black_box(&body), Some(4));
            let materialized = rows
                .iter()
                .map(|(start, end)| body[*start..*end].to_owned())
                .collect::<Vec<_>>();

            black_box(materialized.len())
        });
}

/// The same 256 KB body appended 128 bytes at a time, as a running tool does.
#[divan::bench]
fn wrap_cache_append_256kb(bencher: Bencher) {
    let body = body(256 * 1024);

    bencher.bench_local(|| {
        let mut cache = WrapCache::new(WIDTH);
        let mut end = 0;
        let mut rows = 0;

        while end < body.len() {
            end = (end + 128).min(body.len());

            if !body.is_char_boundary(end) {
                continue;
            }

            rows = cache.page(&body[..end], Some(4)).0;
        }

        black_box(rows)
    });
}

#[divan::bench(args = ["@src/fuz", "@mod"])]
fn mention_suggestions_50k(bencher: Bencher, input: &str) {
    let files = paths(50_000);

    bencher.bench(|| suggestions(black_box(input), &[], &[], &files, &[], 0).len());
}

/// The pre-optimization matcher, kept so the "before" number stays
/// reproducible: a `Vec<char>` per query and per candidate, and a full sort of
/// every match.
fn legacy_score(query: &str, haystack: &str) -> Option<i32> {
    fn boundary(character: char) -> bool {
        character.is_whitespace() || matches!(character, '/' | '-' | '_' | ':' | '.')
    }

    fn folded(left: char, right: char) -> bool {
        left == right || left.to_lowercase().eq(right.to_lowercase())
    }

    let query = query.chars().collect::<Vec<_>>();

    if query.is_empty() {
        return Some(0);
    }

    let haystack = haystack.chars().collect::<Vec<_>>();
    let mut total = 0;
    let mut next = 0;
    let mut previous = None;

    for expected in query {
        let position =
            (next..haystack.len()).find(|&position| folded(haystack[position], expected))?;
        let contiguous = previous.is_some_and(|previous: usize| position == previous + 1);
        let at_boundary = position == 0 || boundary(haystack[position - 1]);

        total += if contiguous {
            3
        } else if at_boundary {
            2
        } else {
            1
        };
        previous = Some(position);
        next = position + 1;
    }

    Some(total)
}

fn legacy_mention(query: &str, files: &[String]) -> usize {
    let mut rows = files
        .iter()
        .filter_map(|path| legacy_score(query, path).map(|score| (score, path)))
        .collect::<Vec<_>>();

    rows.sort_by(|(left_score, left), (right_score, right)| {
        right_score
            .cmp(left_score)
            .then_with(|| left.len().cmp(&right.len()))
            .then_with(|| left.cmp(right))
    });

    rows.truncate(50);

    rows.len()
}

#[divan::bench(args = ["src/fuz", "mod"])]
fn mention_suggestions_50k_before(bencher: Bencher, query: &str) {
    let files = paths(50_000);

    bencher.bench(|| legacy_mention(black_box(query), &files));
}

#[divan::bench]
fn composer_lines_8kb(bencher: Bencher) {
    let text = "abcdefghij".repeat(800);

    bencher.bench(|| composer_lines(black_box(&text), WIDTH).len());
}

/// The previous composer wrap, which recounted the whole line in progress for
/// every character it appended.
#[divan::bench]
fn composer_lines_8kb_before(bencher: Bencher) {
    let text = "abcdefghij".repeat(800);

    fn legacy(input: &str, width: usize) -> Vec<String> {
        let width = width.max(1);
        let mut lines = Vec::new();

        for logical in input.split('\n') {
            if logical.is_empty() {
                lines.push(String::new());

                continue;
            }

            let mut current = String::new();

            for character in logical.chars() {
                if current.chars().count() == width {
                    lines.push(std::mem::take(&mut current));
                }

                current.push(character);
            }

            lines.push(current);
        }

        lines
    }

    bencher.bench(|| legacy(black_box(&text), WIDTH).len());
}

/// A 20 000-line transcript: mostly prose, with tool cards sprinkled through it.
fn transcript() -> AppState {
    let mut state = AppState::new(Header {
        model: "vendor/model".to_owned(),
        mode: dx_core::policy::Mode::Coding,
        session_id: "bench".to_owned(),
        project_root: std::path::PathBuf::from("/work/project"),
        launch_dir: std::path::PathBuf::from("/work/project"),
        version: "0.1.0".to_owned(),
        branch: None,
    });

    state.transcript.entries = (0..20_000)
        .map(|index| match index % 20 {
            0 => Entry::Tool {
                call_id: format!("call-{index}"),
                name: "bash".to_owned(),
                status: "ok".to_owned(),
                content: format!("output {index}\nl2\nl3\nl4\nl5\nl6\n"),
                truncated: false,
                title: format!("command {index}"),
                preview: ToolPreview::default(),
                duration: None,
                placement: Default::default(),
                images: Vec::new(),
                facts: None,
            },
            _ => Entry::User(
                format!("prompt {index} with a little more text to wrap"),
                dx_core::policy::Mode::Coding,
            ),
        })
        .collect();

    state
}

/// Ctrl-O on a 20 000-line transcript, rebuilding only the tool cards.
#[divan::bench(sample_count = 10, sample_size = 1)]
fn toggle_expanded_20k(bencher: Bencher) {
    bencher
        .with_inputs(|| {
            let mut state = transcript();
            let mut layout = TranscriptLayout::default();

            {
                let mut view = state.view();

                layout.sync(&mut view, WIDTH);
            }

            (state, layout)
        })
        .bench_local_values(|(mut state, mut layout)| {
            state.toggle_expanded();

            let mut view = state.view();

            layout.sync(&mut view, WIDTH);
            black_box(layout.total_lines())
        });
}

/// The same toggle before partial invalidation: the whole layout was cleared
/// and every entry rendered again.
#[divan::bench(sample_count = 10, sample_size = 1)]
fn toggle_expanded_20k_before(bencher: Bencher) {
    bencher
        .with_inputs(transcript)
        .bench_local_values(|mut state| {
            state.toggle_expanded();

            let mut layout = TranscriptLayout::default();

            let mut view = state.view();

            layout.sync(&mut view, WIDTH);
            black_box(layout.total_lines())
        });
}

/// Height of the swarmed terminal, tall enough for the transcript and a drawer.
const SWARM_HEIGHT: u16 = 40;

/// Members of the bench swarm: ids, names, and statuses.
const MEMBERS: [(&str, &str, ChildStatus); 4] = [
    ("a2", "planner", ChildStatus::Working),
    ("a3", "verifier", ChildStatus::Working),
    ("a4", "scribe", ChildStatus::Sleeping),
    ("a5", "runner", ChildStatus::Paused),
];

/// A root transcript shaped like a real swarm session: markdown replies and
/// multi-KB tool bodies, about 150 entries in all.
fn root_entries() -> Vec<Entry> {
    let reply = document(2 * 1024);
    let output = body(2 * 1024);

    (0..150)
        .map(|index| match index % 15 {
            3 | 9 | 14 => Entry::User(
                format!("prompt {index}: fix the failing case and explain what you changed"),
                dx_core::policy::Mode::Coding,
            ),
            _ if index % 2 == 0 => Entry::Tool {
                call_id: format!("call-{index}"),
                name: "bash".to_owned(),
                status: "ok".to_owned(),
                content: output.clone(),
                truncated: false,
                title: format!("cargo test -p dx-core {index}"),
                preview: ToolPreview::default(),
                duration: None,
                placement: Default::default(),
                images: Vec::new(),
                facts: None,
            },
            _ => Entry::Assistant(reply.clone()),
        })
        .collect()
}

/// One board post, long enough that its detail pane is markdown of its own.
fn bench_post(id: u64) -> PostView {
    PostView {
        id,
        from: MEMBERS[(id as usize) % MEMBERS.len()].1.to_owned(),
        to: vec!["coordinator".to_owned()],
        text: format!("## report {id}\n\n{}", document(160).replace('\n', " ")),
        at_ms: 1_796_000_000_000 + id * 1_000,
        done: false,
    }
}

fn bench_agent(index: usize) -> AgentView {
    let (id, name, status) = MEMBERS[index];

    AgentView {
        id: id.to_owned(),
        name: Some(name.to_owned()),
        group: None,
        role: "worker".to_owned(),
        model: "vendor/model".to_owned(),
        context_limit: None,
        turns: u64::try_from(index).unwrap_or(0),
        queued: false,
        status,
        elapsed_ms: 13 * 60 * 1_000,
        steps: 12,
        swarm: Some("audit".to_owned()),
        worktree: None,
        branch: None,
        report: None,
    }
}

/// A session with a long transcript and a live swarm of four members and forty
/// posts: the state a swarm draws frames from.
fn swarm_state() -> AppState {
    let mut state = AppState::new(Header {
        model: "vendor/model".to_owned(),
        mode: dx_core::policy::Mode::Coding,
        session_id: "bench".to_owned(),
        project_root: std::path::PathBuf::from("/work/project"),
        launch_dir: std::path::PathBuf::from("/work/project"),
        version: "0.1.0".to_owned(),
        branch: None,
    });

    state.transcript.entries = root_entries();
    state.agents.views = (0..MEMBERS.len()).map(bench_agent).collect();
    state.swarm = Some(SwarmView {
        name: "auth-fix".to_owned(),
        phase: SwarmPhase::Live,
        budget_usd: "5.00".to_owned(),
        spent_usd: "1.20".to_owned(),
        posts: (1..=40).map(bench_post).collect(),
        integration_branch: None,
    });
    state.busy = true;
    state
}

/// A terminal and the layout state that draws it, laid out once so a bench
/// measures the change and the frame rather than the first full layout.
fn swarm_frame() -> (Terminal<TestBackend>, AppState, TranscriptLayout) {
    let backend = TestBackend::new(WIDTH as u16, SWARM_HEIGHT);
    let terminal = Terminal::new(backend).expect("test terminal");
    let mut state = swarm_state();
    let mut layout = TranscriptLayout::default();

    {
        let mut view = state.view();

        layout.sync(&mut view, WIDTH);
    }

    (terminal, state, layout)
}

fn draw_frame(
    terminal: &mut Terminal<TestBackend>,
    state: &mut AppState,
    layout: &mut TranscriptLayout,
) {
    terminal
        .draw(|frame| dx_tui::render(frame, state, layout))
        .expect("draw succeeds");

    black_box(terminal.backend().buffer().area);
}

/// One member's structural event (a report card getting its report, a post to
/// the user, or a state change) followed by one frame, on a long transcript.
#[divan::bench(args = ["report", "post", "state"], sample_count = 20, sample_size = 1)]
fn swarm_structural_event_frame(bencher: Bencher, kind: &str) {
    bencher
        .with_inputs(swarm_frame)
        .bench_local_values(|(mut terminal, mut state, mut layout)| {
            let event = match kind {
                "report" => AgentEvent::AgentFinished {
                    agent: "a2".to_owned(),
                    role: "worker".to_owned(),
                    status: ChildStatus::Sleeping,
                    summary: document(1_024),
                    steps: 13,
                    worktree: None,
                    branch: None,
                    elapsed_ms: 780_000,
                },
                "post" => AgentEvent::BoardPosted {
                    swarm: "auth-fix".to_owned(),
                    id: 41,
                    at_ms: 1_796_000_060_000,
                    from: "planner".to_owned(),
                    to: vec!["user".to_owned()],
                    text: document(512),
                    done: false,
                },
                _ => AgentEvent::MemberState {
                    agent: "a3".to_owned(),
                    name: Some("verifier".to_owned()),
                    status: ChildStatus::Sleeping,
                    queued: false,
                },
            };

            state.apply_event(event);
            draw_frame(&mut terminal, &mut state, &mut layout);
        });
}

/// Five hundred nested member events (text deltas, tool starts, progress, and
/// results) drained the way the run loop drains them, then one frame.
#[divan::bench(sample_count = 20, sample_size = 1)]
fn swarm_nested_burst_frame(bencher: Bencher) {
    bencher
        .with_inputs(|| {
            let (terminal, state, layout) = swarm_frame();
            let (tx, rx) = mpsc::channel(500);

            for index in 0..500 {
                let agent = MEMBERS[index % MEMBERS.len()].0.to_owned();
                let event = match index % 10 {
                    7 => AgentEvent::ToolCallStarted {
                        parent_call_id: None,
                        call_id: format!("call-{index}"),
                        tool: "bash".to_owned(),
                        arguments: serde_json::json!({"command": "cargo test"}),
                    },
                    8 => AgentEvent::ToolProgress {
                        call_id: format!("call-{index}"),
                        chunk: "running 41 tests\n".repeat(4),
                        truncated: false,
                    },
                    9 => AgentEvent::ToolResult {
                        nested_arguments: None,
                        parent_call_id: None,
                        call_id: format!("call-{}", index - 2),
                        tool: "bash".to_owned(),
                        status: ToolStatus::Ok,
                        content: "ok\n".repeat(40),
                        truncated: false,
                        process_id: None,
                        images: Vec::new(),
                        facts: None,
                    },
                    _ => AgentEvent::TextDelta {
                        text: "streamed member prose again and again ".to_owned(),
                    },
                };

                tx.try_send(
                    AgentEvent::AgentEvent {
                        agent,
                        event: Box::new(event),
                    }
                    .into(),
                )
                .expect("capacity for the full burst");
            }

            (terminal, state, layout, rx, tx)
        })
        .bench_local_values(|(mut terminal, mut state, mut layout, mut rx, _tx)| {
            let mut attention = Attention::new(std::sync::Arc::new(RecordingNotifier::default()));

            black_box(dx_tui::run::bench_drain_events(
                &mut rx,
                &mut state,
                &mut attention,
            ));

            draw_frame(&mut terminal, &mut state, &mut layout);
        });
}

/// The same burst while one member's view is open: every delta reaches the
/// member transcript, so this is the coalescing path with its one join per
/// stream.
#[divan::bench(sample_count = 20, sample_size = 1)]
fn swarm_member_view_burst_frame(bencher: Bencher) {
    bencher
        .with_inputs(|| {
            let (terminal, mut state, layout) = swarm_frame();
            let (tx, rx) = mpsc::channel(500);
            let view = state.agents.views[0].clone();

            state.open_member(&view);

            for index in 0..500 {
                tx.try_send(
                    AgentEvent::AgentEvent {
                        agent: view.id.clone(),
                        event: Box::new(match index % 10 {
                            7 => AgentEvent::ToolCallStarted {
                                parent_call_id: None,
                                call_id: format!("call-{index}"),
                                tool: "bash".to_owned(),
                                arguments: serde_json::json!({ "command": "cargo test" }),
                            },
                            8 => AgentEvent::ToolProgress {
                                call_id: format!("call-{index}"),
                                chunk: "running 41 tests\n".repeat(4),
                                truncated: false,
                            },
                            9 => AgentEvent::ToolResult {
                                nested_arguments: None,
                                parent_call_id: None,
                                call_id: format!("call-{}", index - 2),
                                tool: "bash".to_owned(),
                                status: ToolStatus::Ok,
                                content: "ok\n".repeat(40),
                                truncated: false,
                                process_id: None,
                                images: Vec::new(),
                                facts: None,
                            },
                            _ => AgentEvent::TextDelta {
                                text: "streamed member prose again and again ".to_owned(),
                            },
                        }),
                    }
                    .into(),
                )
                .expect("capacity for the full burst");
            }

            (terminal, state, layout, rx, tx)
        })
        .bench_local_values(|(mut terminal, mut state, mut layout, mut rx, _tx)| {
            let mut attention = Attention::new(std::sync::Arc::new(RecordingNotifier::default()));

            black_box(dx_tui::run::bench_drain_events(
                &mut rx,
                &mut state,
                &mut attention,
            ));

            draw_frame(&mut terminal, &mut state, &mut layout);
        });
}

/// One frame of the same session with no event and no drawer: the cost every
/// scenario above adds to.
#[divan::bench(sample_count = 20, sample_size = 1)]
fn swarm_plain_frame(bencher: Bencher) {
    bencher
        .with_inputs(swarm_frame)
        .bench_local_values(|(mut terminal, mut state, mut layout)| {
            draw_frame(&mut terminal, &mut state, &mut layout);
        });
}

/// One frame with the board drawer open over the long transcript.
#[divan::bench(sample_count = 20, sample_size = 1)]
fn swarm_board_frame(bencher: Bencher) {
    bencher
        .with_inputs(|| {
            let (mut terminal, mut state, mut layout) = swarm_frame();

            open_board(&mut state);
            draw_frame(&mut terminal, &mut state, &mut layout);

            (terminal, state, layout)
        })
        .bench_local_values(|(mut terminal, mut state, mut layout)| {
            draw_frame(&mut terminal, &mut state, &mut layout);
        });
}

/// Opening and closing the board drawer, one frame each way.
#[divan::bench(sample_count = 20, sample_size = 1)]
fn swarm_board_toggle(bencher: Bencher) {
    bencher
        .with_inputs(|| {
            let (mut terminal, mut state, mut layout) = swarm_frame();
            let (commands, _rx) = dx_tui::bridge::command_channel();

            draw_frame(&mut terminal, &mut state, &mut layout);

            (terminal, state, layout, commands)
        })
        .bench_local_values(|(mut terminal, mut state, mut layout, commands)| {
            open_board(&mut state);
            draw_frame(&mut terminal, &mut state, &mut layout);
            Board::key(
                &mut state,
                ratatui::crossterm::event::KeyCode::Char('q'),
                &commands,
            );
            draw_frame(&mut terminal, &mut state, &mut layout);
        });
}
