use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use dx_core::event::{OccurrenceId, ScopedCallId};
use ratatui::layout::Rect;

use crate::theme::Theme;
use crate::transcript::groups::GroupKey;
use crate::transcript::{FocusRestore, RowHit, RowPress};

use super::{AppState, Entry, MAX_VIEW_MEMORY, MAX_VIEW_STACK, Streams, ToolRuns, ViewKey};

/// One cell in the rendered transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Point {
    pub line: usize,
    pub column: usize,
}

impl Point {
    pub fn new(line: usize, column: usize) -> Self {
        Self { line, column }
    }
}

impl PartialOrd for Point {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Point {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.line
            .cmp(&other.line)
            .then_with(|| self.column.cmp(&other.column))
    }
}

/// An in-app drag selection over rendered transcript lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: Point,
    pub focus: Point,
    pub dragging: bool,
    /// Arrival time of the last click, for double-click detection.
    pub click_ms: u64,
    pub clicks: u8,
}

impl Selection {
    /// Anchor and focus in reading order.
    pub fn ordered(&self) -> (Point, Point) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    /// A selection that covers no text.
    pub fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }
}

/// Identity of one transcript row across history refreshes and view switches.
///
/// `Message` names a committed occurrence, `Call` the scoped tool dispatch it
/// belongs to, `Group` the first call of a grouped run, `Source`/`Nested`
/// rows inside a codemode card, `Agent` a clickable member target, `Skill` a
/// user skill occurrence, and `CallId`/`Local` cover rows whose producer
/// supplied no stable occurrence.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RowKey {
    Message(OccurrenceId),
    /// A multi-call group summary row, keyed by its first call.
    Group(GroupKey),
    Call(ScopedCallId),
    CallId(String),
    /// A codemode script source fold under its owning call row.
    Source(Box<RowKey>),
    /// One ordered nested call inside a codemode script.
    Nested(Box<RowKey>, String),
    /// A clickable `@name` member target.
    Agent(String),
    /// A user skill invocation occurrence.
    Skill(OccurrenceId),
    Local(u64),
}

impl RowKey {
    /// The visible row that owns this row when it is folded or omitted.
    pub(crate) fn ancestor(&self) -> Option<RowKey> {
        match self {
            RowKey::Nested(parent, _) | RowKey::Source(parent) => Some((**parent).clone()),
            RowKey::Call(scope) => {
                let parent_occurrence = scope.parent_occurrence?;

                Some(RowKey::Call(ScopedCallId {
                    turn: scope.turn,
                    call_id: scope.parent_call_id.clone().unwrap_or_default(),
                    occurrence: parent_occurrence,
                    parent_call_id: None,
                    parent_occurrence: None,
                }))
            }
            _ => None,
        }
    }

    /// Whether a change to `self` affects the details of `row`.
    pub(crate) fn belongs_to(&self, row: &RowKey) -> bool {
        if self == row {
            return true;
        }

        match self {
            RowKey::Source(parent) | RowKey::Nested(parent, _) => parent.belongs_to(row),
            _ => false,
        }
    }
}

/// Bounded per-view display state kept while another view is on screen.
#[derive(Clone, Debug)]
pub struct ViewMemory {
    /// Stable top visible row and offset within that row.
    pub anchor: Option<(RowKey, usize)>,
    /// Whether the view was following the newest output.
    pub follow: bool,
    /// Rows expanded individually in this view.
    pub open: HashSet<RowKey>,
    /// Global expand-all override for this view.
    pub expand_all: bool,
    /// Focused row, when focus mode owned the keyboard in this view.
    pub focus: Option<RowKey>,
    /// Groups the user closed explicitly while child flags stayed set.
    pub(crate) closed_groups: HashSet<RowKey>,
    /// Reading state captured when focus mode was entered in this view.
    pub(crate) focus_restore: Option<FocusRestore>,
}

impl Default for ViewMemory {
    fn default() -> Self {
        Self {
            anchor: None,
            follow: true,
            open: HashSet::new(),
            expand_all: false,
            focus: None,
            closed_groups: HashSet::new(),
            focus_restore: None,
        }
    }
}

