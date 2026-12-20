//! Pending input: the prompt queue and the images the next prompt carries.
//!
//! Both belong to the session and are replaced together when the session
//! changes, so one module owns the journaled queue operations, the attachment
//! intake, and the events that keep the composer and the queue panel honest.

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
pub(crate) struct Queue {
    items: VecDeque<QueuedInput>,
    /// Set when the session cannot safely start another turn, so the queue is
    /// held instead of consumed.
    paused: bool,
}

impl Queue {
    pub(crate) fn new(items: Vec<QueuedInput>, paused: bool) -> Self {
        Self {
            items: items.into(),
            paused,
        }
    }

    /// What the queue panel shows.
    pub(crate) fn texts(&self) -> Vec<String> {
        self.items.iter().map(|item| item.text.clone()).collect()
    }

    pub(super) fn emit(&self, events: &Events) {
        events.control(UiControl::QueueUpdated {
            items: self.texts(),
            paused: self.paused,
        });
    }

    /// The next item a turn may start with, unless the queue is held.
    pub(crate) fn next(&self) -> Option<QueuedInput> {
        if self.paused {
            return None;
        }

        self.items.front().cloned()
    }

    /// The first queued item matching a predicate, without changing order.
    pub(crate) fn first_matching(
        &self,
        mut predicate: impl FnMut(&QueuedInput) -> bool,
    ) -> Option<QueuedInput> {
        self.items.iter().find(|item| predicate(item)).cloned()
    }

    /// Remove one queued item by durable identity after its commit succeeds.
    pub(crate) fn remove(&mut self, id: &str) -> Option<QueuedInput> {
        let index = self.items.iter().position(|item| item.id == id)?;

        self.items.remove(index)
    }

    pub(crate) fn push_back(&mut self, item: QueuedInput) {
        self.items.push_back(item);
    }

    /// Record a durably committed follow-up without another journal write.
    pub(crate) fn commit_add(&mut self, item: QueuedInput) {
        self.items.push_back(item);
    }

    pub(crate) fn pop_front(&mut self) {
        self.items.pop_front();
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn paused(&self) -> bool {
        self.paused
    }

    pub(crate) fn reset(&mut self, items: Vec<QueuedInput>, paused: bool) {
        self.items = items.into();
        self.paused = paused;
    }

    pub(crate) fn pause(&mut self) {
        self.paused = true;
    }

    pub(crate) fn unpause(&mut self) {
        self.paused = false;
    }

    /// Take every queued follow-up out for a retraction.
    pub(crate) fn drain_texts(&mut self) -> Vec<String> {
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
            events
                .send(AgentEvent::Error {
                    message: format!("could not record the queued follow-up: {error}"),
                })
                .await;

            return;
        }

        self.push_back(QueuedInput { id, text });
        self.emit(events);
    }
}

/// Images that will ride the next ordinary submitted prompt.
///
/// The draft names them by stable identity, never by display position: a
/// submission selects exactly the images it names, queued and background turns
/// select none, and an identity the driver no longer holds fails closed.
pub(crate) struct Attachments {
    pending: Vec<ImageInput>,
    max_encoded_bytes: usize,
}

