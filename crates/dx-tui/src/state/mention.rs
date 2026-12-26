//! How a submitted prompt is addressed: an ordinary prompt, the session's own
//! agent by its board keyword, or a message to a member.
//!
//! A prompt that begins with `@<name>` addresses a swarm member or a group;
//! `@coordinator` is the one address that means the session's own agent.
//! Everything else stays a prompt, and `@` keeps its file-mention meaning: a
//! token that is not shaped like a member name — `@src/main.rs` — is never
//! routed, so the syntax the user already types for paths is untouched.
//!
//! The token is read by [`dx_core::board::leading_address`], the grammar a board
//! mention uses, so `@worker-1, please rebase` addresses `worker-1` here exactly
//! as it notifies it there.
//!
//! Unknown names are refused rather than sent: a prompt that begins with a
//! member-shaped address and reaches nobody must not reach the model instead,
//! because the user was not writing to it.

use dx_core::board::{ALL, COORDINATOR, leading_address};
use dx_core::subagent::ChildStatus;

use crate::bridge::AgentView;

use super::{AppState, MemberView};

/// What a submitted prompt is, once its leading token is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptRoute {
    /// An ordinary prompt for the session's own agent.
    Prompt,
    /// An explicit `@coordinator` address, whose body uses the normal
    /// coordinator submit/steer/queue path.
    Coordinator { text: String },
    /// A message to one member, group, or `all`.
    Member { target: String, text: String },
    /// A name-shaped token that addresses nobody in this session.
    Unknown { token: String },
    /// A member address with nothing after it.
    Empty { target: String },
}

/// What one composer submission addresses.
///
/// Unlike [`route_prompt`], this includes the default a visible member view
/// supplies: plain text in that view belongs to the member on screen, while a
/// typed address still wins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerRoute {
    /// The session's own agent, through its normal submit/steer/queue path.
    Root { text: String },
    /// One member, group, or `all` receives the text.
    Member { target: String, text: String },
    /// The typed address names no member; the draft stays.
    Unknown { token: String },
    /// The typed address has no body; the draft stays.
    Empty { target: String },
    /// The viewed member is no longer on the roster; the draft stays.
    Stale { target: String },
}

/// Where a `/skill:<name>` command currently targets.
///
/// A viewed member is the destination while it is a live member of the
/// session; a removed or failed viewed member is stale and must refuse instead
/// of falling back to the root catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillTarget {
    Root,
    Member { id: String, name: String },
    Stale { target: String },
}

/// Read the skill destination for the current composer view.
pub fn skill_target(members: &[AgentView], viewed: Option<&MemberView>) -> SkillTarget {
    let Some(member) = viewed else {
        return SkillTarget::Root;
    };

    match members.iter().find(|view| view.id == member.agent) {
        Some(view)
            if view.status != dx_core::subagent::ChildStatus::Removed
                && view.status != dx_core::subagent::ChildStatus::Failed =>
        {
            SkillTarget::Member {
                id: view.id.clone(),
                name: member.name.clone(),
            }
        }
        _ => SkillTarget::Stale {
            target: member.name.clone(),
        },
    }
}

impl AppState {
    /// Where the slash skill command currently targets.
    pub(crate) fn skill_target(&self) -> SkillTarget {
        skill_target(&self.agents.views, self.member.as_ref())
    }
}

/// Read one submitted prompt.
///
/// `members` is the roster the composer can address, and `swarm_live` says
/// whether `@all` means anything: it does not while no swarm is running, so the
/// same word is an ordinary prompt then.
pub fn route_prompt(input: &str, members: &[AgentView], swarm_live: bool) -> PromptRoute {
    let input = input.trim_start();
    // A token that cannot be a member name is a file mention, whatever the
    // roster holds: `@src/main.rs` keeps its meaning.
    let Some((token, rest)) = leading_address(input) else {
        return PromptRoute::Prompt;
    };

    // A token that runs on into a path is that path and not an address, even
    // when it spells the coordinator keyword: `@coordinator.md` is a file.
    if rest.starts_with(['/', '.']) {
        return PromptRoute::Prompt;
    }

    let text = rest.trim();

    // The coordinator keyword means the session's own agent everywhere, swarm
    // or not. It is never a board post and never wakes a member named in the
    // body.
    if token == COORDINATOR {
        return match text.is_empty() {
            true => PromptRoute::Empty {
                target: token.to_owned(),
            },
            false => PromptRoute::Coordinator {
                text: text.to_owned(),
            },
        };
    }

    let addressed = (swarm_live && token == ALL)
        || members.iter().any(|member| {
            member.id == token
                || member.name.as_deref() == Some(token)
                || member.group.as_deref() == Some(token)
        });

    if !addressed {
        // Without any member to address there is no member syntax at all, so the
        // prompt is the user's own (an `@` in ordinary prose or an unfinished
        // path). Once agents exist, a name-shaped token that matches nothing is
        // a mistake worth reporting.
        return match swarm_live || !members.is_empty() {
            true => PromptRoute::Unknown {
                token: token.to_owned(),
            },
            false => PromptRoute::Prompt,
        };
    }

    if text.is_empty() {
        return PromptRoute::Empty {
            target: token.to_owned(),
        };
    }

    PromptRoute::Member {
        target: token.to_owned(),
        text: text.to_owned(),
    }
}

