//! The swarm board drawer: its roster, its posts feed, and the keys that move
//! through them.
//!
//! The drawer sits in the panel slot above the composer, where the activity
//! drawer lives, and is drawn by [`crate::ui`]. It owns only display state:
//! posts, budget, and phase come from [`crate::state::SwarmView`], rows come
//! from the agent and process snapshots the driver publishes.

use dx_core::event::ProcessState;
use dx_core::subagent::ChildStatus;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::text::Line;
use tokio::sync::mpsc;

use crate::bridge::{ProcessReply, TuiCommand};
use crate::state::{AppState, PostView, SwarmView, format_elapsed};
use crate::theme::Theme;

/// Rows one mouse wheel notch scrolls the detail pane, matching the transcript's
/// own scroll step so the two draw at the same speed.
const DETAIL_WHEEL_ROWS: usize = 3;

/// The pane the board's movement keys act in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Pane {
    Roster,
    #[default]
    Feed,
}

impl Pane {
    fn other(self) -> Self {
        match self {
            Self::Roster => Self::Feed,
            Self::Feed => Self::Roster,
        }
    }

    /// The pane name the hint line prints.
    pub fn label(self) -> &'static str {
        match self {
            Self::Roster => "roster",
            Self::Feed => "feed",
        }
    }
}

/// The roster's grouping, in the order the pane shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    Coordinator,
    Working,
    Sleeping,
    Paused,
    Failed,
    Removed,
    Subagent,
    Process,
}

/// One roster row: the coordinator, a swarm member, a plain subagent, or a
/// managed process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterRow {
    /// What addressing this row uses: the member name, an agent id, the keyword
    /// `coordinator`, or a process id.
    pub key: String,
    /// The registry id behind an agent row, which is how the driver finds the
    /// member whose journal the member view shows.
    pub agent: Option<String>,
    pub group: Group,
    /// The status word, with `(queued)` for a member waiting for a slot.
    pub status: String,
    /// The row can be stopped (a running process) or opened (an agent).
    pub process: bool,
    pub elapsed_ms: Option<u128>,
    pub model: String,
    /// The member's role, or the process command.
    pub description: String,
}

impl RosterRow {
    /// The glyph a row leads with: the state at a glance, before its word.
    pub fn glyph(&self) -> &'static str {
        if self.process {
            return "▪";
        }

        match self.group {
            Group::Coordinator => "◆",
            Group::Working => "●",
            Group::Sleeping => "○",
            Group::Paused => "▮",
            Group::Failed => "✗",
            Group::Removed => "✕",
            Group::Subagent => "◇",
            Group::Process => "▪",
        }
    }

    /// The address the row shows: `@name` for an agent, the bare id otherwise.
    pub fn label(&self) -> String {
        if self.process {
            self.key.clone()
        } else {
            format!("@{}", self.key)
        }
    }

    /// One roster line: status, address, elapsed, model.
    ///
    /// A process has no model, so its command takes that column: it is what
    /// tells two processes apart.
    pub fn line(&self) -> String {
        let mut parts = vec![self.status.clone(), self.label()];

        if let Some(elapsed) = self.elapsed_ms {
            parts.push(format_elapsed(elapsed));
        }

        if !self.model.is_empty() {
            parts.push(self.model.clone());
        } else if self.process {
            parts.push(self.description.clone());
        }

        parts.join(" · ")
    }
}

/// The board drawer.
#[derive(Debug, Clone, Default)]
pub struct Board {
    pub open: bool,
    pub pane: Pane,
    /// Keep the newest post selected as posts arrive.
    pub follow: bool,
    /// The feed filter: sender, recipient, or post body text.
    pub filter: String,
    /// Typed characters extend the filter instead of acting as keys.
    pub filtering: bool,
    /// A process stop waiting for confirmation.
    pub confirm: Option<String>,
    /// The selected post is repeated in full under the feed.
    pub detail: bool,
    /// Rows the detail pane is scrolled past, for a long post.
    pub detail_scroll: usize,
    /// Rows the detail pane showed in the last frame, which is what a page key
    /// moves by.
    pub detail_rows: usize,
    /// The drawer's screen rect as the last frame drew it, so the mouse can tell
    /// a wheel notch over the drawer from one over the transcript, and a page
    /// key moves by the rows that were really on screen. It is `None` until a
    /// frame has drawn the drawer since it opened, one frame stale after it
    /// closes, and empty when the layout clipped the drawer away.
    pub area: Option<Rect>,
    /// Selected roster address.
    selected: Option<String>,
    /// Selected post number.
    post: Option<u64>,
    /// The selected post's markdown, kept between frames.
    detail_lines: Option<DetailLines>,
    /// Frames that rendered the markdown again, for the cache's test.
    #[cfg(test)]
    pub(crate) detail_renders: usize,
}

