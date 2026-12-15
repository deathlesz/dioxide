use ratatui::crossterm::event::KeyCode;
use tokio::sync::mpsc;

use dx_core::metrics::{UsageScope, UsageSnapshotV1};

use crate::bridge::{LimitsSnapshot, TuiCommand};
use crate::question::QuestionProgress;

use super::AppState;

pub(crate) fn picker_position(index: usize, count: usize, down: bool) -> usize {
    if down {
        index.saturating_add(1).min(count.saturating_sub(1))
    } else {
        index.saturating_sub(1)
    }
}

pub(crate) fn ranked_indices(query: &str, fields: &[&[&str]]) -> Vec<usize> {
    let mut matches: Vec<_> = fields
        .iter()
        .enumerate()
        .filter_map(|(i, row)| Some((crate::fuzzy::best(query, row.iter().copied())?, i)))
        .collect();
    matches.sort_by_key(|&(score, _)| std::cmp::Reverse(score));
    matches.into_iter().map(|(_, i)| i).collect()
}

pub(crate) fn tab_step(code: KeyCode) -> Option<isize> {
    match code {
        KeyCode::Tab | KeyCode::Right => Some(1),
        KeyCode::BackTab | KeyCode::Left => Some(-1),
        _ => None,
    }
}

/// The modal offered after `present_plan` succeeds in plan mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanChoice {
    pub plan: String,
    pub highlight: usize,
}

/// What the user picked in the plan hand-off modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanAction {
    ImplementHere,
    ImplementInNewSession,
    Stay,
}

impl PlanChoice {
    pub const ROWS: usize = 3;

    pub fn move_highlight(&mut self, down: bool) {
        let last = Self::ROWS - 1;

        self.highlight = if down {
            (self.highlight + 1).min(last)
        } else {
            self.highlight.saturating_sub(1)
        };
    }

    pub fn action(&self) -> PlanAction {
        match self.highlight {
            0 => PlanAction::ImplementHere,
            1 => PlanAction::ImplementInNewSession,
            _ => PlanAction::Stay,
        }
    }
}

/// Which collection the `/usage` panel shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UsagePanelScope {
    /// The current session, including resumed history and its children.
    #[default]
    Session,
    /// Every locally recorded session across projects.
    AllTime,
}

impl UsagePanelScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::Session => "Session",
            Self::AllTime => "All time",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::Session => Self::AllTime,
            Self::AllTime => Self::Session,
        }
    }

    fn to_scope(self, session_id: &str) -> UsageScope {
        match self {
            Self::Session => UsageScope::Session {
                session_id: session_id.to_owned(),
            },
            Self::AllTime => UsageScope::AllTime,
        }
    }
}

/// One navigable section of the usage panel, in display order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UsageSection {
    #[default]
    Overview,
    Models,
    Agents,
    Tools,
    Performance,
    History,
}

impl UsageSection {
    pub const ALL: [Self; 6] = [
        Self::Overview,
        Self::Models,
        Self::Agents,
        Self::Tools,
        Self::Performance,
        Self::History,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Models => "Models",
            Self::Agents => "Agents",
            Self::Overview => "Overview",
            Self::Tools => "Tools",
            Self::Performance => "Performance",
            Self::History => "History",
        }
    }

    pub(crate) fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|section| *section == self)
            .unwrap_or(0)
    }

    pub(crate) fn step(self, forward: bool) -> Self {
        let index = self.index();
        let next = if forward {
            (index + 1) % Self::ALL.len()
        } else if index == 0 {
            Self::ALL.len() - 1
        } else {
            index - 1
        };

        Self::ALL[next]
    }
}

/// The data the open panel has for its current scope.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) enum UsagePanelData {
    #[default]
    Loading,
    Ready(Box<UsageSnapshotV1>),
    Failed(String),
}

/// The on-demand `/usage` panel state.
///
/// Display state only: it holds the snapshot the driver loaded, the limits
/// answer for this panel generation, and the scroll/section position. It never
/// reads storage and never changes the conversation or the footer totals.
#[derive(Debug, Clone)]
pub struct UsagePanel {
    pub(crate) open: bool,
    pub(crate) generation: u64,
    pub(crate) request_generation: u64,
    pub(crate) scope: UsagePanelScope,
    pub(crate) requested_scope: Option<UsageScope>,
    pub(crate) section: UsageSection,
    pub(crate) weeks_back: u32,
    pub(crate) scroll: usize,
    pub(crate) page_rows: usize,
    pub(crate) total_lines: usize,
    pub(crate) data: UsagePanelData,
    pub(crate) limits: LimitsSnapshot,
    /// A close the run loop still has to send, set when a session switch
    /// drops the panel and there is no command sender here.
    pub(crate) pending_limits_close: Option<u64>,
}