/// Read one composer submission, including the destination a viewed member gives
/// plain text.
///
/// `viewed` is the member whose conversation replaced the transcript. Its
/// visible target is the default for text without a leading address; an explicit
/// address still wins, and a member that cannot receive the text refuses it
/// rather than falling through to the coordinator. `active_swarm` is the name of
/// the swarm on screen, not merely a flag: a failed member of this swarm is a
/// successful board publication target, while a failed plain child is not.
/// Slash commands stay commands: they never become a member message.
pub fn route_composer(
    input: &str,
    members: &[AgentView],
    active_swarm: Option<&str>,
    viewed: Option<&MemberView>,
) -> ComposerRoute {
    let text = input.trim();

    if text.is_empty() || text.starts_with('/') {
        return ComposerRoute::Root {
            text: input.to_owned(),
        };
    }

    match route_prompt(input, members, active_swarm.is_some()) {
        PromptRoute::Prompt => match viewed {
            Some(member)
                if members.iter().any(|view| {
                    view.id == member.agent && default_delivery_allowed(view, active_swarm)
                }) =>
            {
                ComposerRoute::Member {
                    target: member.name.clone(),
                    text: text.to_owned(),
                }
            }
            Some(member) => ComposerRoute::Stale {
                target: member.name.clone(),
            },
            None => match inline_member_target(text, members, active_swarm) {
                Some(target) => ComposerRoute::Member {
                    target,
                    text: text.to_owned(),
                },
                None => ComposerRoute::Root {
                    text: input.to_owned(),
                },
            },
        },
        PromptRoute::Coordinator { text } => ComposerRoute::Root { text },
        PromptRoute::Member { target, text } => {
            if member_delivery_allowed(&target, members, active_swarm) {
                ComposerRoute::Member { target, text }
            } else {
                ComposerRoute::Stale { target }
            }
        }
        PromptRoute::Unknown { token } => ComposerRoute::Unknown { token },
        PromptRoute::Empty { target } => ComposerRoute::Empty { target },
    }
}

/// Whether the visible member's default route can deliver.
///
/// A failed member of the active swarm is addressed through the board, and the
/// publication succeeds even when waking that member fails. A failed plain child
/// has no such publication and the registry refuses its wake, so the draft must
/// stay. A removed member is stale in both cases.
fn default_delivery_allowed(view: &AgentView, active_swarm: Option<&str>) -> bool {
    if view.status.is_removed() {
        return false;
    }

    view.status != ChildStatus::Failed || in_active_swarm(view, active_swarm)
}

/// The first inline mention that addresses a live member of the active swarm.
fn inline_member_target(
    text: &str,
    members: &[AgentView],
    active_swarm: Option<&str>,
) -> Option<String> {
    active_swarm?;
    dx_core::board::mentions(text)
        .into_iter()
        .find(|token| member_delivery_allowed(token, members, active_swarm))
}

/// Whether the target is an address of the active swarm, which makes the send a
/// board publication before any wake is attempted.
fn board_addresses(target: &str, members: &[AgentView], active_swarm: Option<&str>) -> bool {
    let Some(swarm) = active_swarm else {
        return false;
    };

    if target == ALL {
        return true;
    }

    members.iter().any(|view| {
        in_active_swarm(view, Some(swarm))
            && (view.id == target
                || view.name.as_deref() == Some(target)
                || view.group.as_deref() == Some(target))
    })
}

