use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

fn next_conversation_identity() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::content::{Content, ImageInput};
use crate::continuation::Continuation;
use crate::event::SkillInvocation;
use crate::tool::{ToolCall, ToolResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// How a message entered a conversation when it was not typed into it.
///
/// Recorded with the message so a rebuilt transcript can tell a message another
/// agent or the user delivered to a member from input the member's own prompt
/// contained. A record written before this existed carries none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageSource {
    /// Delivered to a member by another agent or the user.
    Delivered,
    /// Instructions dx wrote for a coordinator when `/swarm` opened one. They
    /// are part of the conversation but not an ordinary prompt the user typed.
    Swarm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Content>,
    /// How this message entered the conversation, when it was delivered rather
    /// than typed. Absent on every ordinary message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<MessageSource>,
    /// Identity of the one delivery that produced this message, when it was
    /// delivered. It is durable so a view can match a live delivery to the
    /// journal record it already read without matching on text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery_id: Option<String>,
    /// The typed user skill invocation this message carries, when dx loaded a
    /// skill for it. Kept outside the wire content so journal replay never
    /// infers an invocation from user-provided text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    skill_invocation: Option<SkillInvocation>,
    /// Whether the formatted skill prompt was truncated to the output limit.
    #[serde(default, skip_serializing_if = "is_false")]
    skill_truncated: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Message {
    pub fn new(role: Role, content: Vec<Content>) -> Self {
        Self {
            role,
            content,
            source: None,
            delivery_id: None,
            skill_invocation: None,
            skill_truncated: false,
        }
    }

    pub fn system_text(text: impl Into<String>) -> Self {
        Self::new(Role::System, vec![Content::text(text)])
    }

    pub fn user_text(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![Content::text(text)])
    }

    /// A user message another agent or the user delivered to a member.
    ///
    /// The text is the delivered text; the source is what lets a rebuilt
    /// transcript draw it as a received message instead of a prompt the member
    /// typed.
    pub fn delivered_user_text(text: impl Into<String>) -> Self {
        Self::delivered_user_text_with_id(text, None)
    }

    /// A delivered message carrying the identity of its delivery.
    pub fn delivered_user_text_with_id(
        text: impl Into<String>,
        delivery_id: Option<String>,
    ) -> Self {
        Self {
            source: Some(MessageSource::Delivered),
            delivery_id,
            ..Self::user_text(text)
        }
    }

    /// Record how this message entered the conversation.
    pub fn with_source(mut self, source: MessageSource) -> Self {
        self.source = Some(source);

        self
    }

    /// Record the typed skill invocation this message was formatted for.
    pub fn with_skill_invocation(mut self, invocation: SkillInvocation, truncated: bool) -> Self {
        self.skill_invocation = Some(invocation);
        self.skill_truncated = truncated;

        self
    }

    /// The typed skill invocation this message carries, when dx loaded one.
    pub fn skill_invocation(&self) -> Option<&SkillInvocation> {
        self.skill_invocation.as_ref()
    }

    /// Whether the formatted skill prompt was truncated to the output limit.
    pub fn skill_truncated(&self) -> bool {
        self.skill_truncated
    }

    /// How this message entered the conversation, when it was delivered rather
    /// than typed.
    pub fn source(&self) -> Option<MessageSource> {
        self.source
    }

    /// The identity of the delivery that produced this message, when known.
    pub fn delivery_id(&self) -> Option<&str> {
        self.delivery_id.as_deref()
    }

    pub fn user_with_images(text: Option<String>, images: Vec<ImageInput>) -> Self {
        let mut content = Vec::new();

        if let Some(text) = text
            && !text.is_empty()
        {
            content.push(Content::text(text));
        }

        content.extend(images.into_iter().map(Content::image));

        Self::new(Role::User, content)
    }

    pub fn assistant(content: Vec<Content>) -> Self {
        Self::new(Role::Assistant, content)
    }

    pub fn tool_results(results: impl IntoIterator<Item = ToolResult>) -> Self {
        let content = results
            .into_iter()
            .map(Content::ToolResult)
            .collect::<Vec<_>>();

        Self::new(Role::Tool, content)
    }

    /// Concatenated text content, ignoring tool calls and results.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(Content::as_text)
            .collect::<Vec<_>>()
            .join("")
    }

    pub fn images(&self) -> impl Iterator<Item = &ImageInput> {
        self.content.iter().filter_map(Content::as_image)
    }

    pub fn has_images(&self) -> bool {
        self.content
            .iter()
            .any(|content| content.as_image().is_some())
    }

    /// Whether this message contributes an image to the request at all.
    ///
    /// A tool result's images are hoisted into a user message by the transport,
    /// so they count here even though the message itself is `Role::Tool`.
    pub fn carries_images(&self) -> bool {
        self.has_images() || self.results().any(|result| !result.images.is_empty())
    }

    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.content.iter().filter_map(Content::as_tool_call)
    }

    pub fn results(&self) -> impl Iterator<Item = &ToolResult> {
        self.content.iter().filter_map(Content::as_tool_result)
    }

    /// The provider state this message carries, if the response had any.
    pub fn continuation(&self) -> Option<&Continuation> {
        self.content.iter().find_map(Content::as_continuation)
    }

    /// The same message without provider state.
    ///
    /// A request that a route did not itself dispatch (a side question, a
    /// summary) keeps the visible text and calls but never the opaque state,
    /// even when it targets the originating route. `None` means there is nothing
    /// left to send: the message either carried only that state or was already
    /// empty.
    pub fn without_continuation(mut self) -> Option<Self> {
        self.content
            .retain(|content| !matches!(content, Content::Continuation(_)));

        (!self.content.is_empty()).then_some(self)
    }
}

