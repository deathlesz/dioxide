//! Pending input: the prompt queue and the images the next prompt carries.
//!
//! Both belong to the session and are replaced together when the session
//! changes, so one module owns the journaled queue operations, the attachment
//! intake, and the events that keep the tray and the queue panel honest.

use std::collections::VecDeque;
use std::sync::Arc;

use dx_core::content::ImageInput;
use dx_core::event::AgentEvent;
use dx_tui::bridge::UiControl;
use dx_tui::clipboard::{ClipboardImageSource, SystemClipboard};

use super::Runtime;
use super::events::Events;
use super::frontend::emit_attachment;
use crate::compose::Session;
use crate::images;
use crate::session::{QueuedInput, SessionJournal};
use crate::state::StatePaths;

/// Follow-ups waiting for the turn boundary, oldest first.
pub(super) struct Queue {
    items: VecDeque<QueuedInput>,
    /// Set when the session cannot safely start another turn, so the queue is
    /// held instead of consumed.
    paused: bool,
}

impl Queue {
    pub(super) fn new(items: Vec<QueuedInput>, paused: bool) -> Self {
        Self {
            items: items.into(),
            paused,
        }
    }

    /// What the queue panel shows.
    pub(super) fn texts(&self) -> Vec<String> {
        self.items.iter().map(|item| item.text.clone()).collect()
    }

    pub(super) fn emit(&self, events: &Events) {
        events.control(UiControl::QueueUpdated {
            items: self.texts(),
            paused: self.paused,
        });
    }

    /// The next item a turn may start with, unless the queue is held.
    pub(super) fn next(&self) -> Option<QueuedInput> {
        if self.paused {
            return None;
        }

        self.items.front().cloned()
    }

    pub(super) fn push_back(&mut self, item: QueuedInput) {
        self.items.push_back(item);
    }

    pub(super) fn push_front(&mut self, item: QueuedInput) {
        self.items.push_front(item);
    }

    pub(super) fn pop_front(&mut self) {
        self.items.pop_front();
    }

    pub(super) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(super) fn reset(&mut self, items: Vec<QueuedInput>, paused: bool) {
        self.items = items.into();
        self.paused = paused;
    }

    pub(super) fn pause(&mut self) {
        self.paused = true;
    }

    pub(super) fn unpause(&mut self) {
        self.paused = false;
    }

    /// Take every queued follow-up out for a retraction.
    pub(super) fn drain_texts(&mut self) -> Vec<String> {
        self.paused = false;

        self.items.drain(..).map(|item| item.text).collect()
    }

    /// Journal a follow-up and hold it for the next turn boundary.
    pub(super) async fn add(
        &mut self,
        text: String,
        journal: &Option<Arc<SessionJournal>>,
        events: &Events,
    ) {
        let id = uuid::Uuid::new_v4().to_string();
        if let Some(journal) = journal
            && let Err(error) = journal.queue_add(id.clone(), text.clone()).await
        {
            events.send(AgentEvent::Error {
                message: format!("could not record the queued follow-up: {error}"),
            });

            return;
        }

        self.push_back(QueuedInput { id, text });
        self.emit(events);
    }
}

/// Images that will ride the next submitted prompt.
pub(super) struct Attachments {
    pending: Vec<ImageInput>,
    max_encoded_bytes: usize,
}

impl Attachments {
    pub(super) fn new(max_encoded_bytes: usize) -> Self {
        Self {
            pending: Vec::new(),
            max_encoded_bytes,
        }
    }

    pub(super) fn images(&self) -> &[ImageInput] {
        &self.pending
    }

    pub(super) fn take(&mut self) -> Vec<ImageInput> {
        std::mem::take(&mut self.pending)
    }

    pub(super) fn clear(&mut self) {
        self.pending.clear();
    }

    /// Show the images a resumed session had already attached.
    pub(super) fn restore(&mut self, attachments: Vec<ImageInput>, events: &Events) {
        self.pending = attachments;
        for image in &self.pending {
            emit_attachment(events, image);
        }
    }