/// One board post's markdown as the drawer last rendered it.
///
/// The drawer redraws at least once a second while any member works, and parsing
/// a post that is a few kilobytes of markdown is the most expensive part of that
/// frame. The lines are kept until one of the inputs they were built from
/// changes; the height and the scroll only window them, so they are not part of
/// the key.
#[derive(Debug, Clone)]
struct DetailLines {
    post: u64,
    width: usize,
    theme: Theme,
    lines: Vec<Line<'static>>,
}

/// Open the board drawer, which `/swarm board` and a `↓` press both do.
pub fn open_board(state: &mut AppState) {
    state.activity.open = false;
    let board = &mut state.board;

    board.open = true;
    board.filtering = false;
    // The pane the user left the drawer in comes back, so reopening the board is a
    // return to where they were rather than a reset; the feed reattaches to the
    // newest post while the roster keeps its row.
    board.follow = true;
    board.area = None;
    state.set_status("swarm board".to_owned());
}

impl Board {
    /// A different session has no board, and no selection in it.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether the drawer is on screen, which is what takes the keyboard.
    ///
    /// A drawer the layout clipped away (a terminal too short to give it a row)
    /// must not swallow keys the user cannot see it use, so a not-yet-drawn board
    /// counts as shown and a clipped one does not.
    pub fn shown(&self) -> bool {
        self.open && self.area.is_none_or(|area| !area.is_empty())
    }

    /// Close the drawer and drop the display state that closing clears, so a
    /// reopened board starts from the whole feed again.
    fn close(&mut self) {
        self.open = false;
        self.filtering = false;
        self.filter.clear();
        self.confirm = None;
        self.detail_scroll = 0;
    }

    /// The roster rows, grouped coordinator → working → sleeping → paused →
    /// failed → removed → plain subagents → processes, in registry order within
    /// a group.
    pub fn roster(state: &AppState) -> Vec<RosterRow> {
        let swarm = state.swarm.as_ref();
        let mut rows = vec![RosterRow {
            key: "coordinator".to_owned(),
            agent: None,
            group: Group::Coordinator,
            status: if state.busy { "working" } else { "idle" }.to_owned(),
            process: false,
            elapsed_ms: None,
            model: state.header.model.clone(),
            description: "coordinator".to_owned(),
        }];

        for agent in &state.agents.views {
            let key = agent.name.clone().unwrap_or_else(|| agent.id.clone());
            // The registry knows a member; board traffic is only the fallback
            // for a row whose snapshot predates the flag.
            let member = agent.swarm
                || swarm.is_some_and(|swarm| {
                    swarm.mentions(&key)
                        || swarm.mentions(&agent.id)
                        || agent
                            .group
                            .as_ref()
                            .is_some_and(|group| swarm.mentions(group))
                });
            rows.push(RosterRow {
                key: key.clone(),
                agent: Some(agent.id.clone()),
                group: if member {
                    group_of(agent.status)
                } else {
                    Group::Subagent
                },
                status: agent.status_label().to_owned(),
                process: false,
                elapsed_ms: Some(state.agent_elapsed(agent).as_millis()),
                model: agent.model.clone(),
                description: agent.role.clone(),
            });
        }

        for process in &state.processes.views {
            rows.push(RosterRow {
                key: process.id.clone(),
                agent: None,
                group: Group::Process,
                status: process.state.as_str().to_owned(),
                process: true,
                elapsed_ms: Some(process.elapsed_ms),
                model: String::new(),
                description: process.command.clone(),
            });
        }

        // A stable sort keeps each group in registry order.
        rows.sort_by_key(|row| row.group);
        rows
    }