impl Default for UsagePanel {
    fn default() -> Self {
        Self {
            open: false,
            generation: 0,
            request_generation: 0,
            scope: UsagePanelScope::Session,
            requested_scope: None,
            section: UsageSection::Overview,
            weeks_back: 0,
            scroll: 0,
            page_rows: 0,
            total_lines: 0,
            data: UsagePanelData::Loading,
            limits: LimitsSnapshot::default(),
            pending_limits_close: None,
        }
    }
}

impl UsagePanel {
    fn next_generation(current: u64) -> u64 {
        current
            .checked_add(1)
            .filter(|generation| *generation != 0)
            .unwrap_or(1)
    }

    fn max_scroll(&self) -> usize {
        self.total_lines.saturating_sub(self.page_rows.max(1))
    }

    fn scroll_by(&mut self, delta: isize) {
        let current = isize::try_from(self.scroll).unwrap_or(isize::MAX);
        let max = isize::try_from(self.max_scroll()).unwrap_or(isize::MAX);

        self.scroll = current.saturating_add(delta).clamp(0, max) as usize;
    }
}

/// The panels that open over the transcript and take the keyboard first.
#[derive(Debug, Clone, Default)]
pub struct Overlays {
    pub question: Option<QuestionProgress>,
    /// The plan hand-off modal offered once a plan-presenting turn finishes.
    pub plan_choice: Option<PlanChoice>,
    pub(super) pending_plan: Option<String>,
    /// The on-demand usage panel; `open` is false until `/usage` runs.
    pub usage: UsagePanel,
}

impl AppState {
    pub fn dismiss_plan_choice(&mut self) {
        self.overlays.plan_choice = None;
        self.overlays.pending_plan = None;
    }

    pub fn move_plan_choice(&mut self, down: bool) {
        if let Some(choice) = &mut self.overlays.plan_choice {
            choice.move_highlight(down);
        }
    }

    /// Open `/usage` for the current session and ask for both the local
    /// snapshot and the selected subscription route's limits.
    pub fn open_usage_panel(&mut self, commands: &mpsc::UnboundedSender<TuiCommand>) {
        self.board.open = false;
        self.activity.open = false;

        let session_id = self.header.session_id.clone();
        let panel = &mut self.overlays.usage;

        panel.open = true;
        panel.generation = UsagePanel::next_generation(panel.generation);
        panel.request_generation = UsagePanel::next_generation(panel.request_generation);
        panel.scope = UsagePanelScope::Session;
        panel.section = UsageSection::Overview;
        panel.weeks_back = 0;
        panel.scroll = 0;
        panel.page_rows = 0;
        panel.total_lines = 0;
        panel.data = UsagePanelData::Loading;
        panel.limits = LimitsSnapshot::default();

        let requested_scope = panel.scope.to_scope(&session_id);
        panel.requested_scope = Some(requested_scope.clone());

        let panel_generation = panel.generation;
        let request_generation = panel.request_generation;

        let _ = commands.send(TuiCommand::UsageLimits { panel_generation });
        let _ = commands.send(TuiCommand::UsageSnapshot {
            panel_generation,
            request_generation,
            scope: requested_scope,
        });
    }

    /// Close the open `/usage` panel and release the driver's panel generation.
    pub fn close_usage_panel(&mut self, commands: &mpsc::UnboundedSender<TuiCommand>) {
        let Some(panel_generation) = self.close_usage_panel_locally() else {
            return;
        };

        let _ = commands.send(TuiCommand::UsageLimitsClosed { panel_generation });

        if self.overlays.usage.pending_limits_close == Some(panel_generation) {
            self.overlays.usage.pending_limits_close = None;
        }
    }

    /// Drop the open panel and record the limits close the run loop still has
    /// to send. A session switch has no command sender here, so it takes the
    /// pending close from [`AppState::take_usage_limits_close`] on its next
    /// turn of the loop.
    pub(super) fn close_usage_panel_locally(&mut self) -> Option<u64> {
        let panel = &mut self.overlays.usage;
        let panel_generation = panel.open.then_some(panel.generation);

        if let Some(panel_generation) = panel_generation {
            panel.pending_limits_close = Some(panel_generation);
        }

        panel.open = false;
        panel.data = UsagePanelData::Loading;
        panel.limits = LimitsSnapshot::default();
        panel.requested_scope = None;
        panel.scroll = 0;
        panel.page_rows = 0;
        panel.total_lines = 0;

        panel_generation
    }

