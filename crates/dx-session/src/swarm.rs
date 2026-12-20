//! The shared `/swarm` command grammar.
//!
//! The terminal interface and `dx run` parse a `/swarm` argument through the
//! same [`parse_swarm`], so the frontends cannot disagree about it. What each
//! frontend does with the result stays at its own call site.

/// What `/swarm` asked the session to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwarmCommand {
    /// Start a swarm for this task, which submits the coordinator's turn. The
    /// budget is the dollar amount `/swarm --budget <usd>` named, or the
    /// configured one when the user gave none.
    Start {
        task: String,
        budget_usd: Option<String>,
    },
    /// Show the board. Drawn by the frontend from state it holds.
    Board,
    /// Raise the swarm's budget, as a dollar amount.
    Budget { usd: String },
    /// Finish the swarm: pause its members and keep everything they made.
    Finish,
    /// Report the swarm. Drawn by the frontend from state it holds.
    Status,
}

/// What one `/swarm` argument asks for.
///
/// The grammar is the specification's: `/swarm [--budget <usd>] <task>` starts a
/// swarm, and `board`, `budget <usd>`, `finish`, and `status` are subcommands.
/// A bare task is the common case, so the first word names a subcommand only
/// when it is one; `start` stays an accepted alias. The board and the status
/// report need nothing from the session runtime, but they are parsed here with
/// the rest so the command has one grammar and one usage line.
pub fn parse_swarm(argument: &str) -> Result<SwarmCommand, String> {
    const USAGE: &str =
        "usage: /swarm [--budget <usd>] <task> | /swarm <board|budget <usd>|finish|status>";

    let argument = argument.trim();

    if argument.is_empty() {
        return Ok(SwarmCommand::Board);
    }

    let (action, rest) = argument
        .split_once(char::is_whitespace)
        .map(|(action, rest)| (action, rest.trim()))
        .unwrap_or((argument, ""));

    let no_argument = || match rest.is_empty() {
        true => Ok(()),
        false => Err(format!("/swarm {action} takes no argument; {USAGE}")),
    };

    match action {
        "board" => no_argument().map(|()| SwarmCommand::Board),
        "budget" if rest.is_empty() => Err("usage: /swarm budget <usd>".to_owned()),
        "budget" => Ok(SwarmCommand::Budget {
            usd: rest.to_owned(),
        }),
        "finish" => no_argument().map(|()| SwarmCommand::Finish),
        "status" => no_argument().map(|()| SwarmCommand::Status),
        "start" => start_command(rest),
        // Anything else is a task: `/swarm audit the parser` is the documented
        // form, and a task is never mistaken for a subcommand.
        _ => start_command(argument),
    }
}

/// The `[--budget <usd>] <task>` part of `/swarm`.
fn start_command(argument: &str) -> Result<SwarmCommand, String> {
    const USAGE: &str = "usage: /swarm [--budget <usd>] <task>";

    let (budget_usd, task) = match argument.strip_prefix("--budget") {
        Some(rest) if rest.is_empty() || rest.starts_with(char::is_whitespace) => {
            let rest = rest.trim_start();

            if rest.is_empty() {
                return Err(USAGE.to_owned());
            }

            let (amount, task) = rest
                .split_once(char::is_whitespace)
                .map(|(amount, task)| (amount, task.trim()))
                .unwrap_or((rest, ""));

            (Some(amount.to_owned()), task.to_owned())
        }
        _ => (None, argument.trim().to_owned()),
    };

    match task.is_empty() {
        true => Err(USAGE.to_owned()),
        false => Ok(SwarmCommand::Start { task, budget_usd }),
    }
}

#[cfg(test)]
mod tests {
    use super::{SwarmCommand, parse_swarm};

    #[test]
    fn shared_swarm_parse() {
        let start = |task: &str| SwarmCommand::Start {
            task: task.to_owned(),
            budget_usd: None,
        };
        let budgeted = |task: &str, usd: &str| SwarmCommand::Start {
            task: task.to_owned(),
            budget_usd: Some(usd.to_owned()),
        };

        // The specification's grammar: a bare task starts a swarm.
        let cases = [
            ("audit the parser", Ok(start("audit the parser"))),
            ("  audit the parser  ", Ok(start("audit the parser"))),
            ("Fix the Auth Flow", Ok(start("Fix the Auth Flow"))),
            ("start audit the parser", Ok(start("audit the parser"))),
            ("start   spaced   task  ", Ok(start("spaced   task"))),
            ("--budget 2.50 audit it", Ok(budgeted("audit it", "2.50"))),
            (
                "start --budget 2.50 audit it",
                Ok(budgeted("audit it", "2.50")),
            ),
            ("", Ok(SwarmCommand::Board)),
            ("board", Ok(SwarmCommand::Board)),
            (
                "budget 2.50",
                Ok(SwarmCommand::Budget {
                    usd: "2.50".to_owned(),
                }),
            ),
            ("finish", Ok(SwarmCommand::Finish)),
            ("status", Ok(SwarmCommand::Status)),
        ];

        for (argument, expected) in cases {
            assert_eq!(parse_swarm(argument), expected, "{argument}");
        }

        for (argument, expected) in [
            ("start", "usage: /swarm [--budget <usd>] <task>"),
            ("--budget", "usage: /swarm [--budget <usd>] <task>"),
            ("--budget 3", "usage: /swarm [--budget <usd>] <task>"),
            ("--budget 3 ", "usage: /swarm [--budget <usd>] <task>"),
            ("budget", "usage: /swarm budget <usd>"),
            ("board now", "takes no argument"),
            ("finish later", "takes no argument"),
            ("status please", "takes no argument"),
        ] {
            let error = parse_swarm(argument).expect_err(argument);

            assert!(error.contains(expected), "{argument}: {error}");
        }

        // A first word that is a subcommand is one: a task spelled with it is
        // told which argument the subcommand takes rather than started.
        let error = parse_swarm("status of the parsers please").expect_err("not a task");

        assert!(error.contains("takes no argument"), "{error}");
    }
}