/// The entry list, its scroll and selection, and the geometry the renderer
/// publishes so mouse positions map back to transcript lines.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    pub entries: Vec<Entry>,
    /// Stable key for each entry, parallel to [`Self::entries`].
    pub(crate) row_keys: Vec<RowKey>,
    next_local_key: u64,
    /// Top visible row captured by the last render, for view memory.
    pub(crate) top_anchor: Option<(RowKey, usize)>,
    /// Row anchor waiting for history to install and the layout to measure.
    pub(crate) pending_anchor: Option<(RowKey, usize)>,
    /// Whether history needed by [`Self::pending_anchor`] is installed.
    pub(crate) pending_anchor_ready: bool,
    /// Per-row expansion hooks owned by view memory.
    pub(crate) open_rows: HashSet<RowKey>,
    /// Groups explicitly collapsed while their child open flags remain.
    pub(crate) closed_groups: HashSet<RowKey>,
    /// Focused row hook owned by view memory.
    pub(crate) focus: Option<RowKey>,
    /// Visible line of the focused row from the last published frame.
    pub(crate) focus_line: Option<usize>,
    /// Reading state to restore when focus mode exits.
    pub(crate) focus_restore: Option<FocusRestore>,
    /// Clipped interactive hit rectangles published by the last frame.
    pub(crate) hits: Arc<Vec<RowHit>>,
    /// View key the hit rectangles were published for.
    pub(crate) hit_view: Option<ViewKey>,
    /// Layout revision of the published hit rectangles.
    pub(crate) hit_revision: u64,
    /// Nearest bottom visible group target for F2.
    pub(crate) default_focus: Option<RowKey>,
    /// Pressed clock target waiting for a matching release.
    pub(crate) row_press: Option<RowPress>,
    /// Revision of the complete entry list. Appending is detected by length;
    /// replacing history increments this counter.
    pub(crate) generation: u64,
    /// Entries rewritten in place since the layout last rebuilt them. Rebuilding
    /// the whole transcript would re-render every markdown block and tool body
    /// for one card that changed.
    pub(crate) dirty_entries: std::collections::BTreeSet<usize>,
    /// Revision of [`Self::dirty_entries`], so a layout can tell it has already
    /// rebuilt them.
    pub(crate) dirty_generation: u64,
    /// Lines between the bottom of the transcript and the viewport.
    pub scroll: usize,
    pub(crate) detached_at_tail: bool,
    /// Largest useful value for [`Transcript::scroll`], set by the renderer.
    pub max_scroll: usize,
    /// Interior height of the viewport, set by the renderer.
    pub height: usize,
    /// Screen area of the transcript, set by the renderer.
    pub area: Rect,
    /// First rendered line of the transcript, set by the renderer.
    pub start: usize,
    /// Mouse drag selection over the transcript.
    pub(crate) selection: Option<Selection>,
    pub(crate) jump_area: Rect,
    pub(crate) jump_mouse_down: bool,
    /// Tool outputs are collapsed by default; `ctrl+o` shows every line.
    pub expanded: bool,
}

impl Transcript {
    /// Follow the tail again, so new content stays on screen.
    pub(crate) fn jump_to_latest(&mut self) {
        self.scroll = 0;
        self.detached_at_tail = false;
    }

    /// Fill missing row keys with bounded local identities for entries built
    /// directly by tests or older call sites.
    pub(crate) fn ensure_row_keys(&mut self) {
        if self.row_keys.len() > self.entries.len() {
            self.row_keys.truncate(self.entries.len());
        }

        while self.row_keys.len() < self.entries.len() {
            let key = self.next_local();
            self.row_keys.push(key);
        }
    }

    fn next_local(&mut self) -> RowKey {
        let id = self.next_local_key;
        self.next_local_key = self.next_local_key.wrapping_add(1);

        RowKey::Local(id)
    }

