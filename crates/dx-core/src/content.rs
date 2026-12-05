use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::continuation::Continuation;
use crate::tool::{ToolCall, ToolResult};

/// A validated image stored in session-owned storage.
///
/// The bytes live outside the conversation so resuming a session does not
/// require duplicating a large base64 payload in the journal. Providers read the
/// file only when building a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageInput {
    pub media_type: String,
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
}

impl ImageInput {
    pub fn new(
        media_type: impl Into<String>,
        path: PathBuf,
        width: u32,
        height: u32,
        bytes: u64,
    ) -> Self {
        Self {
            media_type: media_type.into(),
            path,
            width,
            height,
            bytes,
        }
    }
}

/// One piece of normalized conversation content.
///
/// Providers translate these variants to their wire format; nothing in the core
/// assumes a particular protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Content {
    Text {
        text: String,
    },
    Image(ImageInput),
    ToolCall(ToolCall),
    ToolResult(ToolResult),
    /// Provider state that came with one assistant response.
    ///
    /// The agent appends it after the normalized text and calls. Nothing
    /// dispatches, displays, or searches it.
    Continuation(Continuation),
}

impl Content {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn image(image: ImageInput) -> Self {
        Self::Image(image)
    }

    pub fn continuation(continuation: Continuation) -> Self {
        Self::Continuation(continuation)
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text),
            _ => None,
        }
    }

    pub fn as_image(&self) -> Option<&ImageInput> {
        match self {
            Self::Image(image) => Some(image),
            _ => None,
        }
    }

    pub fn as_tool_call(&self) -> Option<&ToolCall> {
        match self {
            Self::ToolCall(call) => Some(call),
            _ => None,
        }
    }

    pub fn as_tool_result(&self) -> Option<&ToolResult> {
        match self {
            Self::ToolResult(result) => Some(result),
            _ => None,
        }
    }

    pub fn as_continuation(&self) -> Option<&Continuation> {
        match self {
            Self::Continuation(continuation) => Some(continuation),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::{Content, ImageInput};
    use crate::continuation::Continuation;
    use crate::tool::{ToolCall, ToolResult, ToolStatus};

    fn image() -> ImageInput {
        ImageInput::new(
            "image/png",
            PathBuf::from("/state/dx/attachments/a1.png"),
            320,
            200,
            4096,
        )
    }

    fn call() -> ToolCall {
        ToolCall::new("call-1", "read_file", json!({ "path": "src/lib.rs" }))
    }

    fn result() -> ToolResult {
        ToolResult::new(&call(), ToolStatus::Ok, "file contents", false)
    }

    fn continuation() -> Continuation {
        Continuation::new(
            "signed-provider",
            "signed-model",
            json!({ "opaque_signature": "sig" }),
        )
    }

    /// One content of every variant, in the order the accessors are checked.
    fn every_variant() -> [Content; 5] {
        [
            Content::text("hello"),
            Content::image(image()),
            Content::ToolCall(call()),
            Content::ToolResult(result()),
            Content::continuation(continuation()),
        ]
    }

    #[test]
    fn each_variant_is_reachable_through_exactly_its_own_accessor() {
        for (index, content) in every_variant().iter().enumerate() {
            let reached: Vec<usize> = [
                content.as_text().is_some(),
                content.as_image().is_some(),
                content.as_tool_call().is_some(),
                content.as_tool_result().is_some(),
                content.as_continuation().is_some(),
            ]
            .iter()
            .enumerate()
            .filter(|(_, hit)| **hit)
            .map(|(position, _)| position)
            .collect();

            assert_eq!(reached, vec![index], "{content:?}");
        }
    }

    #[test]
    fn an_accessor_returns_the_payload_the_content_holds() {
        assert_eq!(Content::text("hello").as_text(), Some("hello"));
        assert_eq!(
            Content::text(String::from("owned")).as_text(),
            Some("owned")
        );
        assert_eq!(Content::image(image()).as_image(), Some(&image()));
        assert_eq!(Content::ToolCall(call()).as_tool_call(), Some(&call()));
        assert_eq!(
            Content::ToolResult(result()).as_tool_result(),
            Some(&result())
        );
        assert_eq!(
            Content::continuation(continuation()).as_continuation(),
            Some(&continuation())
        );
    }

    #[test]
    fn every_variant_round_trips_through_the_journal_encoding() {
        for content in every_variant() {
            let encoded = serde_json::to_value(&content).expect("encode");
            let decoded: Content = serde_json::from_value(encoded.clone()).expect("decode");

            assert_eq!(decoded, content, "{encoded}");
        }
    }

    #[test]
    fn content_saved_by_an_earlier_session_still_decodes() {
        // Journals are written by earlier versions of this enum; renaming the tag
        // or a field would make an existing session unreadable on resume.
        let saved = r#"{"kind":"text","text":"earlier turn"}"#;
        let content: Content = serde_json::from_str(saved).expect("decode");

        assert_eq!(content.as_text(), Some("earlier turn"));
    }
}