    /// Store one attachment in the session's image directory.
    async fn attach(
        &mut self,
        paths: &StatePaths,
        path: Option<String>,
        bytes: Option<Vec<u8>>,
        media_type: Option<String>,
        journal: &Option<Arc<SessionJournal>>,
        events: &Events,
    ) {
        let Some(journal) = journal else {
            events.send(AgentEvent::Warning {
                message: "attachments require a saved session".to_owned(),
            });

            return;
        };

        let result = match (path, bytes) {
            (Some(path), _) => images::attach_path(
                paths,
                journal.id(),
                std::path::Path::new(&path),
                self.max_encoded_bytes,
            ),
            (None, Some(bytes)) => images::attach_bytes(
                paths,
                journal.id(),
                &bytes,
                media_type.as_deref(),
                self.max_encoded_bytes,
            ),
            (None, None) => Err("no image data was provided".to_owned()),
        };

        match result {
            Ok(image) => {
                if let Err(error) = journal.record_attachment(image.clone()).await {
                    events.send(AgentEvent::Error {
                        message: format!("could not record the attachment: {error}"),
                    });

                    return;
                }

                events.control(UiControl::AttachmentAdded {
                    path: image.path.display().to_string(),
                    media_type: image.media_type.clone(),
                    width: image.width,
                    height: image.height,
                    bytes: image.bytes,
                });
                self.pending.push(image);
            }
            Err(error) => {
                events.send(AgentEvent::Warning { message: error });
            }
        }
    }

    /// Read one clipboard image and attach it.
    ///
    /// A clipboard that simply holds no image is silent; a missing backend or a
    /// helper failure still warns. Both command paths call this so their behavior
    /// cannot drift. The helper is bounded by the same encoded-size limit the
    /// attachment validation enforces, so an oversized paste is refused at the
    /// clipboard instead of being buffered first.
    async fn paste(
        &mut self,
        paths: &StatePaths,
        journal: &Option<Arc<SessionJournal>>,
        events: &Events,
    ) {
        let limit = self.max_encoded_bytes;

        match tokio::task::spawn_blocking(move || SystemClipboard.read_image(limit)).await {
            Ok(Ok(image)) => {
                self.attach(
                    paths,
                    None,
                    Some(image.bytes),
                    Some(image.media_type),
                    journal,
                    events,
                )
                .await;
            }
            Ok(Err(error)) => {
                if !error.is_silent() {
                    events.send(AgentEvent::Warning {
                        message: error.to_string(),
                    });
                }
            }
            Err(error) => {
                events.send(AgentEvent::Warning {
                    message: format!("clipboard task failed: {error}"),
                });
            }
        }
    }
}

/// `TuiCommand::Queue`: hold a follow-up for the next turn boundary.
pub(super) async fn enqueue(
    runtime: &mut Runtime,
    session: &Session,
    text: String,
    events: &Events,
) {
    runtime.queue.add(text, &session.journal, events).await;
}

/// `TuiCommand::Dequeue`: retract steering and queued follow-ups.
///
/// The acknowledgement carries the exact entries removed so the frontend
/// rebuilds the draft from what the driver gave back, not from a stale
/// snapshot.
pub(super) async fn retract(session: &Session, runtime: &mut Runtime, events: &Events) {
    if let Some(journal) = &session.journal
        && let Err(error) = journal.queue_retract().await
    {
        events.send(AgentEvent::Error {
            message: format!("could not retract pending input: {error}"),
        });
        return;
    }

    let steering = session
        .agent
        .take_pending_steering()
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect();
    let follow_ups = runtime.queue.drain_texts();

    runtime.queue.emit(events);
    events.control(UiControl::PendingInputRetracted {
        steering,
        follow_ups,
    });
}

/// `TuiCommand::Attach`: store an image for the next prompt.
pub(super) async fn attach(
    runtime: &mut Runtime,
    session: &Session,
    path: Option<String>,
    bytes: Option<Vec<u8>>,
    media_type: Option<String>,
    events: &Events,
) {
    runtime
        .attachments
        .attach(
            &runtime.paths,
            path,
            bytes,
            media_type,
            &session.journal,
            events,
        )
        .await;
}

/// `TuiCommand::PasteClipboard`: attach whatever image the clipboard holds.
pub(super) async fn paste(runtime: &mut Runtime, session: &Session, events: &Events) {
    runtime
        .attachments
        .paste(&runtime.paths, &session.journal, events)
        .await;
}
