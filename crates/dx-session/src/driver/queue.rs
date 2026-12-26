//! Pending input: the prompt queue and the images the next prompt carries.
//!
//! Both belong to the session and are replaced together when the session
//! changes, so one module owns the journaled queue operations, the attachment
//! intake, and the events that keep the composer and the queue panel honest.

use std::collections::VecDeque;

use crate::session::QueuedInput;
use dx_core::content::ImageInput;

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

    /// What the queue panel shows: each item's compact invocation label, or
    /// its text when it carries no skill.
    pub(crate) fn texts(&self) -> Vec<String> {
        self.items.iter().map(QueuedInput::label).collect()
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

    /// Record a durably committed follow-up without another journal write.
    pub(crate) fn commit_add(&mut self, item: QueuedInput) {
        self.items.push_back(item);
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

    /// Take every queued follow-up out for a retraction, exposing the label
    /// the user edits rather than a prepared skill prompt.
    pub(crate) fn drain_texts(&mut self) -> Vec<String> {
        self.paused = false;

        self.items.drain(..).map(|item| item.label()).collect()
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

    pub(crate) fn max_encoded_bytes(&self) -> usize {
        self.max_encoded_bytes
    }

    /// Replace pending images when restoring a session.
    pub(crate) fn replace_pending(&mut self, images: Vec<ImageInput>) {
        self.pending = images;
    }

    /// Keep one newly accepted image pending for the next prompt.
    pub(crate) fn push_pending(&mut self, image: ImageInput) {
        self.pending.push(image);
    }

    /// Forget one pending image by identity without publishing.
    pub(crate) fn remove_pending(&mut self, id: &str) -> bool {
        let before = self.pending.len();
        self.pending.retain(|image| Self::id(image) != id);
        self.pending.len() != before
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
