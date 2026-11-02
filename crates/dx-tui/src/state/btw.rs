use crate::bridge::{BtwRequestId, BtwUpdate};

use super::{AppState, BtwPanel};

/// The `/btw` side answer, when one is open. Never a transcript entry.
#[derive(Debug, Clone, Default)]
pub(crate) struct Btw {
    pub(crate) panel: Option<BtwPanel>,
    pub(crate) last_id: BtwRequestId,
}

impl AppState {
    /// Open a side panel for `question`, streaming.
    pub fn open_btw(&mut self, question: &str) -> BtwRequestId {
        self.btw.last_id = self
            .btw
            .last_id
            .checked_add(1)
            .expect("side request IDs exhausted");
        self.btw.panel = Some(BtwPanel {
            id: self.btw.last_id,
            question: question.to_owned(),
            answer: String::new(),
            streaming: true,
            error: None,
        });

        self.btw.last_id
    }

    /// Drop late updates for a dismissed or replaced panel.
    pub fn apply_btw(&mut self, update: BtwUpdate) {
        let Some(panel) = self
            .btw
            .panel
            .as_mut()
            .filter(|panel| panel.id == update.id())
        else {
            return;
        };

        match update {
            BtwUpdate::Delta { answer, .. } => {
                panel.answer = answer;
                panel.streaming = true;
            }
            BtwUpdate::Finished { answer, .. } => {
                panel.answer = answer;
                panel.streaming = false;
            }
            BtwUpdate::Failed { message, .. } => {
                panel.streaming = false;
                panel.error = Some(message);
            }
        }
    }

    /// Close the side panel, if one is open.
    pub fn close_btw(&mut self) {
        self.btw.panel = None;
    }
}