    /// Append one entry with an optional stable key, assigning a bounded local
    /// key when the producer had no occurrence identity.
    pub(crate) fn push_row(&mut self, entry: Entry, key: Option<RowKey>) {
        self.ensure_row_keys();
        let key = match key {
            Some(key) => key,
            None => self.next_local(),
        };

        self.entries.push(entry);
        self.row_keys.push(key);
    }

    /// Invalidate published geometry and any pending click when history
    /// replaces the rows they were captured against.
    fn invalidate_history_geometry(&mut self) {
        self.row_press = None;
        self.selection = None;
        self.hits = Arc::new(Vec::new());
        self.hit_view = None;
        self.default_focus = None;
        self.hit_revision = self.hit_revision.wrapping_add(1);
        self.generation = self.generation.wrapping_add(1);
    }

    /// Replace the entry list and its parallel keys from a history snapshot.
    pub(crate) fn replace_rows(&mut self, entries: Vec<Entry>, row_keys: Vec<RowKey>) {
        debug_assert_eq!(entries.len(), row_keys.len());
        for key in &row_keys {
            if let RowKey::Local(id) = key {
                self.next_local_key = self.next_local_key.max(id.saturating_add(1));
            }
        }
        self.entries = entries;
        self.row_keys = row_keys;
        self.top_anchor = None;
        self.invalidate_history_geometry();
    }

    /// Clear committed rows before a history snapshot is installed, keeping
    /// any pending memory restore for the rows about to arrive.
    pub(crate) fn clear_for_history(&mut self) {
        self.entries.clear();
        self.row_keys.clear();
        self.dirty_entries.clear();
        self.top_anchor = None;
        self.invalidate_history_geometry();
    }

    /// Arm a memory restore; the renderer applies it once the layout has
    /// measured the matching history rows.
    pub(crate) fn arm_anchor_restore(&mut self, anchor: (RowKey, usize), ready: bool) {
        self.pending_anchor = Some(anchor);
        self.pending_anchor_ready = ready;
    }

    /// Mark history needed by a pending restore as installed.
    pub(crate) fn mark_restore_ready(&mut self) {
        if self.pending_anchor.is_some() {
            self.pending_anchor_ready = true;
        }
    }

    pub(crate) fn has_pending_anchor(&self) -> bool {
        self.pending_anchor.is_some()
    }

    /// Mark one entry rewritten in place, so a layout rebuilds that entry alone.
    ///
    /// An append is already detected by length, and bumping the whole-transcript
    /// revision instead would lay out every markdown block and tool body again.
    pub(crate) fn mark_entry(&mut self, index: usize) {
        self.dirty_entries.insert(index);
        self.dirty_generation = self.dirty_generation.wrapping_add(1);
    }

    /// Whether the view is not following the tail.
    pub(crate) fn detached(&self) -> bool {
        self.scroll > 0 || self.detached_at_tail
    }

    /// Scroll up one page, with a minimum step for tiny terminals.
    pub(crate) fn page_step(&self) -> usize {
        self.height.max(1)
    }

    pub(crate) fn scroll_up(&mut self, lines: usize) {
        self.pending_anchor = None;
        self.pending_anchor_ready = false;
        self.scroll = self.scroll.saturating_add(lines).min(self.max_scroll);
    }

    pub(crate) fn scroll_down(&mut self, lines: usize) {
        self.pending_anchor = None;
        self.pending_anchor_ready = false;
        self.scroll = self.scroll.min(self.max_scroll).saturating_sub(lines);

        if self.scroll == 0 {
            self.jump_to_latest();
        }
    }

    /// Unique interactive rows visible in the last published frame, in
    /// top-to-bottom order.
    pub(crate) fn focus_targets(&self) -> Vec<RowKey> {
        let mut seen = HashSet::new();
        let mut targets = Vec::new();

        for hit in self.hits.iter() {
            if seen.insert(hit.row.clone()) {
                targets.push(hit.row.clone());
            }
        }

        targets
    }

