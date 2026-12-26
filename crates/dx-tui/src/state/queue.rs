use super::{AppState, Entry};

/// The follow-up queue and the input the driver has accepted but not consumed.
#[derive(Debug, Clone, Default)]
pub struct Queue {
    /// Follow-up prompts waiting behind the current turn.
    pub items: Vec<String>,
    pub paused: bool,
    /// Steering text the driver has accepted but not yet delivered.
    pub(crate) steering: Vec<String>,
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
        occurrence: Option<dx_core::event::OccurrenceId>,
        skill: Option<dx_core::event::SkillInvocation>,
        skill_truncated: bool,
    ) {
        if source == dx_core::event::UserMessageSource::Steered && skill.is_none() {
            self.drop_steering(&text);
        }

        // The instructions `/swarm` wrote for the coordinator are not a prompt
        // the user typed: the driver publishes a card for them instead, and the
        // full block lives only in the journal and the conversation.
        if source != dx_core::event::UserMessageSource::Swarm && !text.is_empty() {
            if let Some(invocation) = skill {
                self.acknowledge_skill_delivery(&invocation);
                self.commit_reasoning();
                let key = occurrence.map(super::RowKey::Skill);
                self.transcript.push_row(
                    Entry::Skill {
                        invocation,
                        content: text,
                        truncated: skill_truncated,
                    },
                    key,
                );
            } else {
                // Board posts steered into the coordinator's turn are a notice,
                // drawn as the decoded card rather than the raw envelope.
                let entry =
                    super::notice_entry(&text).unwrap_or(Entry::User(text, self.header.mode));
                let key = occurrence.map(super::RowKey::Message);

                self.transcript.push_row(entry, key);
            }
        }

        if !images.is_empty() {
            self.transcript.push_row(Entry::Images(images), None);
        }

        if source == dx_core::event::UserMessageSource::Submitted {
            self.set_status("requesting the model…".to_owned());
        }
    }

    /// The driver published the follow-up queue and whether it is paused.
    pub(super) fn apply_queue(&mut self, items: Vec<String>, paused: bool) {
        let added = added_queue_labels(&self.queue.items, &items);
        self.accept_queued_skills(&added);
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

    /// Validate an attachment into the composer at the cursor.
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
        let id = image.path.display().to_string();

        // The driver can restore a pending image after a recovery pass, and a
        // duplicated event must not create two tokens with one identity.
        if let Some(token) = self.input.attachments().iter().find(|token| token.id == id) {
            self.set_status(format!("{name} is already [image #{}]", token.label));

            return;
        }

        let label = self.input.insert_attachment(id);

        self.note_composer_activity();
        self.refresh_completions();
        self.set_status(format!("attached {name} as [image #{label}]"));
    }

    /// Drop one inline image the driver no longer holds.
    pub(super) fn remove_attachment(&mut self, path: &str) {
        if self.input.remove_attachment(path) {
            let _ = self.input.take_removed_attachments();
            self.set_status("image removed from the draft".to_owned());
        }
    }

    /// Why the draft cannot leave by a route other than a normal coordinator
    /// submission, if it carries inline images.
    ///
    /// Queued follow-ups, steering, and member sends call this before taking
    /// the draft, and so does the member-target route decision.
    pub fn attachment_route_refusal(&self) -> Option<String> {
        (!self.input.attachments().is_empty()).then(|| {
            "images can only be sent with a normal coordinator prompt; remove them from the draft first"
                .to_owned()
        })
    }

    /// Refuse a non-submit route that carries images, and show why.
    ///
    /// Returns true when the draft must be kept. Member-target routing calls
    /// this before taking the draft, exactly as Ctrl-Q, a busy Enter, and a
    /// member send do.
    pub fn refuse_attachment_route(&mut self) -> bool {
        let Some(message) = self.attachment_route_refusal() else {
            return false;
        };

        self.refuse(message);

        true
    }

    /// Why an ordinary image submission must wait for discovery to settle.
    ///
    /// The driver holds gated prompts in the queue, and a queued turn never
    /// carries images; refusing here keeps the token and the image together
    /// instead of leaving an invisible pending image behind.
    pub fn attachment_submit_refusal(&self) -> Option<String> {
        if self.input.attachments().is_empty() {
            return None;
        }

        (self.catalog_pending() || self.mcp_pending()).then(|| {
            "the model or MCP startup is still settling; the image prompt was not sent and the draft was kept"
                .to_owned()
        })
    }

    /// Refuse an image submission deferred by discovery, and show why.
    pub fn refuse_attachment_submit(&mut self) -> bool {
        let Some(message) = self.attachment_submit_refusal() else {
            return false;
        };

        self.refuse(message);

        true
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

        for label in steering.iter().chain(follow_ups.iter()) {
            if let Some(position) = self
                .turn
                .pending_skills
                .iter()
                .position(|pending| pending.view.agent.is_none() && pending.label == *label)
            {
                self.turn.pending_skills.remove(position);
            }
        }
        steering.extend(follow_ups);
        let draft = self.input.typed_text();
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

/// Labels newly appended to the visible queue between two snapshots.
fn added_queue_labels(previous: &[String], next: &[String]) -> Vec<String> {
    let mut matched = vec![false; previous.len()];
    let mut added = Vec::new();

    'label: for label in next {
        for (index, old) in previous.iter().enumerate() {
            if !matched[index] && old == label {
                matched[index] = true;
                continue 'label;
            }
        }
        added.push(label.clone());
    }

    added
}