/// Append-only conversation history for the current process.
///
/// The journal records each message, and resuming a session replays those
/// records back into this type.
#[derive(Debug, Serialize, Deserialize)]
pub struct Conversation {
    messages: Vec<Message>,
    /// Turn that recorded each message, when known. Journal replay restores
    /// it alongside the message so a display projection can identify the row
    /// within its turn. It never travels to a provider and is not serialized
    /// with the conversation itself.
    #[serde(skip)]
    turns: Vec<u64>,
    /// Changes whenever the message list changes, so cached work keyed on the
    /// conversation cannot outlive an edit, append, or rewind.
    #[serde(skip)]
    revision: u64,
    /// Distinguishes this conversation object from another carrying the same
    /// messages, so a skipped-work cache never matches a fresh conversation.
    #[serde(skip, default = "next_conversation_identity")]
    identity: u64,
}

impl Default for Conversation {
    fn default() -> Self {
        Self {
            messages: Vec::new(),
            turns: Vec::new(),
            revision: 0,
            identity: next_conversation_identity(),
        }
    }
}

impl Clone for Conversation {
    fn clone(&self) -> Self {
        Self {
            messages: self.messages.clone(),
            turns: self.turns.clone(),
            revision: self.revision,
            identity: next_conversation_identity(),
        }
    }
}

impl PartialEq for Conversation {
    fn eq(&self, other: &Self) -> bool {
        self.messages == other.messages
    }
}

impl Eq for Conversation {}

impl Conversation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn identity(&self) -> u64 {
        self.identity
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Turn numbers recorded alongside the messages, if the conversation was
    /// rebuilt from a journal or filled by an agent.
    pub fn message_turns(&self) -> &[u64] {
        &self.turns
    }

    /// The turn recorded for the message at `index`, or zero when unknown.
    pub fn turn_at(&self, index: usize) -> u64 {
        self.turns.get(index).copied().unwrap_or(0)
    }