impl Attachments {
    pub(crate) fn new(max_encoded_bytes: usize) -> Self {
        Self {
            pending: Vec::new(),
            max_encoded_bytes,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.pending.clear();
    }

    pub(crate) fn max_encoded_bytes(&self) -> usize {
        self.max_encoded_bytes
    }

    /// Replace restored pending images without emitting legacy controls.
    pub(crate) fn replace_pending(&mut self, images: Vec<ImageInput>) {
        self.pending = images;
    }

    /// Stable identity of a pending image: its stored path.
    fn id(image: &ImageInput) -> String {
        image.path.display().to_string()
    }

    /// The named images, in the requested order, without taking them.
    ///
    /// Resolution happens before anything is removed, so one stale identity
    /// refuses the whole submission instead of silently substituting whatever
    /// is pending now. The images are forgotten only after the submission's
    /// journal record is accepted, so a failed write keeps them pending.
    pub(crate) fn select(&self, ids: &[String]) -> Result<Vec<ImageInput>, String> {
        let mut positions = Vec::with_capacity(ids.len());

        for id in ids {
            let Some(position) = self.pending.iter().position(|image| Self::id(image) == *id)
            else {
                return Err(format!(
                    "the image {id} is no longer pending; the prompt was not sent"
                ));
            };

            if positions.contains(&position) {
                return Err(format!(
                    "the image {id} was named twice; the prompt was not sent"
                ));
            }

            positions.push(position);
        }

        Ok(positions
            .iter()
            .map(|position| self.pending[*position].clone())
            .collect())
    }

    /// Forget images a successful submission named.
    pub(crate) fn consume(&mut self, ids: &[String]) {
        self.pending
            .retain(|image| !ids.iter().any(|id| Self::id(image) == *id));
    }

    /// Forget one image by stable identity.
    pub(super) fn remove(&mut self, id: &str, events: &Events) -> bool {
        let before = self.pending.len();

        self.pending.retain(|image| Self::id(image) != id);

        if self.pending.len() == before {
            return false;
        }

        events.control(UiControl::AttachmentRemoved {
            path: id.to_owned(),
        });

        true
    }

    /// Show the images a resumed session had already attached.
    pub(super) fn restore(&mut self, attachments: Vec<ImageInput>, events: &Events) {
        self.pending = attachments;
        for image in &self.pending {
            emit_attachment(events, image);
        }
    }

    /// Store one attachment in the session's image directory.
    pub(super) async fn attach(
        &mut self,
        paths: &StatePaths,
        path: Option<String>,
        bytes: Option<Vec<u8>>,
        media_type: Option<String>,
        journal: &Option<Arc<SessionJournal>>,
        events: &Events,
    ) {
        let Some(journal) = journal else {
            events
                .send(AgentEvent::Warning {
                    message: "attachments require a saved session".to_owned(),
                })
                .await;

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
                    events
                        .send(AgentEvent::Error {
                            message: format!("could not record the attachment: {error}"),
                        })
                        .await;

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
                events.send(AgentEvent::Warning { message: error }).await;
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
                    events
                        .send(AgentEvent::Warning {
                            message: error.to_string(),
                        })
                        .await;
                }
            }
            Err(error) => {
                events
                    .send(AgentEvent::Warning {
                        message: format!("clipboard task failed: {error}"),
                    })
                    .await;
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
        events
            .send(AgentEvent::Error {
                message: format!("could not retract pending input: {error}"),
            })
            .await;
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

/// `TuiCommand::RemoveAttachment`: durably forget one inline image by identity.
///
/// The removal record is written before the pending image is dropped, so a
/// resume agrees with the draft. If the journal refuses it, the image stays
/// pending and its token is restored instead of detaching the two.
pub(super) async fn remove(
    runtime: &mut Runtime,
    journal: &Option<Arc<SessionJournal>>,
    id: &str,
    events: &Events,
) {
    let Ok(images) = runtime.attachments.select(&[id.to_owned()]) else {
        return;
    };
    let Some(image) = images.into_iter().next() else {
        return;
    };

    if let Some(journal) = journal
        && let Err(error) = journal.record_attachment_removed(id.to_owned()).await
    {
        events
            .send(AgentEvent::Error {
                message: format!("could not record the image removal: {error}"),
            })
            .await;
        emit_attachment(events, &image);

        return;
    }

    runtime.attachments.remove(id, events);
}

/// Put the images a deferred submission named back into the draft.
///
/// A queued prompt cannot carry images; the driver keeps them pending and
/// re-publishes their tokens so the user can see, remove, or submit them again.
pub(super) fn restore_selected(runtime: &Runtime, ids: &[String], events: &Events) {
    let Ok(images) = runtime.attachments.select(ids) else {
        return;
    };

    for image in &images {
        emit_attachment(events, image);
    }
}

#[cfg(test)]
mod tests {
    use super::Attachments;
    use dx_core::content::ImageInput;

    fn image(path: &std::path::Path) -> ImageInput {
        ImageInput::new("image/png", path.to_owned(), 1, 1, 3)
    }

    /// Only a submission that names an image by identity may take it. Queued
    /// and background turns name none, and one stale identity refuses the
    /// submission rather than substituting whatever is pending now.
    #[test]
    fn only_the_explicit_normal_submit_consumes_attachments() {
        let directory = tempfile::tempdir().expect("temp images");
        let one_path = directory.path().join("one.png");
        let two_path = directory.path().join("two.png");
        let late_path = directory.path().join("late.png");
        let one = image(&one_path);
        let two = image(&two_path);
        let late = image(&late_path);
        let mut attachments = Attachments::new(1024);

        attachments.pending = vec![one.clone(), two.clone()];

        // An unrelated queued or background turn passes no identities: it
        // consumes nothing.
        assert!(attachments.select(&[]).expect("no ids").is_empty());
        assert_eq!(attachments.pending, vec![one.clone(), two.clone()]);

        // An identity the driver does not hold fails closed, and nothing is
        // removed or replaced by the image that happens to be pending.
        let stale = late.path.display().to_string();

        assert!(attachments.select(&[stale]).is_err());
        assert_eq!(attachments.pending, vec![one.clone(), two.clone()]);

        // A deleted image is gone even if its old identity is submitted.
        let removed = two.path.display().to_string();

        attachments.pending.retain(|image| image.path != two.path);
        assert!(attachments.select(&[removed]).is_err());
        assert_eq!(attachments.pending, vec![one.clone()]);

        // A normal submission selects exactly the named images in its own
        // order, and only the accepted submission forgets them.
        attachments.pending = vec![one.clone(), two.clone()];

        let ids = [
            two.path.display().to_string(),
            one.path.display().to_string(),
        ];
        let selected = attachments.select(&ids).expect("both pending");

        assert_eq!(selected, vec![two, one]);
        assert_eq!(attachments.pending.len(), 2);

        attachments.consume(&ids);
        assert!(attachments.pending.is_empty());
    }
}
