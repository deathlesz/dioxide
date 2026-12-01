//! How a submitted prompt is addressed: an ordinary prompt, or a message to a
//! member.
//!
//! A prompt that begins with `@<name>` addresses a swarm member or a group.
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

use dx_core::board::{ALL, leading_address};

use crate::bridge::AgentView;

/// What a submitted prompt is, once its leading token is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptRoute {
    /// An ordinary prompt for the session's own agent.
    Prompt,
    /// A message to one member, group, or `all`.
    Member { target: String, text: String },
    /// A name-shaped token that addresses nobody in this session.
    Unknown { token: String },
    /// A member address with nothing after it.
    Empty { target: String },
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

    let addressed = (swarm_live && token == ALL)
        || members.iter().any(|member| {
            member.id == token
                || member.name.as_deref() == Some(token)
                || member.group.as_deref() == Some(token)
        });

    // A token nobody answers to that runs on into a path is that path and not a
    // mistyped name: `@src/main.rs` is a file mention, `@nobody look` a mistake.
    if !addressed && rest.starts_with(['/', '.']) {
        return PromptRoute::Prompt;
    }

    let text = rest.trim();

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

#[cfg(test)]
mod tests {
    use dx_core::subagent::ChildStatus;

    use super::{PromptRoute, route_prompt};
    use crate::bridge::AgentView;

    fn member(id: &str, name: Option<&str>, group: Option<&str>) -> AgentView {
        AgentView {
            id: id.to_owned(),
            name: name.map(str::to_owned),
            group: group.map(str::to_owned),
            role: "general".to_owned(),
            model: "vendor/model".to_owned(),
            turns: 0,
            queued: false,
            status: ChildStatus::Sleeping,
            elapsed_ms: 0,
            steps: 0,
            swarm: true,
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
}
