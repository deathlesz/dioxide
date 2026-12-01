use super::{AppState, Entry};

/// The follow-up queue and the input the driver has accepted but not consumed.
#[derive(Debug, Clone, Default)]
pub struct Queue {
    /// Follow-up prompts waiting behind the current turn.
    pub items: Vec<String>,
    pub paused: bool,
    /// Steering text the driver has accepted but not yet delivered.
    pub(crate) steering: Vec<String>,
    /// Validated images waiting to be submitted with the next prompt.
    pub(crate) attachments: Vec<dx_core::content::ImageInput>,
}

impl AppState {
    /// A message entered the conversation. The transcript entry is written
    /// here rather than at submit time, so a failed submission never leaves a
    /// phantom line.
    pub(super) fn user_message(
        &mut self,
        text: String,
        source: dx_core::event::UserMessageSource,
        images: Vec<dx_core::content::ImageInput>,
    ) {
        if source == dx_core::event::UserMessageSource::Steered {
            self.drop_steering(&text);
        }

        // The instructions `/swarm` wrote for the coordinator are not a prompt
        // the user typed: the driver publishes a card for them instead, and the
        // full block lives only in the journal and the conversation.
        if source != dx_core::event::UserMessageSource::Swarm && !text.is_empty() {
            // Board posts steered into the coordinator's turn are a notice,
            // drawn as the decoded card rather than the raw envelope.
            let entry = super::notice_entry(&text).unwrap_or(Entry::User(text, self.header.mode));

            self.transcript.entries.push(entry);
        }

        if !images.is_empty() {
            self.confirm_attachments(&images);
            self.transcript.entries.push(Entry::Images(images));
        }

        if source == dx_core::event::UserMessageSource::Submitted {
            self.set_status("requesting the model…".to_owned());
        }
    }

    /// The driver published the follow-up queue and whether it is paused.
    pub(super) fn apply_queue(&mut self, items: Vec<String>, paused: bool) {
        self.queue.items = items;
        self.queue.paused = paused;
    }

    /// Steering text the driver accepted but has not delivered yet.
    pub fn pending_steering(&self) -> &[String] {
        &self.queue.steering
    }

    /// Remember a steer the driver is about to receive.
    pub fn remember_steering(&mut self, text: String) {
        self.queue.steering.push(text);
    }

    /// The transcript entry for a steered message replaces the unsent input
    /// line, so the two never show the same text twice.
    pub(super) fn drop_steering(&mut self, text: &str) {
        if let Some(position) = self
            .queue
            .steering
            .iter()
            .position(|pending| pending == text)
        {
            self.queue.steering.remove(position);
        }
    }

    /// A turn boundary demotes anything undelivered into the follow-up queue,
    /// which arrives as its own [`crate::bridge::UiControl::QueueUpdated`].
    pub(super) fn clear_steering(&mut self) {
        self.queue.steering.clear();
    }

    /// The driver confirmed these submissions, so their tray entries become
    /// transcript content instead of being requeued.
    pub(super) fn confirm_attachments(&mut self, images: &[dx_core::content::ImageInput]) {
        self.queue
            .attachments
            .retain(|pending| !images.iter().any(|image| image.path == pending.path));
    }

    /// Validate an attachment into the tray, once per path.
    pub(super) fn attach_image(
        &mut self,
        path: String,
        media_type: String,
        width: u32,
        height: u32,
        bytes: u64,
    ) {
        let name = std::path::Path::new(&path)
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or(&path)
            .to_owned();
        let image = dx_core::content::ImageInput::new(
            media_type,
            std::path::PathBuf::from(path),
            width,
            height,
            bytes,
        );

        if !self
            .queue
            .attachments
            .iter()
            .any(|pending| pending.path == image.path)
        {
            self.queue.attachments.push(image);
        }

        self.set_status(format!("attached {name}"));
    }

    /// The driver acknowledges exactly what it retracted, which may differ
    /// from the preview the user saw when pressing Alt-Up.
    pub(super) fn restore_retracted_input(
        &mut self,
        mut steering: Vec<String>,
        follow_ups: Vec<String>,
    ) {
        let count = steering.len() + follow_ups.len();
        if count == 0 {
            self.set_status("no pending messages".to_owned());
            return;
        }

        for text in &steering {
            if let Some(index) = self
                .queue
                .steering
                .iter()
                .position(|pending| pending == text)
            {
                self.queue.steering.remove(index);
            }
        }

        steering.extend(follow_ups);
        let draft = self.input.as_str();
        if !draft.is_empty() {
            steering.push(draft.to_owned());
        }
        self.input.set_text(steering.join("\n\n"));
        self.refresh_completions();
        self.transcript.jump_to_latest();
        self.set_status(format!(
            "restored {count} pending message{} to the composer",
            if count == 1 { "" } else { "s" }
        ));
    }
}
