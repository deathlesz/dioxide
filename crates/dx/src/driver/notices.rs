//! Injecting queued notices, shared by the legacy driver and the session actor.

use dx_core::event::AgentEvent;
use dx_core::notice::{Notice, ProcessNotice};
use dx_core::subagent::AgentNotice;

use crate::compose::Session;

/// Which queued notices this delivery includes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NoticeScope {
    pub(crate) agents: bool,
    pub(crate) process: bool,
}

impl NoticeScope {
    pub(crate) const ALL: Self = Self {
        agents: true,
        process: true,
    };
}

/// The original drained sources double as delivery receipts. Only the
/// committed prefix survives a failure. No second queue of events is needed.
#[derive(Default)]
pub(crate) struct Delivery {
    agents: Vec<AgentNotice>,
    processes: Vec<ProcessNotice>,
    board: bool,
    error: Option<String>,
}

impl Delivery {
    pub(crate) fn result(&self) -> Result<bool, ()> {
        if self.error.is_some() {
            Err(())
        } else {
            Ok(self.board || !self.agents.is_empty() || !self.processes.is_empty())
        }
    }

    pub(crate) fn events(self) -> impl Iterator<Item = AgentEvent> {
        self.agents
            .into_iter()
            .map(|notice| AgentEvent::AgentNoticeDelivered {
                agent: notice.report.agent.to_string(),
            })
            .chain(
                self.processes
                    .into_iter()
                    .map(|notice| AgentEvent::ProcessNoticeDelivered {
                        process_id: notice.process_id,
                    }),
            )
            .chain(self.error.map(|message| AgentEvent::Error { message }))
    }
}

/// Fold reports, board posts and unclaimed exits into the conversation in
/// order. A failed report or exit remains readable with the status tools.
pub(crate) async fn deliver_pending(
    session: &mut Session,
    process_notices: &mut Vec<ProcessNotice>,
    scope: NoticeScope,
) -> Delivery {
    let mut delivery = Delivery::default();
    if scope.agents
        && let Some(state) = &session.agents
    {
        delivery.agents = state
            .registry
            .notices_for(&dx_core::AgentId::root())
            .drain();
        for (index, notice) in delivery.agents.iter().enumerate() {
            if let Err(error) = session
                .agent
                .record_notice(
                    &Notice::Agent(Box::new(notice.clone())),
                    &mut session.conversation,
                )
                .await
            {
                delivery.agents.truncate(index);
                delivery.error = Some(format!("could not deliver an agent report: {error}"));
                return delivery;
            }
        }

        match super::swarm::record_board_notices(session).await {
            Ok(count) => delivery.board = count != 0,
            Err(error) => {
                delivery.error = Some(format!("could not deliver a board post: {error}"));
                return delivery;
            }
        }
    }

    if scope.process {
        delivery.processes = std::mem::take(process_notices);
        let mut committed = 0;
        for index in 0..delivery.processes.len() {
            let notice = &delivery.processes[index];
            // process_wait can claim an exit after it enters the queue.
            if session.processes.notice_claimed(&notice.process_id) {
                continue;
            }
            if let Err(error) = session
                .agent
                .record_notice(&Notice::Process(notice.clone()), &mut session.conversation)
                .await
            {
                delivery.error = Some(format!("could not deliver a process notice: {error}"));
                break;
            }
            delivery.processes.swap(index, committed);
            committed += 1;
        }
        delivery.processes.truncate(committed);
    }
    delivery
}