    /// Append a message while preserving the turn of the caller recording it.
    pub fn push_at_turn(&mut self, message: Message, turn: u64) {
        while self.turns.len() < self.messages.len() {
            self.turns.push(0);
        }
        self.messages.push(message);
        self.turns.push(turn);
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn push(&mut self, message: Message) {
        self.push_at_turn(message, 0);
    }

    pub fn clear(&mut self) {
        if !self.messages.is_empty() {
            self.revision = self.revision.wrapping_add(1);
        }
        self.messages.clear();
        self.turns.clear();
    }

    /// Changes whenever the message list changes.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Keep only the first `len` messages.
    pub fn truncate(&mut self, len: usize) {
        if len < self.messages.len() {
            self.revision = self.revision.wrapping_add(1);
        }
        self.messages.truncate(len);
        if self.turns.len() > len {
            self.turns.truncate(len);
        }
    }

    pub fn push_user_text(&mut self, text: impl Into<String>) {
        self.push(Message::user_text(text));
    }

    pub fn last(&self) -> Option<&Message> {
        self.messages.last()
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Whether a tool result for `call_id` is already recorded.
    ///
    /// The agent consults this before dispatch so a restarted or replayed turn
    /// never executes an action twice.
    pub fn has_result_for(&self, call_id: &str) -> bool {
        self.messages
            .iter()
            .flat_map(Message::results)
            .any(|result| result.call_id.as_str() == call_id)
    }

    /// Tool calls in the history that have no recorded result yet.
    pub fn unanswered_tool_calls(&self) -> Vec<&ToolCall> {
        let answered = self
            .messages
            .iter()
            .flat_map(Message::results)
            .map(|result| result.call_id.as_str())
            .collect::<Vec<_>>();

        self.messages
            .iter()
            .flat_map(Message::tool_calls)
            .filter(|call| !answered.contains(&call.id.as_str()))
            .collect()
    }
}

/// Identity for one delivery into a member conversation.
///
/// The process id, the first-call instant, and a counter make the identity
/// unique among the deliveries this process journals; the value is stored in
/// the journal and published on the live event, never derived from the text.
pub fn new_delivery_id() -> String {
    static START: OnceLock<u128> = OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let start = *START.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0)
    });
    let count = NEXT.fetch_add(1, Ordering::Relaxed);

    format!("{:x}-{start:x}-{count:x}", std::process::id())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::content::ImageInput;
    use crate::tool::{ToolCall, ToolResult, ToolStatus};

    use super::Message;

    fn image() -> ImageInput {
        ImageInput::new("image/png", PathBuf::from("/state/shot.png"), 40, 30, 64)
    }

    /// Delivery provenance and its identity are additive journal fields: an
    /// older record without either still decodes, and a new record keeps the
    /// identity it was journaled with.
    #[test]
    fn a_delivery_identity_is_optional_and_round_trips() {
        let older = Message::delivered_user_text("delivered before identities");
        let encoded = serde_json::to_value(&older).expect("message encodes");

        assert!(
            encoded.get("delivery_id").is_none(),
            "an absent identity must not be written: {encoded}"
        );
        assert_eq!(encoded["source"], "delivered");

        let decoded: Message = serde_json::from_value(encoded).expect("the older record decodes");

        assert_eq!(decoded.source(), Some(super::MessageSource::Delivered));
        assert_eq!(decoded.delivery_id(), None);

        let identified =
            Message::delivered_user_text_with_id("delivered now", Some("delivery-1".to_owned()));
        let encoded = serde_json::to_value(&identified).expect("message encodes");

        assert_eq!(encoded["delivery_id"], "delivery-1");

        let decoded: Message = serde_json::from_value(encoded).expect("the record decodes");

        assert_eq!(decoded.delivery_id(), Some("delivery-1"));

        let swarm = Message::user_text("Start swarm").with_source(super::MessageSource::Swarm);
        let encoded = serde_json::to_value(&swarm).expect("message encodes");

        assert_eq!(encoded["source"], "swarm");

        let decoded: Message = serde_json::from_value(encoded).expect("the record decodes");

        assert_eq!(decoded.source(), Some(super::MessageSource::Swarm));
    }

    #[test]
    fn a_tool_result_image_counts_as_an_image_the_request_carries() {
        // `has_images` asks what the message itself holds; the request also
        // carries whatever a result returned, so the capability guard has to
        // use the wider question.
        let call = ToolCall::new("call-1", "read_file", serde_json::json!({}));
        let plain = Message::tool_results([ToolResult::new(&call, ToolStatus::Ok, "a.txt", false)]);
        let with_image =
            Message::tool_results([ToolResult::new(&call, ToolStatus::Ok, "shot.png", false)
                .with_images(vec![image()])]);

        assert!(!plain.has_images());
        assert!(!plain.carries_images());
        assert!(!with_image.has_images());
        assert!(with_image.carries_images());

        // A user attachment still counts both ways.
        let submitted = Message::user_with_images(None, vec![image()]);

        assert!(submitted.has_images());
        assert!(submitted.carries_images());
    }
}