    /// The feed: newest last, narrowed by the filter.
    pub fn posts<'a>(&self, swarm: &'a SwarmView) -> Vec<&'a PostView> {
        let filter = self.filter.to_lowercase();

        swarm
            .posts
            .iter()
            .filter(|post| {
                filter.is_empty()
                    || post.from.to_lowercase().contains(&filter)
                    || post.text.to_lowercase().contains(&filter)
                    || post
                        .to
                        .iter()
                        .any(|address| address.to_lowercase().contains(&filter))
            })
            .collect()
    }

    /// The index of the selected post in `posts`.
    pub fn post_index(&self, posts: &[&PostView]) -> Option<usize> {
        if posts.is_empty() {
            return None;
        }

        if self.follow {
            return Some(posts.len() - 1);
        }

        let selected = self.post?;

        Some(
            posts
                .iter()
                .position(|post| post.id == selected)
                .unwrap_or(posts.len() - 1),
        )
    }

    /// The selected post.
    pub fn selected_post<'a>(&self, posts: &[&'a PostView]) -> Option<&'a PostView> {
        self.post_index(posts).map(|index| posts[index])
    }

    /// The selected post's markdown as it was last rendered, if that rendering is
    /// still current for this post, width, and theme.
    pub fn cached_detail(&self, post: u64, width: usize, theme: Theme) -> Option<&[Line<'static>]> {
        self.detail_lines
            .as_ref()
            .filter(|cache| cache.post == post && cache.width == width && cache.theme == theme)
            .map(|cache| cache.lines.as_slice())
    }

    /// Keep `lines` as the selected post's rendering for this width and theme.
    pub fn cache_detail(
        &mut self,
        post: u64,
        width: usize,
        theme: Theme,
        lines: Vec<Line<'static>>,
    ) {
        self.detail_lines = Some(DetailLines {
            post,
            width,
            theme,
            lines,
        });
    }

    /// The index of the selected roster row.
    pub fn roster_index(&self, rows: &[RosterRow]) -> usize {
        rows.iter()
            .position(|row| Some(&row.key) == self.selected.as_ref())
            .unwrap_or(0)
    }

    /// The selected roster row.
    pub fn selected_row<'a>(&self, rows: &'a [RosterRow]) -> Option<&'a RosterRow> {
        rows.get(self.roster_index(rows))
    }

    /// A stop request's outcome, so the drawer does not keep asking.
    pub fn accept(&mut self, reply: &ProcessReply) {
        if let ProcessReply::Stop { id, .. } = reply
            && self.confirm.as_deref() == Some(id.as_str())
        {
            self.confirm = None;
        }
    }

    /// Apply one key press while the drawer is open.
    ///
    /// A board with no swarm is still a drawer the user can close, so nothing
    /// here refuses the key outright; the actions that need a swarm are the ones
    /// that check for it.
    pub fn key(state: &mut AppState, key: KeyCode, commands: &mpsc::UnboundedSender<TuiCommand>) {
        let mut board = std::mem::take(&mut state.board);
        board.handle(state, key, commands);
        state.board = board;
    }

    /// Apply one mouse wheel notch over the drawer.
    ///
    /// The wheel reads what is under the pointer: with the detail pane expanded
    /// it scrolls the post a few rows at a time, and otherwise it moves the feed
    /// selection one post, because a post is a row rather than a page.
    pub fn wheel(state: &mut AppState, up: bool) {
        let mut board = std::mem::take(&mut state.board);

        if board.detail && board.detail_rows > 0 {
            board.scroll_detail(if up {
                -(DETAIL_WHEEL_ROWS as isize)
            } else {
                DETAIL_WHEEL_ROWS as isize
            });
        } else {
            board.move_by(state, if up { -1 } else { 1 });
        }

        state.board = board;
    }

    /// Scroll the detail pane by `rows`, clamped so it cannot run past the end of
    /// the post the pane is showing.
    fn scroll_detail(&mut self, rows: isize) {
        let last = self.detail_lines.as_ref().map_or(0, |cache| {
            cache.lines.len().saturating_sub(self.detail_rows.max(1))
        });

        self.detail_scroll = self.detail_scroll.saturating_add_signed(rows).min(last);
    }

    fn handle(
        &mut self,
        state: &mut AppState,
        key: KeyCode,
        commands: &mpsc::UnboundedSender<TuiCommand>,
    ) {
        if self.filtering {
            match key {
                KeyCode::Char(character) => self.filter.push(character),
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                KeyCode::Esc => {
                    self.filter.clear();
                    self.filtering = false;
                }
                KeyCode::Enter => self.filtering = false,
                _ => {}
            }

            return;
        }

        if let Some(id) = self.confirm.clone() {
            match key {
                KeyCode::Enter => {
                    self.confirm = None;
                    let running =
                        state.processes.views.iter().any(|process| {
                            process.id == id && process.state == ProcessState::Running
                        });

                    if running {
                        state.expect_process_stop(id.clone());
                        let _ = commands.send(TuiCommand::ProcessStop(id));
                    } else {
                        self.confirm = None;
                    }
                }
                KeyCode::Esc => self.confirm = None,
                _ => {}
            }

            return;
        }

        match key {
            // A filter is the first thing Escape gives up; `q` closes whatever
            // else is set, because it only ever means "close".
            KeyCode::Esc => {
                if self.filter.is_empty() {
                    self.close();
                } else {
                    self.filter.clear();
                    self.detail_scroll = 0;
                }
            }
            KeyCode::Char('q') => self.close(),
            KeyCode::Char('p') => {
                self.filter.clear();
                self.filtering = true;
                self.detail_scroll = 0;
            }
            KeyCode::Char('f') => self.follow = !self.follow,
            KeyCode::Tab | KeyCode::BackTab => self.pane = self.pane.other(),
            KeyCode::Char('j') | KeyCode::Down => self.move_by(state, 1),
            KeyCode::Char('k') | KeyCode::Up => self.move_by(state, -1),
            KeyCode::Char('g') => self.select_first(state),
            KeyCode::Char('G') => self.select_last(state),
            KeyCode::PageDown => self.scroll_detail(self.detail_rows.max(1) as isize),
            KeyCode::PageUp => self.scroll_detail(-(self.detail_rows.max(1) as isize)),
            KeyCode::Enter => self.enter(state, commands),
            KeyCode::Char('s') => self.stop(state),
            _ => {}
        }
    }

    /// Move the selection in the focused pane by `delta` rows.
    fn move_by(&mut self, state: &AppState, delta: isize) {
        match self.pane {
            Pane::Roster => {
                let rows = Self::roster(state);
                let last = rows.len().saturating_sub(1);
                let next = self
                    .roster_index(&rows)
                    .saturating_add_signed(delta)
                    .min(last);

                if let Some(row) = rows.get(next) {
                    self.selected = Some(row.key.clone());
                }
            }
            Pane::Feed => {
                let Some(swarm) = state.swarm.as_ref() else {
                    return;
                };

                let posts = self.posts(swarm);
                let Some(index) = self.post_index(&posts) else {
                    return;
                };

                let next = index.saturating_add_signed(delta).min(posts.len() - 1);
                self.detail_scroll = 0;
                self.post = Some(posts[next].id);
                // Moving by hand leaves follow mode; only the newest row keeps it.
                self.follow = next == posts.len() - 1;
            }
        }
    }

    fn select_first(&mut self, state: &AppState) {
        match self.pane {
            Pane::Roster => {
                if let Some(row) = Self::roster(state).first() {
                    self.selected = Some(row.key.clone());
                }
            }
            Pane::Feed => {
                if let Some(swarm) = state.swarm.as_ref()
                    && let Some(post) = self.posts(swarm).first()
                {
                    self.post = Some(post.id);
                    self.follow = false;
                }
            }
        }
    }

    fn select_last(&mut self, state: &AppState) {
        match self.pane {
            Pane::Roster => {
                if let Some(row) = Self::roster(state).last() {
                    self.selected = Some(row.key.clone());
                }
            }
            Pane::Feed => self.follow = true,
        }
    }

    /// `Enter`: open the selected member, or expand the selected post.
    fn enter(&mut self, state: &mut AppState, commands: &mpsc::UnboundedSender<TuiCommand>) {
        match self.pane {
            Pane::Roster => {
                let rows = Self::roster(state);
                let Some(row) = self.selected_row(&rows) else {
                    return;
                };

                // The coordinator row is the session's own conversation, which is
                // what `esc back` in the member banner returns to: Enter on it is
                // that same door, and on the coordinator's own view it only closes
                // the drawer.
                if row.group == Group::Coordinator {
                    // The close is the same door `q` and `esc` are, so a filter
                    // and a scroll do not outlive it.
                    self.close();
                    state.close_member();

                    return;
                }

                let Some(agent) = row.agent.clone() else {
                    return;
                };

                // The member view takes the screen, so the drawer closes; the
                // local copy carries that, because it is written back below.
                self.close();
                state.show_member(&agent, commands);
            }
            Pane::Feed => self.detail = !self.detail,
        }
    }

    /// `s`: ask before stopping the selected process.
    fn stop(&mut self, state: &AppState) {
        if self.pane != Pane::Roster {
            return;
        }

        let rows = Self::roster(state);
        let Some(row) = self.selected_row(&rows) else {
            return;
        };

        let running = state
            .processes
            .views
            .iter()
            .any(|process| process.id == row.key && process.state == ProcessState::Running);

        if row.process && running {
            self.confirm = Some(row.key.clone());
        }
    }
}