/// The view is a live member of the swarm on screen.
fn in_active_swarm(view: &AgentView, active_swarm: Option<&str>) -> bool {
    active_swarm.is_some_and(|swarm| view.swarm.as_deref() == Some(swarm))
        && !view.status.is_removed()
}

/// Whether a direct wake would reach at least one member.
///
/// The registry resolves an id before names and names before groups, all with
/// removed members excluded, and a failed member is the one status whose wake it
/// refuses. A target that resolves only to failed members would otherwise consume
/// the draft and draw no card.
fn member_delivery_allowed(
    target: &str,
    members: &[AgentView],
    active_swarm: Option<&str>,
) -> bool {
    if board_addresses(target, members, active_swarm) {
        return true;
    }

    let by_id = members
        .iter()
        .find(|view| view.id == target && !view.status.is_removed());

    let resolved = match by_id {
        Some(view) => vec![view],
        None => {
            let named = members
                .iter()
                .filter(|view| view.name.as_deref() == Some(target) && !view.status.is_removed())
                .collect::<Vec<_>>();

            if named.is_empty() {
                members
                    .iter()
                    .filter(|view| {
                        view.group.as_deref() == Some(target) && !view.status.is_removed()
                    })
                    .collect()
            } else {
                named
            }
        }
    };

    resolved
        .iter()
        .any(|view| view.status != ChildStatus::Failed)
}

#[cfg(test)]
mod tests {
    use dx_core::subagent::ChildStatus;

    use super::{ComposerRoute, MemberView, PromptRoute, route_composer, route_prompt};
    use crate::bridge::AgentView;

    fn member(id: &str, name: Option<&str>, group: Option<&str>) -> AgentView {
        AgentView {
            id: id.to_owned(),
            name: name.map(str::to_owned),
            group: group.map(str::to_owned),
            role: "general".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 0,
            queued: false,
            status: ChildStatus::Sleeping,
            elapsed_ms: 0,
            steps: 0,
            swarm: Some("audit".to_owned()),
            worktree: None,
            branch: None,
            report: None,
        }
    }

    fn roster() -> Vec<AgentView> {
        vec![
            member("a1", Some("parser"), Some("worker")),
            member("a2", Some("worker-2"), Some("worker")),
            member("a3", None, None),
        ]
    }

    fn route(input: &str, swarm_live: bool) -> PromptRoute {
        route_prompt(input, &roster(), swarm_live)
    }

    fn sent(input: &str, swarm_live: bool) -> Option<(String, String)> {
        match route(input, swarm_live) {
            PromptRoute::Member { target, text } => Some((target, text)),
            _ => None,
        }
    }

    #[test]
    fn a_prompt_without_an_address_is_the_sessions_own() {
        for input in [
            "fix the parser",
            "ask @parser about it",
            "@",
            "@ ",
            "@ src/main.rs",
        ] {
            assert_eq!(route(input, true), PromptRoute::Prompt, "{input}");
        }
    }

    #[test]
    fn a_name_a_member_answers_to_is_a_member_message() {
        assert_eq!(
            sent("@parser check the loader", true),
            Some(("parser".to_owned(), "check the loader".to_owned()))
        );
        // The id and the group are addresses too.
        assert_eq!(
            sent("@a3 reread the brief", false),
            Some(("a3".to_owned(), "reread the brief".to_owned()))
        );
        assert_eq!(
            sent("@worker land both", false),
            Some(("worker".to_owned(), "land both".to_owned()))
        );
        // A message may be several lines; every one of them is kept.
        assert_eq!(
            sent("@parser first\nsecond", false),
            Some(("parser".to_owned(), "first\nsecond".to_owned()))
        );
    }

    /// Only a token a member could actually be named is intercepted. A prompt
    /// that merely starts with an `@` word — a file mention, a TODO, a filename —
    /// stays the user's own, even while agents exist.
    #[test]
    fn a_token_that_cannot_name_a_member_stays_an_ordinary_prompt() {
        for input in [
            "@src/main.rs read this",
            "@docs/design.md",
            "@v1.2 review it",
            "@/tmp/x",
            "@TODO finish the parser",
            "@Makefile",
            "@UPPER-CASE name",
            "@this-name-is-longer-than-twenty-four-bytes read it",
        ] {
            assert_eq!(route(input, true), PromptRoute::Prompt, "{input}");
        }

        // The cap and the shape are one rule: a name at the limit is an address,
        // one byte past it is prose.
        let longest = format!("a{}", "b".repeat(23));

        assert_eq!(longest.len(), 24);
        assert_eq!(
            route_prompt(&format!("@{longest} check the loader"), &roster(), false),
            PromptRoute::Unknown {
                token: longest.clone()
            },
            "a name-shaped token at the limit is an address that misses"
        );
    }

