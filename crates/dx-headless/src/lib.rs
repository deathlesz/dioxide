//! Noninteractive session consumer: ordered output, signal handling and exit policy.
pub mod exit;
mod output;
mod run;
pub mod text;

pub use run::{RunInput, run, swarm_command_guidance};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Json,
    Text,
}

#[cfg(test)]
mod headless_exit {
    //! Characterization tests for the headless exit-code contract.
    //!
    //! The codes themselves are documented in `exit.rs`; these tables pin which
    //! outcome of a finished turn produces which code, including the precedence
    //! between a failed write and the turn's own result.

    use dx_core::AgentError;
    use dx_core::agent::{TurnFinish, TurnOutcome};

    use crate::exit;
    use crate::run::headless_exit_code;
    use dx_session::SessionError;

    fn turn(finish: TurnFinish) -> TurnOutcome {
        TurnOutcome { steps: 1, finish }
    }

    #[test]
    fn a_finished_headless_run_maps_to_its_documented_exit_code() {
        let cases = [
            (Ok(turn(TurnFinish::Stop)), None, None, exit::SUCCESS),
            (Ok(turn(TurnFinish::Length)), None, None, exit::SUCCESS),
            (Ok(turn(TurnFinish::MaxSteps)), None, None, exit::SUCCESS),
            (
                Ok(turn(TurnFinish::InputRequired)),
                None,
                None,
                exit::INPUT_REQUIRED,
            ),
            (
                Err(SessionError::Agent(AgentError::Cancelled)),
                None,
                None,
                exit::INTERRUPTED,
            ),
            (
                Err(SessionError::Agent(AgentError::EventSinkClosed)),
                None,
                None,
                exit::FAILURE,
            ),
            (
                Err(SessionError::Storage("disk full".to_owned())),
                None,
                None,
                exit::FAILURE,
            ),
            (
                Ok(turn(TurnFinish::Stop)),
                Some(exit::FAILURE),
                None,
                exit::FAILURE,
            ),
            (
                Ok(turn(TurnFinish::InputRequired)),
                Some(exit::FAILURE),
                None,
                exit::FAILURE,
            ),
        ];

        assert_eq!(
            headless_exit_code(None, Some(exit::USAGE), None, None),
            exit::USAGE
        );
        assert_eq!(
            headless_exit_code(None, Some(exit::USAGE), Some(exit::FAILURE), None),
            exit::FAILURE
        );

        for (outcome, write_error, termination, expected) in cases {
            let described = format!(
                "outcome {outcome:?} with write_error {write_error:?} and termination \
                     {termination:?}"
            );

            assert_eq!(
                headless_exit_code(Some(outcome), None, write_error, termination),
                expected,
                "{described}"
            );
        }

        assert_eq!(
            headless_exit_code(
                Some(Err(SessionError::Agent(AgentError::Cancelled))),
                Some(exit::USAGE),
                Some(exit::FAILURE),
                Some(143),
            ),
            143,
            "a termination signal owns the exit code after graceful cleanup"
        );
    }
}