    /// Start focus mode on one visible row, saving the reading state to
    /// restore when focus exits.
    pub(crate) fn enter_focus(&mut self, key: RowKey) -> bool {
        if self.focus.is_some() {
            return false;
        }
        if self.default_focus.as_ref() != Some(&key) && !self.hits.iter().any(|hit| hit.row == key)
        {
            return false;
        }
        if self.selection.is_some_and(|selection| selection.is_empty()) {
            self.selection = None;
        }
        self.focus_restore = Some(FocusRestore {
            follow: !self.detached(),
            scroll: self.scroll,
            detached_at_tail: self.detached_at_tail,
        });
        self.focus_line = self
            .hits
            .iter()
            .find(|hit| hit.row == key)
            .map(|hit| hit.line);
        self.focus = Some(key);

        true
    }

    /// Leave focus mode and restore the reading state captured on entry.
    pub(crate) fn exit_focus(&mut self) -> bool {
        let had_focus = self.focus.take().is_some();
        self.focus_line = None;

        if let Some(restore) = self.focus_restore.take() {
            if restore.follow {
                self.jump_to_latest();
            } else {
                self.scroll = restore.scroll;
                self.detached_at_tail = restore.detached_at_tail;
            }
        }

        had_focus
    }

    /// The visible action a focused key resolves to: itself or a visible
    /// ancestor after folding.
    pub(crate) fn visible_focus_action(&self, key: &RowKey) -> Option<RowKey> {
        if self.hits.iter().any(|hit| &hit.row == key) {
            return Some(key.clone());
        }

        let mut current = key.ancestor();
        while let Some(ancestor) = current {
            if self.hits.iter().any(|hit| hit.row == ancestor) {
                return Some(ancestor);
            }
            current = ancestor.ancestor();
        }

        None
    }

    /// Move focus one visible action up or down, stopping at the ends.
    pub(crate) fn move_focus(&mut self, forward: bool) -> bool {
        let targets = self.focus_targets();
        if targets.is_empty() {
            return false;
        }

        let index = self
            .focus
            .as_ref()
            .and_then(|key| targets.iter().position(|target| target == key))
            .or_else(|| {
                let origin = self.focus_line;
                self.hits
                    .iter()
                    .min_by_key(|hit| origin.map_or(0, |line| line.abs_diff(hit.line)))
                    .and_then(|hit| targets.iter().position(|target| target == &hit.row))
            });
        let next = match (index, forward) {
            (Some(index), true) => (index + 1).min(targets.len() - 1),
            (Some(index), false) => index.saturating_sub(1),
            (None, true) => 0,
            (None, false) => targets.len() - 1,
        };
        let key = targets[next].clone();
        self.focus_line = self
            .hits
            .iter()
            .find(|hit| hit.row == key)
            .map(|hit| hit.line);
        self.focus = Some(key);

        true
    }

    pub(crate) fn arm_row_press(&mut self, press: RowPress) {
        self.row_press = Some(press);
    }

    pub(crate) fn cancel_row_press(&mut self) {
        self.row_press = None;
    }

    pub(crate) fn take_row_press(&mut self) -> Option<RowPress> {
        self.row_press.take()
    }
}

impl AppState {
    /// The transcript on screen: the member's conversation while one is open,
    /// the session's own otherwise.
    pub fn active_transcript(&self) -> &Transcript {
        match &self.member {
            Some(member) => &member.transcript,
            None => &self.transcript,
        }
    }

    pub fn active_transcript_mut(&mut self) -> &mut Transcript {
        match &mut self.member {
            Some(member) => &mut member.transcript,
            None => &mut self.transcript,
        }
    }

    /// Append one informational line and follow it when the session transcript
    /// is already at its tail.
    ///
    /// The line belongs to the session's transcript, so that is the one that
    /// follows it: a member on screen keeps the reading position the user left,
    /// and a scrolled-up root keeps its top row while background lines arrive.
    pub fn push_info(&mut self, text: impl Into<String>) {
        let follow = !self.transcript.detached();
        self.transcript.push_row(Entry::Info(text.into()), None);

        if follow {
            self.transcript.jump_to_latest();
        }
    }

