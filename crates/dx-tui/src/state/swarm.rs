//! The swarm, its board, and its budget as the dashboard shows them.
//!
//! Fed by the swarm events ([`dx_core::event::AgentEvent::SwarmStarted`],
//! [`dx_core::event::AgentEvent::BoardPosted`], and the two lifecycle events)
//! plus one wholesale replacement the driver publishes on resume and on a
//! session switch. One swarm is active per session, so the state is one view,
//! not a list.

use std::borrow::Cow;

use dx_core::swarm::SwarmPhase;

use super::{AppState, CardPlacement, Entry};

/// One board post, as the feed, the detail pane, and a status row draw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostView {
    pub id: u64,
    /// The sender's address without its `@`: a member name, an agent id, or one
    /// of the keywords `coordinator` and `dx`.
    pub from: String,
    /// The addresses the post was delivered to, without a leading `@`.
    pub to: Vec<String>,
    pub text: String,
    /// Unix milliseconds when the board numbered the post.
    pub at_ms: u64,
    pub done: bool,
}

impl PostView {
    /// The body up to its first line break, with inline markdown markers
    /// removed: one feed row, or one status row.
    ///
    /// The feed row is plain text in a fixed-width terminal, so a post written
    /// as markdown would otherwise print its own markers there (`**Swarm
    /// finished**` reads as stars, while the detail pane renders it properly).
    pub fn summary(&self) -> Cow<'_, str> {
        let line = self.text.lines().next().unwrap_or_default();

        strip_inline_markdown(line)
    }

    /// Whether the post was addressed to the user, who reads it as a card.
    pub fn to_user(&self) -> bool {
        self.to
            .iter()
            .any(|address| address == dx_core::board::USER)
    }

    /// Whether this post was sent by, or addressed to, one address.
    pub fn mentions(&self, key: &str) -> bool {
        self.from == key || self.to.iter().any(|address| address == key)
    }

    /// The sender of the feed row: `@from`.
    ///
    /// A post is for everyone, so who it went to is not part of its heading: a
    /// reader who has to know the sender only has to look at the first column.
    pub fn sender(&self) -> String {
        if dx_core::subagent::AgentId::from(self.from.as_str())
            .sequence()
            .is_some()
        {
            "Subagent".to_owned()
        } else {
            format!("@{}", self.from)
        }
    }

    /// The post's clock time as `hh:mm:ss`.
    ///
    /// The stamp is a wall-clock instant, and dx keeps no timezone data, so the
    /// clock is UTC.
    pub fn clock(&self) -> String {
        let seconds = (self.at_ms / 1000) % 86_400;

        format!(
            "{:02}:{:02}:{:02}",
            seconds / 3600,
            (seconds % 3600) / 60,
            seconds % 60
        )
    }
}

/// One line of a post with its inline markdown markers removed.
///
/// Only backticks and runs of two or more asterisks go: a lone `*` and `_`
/// occur inside real text (`2 * 3`, `swarm_hub.rs`) and cannot be told apart
/// from an emphasis marker, so a feed row keeps them.
fn strip_inline_markdown(line: &str) -> Cow<'_, str> {
    if !line.contains(['`', '*']) {
        return Cow::Borrowed(line);
    }

    let mut out = String::with_capacity(line.len());
    let mut stars = 0;

    for character in line.chars() {
        match character {
            '`' => {}
            '*' => stars += 1,
            other => {
                // A lone asterisk is text; a pair or a run of them is a marker.
                if stars == 1 {
                    out.push('*');
                }

                stars = 0;
                out.push(other);
            }
        }
    }

    if stars == 1 {
        out.push('*');
    }

    Cow::Owned(out)
}

/// The swarm on screen: its phase, its money, and its board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmView {
    pub name: String,
    pub phase: SwarmPhase,
    /// The budget as the event spelled it, so a display never re-rounds it.
    pub budget_usd: String,
    pub spent_usd: String,
    /// Posts in board order; the newest is last.
    pub posts: Vec<PostView>,
    /// The branch the members land on, once the swarm has an integration
    /// worktree. Nothing is merged into the user's branch by it.
    pub integration_branch: Option<String>,
}