    /// The address is read with the board's grammar, so what the composer
    /// delivers to a member is what the same words would notify on the board.
    #[test]
    fn the_address_is_read_with_the_grammar_the_board_uses() {
        assert_eq!(
            sent("@parser, check the loader", false),
            Some(("parser".to_owned(), "check the loader".to_owned()))
        );
        assert_eq!(
            sent("@worker-2: rebase", false),
            Some(("worker-2".to_owned(), "rebase".to_owned()))
        );

        // A word that runs on past the token is prose here as it is there.
        assert_eq!(route("@allé stand down", true), PromptRoute::Prompt);
        assert_eq!(route("@parserX check", true), PromptRoute::Prompt);
    }

    #[test]
    fn all_addresses_the_swarm_only_while_one_is_live() {
        assert_eq!(
            sent("@all stand down", true),
            Some(("all".to_owned(), "stand down".to_owned()))
        );
        // Without a live swarm `@all` names nobody, so it is a mistake the user
        // is told about, not a prompt for the model.
        assert_eq!(
            route("@all stand down", false),
            PromptRoute::Unknown {
                token: "all".to_owned()
            }
        );
    }

    #[test]
    fn an_unknown_name_is_refused_once_anything_could_be_addressed() {
        assert_eq!(
            route("@nobody look here", true),
            PromptRoute::Unknown {
                token: "nobody".to_owned()
            }
        );
        assert_eq!(
            route("@nobody look here", false),
            PromptRoute::Unknown {
                token: "nobody".to_owned()
            },
            "agents exist, so a name-shaped token is an address that misses"
        );

        // With no member and no swarm there is nothing to mistype.
        assert_eq!(
            route_prompt("@nobody look here", &[], false),
            PromptRoute::Prompt
        );
    }

    #[test]
    fn an_address_with_no_text_is_not_sent() {
        assert_eq!(
            route("@parser", true),
            PromptRoute::Empty {
                target: "parser".to_owned()
            }
        );
        assert_eq!(
            route("@parser    ", true),
            PromptRoute::Empty {
                target: "parser".to_owned()
            }
        );
    }

    /// `@coordinator` is the one address for the session's own agent. It works
    /// with or without a swarm, and a path that merely starts with the word
    /// keeps its file-mention meaning.
    #[test]
    fn an_explicit_coordinator_address_uses_the_root_path() {
        assert_eq!(
            route("@coordinator take this", false),
            PromptRoute::Coordinator {
                text: "take this".to_owned()
            }
        );
        assert_eq!(
            route("@coordinator", false),
            PromptRoute::Empty {
                target: "coordinator".to_owned()
            }
        );
        assert_eq!(
            route("@coordinator.md read this", true),
            PromptRoute::Prompt
        );
        assert_eq!(route("@coordinator/notes", true), PromptRoute::Prompt);
    }

    fn viewed(agent: &str, name: &str) -> MemberView {
        let mut member = MemberView::default();
        member.agent = agent.to_owned();
        member.name = name.to_owned();
        member
    }

    #[test]
    fn inline_member_mentions_route_without_capturing_prose_or_files() {
        let members = roster();

        assert_eq!(
            route_composer("please @worker-2 rebase", &members, Some("audit"), None),
            ComposerRoute::Member {
                target: "worker-2".to_owned(),
                text: "please @worker-2 rebase".to_owned()
            }
        );
        for preserved in [
            "see `@worker-2` and @src/main.rs",
            "ask @nobody about it",
            "@worker-2.md is in a file",
        ] {
            assert_eq!(
                route_composer(preserved, &members, Some("audit"), None),
                ComposerRoute::Root {
                    text: preserved.to_owned()
                },
                "{preserved}"
            );
        }
        assert_eq!(
            route_composer("please @worker-2 rebase", &members, None, None),
            ComposerRoute::Root {
                text: "please @worker-2 rebase".to_owned()
            },
            "without a swarm an inline mention stays an ordinary prompt"
        );

        let viewed = viewed("a1", "parser");
        assert_eq!(
            route_composer(
                "please @worker-2 check",
                &members,
                Some("audit"),
                Some(&viewed)
            ),
            ComposerRoute::Member {
                target: "parser".to_owned(),
                text: "please @worker-2 check".to_owned()
            }
        );
        assert_eq!(
            route_composer("@worker-2 rebase", &members, Some("audit"), Some(&viewed)),
            ComposerRoute::Member {
                target: "worker-2".to_owned(),
                text: "rebase".to_owned()
            }
        );
    }