    /// Append one warning line and follow it when the transcript is at its tail.
    pub fn push_warning(&mut self, text: impl Into<String>) {
        let follow = !self.transcript.detached();
        self.transcript.push_row(Entry::Warning(text.into()), None);

        if follow {
            self.transcript.jump_to_latest();
        }
    }

    /// Mark one committed entry rewritten in place.
    ///
    /// The layout rebuilds that entry alone: an append is already detected by
    /// length, and bumping the whole-transcript revision instead would lay out
    /// every markdown block and tool body again.
    pub(crate) fn touch_entry(&mut self, index: usize) {
        self.transcript.mark_entry(index);
    }

    /// Show or hide full tool output in the transcript on screen.
    ///
    /// The renderer rebuilds only tool entries when this flips, so a toggle
    /// never re-parses a long transcript.
    pub fn toggle_expanded(&mut self) {
        let expanded = self.active_transcript().expanded;
        self.active_transcript_mut().expanded = !expanded;
    }

    /// Toggle one row's own details without touching its neighbours.
    ///
    /// A single call row toggles directly. A multi-call group summary toggles
    /// the child list, and closing that list keeps every child's own flag so
    /// reopening or clearing expand-all restores the same individual choices.
    pub fn toggle_row(&mut self, key: RowKey) {
        let transcript = self.active_transcript_mut();

        match key {
            RowKey::Group(group) => {
                let group_key = RowKey::Group(group);
                if transcript.open_rows.remove(&group_key) {
                    transcript.closed_groups.insert(group_key);
                } else {
                    transcript.open_rows.insert(group_key.clone());
                    transcript.closed_groups.remove(&group_key);
                }
            }
            RowKey::Source(_) | RowKey::Nested(..) => {
                if !transcript.open_rows.remove(&key) {
                    transcript.open_rows.insert(key);
                }
            }
            RowKey::Call(_)
            | RowKey::CallId(_)
            | RowKey::Skill(_)
            | RowKey::Message(_)
            | RowKey::Local(_) => {
                if !transcript.open_rows.remove(&key) {
                    transcript.open_rows.insert(key);
                }
            }
            RowKey::Agent(_) => {}
        }
    }

    /// Activate one interactive transcript row: folding toggles and `@name`
    /// targets route to the member view. Hit geometry comes from the layout's
    /// separate row action metadata, never from rendered glyph text.
    pub fn activate_row(&mut self, key: RowKey, commands: &crate::bridge::TuiCommandSender) {
        match key {
            RowKey::Agent(agent) => {
                let resolved = self
                    .agents
                    .views
                    .iter()
                    .find(|view| view.id == agent)
                    .map(|view| view.id.clone())
                    .or_else(|| {
                        self.agents
                            .views
                            .iter()
                            .find(|view| view.name.as_deref() == Some(agent.as_str()))
                            .map(|view| view.id.clone())
                    })
                    .unwrap_or(agent);
                self.show_member(&resolved, commands);
            }
            other => self.toggle_row(other),
        }
    }

    /// One transcript viewport, with a minimum step for tiny terminals.
    pub fn page_step(&self) -> usize {
        self.active_transcript().page_step()
    }

    pub fn scroll_up(&mut self, lines: usize) {
        self.active_transcript_mut().scroll_up(lines);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        self.active_transcript_mut().scroll_down(lines);
    }

    pub(crate) fn jump_to_latest(&mut self) {
        self.active_transcript_mut().jump_to_latest();
    }

    /// The clock the spinner glyph follows: the root's own turn while it runs,
    /// the viewed member's work otherwise.
    ///
    /// A member is watched at an idle prompt as often as mid-turn, and its live
    /// tool cards have to keep moving then: the run loop advances the frame from
    /// this clock.
    pub(crate) fn spinner_anchor(&self) -> Option<Instant> {
        self.turn.compacting.or(self.turn.started).or_else(|| {
            self.member
                .as_ref()
                .and_then(|member| member.compacting.or(member.working_since))
        })
    }

    pub(crate) fn detached(&self) -> bool {
        self.active_transcript().detached()
    }

    /// Revision of the complete entry list. Appending is detected by length;
    /// replacing history increments this counter.
    pub fn entries_generation(&self) -> u64 {
        self.transcript.generation
    }