/// The group a swarm member's state belongs to.
fn group_of(status: ChildStatus) -> Group {
    match status {
        ChildStatus::Working => Group::Working,
        ChildStatus::Sleeping => Group::Sleeping,
        ChildStatus::Paused => Group::Paused,
        ChildStatus::Failed => Group::Failed,
        ChildStatus::Removed => Group::Removed,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dx_core::event::{AgentEvent, ProcessState};
    use dx_core::policy::Mode;
    use dx_core::subagent::ChildStatus;
    use ratatui::crossterm::event::KeyCode;
    use ratatui::text::Line;
    use tokio::sync::mpsc;

    use super::{Board, Group, Pane, open_board};
    use crate::bridge::{AgentView, ProcessView, TuiCommand};
    use crate::state::{AppState, Header};

    fn state() -> AppState {
        AppState::new(Header {
            model: "vendor/model".to_owned(),
            mode: Mode::Coding,
            session_id: "session-1".to_owned(),
            project_root: PathBuf::from("/work/project"),
            launch_dir: PathBuf::from("/work/project"),
            version: "0.1.0".to_owned(),
            branch: None,
        })
    }

    fn agent(id: &str, name: Option<&str>, status: ChildStatus, queued: bool) -> AgentView {
        AgentView {
            id: id.to_owned(),
            name: name.map(str::to_owned),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            turns: 2,
            queued,
            status,
            elapsed_ms: 12_000,
            steps: 3,
            swarm: false,
            worktree: None,
            branch: None,
            report: None,
        }
    }

    fn process(id: &str, command: &str) -> ProcessView {
        ProcessView {
            id: id.to_owned(),
            command: command.to_owned(),
            state: ProcessState::Running,
            exit_code: None,
            signal: None,
            elapsed_ms: 3_000,
            total_bytes: 12,
            truncated: false,
            output_incomplete: false,
            cleanup_error: None,
        }
    }

    fn post(state: &mut AppState, id: u64, from: &str, to: &[&str], text: &str) {
        state.apply_event(AgentEvent::BoardPosted {
            swarm: "audit".to_owned(),
            id,
            at_ms: 1_000,
            from: from.to_owned(),
            to: to.iter().map(|address| (*address).to_owned()).collect(),
            text: text.to_owned(),
            done: false,
        });
    }

    /// A live swarm with three posts, a working member, a sleeping member, and
    /// a running process.
    fn swarm_state() -> AppState {
        let mut state = state();

        state.apply_event(AgentEvent::SwarmStarted {
            name: "audit".to_owned(),
            budget_usd: "5".to_owned(),
        });
        state.agents.views = vec![
            agent("a1", Some("parser"), ChildStatus::Sleeping, false),
            agent("a2", Some("verifier"), ChildStatus::Working, false),
        ];
        state.processes.views = vec![process("p1", "cargo test")];
        post(&mut state, 1, "coordinator", &["parser"], "own the parser");
        post(&mut state, 2, "parser", &["coordinator"], "parser done");
        post(&mut state, 3, "verifier", &["user"], "looks good");
        open_board(&mut state);

        state
    }

    fn press(state: &mut AppState, commands: &mpsc::UnboundedSender<TuiCommand>, code: KeyCode) {
        Board::key(state, code, commands);
    }

    /// The post number the feed has selected.
    fn selected(state: &AppState) -> Option<u64> {
        let swarm = state.swarm.as_ref().expect("the swarm");
        let posts = state.board.posts(swarm);

        state.board.selected_post(&posts).map(|post| post.id)
    }

    #[test]
    fn the_roster_groups_the_coordinator_members_subagents_and_processes() {
        let mut state = swarm_state();
        state
            .agents
            .views
            .push(agent("a3", Some("bystander"), ChildStatus::Sleeping, false));
        state
            .agents
            .views
            .push(agent("a4", None, ChildStatus::Paused, false));
        state
            .agents
            .views
            .push(agent("a5", None, ChildStatus::Removed, false));
        state
            .agents
            .views
            .push(agent("a6", None, ChildStatus::Sleeping, true));
        post(&mut state, 4, "a6", &["coordinator"], "waiting");
        // The coordinator posts every member's brief, which is how the roster
        // knows which agents the swarm owns.
        post(&mut state, 5, "a4", &["coordinator"], "paused");
        post(&mut state, 6, "coordinator", &["a5"], "check the docs");

        let rows = Board::roster(&state);
        let order: Vec<_> = rows
            .iter()
            .map(|row| (row.group, row.key.as_str()))
            .collect();

        assert_eq!(
            order,
            vec![
                (Group::Coordinator, "coordinator"),
                (Group::Working, "verifier"),
                (Group::Sleeping, "parser"),
                (Group::Sleeping, "a6"),
                (Group::Paused, "a4"),
                (Group::Removed, "a5"),
                (Group::Subagent, "bystander"),
                (Group::Process, "p1"),
            ],
            "{order:?}"
        );
    }

    #[test]
    fn a_roster_row_shows_status_address_elapsed_and_model() {
        let state = swarm_state();
        let rows = Board::roster(&state);

        assert_eq!(rows[1].line(), "working · @verifier · 12.0s · vendor/model");
        // The coordinator has no start time of its own to measure.
        assert_eq!(rows[0].line(), "idle · @coordinator · vendor/model");
        // A process has no model, so its command takes that column.
        assert_eq!(rows[3].line(), "running · p1 · 3.0s · cargo test");
    }

    #[test]
    fn the_feed_moves_with_the_movement_keys() {
        let (commands, _received) = mpsc::unbounded_channel();

        for (keys, expected) in [
            (vec![], Some(3)),
            (vec![KeyCode::Char('j')], Some(3)),
            (vec![KeyCode::Char('k')], Some(2)),
            (vec![KeyCode::Down, KeyCode::Down], Some(3)),
            (vec![KeyCode::Char('g')], Some(1)),
            (vec![KeyCode::Char('g'), KeyCode::Char('G')], Some(3)),
            (vec![KeyCode::Char('g'), KeyCode::Char('j')], Some(2)),
            (vec![KeyCode::PageDown, KeyCode::Char('g')], Some(1)),
        ] {
            let mut state = swarm_state();

            for key in keys.clone() {
                press(&mut state, &commands, key);
            }

            let posts = state.board.posts(state.swarm.as_ref().expect("the swarm"));
            let selected = state.board.selected_post(&posts).map(|post| post.id);

            assert_eq!(selected, expected, "{keys:?}");
        }
    }

    #[test]
    fn tab_switches_the_pane_and_the_roster_moves_with_j_and_k() {
        let mut state = swarm_state();
        let (commands, _received) = mpsc::unbounded_channel();

        assert_eq!(state.board.pane, Pane::Feed);

        press(&mut state, &commands, KeyCode::Tab);
        assert_eq!(state.board.pane, Pane::Roster);

        press(&mut state, &commands, KeyCode::Char('j'));
        assert_eq!(
            state
                .board
                .selected_row(&Board::roster(&state))
                .map(|row| row.key.clone()),
            Some("verifier".to_owned())
        );

        press(&mut state, &commands, KeyCode::Char('G'));
        press(&mut state, &commands, KeyCode::Char('g'));
        assert_eq!(
            state
                .board
                .selected_row(&Board::roster(&state))
                .map(|row| row.key.clone()),
            Some("coordinator".to_owned())
        );

        press(&mut state, &commands, KeyCode::BackTab);
        assert_eq!(state.board.pane, Pane::Feed);
    }

    #[test]
    fn follow_keeps_the_newest_post_selected_and_a_manual_move_leaves_it() {
        let mut state = swarm_state();
        let (commands, _received) = mpsc::unbounded_channel();

        assert!(state.board.follow);
        post(&mut state, 4, "parser", &["coordinator"], "one more");
        assert_eq!(selected(&state), Some(4));
        assert!(state.board.follow, "a new post left follow mode");

        press(&mut state, &commands, KeyCode::Char('k'));
        assert!(!state.board.follow);
        assert_eq!(selected(&state), Some(3));

        // `↑` is the same move, and it leaves the newest post too.
        press(&mut state, &commands, KeyCode::Char('G'));
        press(&mut state, &commands, KeyCode::Up);
        assert!(!state.board.follow);
        assert_eq!(selected(&state), Some(3));

        press(&mut state, &commands, KeyCode::Char('f'));
        assert!(state.board.follow);
        assert_eq!(selected(&state), Some(4), "follow keeps the newest");
    }

    /// The detail pane as a frame leaves it: the selected post's markdown cached,
    /// and the rows the pane showed measured.
    fn detail_pane(state: &mut AppState, lines: usize, rows: usize) {
        state.board.detail = true;
        state.board.detail_rows = rows;
        state
            .board
            .cache_detail(3, 40, state.theme, vec![Line::default(); lines]);
    }

    #[test]
    fn the_wheel_moves_the_feed_selection_while_the_detail_pane_is_closed() {
        let mut state = swarm_state();

        Board::wheel(&mut state, true);
        assert_eq!(selected(&state), Some(2));
        assert!(!state.board.follow, "the wheel left follow mode on");

        Board::wheel(&mut state, false);
        assert_eq!(selected(&state), Some(3));
    }

    #[test]
    fn the_wheel_scrolls_the_open_detail_pane_and_stops_at_the_end_of_the_post() {
        let mut state = swarm_state();
        // Twelve lines in a four-row window: the furthest start is row eight.
        detail_pane(&mut state, 12, 4);

        for _ in 0..10 {
            Board::wheel(&mut state, false);
        }
        assert_eq!(state.board.detail_scroll, 8);
        assert_eq!(selected(&state), Some(3), "the wheel moved the feed");

        Board::wheel(&mut state, true);
        assert_eq!(state.board.detail_scroll, 5, "a notch is three rows");

        for _ in 0..10 {
            Board::wheel(&mut state, true);
        }
        assert_eq!(state.board.detail_scroll, 0);
    }

    #[test]
    fn a_page_key_moves_the_detail_pane_by_its_height_and_clamps_at_the_end() {
        let mut state = swarm_state();
        let (commands, _received) = mpsc::unbounded_channel();
        detail_pane(&mut state, 12, 4);

        press(&mut state, &commands, KeyCode::PageDown);
        assert_eq!(state.board.detail_scroll, 4, "a page is the pane's height");

        for _ in 0..5 {
            press(&mut state, &commands, KeyCode::PageDown);
        }
        assert_eq!(
            state.board.detail_scroll, 8,
            "the pane scrolled past the post"
        );

        press(&mut state, &commands, KeyCode::PageUp);
        assert_eq!(state.board.detail_scroll, 4);
    }

    #[test]
    fn closing_and_reopening_the_drawer_keeps_the_pane_and_the_roster_selection() {
        let mut state = swarm_state();
        let (commands, _received) = mpsc::unbounded_channel();

        press(&mut state, &commands, KeyCode::Tab);
        press(&mut state, &commands, KeyCode::Char('j'));
        assert_eq!(
            state
                .board
                .selected_row(&Board::roster(&state))
                .map(|row| row.key.clone()),
            Some("verifier".to_owned())
        );

        press(&mut state, &commands, KeyCode::Esc);
        assert!(!state.board.open);

        open_board(&mut state);
        assert_eq!(state.board.pane, Pane::Roster, "the drawer forgot its pane");
        assert_eq!(
            state
                .board
                .selected_row(&Board::roster(&state))
                .map(|row| row.key.clone()),
            Some("verifier".to_owned()),
            "the drawer forgot its roster row"
        );

        // A different session starts from the feed and the coordinator row.
        state.board.reset();
        assert_eq!(state.board.pane, Pane::Feed);
        assert_eq!(
            state
                .board
                .selected_row(&Board::roster(&state))
                .map(|row| row.key.clone()),
            Some("coordinator".to_owned())
        );
    }

    #[test]
    fn enter_on_the_coordinator_returns_to_the_session_view() {
        let mut state = swarm_state();
        let (commands, mut received) = mpsc::unbounded_channel();

        press(&mut state, &commands, KeyCode::Tab);
        press(&mut state, &commands, KeyCode::Enter);
        assert!(
            !state.board.open,
            "enter on the coordinator left the drawer"
        );
        assert!(state.member.is_none());
        assert!(received.try_recv().is_err(), "the coordinator was opened");

        // Viewing a member, with the drawer reopened over that view: the
        // coordinator row is the way back, the same door `esc back` is.
        state.show_member("a2", &commands);
        assert!(state.member.is_some());
        let _ = received.try_recv();
        open_board(&mut state);
        assert_eq!(state.board.pane, Pane::Roster, "the drawer forgot its pane");

        press(&mut state, &commands, KeyCode::Char('g'));
        press(&mut state, &commands, KeyCode::Enter);

        assert!(state.member.is_none(), "the member view stayed on screen");
        assert!(!state.board.open, "the drawer stayed over the session");
    }

    #[test]
    fn enter_closes_the_drawer_as_thoroughly_as_q() {
        let (commands, _received) = mpsc::unbounded_channel();

        // The coordinator row and a member row both leave through Enter, and both
        // are the close `q` and Esc are: the filter and the scroll go with them.
        for (target, keys) in [
            ("coordinator", Vec::new()),
            ("verifier", vec![KeyCode::Char('j')]),
        ] {
            let mut state = swarm_state();

            press(&mut state, &commands, KeyCode::Char('p'));
            for character in "verifier".chars() {
                press(&mut state, &commands, KeyCode::Char(character));
            }
            press(&mut state, &commands, KeyCode::Enter);
            // Twelve lines in a four-row window, scrolled off its first row.
            detail_pane(&mut state, 12, 4);
            press(&mut state, &commands, KeyCode::PageDown);

            assert_eq!(state.board.filter, "verifier", "{target}");
            assert_eq!(state.board.detail_scroll, 4, "{target}");

            press(&mut state, &commands, KeyCode::Tab);
            press(&mut state, &commands, KeyCode::Char('g'));
            for key in keys {
                press(&mut state, &commands, key);
            }
            press(&mut state, &commands, KeyCode::Enter);

            assert!(!state.board.open, "{target}: the drawer stayed open");
            assert!(
                state.board.filter.is_empty(),
                "{target}: the filter outlived the drawer"
            );
            assert_eq!(
                state.board.detail_scroll, 0,
                "{target}: the scroll outlived the drawer"
            );
        }
    }

    #[test]
    fn a_filter_narrows_the_feed_and_escape_clears_it_before_closing() {
        let mut state = swarm_state();
        let (commands, _received) = mpsc::unbounded_channel();

        press(&mut state, &commands, KeyCode::Char('p'));
        assert!(state.board.filtering);

        for character in "parser".chars() {
            press(&mut state, &commands, KeyCode::Char(character));
        }

        let swarm = state.swarm.as_ref().expect("the swarm");
        let ids: Vec<_> = state
            .board
            .posts(swarm)
            .iter()
            .map(|post| post.id)
            .collect();
        assert_eq!(ids, vec![1, 2], "the filter kept the wrong posts");

        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.board.filter.is_empty());
        assert!(!state.board.filtering);
        assert!(
            state.board.open,
            "escape closed the board before the filter"
        );

        press(&mut state, &commands, KeyCode::Esc);
        assert!(!state.board.open);
    }

    #[test]
    fn enter_on_a_member_opens_its_view_and_enter_on_a_post_toggles_the_detail() {
        let mut state = swarm_state();
        let (commands, mut received) = mpsc::unbounded_channel();

        press(&mut state, &commands, KeyCode::Enter);
        assert!(state.board.detail);
        assert!(state.board.open, "the detail toggle closed the board");

        press(&mut state, &commands, KeyCode::Tab);
        press(&mut state, &commands, KeyCode::Char('j'));
        press(&mut state, &commands, KeyCode::Enter);

        assert!(!state.board.open, "the board stayed over the member view");
        assert_eq!(
            state.member.as_ref().map(|member| member.agent.as_str()),
            Some("a2")
        );
        assert_eq!(state.input(), "@verifier ");
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::OpenMember { agent }) if agent == "a2"
        ));
    }

    #[test]
    fn s_asks_before_stopping_a_process() {
        let mut state = swarm_state();
        let (commands, mut received) = mpsc::unbounded_channel();

        press(&mut state, &commands, KeyCode::Tab);
        press(&mut state, &commands, KeyCode::Char('G'));

        assert_eq!(
            state
                .board
                .selected_row(&Board::roster(&state))
                .map(|row| row.key.clone()),
            Some("p1".to_owned())
        );

        press(&mut state, &commands, KeyCode::Char('s'));
        assert_eq!(state.board.confirm.as_deref(), Some("p1"));

        press(&mut state, &commands, KeyCode::Enter);
        assert!(state.board.confirm.is_none());
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::ProcessStop(id)) if id == "p1"
        ));
    }

    #[test]
    fn a_finished_swarm_opens_its_history() {
        let mut state = swarm_state();

        state.apply_event(AgentEvent::SwarmFinished {
            name: "audit".to_owned(),
            spent_usd: "1.0".to_owned(),
            integration_branch: None,
        });
        state.board.open = false;
        open_board(&mut state);

        let swarm = state.swarm.as_ref().expect("the history");
        assert_eq!(
            swarm.header(),
            "swarm audit · finished · 3 posts · $1.0 / $5"
        );
        assert_eq!(
            state.board.post_index(&state.board.posts(swarm)),
            Some(2),
            "the whole feed stayed readable, newest selected"
        );

        // A member's history is still reachable from a finished board, which is
        // the one action the drawer keeps.
        let (commands, mut received) = mpsc::unbounded_channel();
        press(&mut state, &commands, KeyCode::Tab);
        press(&mut state, &commands, KeyCode::Char('j'));
        press(&mut state, &commands, KeyCode::Enter);

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::OpenMember { .. })
        ));
    }

    #[test]
    fn a_board_without_a_swarm_still_closes() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        // `/swarm board` before a swarm exists must not trap the keyboard.
        open_board(&mut state);
        assert!(state.board.open);

        for key in [KeyCode::Char('j'), KeyCode::Char('s'), KeyCode::Tab] {
            press(&mut state, &commands, key);
            assert!(state.board.open, "{key:?} closed an empty board");
        }

        // The one row it lists is the coordinator, and Enter on it closes.
        press(&mut state, &commands, KeyCode::Enter);
        assert!(!state.board.open, "enter on the coordinator left the board");
        assert!(state.member.is_none());

        open_board(&mut state);
        press(&mut state, &commands, KeyCode::Esc);
        assert!(!state.board.open, "escape left the empty board open");
    }

    #[test]
    fn q_closes_the_board_while_escape_clears_the_filter_first() {
        let mut state = swarm_state();
        let (commands, _received) = mpsc::unbounded_channel();

        press(&mut state, &commands, KeyCode::Char('p'));
        for character in "parser".chars() {
            press(&mut state, &commands, KeyCode::Char(character));
        }
        press(&mut state, &commands, KeyCode::Enter);

        assert_eq!(state.board.filter, "parser");
        press(&mut state, &commands, KeyCode::Char('q'));

        assert!(!state.board.open, "q only cleared the filter");
        assert!(
            state.board.filter.is_empty(),
            "the filter outlived the board"
        );
    }
}