    /// The member on screen is the default destination for plain text, an
    /// explicit address overrides it, and a stale view refuses instead of
    /// falling through to the session's own agent.
    #[test]
    fn a_viewed_member_is_the_default_destination_for_plain_text() {
        let member = viewed("a1", "parser");

        assert_eq!(
            route_composer("check the loader", &roster(), None, Some(&member)),
            ComposerRoute::Member {
                target: "parser".to_owned(),
                text: "check the loader".to_owned()
            }
        );
        assert_eq!(
            route_composer("@worker-2 rebase", &roster(), None, Some(&member)),
            ComposerRoute::Member {
                target: "worker-2".to_owned(),
                text: "rebase".to_owned()
            }
        );
        assert_eq!(
            route_composer("@coordinator take this", &roster(), None, Some(&member)),
            ComposerRoute::Root {
                text: "take this".to_owned()
            }
        );
        assert_eq!(
            route_composer("@src/main.rs read this", &roster(), None, Some(&member)),
            ComposerRoute::Member {
                target: "parser".to_owned(),
                text: "@src/main.rs read this".to_owned()
            }
        );

        let mut remaining = roster();
        remaining.retain(|view| view.id != "a1");

        assert_eq!(
            route_composer("check the loader", &remaining, None, Some(&member)),
            ComposerRoute::Stale {
                target: "parser".to_owned()
            }
        );
    }

    /// A failed member of the active swarm still has the board-publication path:
    /// the post succeeds and the wake failure is only reported. A failed plain
    /// child, or a failed member of another swarm, has only the direct wake the
    /// registry refuses, so routing keeps the draft instead.
    #[test]
    fn a_failed_member_is_stale_only_without_an_active_swarm_membership() {
        let member = viewed("a1", "parser");
        let mut members = roster();

        members[0].status = ChildStatus::Failed;
        members[1].status = ChildStatus::Failed;

        assert_eq!(
            route_composer("check the loader", &members, Some("audit"), Some(&member)),
            ComposerRoute::Member {
                target: "parser".to_owned(),
                text: "check the loader".to_owned()
            },
            "a failed member of the active swarm was refused before publication"
        );
        assert_eq!(
            route_composer("@worker-2 rebase", &members, Some("audit"), Some(&member)),
            ComposerRoute::Member {
                target: "worker-2".to_owned(),
                text: "rebase".to_owned()
            }
        );
        assert_eq!(
            route_composer("@all stand down", &members, Some("audit"), Some(&member)),
            ComposerRoute::Member {
                target: "all".to_owned(),
                text: "stand down".to_owned()
            }
        );

        // The same failed member belongs to the previous swarm, not the active
        // one: the board cannot address it, and its direct wake is refused.
        members[0].swarm = Some("previous".to_owned());

        assert_eq!(
            route_composer("check the loader", &members, Some("audit"), Some(&member)),
            ComposerRoute::Stale {
                target: "parser".to_owned()
            }
        );
        assert_eq!(
            route_composer(
                "@parser check the loader",
                &members,
                Some("audit"),
                Some(&member)
            ),
            ComposerRoute::Stale {
                target: "parser".to_owned()
            }
        );

        // A plain failed child has no publication route at all.
        members[0].swarm = None;

        assert_eq!(
            route_composer("check the loader", &members, None, Some(&member)),
            ComposerRoute::Stale {
                target: "parser".to_owned()
            }
        );
        assert_eq!(
            route_composer("@parser check the loader", &members, None, Some(&member)),
            ComposerRoute::Stale {
                target: "parser".to_owned()
            }
        );

        // One wakeable member in a directly addressed group is enough: the send
        // still delivers to it, and the failed one is reported by the driver.
        members[1].status = ChildStatus::Sleeping;

        assert_eq!(
            route_composer("@worker land both", &members, None, Some(&member)),
            ComposerRoute::Member {
                target: "worker".to_owned(),
                text: "land both".to_owned()
            }
        );
    }
}