    /// Save the current view's lightweight reading state before leaving it.
    pub(crate) fn remember_current_view(&mut self) {
        self.active_transcript_mut().cancel_row_press();
        let key = self.view_key();
        if let Some(agent) = &key.agent
            && self
                .agents
                .views
                .iter()
                .any(|view| view.id == *agent && view.status.is_removed())
        {
            return;
        }

        let transcript = self.active_transcript();
        let (anchor, follow) = match &transcript.pending_anchor {
            // A restore that has not been laid out yet still describes where
            // the user left the view; leaving now must not replace it with the
            // temporary pre-render scroll.
            Some(anchor) => (Some(anchor.clone()), false),
            None => (transcript.top_anchor.clone(), !transcript.detached()),
        };
        let memory = ViewMemory {
            anchor,
            follow,
            open: transcript.open_rows.clone(),
            expand_all: transcript.expanded,
            focus: transcript.focus.clone(),
            closed_groups: transcript.closed_groups.clone(),
            focus_restore: transcript.focus_restore,
        };
        self.view_memory.insert(key, memory);
        self.prune_view_memory();
    }

    /// Record a successful destination change on the previous-view stack.
    pub(crate) fn push_previous_view(&mut self, key: ViewKey) {
        if key.epoch != self.session_epoch {
            return;
        }
        if self.previous_views.last() == Some(&key) {
            return;
        }

        self.previous_views.push(key);

        if self.previous_views.len() > MAX_VIEW_STACK {
            // Keep the root at the bottom of the stack so repeated Esc still
            // lands on the session transcript.
            let index = usize::from(self.previous_views[0].agent.is_none());
            self.previous_views.remove(index);
        }
    }

    /// Copy one saved memory into a transcript, arming a renderer restore when
    /// the view was scrolled away from its tail.
    pub(crate) fn apply_view_memory(&mut self, key: &ViewKey, ready: bool) {
        let Some(memory) = self.view_memory.get(key).cloned() else {
            let transcript = match key.agent {
                Some(_) => match self.member.as_mut() {
                    Some(member) => &mut member.transcript,
                    None => return,
                },
                None => &mut self.transcript,
            };
            transcript.pending_anchor = None;
            transcript.pending_anchor_ready = false;
            transcript.jump_to_latest();

            return;
        };
        let transcript = match key.agent {
            Some(_) => match self.member.as_mut() {
                Some(member) => &mut member.transcript,
                None => return,
            },
            None => &mut self.transcript,
        };

        transcript.expanded = memory.expand_all;
        transcript.open_rows = memory.open;
        transcript.closed_groups = memory.closed_groups;
        transcript.focus = memory.focus;
        transcript.focus_line = None;
        transcript.focus_restore = memory.focus_restore;

        if memory.follow {
            transcript.pending_anchor = None;
            transcript.pending_anchor_ready = false;
            transcript.jump_to_latest();
        } else if let Some(anchor) = memory.anchor {
            transcript.arm_anchor_restore(anchor, ready);
        } else {
            transcript.pending_anchor = None;
            transcript.pending_anchor_ready = false;
        }
    }

    /// Restore the root view's saved reading state, when one exists.
    pub(crate) fn restore_root_memory(&mut self) {
        if self
            .view_memory
            .contains_key(&ViewKey::root(self.session_epoch))
        {
            let key = ViewKey::root(self.session_epoch);
            self.apply_view_memory(&key, true);
        }
    }

    /// Drop every saved view position and back destination: a new session or
    /// a rewind replaced the conversation they described.
    pub(crate) fn clear_view_state(&mut self) {
        // Rewind and session switches replace the conversation; cached renders
        // of the old content must not outlive it.
        crate::markdown::clear_render_cache();
        self.view_memory.clear();
        self.previous_views.clear();
        self.transcript.top_anchor = None;
        self.transcript.pending_anchor = None;
        self.transcript.pending_anchor_ready = false;
        self.transcript.open_rows.clear();
        self.transcript.closed_groups.clear();
        self.transcript.focus = None;
        self.transcript.focus_line = None;
        self.transcript.focus_restore = None;
        self.transcript.hits = Arc::new(Vec::new());
        self.transcript.hit_view = None;
        self.transcript.default_focus = None;
        self.transcript.row_press = None;
    }