impl SwarmView {
    /// A live or done swarm owns the drawer and the header phase label; a
    /// finished one is read-only history.
    pub fn is_active(&self) -> bool {
        matches!(self.phase, SwarmPhase::Live | SwarmPhase::Done)
    }

    /// The phase word the header and board drawer print.
    pub fn phase_label(&self) -> &'static str {
        match self.phase {
            SwarmPhase::Live => "live",
            SwarmPhase::Done => "done",
            SwarmPhase::Finished => "finished",
        }
    }

    /// The newest post.
    pub fn latest(&self) -> Option<&PostView> {
        self.posts.last()
    }

    pub fn post_count(&self) -> usize {
        self.posts.len()
    }

    /// Whether one member sent or received a post, which is how the roster
    /// knows the swarm it belongs to.
    pub fn mentions(&self, key: &str) -> bool {
        self.posts.iter().any(|post| post.mentions(key))
    }

    /// The report `/swarm status` prints: the header, who is where, and the
    /// integration branch the members land on.
    pub fn status_report(&self, members: &[(String, String)]) -> String {
        let mut lines = vec![self.header()];

        lines.push(format!(
            "members: {}",
            if members.is_empty() {
                "none".to_owned()
            } else {
                members
                    .iter()
                    .map(|(name, state)| format!("{name} {state}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ));

        match &self.integration_branch {
            Some(branch) => lines.push(format!("integration branch: {branch}")),
            None => lines.push("integration branch: none yet".to_owned()),
        }

        lines.join("\n")
    }

    /// The header line: `swarm · live · 3 posts · $0.42 of $5.00`.
    ///
    /// The generated swarm name is an internal identifier: the header shows
    /// the phase and money a person reads, not the name. The two money columns
    /// are display-only: they use `format_usd` (including `<$0.01` for positive
    /// sub-cent values), and the view keeps the exact journaled strings
    /// untouched. Malformed values keep a `$`-prefixed fallback instead of
    /// losing the currency unit.
    pub fn header(&self) -> String {
        format!(
            "swarm · {} · {} post{} · {} of {}",
            self.phase_label(),
            self.post_count(),
            if self.post_count() == 1 { "" } else { "s" },
            dx_core::usage::format_usd_str(&self.spent_usd),
            dx_core::usage::format_usd_str(&self.budget_usd)
        )
    }
}

impl AppState {
    /// `/swarm` started: a new board replaces any previous one.
    pub(super) fn swarm_started(&mut self, name: String, budget_usd: String) {
        self.swarm = Some(SwarmView {
            name,
            phase: SwarmPhase::Live,
            budget_usd,
            spent_usd: "0".to_owned(),
            posts: Vec::new(),
            integration_branch: None,
        });
        self.set_status("swarm started".to_owned());
    }

    /// The coordinator marked the swarm done; members may still be working.
    pub(super) fn swarm_done(&mut self, name: String) {
        if let Some(swarm) = self.swarm.as_mut().filter(|swarm| swarm.name == name) {
            swarm.phase = SwarmPhase::Done;
            self.set_status("swarm done".to_owned());
        }
    }

    /// The swarms finished: the board stays as read-only history.
    pub(super) fn swarm_finished(
        &mut self,
        name: String,
        spent_usd: String,
        integration_branch: Option<String>,
    ) {
        if let Some(swarm) = self.swarm.as_mut().filter(|swarm| swarm.name == name) {
            swarm.phase = SwarmPhase::Finished;
            swarm.spent_usd = spent_usd;
            swarm.integration_branch = integration_branch.or(swarm.integration_branch.take());
            self.set_status("swarm finished".to_owned());
        }
    }

    /// Spend or budget changed under a running swarm.
    pub(super) fn swarm_budget(&mut self, name: String, budget_usd: String, spent_usd: String) {
        if let Some(swarm) = self.swarm.as_mut().filter(|swarm| swarm.name == name) {
            swarm.budget_usd = budget_usd;
            swarm.spent_usd = spent_usd;
        }
    }

    /// One board post landed: the feed grows by one row, and a post that mentions
    /// the user is also a card in the transcript.
    pub(super) fn board_post(&mut self, swarm_name: &str, post: PostView) {
        let Some(swarm) = self.swarm.as_mut().filter(|swarm| swarm.name == swarm_name) else {
            return;
        };

        if post.to_user() {
            self.transcript.push_row(
                Entry::MemberCard {
                    heading: format!("#{} · {}", post.id, post.sender()),
                    body: post.text.clone(),
                    placement: CardPlacement::default(),
                    call_id: None,
                },
                None,
            );
        }

        // A post can mark the swarm done before its own event arrives.
        if post.done && swarm.phase == SwarmPhase::Live {
            swarm.phase = SwarmPhase::Done;
        }

        swarm.posts.push(post);
    }

    /// Replace the view wholesale, as a resume or a session switch publishes it.
    pub(super) fn apply_swarm_snapshot(
        &mut self,
        name: String,
        phase: SwarmPhase,
        budget_usd: String,
        spent_usd: String,
        posts: Vec<PostView>,
        integration_branch: Option<String>,
    ) {
        self.swarm = Some(SwarmView {
            name,
            phase,
            budget_usd,
            spent_usd,
            posts,
            integration_branch,
        });
    }

    /// A different session has no swarm on screen.
    pub(super) fn clear_swarm(&mut self) {
        self.swarm = None;
        self.board.reset();
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dx_core::policy::Mode;
    use dx_core::swarm::SwarmPhase;

    use super::{PostView, SwarmView};
    use crate::bridge::UiControl;
    use crate::state::{AppState, CardPlacement, Entry, Header};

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

    fn post(id: u64, from: &str, to: &[&str], text: &str) -> PostView {
        PostView {
            id,
            from: from.to_owned(),
            to: to.iter().map(|address| (*address).to_owned()).collect(),
            text: text.to_owned(),
            at_ms: 1_700_000_000_000,
            done: false,
        }
    }

    fn started(state: &mut AppState) {
        state.apply_event(dx_core::event::AgentEvent::SwarmStarted {
            name: "audit".to_owned(),
            budget_usd: "5".to_owned(),
        });
    }

    #[test]
    fn the_swarm_events_build_one_view() {
        let mut state = state();

        started(&mut state);
        state.apply_event(dx_core::event::AgentEvent::BoardPosted {
            swarm: "audit".to_owned(),
            id: 1,
            at_ms: 1_000,
            from: "coordinator".to_owned(),
            to: vec!["worker".to_owned()],
            text: "own the parser".to_owned(),
            done: false,
        });
        state.apply_event(dx_core::event::AgentEvent::SwarmBudget {
            name: "audit".to_owned(),
            budget_usd: "5".to_owned(),
            spent_usd: "0.25".to_owned(),
            exhausted: false,
        });

        let swarm = state.swarm.as_ref().expect("the swarm view");
        assert_eq!(swarm.phase, SwarmPhase::Live);
        assert_eq!(swarm.header(), "swarm · live · 1 post · $0.25 of $5.00");
        assert_eq!(swarm.posts[0].sender(), "@coordinator");
        assert_eq!(post(42, "a7", &[], "hello").sender(), "Subagent");

        state.apply_event(dx_core::event::AgentEvent::SwarmDone {
            name: "audit".to_owned(),
        });
        state.apply_event(dx_core::event::AgentEvent::SwarmFinished {
            name: "audit".to_owned(),
            spent_usd: "0.5".to_owned(),
            integration_branch: Some("dx/session/swarm-audit".to_owned()),
        });

        let swarm = state.swarm.as_ref().expect("the history stays");
        assert_eq!(swarm.phase, SwarmPhase::Finished);
        assert!(!swarm.is_active());
        assert_eq!(swarm.spent_usd, "0.5");
        assert_eq!(swarm.posts.len(), 1, "finishing keeps the board");
        assert_eq!(
            swarm.integration_branch.as_deref(),
            Some("dx/session/swarm-audit"),
            "the finish event names the branch the user reviews"
        );
    }

    #[test]
    fn board_spend_and_budget_show_two_decimal_places() {
        let mut state = state();

        started(&mut state);
        assert_eq!(
            state.swarm.as_ref().expect("the swarm").header(),
            "swarm · live · 0 posts · $0.00 of $5.00"
        );

        state.apply_event(dx_core::event::AgentEvent::SwarmBudget {
            name: "audit".to_owned(),
            budget_usd: "5".to_owned(),
            spent_usd: "1.20".to_owned(),
            exhausted: false,
        });

        let swarm = state.swarm.as_ref().expect("the swarm");

        assert_eq!(swarm.header(), "swarm · live · 0 posts · $1.20 of $5.00");
        // The display rounds; the accounting it came from is untouched.
        assert_eq!(swarm.spent_usd, "1.20");
        assert_eq!(swarm.budget_usd, "5");
    }

    #[test]
    fn swarm_header_uses_shared_usd_format() {
        let mut state = state();
        started(&mut state);

        for (spent, expected) in [
            ("0.006", "<$0.01 of $5.00"),
            ("2.17543351", "$2.18 of $5.00"),
            ("n/a", "$n/a of $5.00"),
            ("$n/a", "$n/a of $5.00"),
        ] {
            state.apply_event(dx_core::event::AgentEvent::SwarmBudget {
                name: "audit".to_owned(),
                budget_usd: "5".to_owned(),
                spent_usd: spent.to_owned(),
                exhausted: false,
            });

            let swarm = state.swarm.as_ref().expect("the swarm");

            assert_eq!(
                swarm.header(),
                format!("swarm · live · 0 posts · {expected}")
            );
            assert_eq!(swarm.spent_usd, spent, "the raw total stays exact");
        }

        state.apply_event(dx_core::event::AgentEvent::SwarmBudget {
            name: "audit".to_owned(),
            budget_usd: "n/a".to_owned(),
            spent_usd: "n/a".to_owned(),
            exhausted: false,
        });

        let swarm = state.swarm.as_ref().expect("the swarm");

        assert_eq!(swarm.header(), "swarm · live · 0 posts · $n/a of $n/a");
    }

    /// The instructions `/swarm` submits are dx's, not the user's: the card
    /// carries them and the transcript gets no user line of twenty lines.
    #[test]
    fn a_swarm_card_takes_the_place_of_the_users_own_line() {
        let mut state = state();
        let instruction = "Start swarm \"audit\" for: audit the parser\n\n<swarm_start>…";

        state.apply_event(dx_core::event::AgentEvent::UserMessage {
            text: instruction.to_owned(),
            source: dx_core::event::UserMessageSource::Swarm,
            images: Vec::new(),
            delivery_id: None,
            skill: None,
            skill_truncated: false,
        });

        assert!(
            state.transcript.entries.is_empty(),
            "the wrapper was echoed as a user turn: {:?}",
            state.transcript.entries
        );

        state.apply_event(UiControl::SwarmCard {
            name: "audit".to_owned(),
            task: "audit the parser".to_owned(),
        });

        assert_eq!(
            state.transcript.entries,
            vec![Entry::MemberCard {
                heading: "▸ swarm".to_owned(),
                body: "audit the parser".to_owned(),
                placement: CardPlacement::default(),
                call_id: None,
            }]
        );
    }

    #[test]
    fn a_snapshot_replaces_the_view_and_a_session_switch_clears_it() {
        let mut state = state();
        started(&mut state);
        state.board.open = true;

        let posts = vec![
            post(1, "coordinator", &["all"], "briefs"),
            post(2, "worker", &["coordinator"], "done"),
        ];
        state.apply_event(UiControl::SwarmSnapshot {
            name: "audit".to_owned(),
            phase: SwarmPhase::Done,
            budget_usd: "2".to_owned(),
            spent_usd: "1.5".to_owned(),
            posts: posts.clone(),
            integration_branch: Some("dx/session/swarm-audit".to_owned()),
        });

        let swarm = state.swarm.as_ref().expect("the snapshot");
        assert_eq!(swarm.posts, posts);
        assert_eq!(swarm.phase, SwarmPhase::Done);
        assert_eq!(swarm.header(), "swarm · done · 2 posts · $1.50 of $2.00");

        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });

        assert!(state.swarm.is_none(), "the old swarm stayed on screen");
        assert!(!state.board.open, "the old board stayed open");
    }

    #[test]
    fn a_post_to_the_user_is_also_a_transcript_card() {
        let mut state = state();
        started(&mut state);

        state.apply_event(dx_core::event::AgentEvent::BoardPosted {
            swarm: "audit".to_owned(),
            id: 7,
            at_ms: 1_000,
            from: "coordinator".to_owned(),
            to: vec!["user".to_owned()],
            text: "The parser is ready; the tests are next.".to_owned(),
            done: true,
        });

        let Entry::MemberCard { heading, body, .. } = state
            .transcript
            .entries
            .last()
            .expect("a card for the user")
        else {
            panic!("the post drew no card");
        };

        assert_eq!(heading, "#7 · @coordinator");
        assert_eq!(body, "The parser is ready; the tests are next.");

        let swarm = state.swarm.as_ref().expect("the board");
        assert_eq!(swarm.phase, SwarmPhase::Done, "a done post sets the phase");
    }

    #[test]
    fn a_post_for_another_swarm_is_ignored() {
        let mut state = state();
        started(&mut state);

        state.apply_event(dx_core::event::AgentEvent::BoardPosted {
            swarm: "other".to_owned(),
            id: 1,
            at_ms: 1_000,
            from: "coordinator".to_owned(),
            to: vec!["all".to_owned()],
            text: "not this board".to_owned(),
            done: false,
        });

        assert_eq!(state.swarm.as_ref().expect("the board").post_count(), 0);
    }

    #[test]
    fn a_post_summary_is_its_first_line_and_its_clock_is_utc() {
        let post = PostView {
            at_ms: 1_700_000_000_000,
            ..post(3, "worker", &["coordinator"], "first line\nsecond line")
        };

        assert_eq!(post.summary(), "first line");
        assert_eq!(post.clock(), "22:13:20");
    }

    /// The feed row is plain text, so the markdown a post is written in must not
    /// reach it: the summary headline is `**Swarm finished**`.
    #[test]
    fn a_post_summary_drops_inline_markdown_markers() {
        for (text, expected) in [
            ("**Swarm finished** · 3 posts", "Swarm finished · 3 posts"),
            ("`code` only", "code only"),
            // A lone asterisk and an underscore are text, not markers.
            ("2 * 3 and swarm_hub.rs", "2 * 3 and swarm_hub.rs"),
            ("trailing **", "trailing "),
            ("plain text", "plain text"),
        ] {
            let post = post(1, "dx", &["user"], text);

            assert_eq!(post.summary(), expected, "{text}");
        }
    }

    #[test]
    fn a_member_is_mentioned_when_it_sent_or_was_named_in_a_post() {
        let swarm = SwarmView {
            name: "audit".to_owned(),
            phase: SwarmPhase::Live,
            budget_usd: "5".to_owned(),
            spent_usd: "0".to_owned(),
            posts: vec![
                post(1, "worker", &["all"], "one"),
                post(2, "verifier", &["all"], "two"),
                post(3, "worker", &["all"], "three"),
            ],
            integration_branch: None,
        };

        assert!(swarm.mentions("worker"));
        assert!(!swarm.mentions("soundcheck"));
    }
}