    /// Take the limits close recorded by a local close, if one is waiting.
    pub(crate) fn take_usage_limits_close(&mut self) -> Option<u64> {
        self.overlays.usage.pending_limits_close.take()
    }

    /// Switch between Session and All time, requesting only a new local
    /// snapshot; limits stay attached to the panel open.
    pub fn toggle_usage_scope(&mut self, commands: &mpsc::UnboundedSender<TuiCommand>) {
        if !self.overlays.usage.open {
            return;
        }

        let session_id = self.header.session_id.clone();
        let panel = &mut self.overlays.usage;

        panel.scope = panel.scope.toggled();
        panel.weeks_back = 0;
        panel.request_generation = UsagePanel::next_generation(panel.request_generation);
        panel.data = UsagePanelData::Loading;
        panel.scroll = 0;

        let requested_scope = panel.scope.to_scope(&session_id);
        panel.requested_scope = Some(requested_scope.clone());

        let panel_generation = panel.generation;
        let request_generation = panel.request_generation;

        let _ = commands.send(TuiCommand::UsageSnapshot {
            panel_generation,
            request_generation,
            scope: requested_scope,
        });
    }

    /// Apply the limits answer for the open panel generation.
    pub fn apply_usage_limits(&mut self, snapshot: LimitsSnapshot) {
        let panel = &mut self.overlays.usage;

        if panel.open && snapshot.panel_generation == panel.generation {
            panel.limits = snapshot;
        }
    }

    /// Apply one loaded snapshot only when it answers the panel's current
    /// generation, request, and scope.
    pub fn apply_usage_snapshot(
        &mut self,
        panel_generation: u64,
        request_generation: u64,
        scope: UsageScope,
        result: Result<Box<UsageSnapshotV1>, String>,
    ) {
        let panel = &mut self.overlays.usage;

        if !panel.open
            || panel.generation != panel_generation
            || panel.request_generation != request_generation
            || panel.requested_scope.as_ref() != Some(&scope)
        {
            return;
        }

        let data = match result {
            Ok(snapshot) if snapshot.scope == scope => UsagePanelData::Ready(snapshot),
            Ok(_) => return,
            Err(message) => UsagePanelData::Failed(message),
        };

        panel.data = data;
    }

    pub fn usage_panel_open(&self) -> bool {
        self.overlays.usage.open
    }

    pub fn usage_panel_scope(&self) -> Option<UsagePanelScope> {
        self.overlays
            .usage
            .open
            .then_some(self.overlays.usage.scope)
    }

    pub fn usage_panel_snapshot(&self) -> Option<&UsageSnapshotV1> {
        let panel = &self.overlays.usage;

        if !panel.open {
            return None;
        }

        match &panel.data {
            UsagePanelData::Ready(snapshot) => Some(snapshot.as_ref()),
            _ => None,
        }
    }

    pub fn usage_panel_section(&self) -> Option<UsageSection> {
        self.overlays
            .usage
            .open
            .then_some(self.overlays.usage.section)
    }

    pub fn usage_panel_scroll(&self) -> usize {
        self.overlays.usage.scroll
    }

    pub fn step_usage_section(&mut self, forward: bool) {
        let panel = &mut self.overlays.usage;

        if !panel.open {
            return;
        }

        panel.section = panel.section.step(forward);
        panel.scroll = 0;
        panel.total_lines = 0;
    }

    pub(crate) fn change_usage_week(&mut self, delta: i32) {
        let panel = &mut self.overlays.usage;
        if panel.section != UsageSection::History || panel.scope != UsagePanelScope::AllTime {
            return;
        }
        panel.weeks_back = if delta == 0 {
            0
        } else {
            panel.weeks_back.saturating_add_signed(delta)
        };
        panel.scroll = 0;
    }

    pub(crate) fn scroll_usage_by(&mut self, delta: isize) {
        if self.overlays.usage.open {
            self.overlays.usage.scroll_by(delta);
        }
    }

    pub(crate) fn page_usage(&mut self, forward: bool) {
        let panel = &mut self.overlays.usage;

        if !panel.open {
            return;
        }

        let page = isize::try_from(panel.page_rows.max(1)).unwrap_or(isize::MAX);

        panel.scroll_by(if forward { page } else { -page });
    }

    pub(crate) fn usage_scroll_edge(&mut self, bottom: bool) {
        let panel = &mut self.overlays.usage;

        if !panel.open {
            return;
        }

        panel.scroll = if bottom { panel.max_scroll() } else { 0 };
    }
}