    /// Forget every saved position for a removed member, including any stack
    /// entries that would otherwise navigate back to it.
    pub(crate) fn forget_agent_view(&mut self, agent: &str) {
        self.view_memory
            .retain(|key, _| key.agent.as_deref() != Some(agent));
        self.previous_views
            .retain(|key| key.agent.as_deref() != Some(agent));
    }

    /// Keep per-view memory bounded and scoped to the current session epoch.
    fn prune_view_memory(&mut self) {
        let epoch = self.session_epoch;
        self.view_memory.retain(|key, _| key.epoch == epoch);
        self.previous_views.retain(|key| key.epoch == epoch);

        while self.view_memory.len() > MAX_VIEW_MEMORY {
            let current = self.view_key();
            let candidate = self
                .view_memory
                .keys()
                .find(|key| **key != current && !self.previous_views.contains(key))
                .cloned()
                .or_else(|| {
                    self.view_memory
                        .keys()
                        .find(|key| **key != current)
                        .cloned()
                });

            let Some(candidate) = candidate else {
                break;
            };
            self.view_memory.remove(&candidate);
        }
    }
}

/// One transcript's render inputs: the entries, the calls still running in it,
/// and the streams that feed its live blocks.
///
/// The session's own transcript and a member's are different entry lists, but
/// they draw through the same renderer and cache, so both hand it this shape.
pub struct TranscriptView<'a> {
    /// The entry list, its scroll and selection, and the geometry it publishes.
    pub transcript: &'a mut Transcript,
    /// Tool calls that have started and not finished in this view.
    pub tools: &'a ToolRuns,
    /// Assistant text and reasoning still arriving.
    pub streams: &'a Streams,
    /// The turn this view draws as in flight, if it tracks one.
    pub busy: Option<BusyTurn>,
    pub show_reasoning: bool,
    pub theme: Theme,
    /// The session that owns the journal and the cached image previews.
    pub session_id: &'a str,
    pub spinner_phase: usize,
    /// Stable identity of the view this transcript belongs to.
    pub view: ViewKey,
    /// Whether history for this view is still loading. A restored focus row
    /// must survive the empty loading frame until the snapshot arrives.
    pub loading: bool,
    /// Entry the rewind highlight is on, when rewind selection is open.
    pub highlighted: Option<usize>,
    /// Mode tint used to mark the focused transcript row.
    pub focus_accent: ratatui::style::Color,
}

/// The turn a view draws as in flight, below its committed entries.
#[derive(Debug, Clone, Copy)]
pub struct BusyTurn {
    pub started: Option<Instant>,
    /// Chooses the verb, so it does not change on every frame.
    pub seed: u64,
    /// Renders the fixed Compacting label instead of a rotating verb.
    pub compacting: bool,
}

impl AppState {
    /// The session transcript's render inputs.
    pub fn view(&mut self) -> TranscriptView<'_> {
        let busy = if let Some(started) = self.turn.compacting {
            Some(BusyTurn {
                started: Some(started),
                seed: self.turn.seed,
                compacting: true,
            })
        } else {
            self.busy.then_some(BusyTurn {
                started: self.turn.started,
                seed: self.turn.seed,
                compacting: false,
            })
        };
        let highlighted = self.rewind_highlight();
        let focus_accent = crate::ui::composer_tint(self);
        let view = ViewKey::root(self.session_epoch);

        TranscriptView {
            transcript: &mut self.transcript,
            tools: &self.tools,
            streams: &self.streams,
            busy,
            show_reasoning: self.reasoning.show_reasoning,
            theme: self.theme,
            session_id: &self.header.session_id,
            spinner_phase: self.turn.spinner_phase,
            view,
            loading: false,
            highlighted,
            focus_accent,
        }
    }
}
