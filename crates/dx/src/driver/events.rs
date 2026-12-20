//! What the legacy driver publishes, and on which channel.
//!
//! The agent loop and the tools write [`AgentEvent`]s: that stream is the public
//! schema a headless reader sees, so the driver never adds a frontend-only
//! message to it. Its own state — the session on screen, the queue, the pending
//! images, display progress — travels on the separate control channel, which
//! only the TUI's bus carries.
//!
//! Both channels draw their position from one counter on the agent emitter, so a
//! control message is stamped with the place it belongs in the agent stream even
//! though it travels beside it. The forwarder uses that stamp to deliver the two
//! streams as one order. Session-publication transitions travel through the
//! runtime publisher instead, never through this legacy control channel.

use dx_core::event::{AgentEvent, EventEmitter};
use dx_tui::bridge::UiControl;
use tokio::sync::mpsc;

/// One frontend message and its place in the run's stream.
pub(super) type StampedControl = (u64, UiControl);

/// The legacy driver's two publication channels.
///
/// This type remains only until the TUI and headless loops migrate to the
/// session actor (Tasks 6–7); Task 8 deletes it with their forwarder.
#[derive(Clone)]
pub(crate) struct Events {
    agent: EventEmitter,
    control: mpsc::UnboundedSender<StampedControl>,
}

impl std::fmt::Debug for Events {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Events").finish_non_exhaustive()
    }
}

impl Events {
    pub(super) fn new(agent: EventEmitter, control: mpsc::UnboundedSender<StampedControl>) -> Self {
        Self { agent, control }
    }

    /// The public stream itself, for a caller that must hand the emitter to the
    /// agent or to a child.
    pub(crate) fn agent(&self) -> &EventEmitter {
        &self.agent
    }

    /// Publish one public event.
    pub(crate) async fn send(&self, event: AgentEvent) {
        self.agent.send(event).await;
    }

    /// Publish one frontend-only message, stamped with the stream position it
    /// has to keep relative to the agent events around it.
    ///
    /// Legacy control stamping for the unmigrated UI loop; Task 8 deletes it.
    pub(super) fn control(&self, control: UiControl) {
        let seq = self.agent.next_seq();

        let _ = self.control.send((seq, control));
    }
}
