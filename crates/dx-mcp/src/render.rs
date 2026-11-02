//! Turn an MCP `CallToolResult` into bounded model-facing text.
//!
//! The text is bounded while it is built: every block is appended to one
//! buffer, and rendering stops as soon as the byte budget is spent. A server
//! that returns a huge block therefore never has that block copied in full.

use std::borrow::Cow;

use dx_core::tool::truncate_output;
use rmcp::model::{CallToolResult, ContentBlock, ResourceContents};

/// Render a result into text no larger than `limit` bytes.
///
/// The flag reports whether the text was cut to fit, exactly as
/// [`truncate_output`] does; the notice it appends is that function's, so the
/// rendered text matches the unbounded rendering whenever the result fits.
pub fn render(result: &CallToolResult, limit: usize) -> (String, bool) {
    let (mut buffer, rendered) = render_blocks(result.content.iter(), limit);

    // `structuredContent` is the machine-readable duplicate of the text blocks.
    // It is only shown when the server sent no text at all, so a server that
    // returns both does not double its answer.
    if !rendered && let Some(structured) = &result.structured_content {
        push_capped(&mut buffer, &structured_text(structured), limit);
    }

    let (text, truncated) = truncate_output(buffer, limit);

    (text, truncated)
}

/// Render `blocks` into one newline-joined buffer, stopping at `limit`.
///
/// The buffer is longer than `limit` only when the joined text was cut short,
/// which is what tells [`truncate_output`] to cut it. Blocks after that point
/// are not visited at all: their text is never rendered or copied. The flag
/// reports whether any block rendered text, which decides the structured
/// fallback.
fn render_blocks<'a>(
    blocks: impl Iterator<Item = &'a ContentBlock>,
    limit: usize,
) -> (String, bool) {
    let mut buffer = String::new();
    let mut rendered = false;

    for block in blocks {
        let Some(part) = part_of(block) else {
            continue;
        };

        if rendered && !push_capped(&mut buffer, "\n", limit) {
            return (buffer, true);
        }

        rendered = true;

        if !part.append(&mut buffer, limit) {
            return (buffer, true);
        }
    }

    (buffer, rendered)
}

/// Append as much of `text` as the budget allows, plus the character that
/// crosses it.
///
/// Returns `true` only when all of `text` was appended and the buffer is still
/// within `limit`, so the caller may continue. `false` means the buffer already
/// holds as much as the result can keep and is longer than `limit`, which is
/// what leaves [`truncate_output`] something to cut. Taking a whole character
/// past the limit rather than a byte-truncated prefix keeps the buffer a valid
/// string prefix, so the final cut is the one an unbounded rendering would get.
fn push_capped(buffer: &mut String, text: &str, limit: usize) -> bool {
    if buffer.len().saturating_add(text.len()) <= limit {
        buffer.push_str(text);

        return true;
    }

    let room = limit.saturating_sub(buffer.len());
    let mut end = room.min(text.len());

    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }

    // A cut that lands exactly on the limit would leave `truncate_output`
    // nothing to cut, so the next character is taken as well.
    if end == room && end < text.len() {
        end += 1;

        while end < text.len() && !text.is_char_boundary(end) {
            end += 1;
        }
    }

    buffer.push_str(&text[..end]);

    buffer.len() <= limit
}

/// One block's contribution to the rendered text, before it is appended.
enum Part<'a> {
    /// Text the block already holds, or a placeholder built for it.
    Text(Cow<'a, str>),
    /// An embedded text resource, kept in pieces so a huge body is never
    /// formatted into one string first.
    Embedded { uri: &'a str, text: &'a str },
}

impl Part<'_> {
    /// Append the part, stopping at the budget; `false` means the result was
    /// cut short.
    fn append(&self, buffer: &mut String, limit: usize) -> bool {
        match self {
            Self::Text(text) => push_capped(buffer, text, limit),
            Self::Embedded { uri, text } => {
                push_capped(buffer, uri, limit)
                    && push_capped(buffer, "\n", limit)
                    && push_capped(buffer, text, limit)
            }
        }
    }
}

/// One block's text, borrowed when the block already holds it.
fn part_of(block: &ContentBlock) -> Option<Part<'_>> {
    match block {
        ContentBlock::Text(text) => Some(Part::Text(Cow::Borrowed(text.text.as_str()))),
        ContentBlock::Image(image) => Some(Part::Text(Cow::Owned(format!(
            "[image content: {}; {}]",
            image.mime_type,
            human_bytes(image.data.len())
        )))),
        ContentBlock::Audio(audio) => Some(Part::Text(Cow::Owned(format!(
            "[audio content: {}; {}]",
            audio.mime_type,
            human_bytes(audio.data.len())
        )))),
        ContentBlock::Resource(resource) => match &resource.resource {
            ResourceContents::TextResourceContents { uri, text, .. } => {
                Some(Part::Embedded { uri, text })
            }
            ResourceContents::BlobResourceContents { uri, blob, .. } => {
                Some(Part::Text(Cow::Owned(format!(
                    "{uri}\n[binary content; {}]",
                    human_bytes(blob.len())
                ))))
            }
            // `ResourceContents` is also `#[non_exhaustive]`. Dropping an
            // unknown shape is better than an empty part, which would add a
            // blank line between the blocks around it.
            _ => None,
        },
        ContentBlock::ResourceLink(link) => Some(Part::Text(Cow::Borrowed(link.uri.as_str()))),
        // `ContentBlock` is `#[non_exhaustive]`: a newer server may send a
        // block this client does not know. It is left out rather than
        // rendered as noise the model cannot act on.
        _ => None,
    }
}

/// The compact JSON a result is shown as when it has no renderable block.
fn structured_text(structured: &serde_json::Value) -> String {
    match serde_json::to_string_pretty(structured) {
        Ok(json) => json,
        Err(error) => format!("[unrenderable structured content: {error}]"),
    }
}

/// A short human-readable size for a base64 payload.
fn human_bytes(len: usize) -> String {
    if len >= 1024 {
        format!("{} KiB", len.div_ceil(1024))
    } else {
        format!("{len} B")
    }
}

#[cfg(test)]
mod tests {
    use super::{human_bytes, render, render_blocks};
    use dx_core::tool::truncate_output;
    use rmcp::model::{
        AudioContent, CallToolResult, ContentBlock, ImageContent, Resource, ResourceContents,
    };

    const ROOMY: usize = 1024;

    fn text(body: &str) -> ContentBlock {
        ContentBlock::text(body)
    }

    fn image(mime: &str, data: &str) -> ContentBlock {
        ContentBlock::Image(ImageContent::new(data, mime))
    }

    fn link(uri: &str) -> ContentBlock {
        ContentBlock::ResourceLink(Resource::new(uri, "res"))
    }

    fn result(content: Vec<ContentBlock>) -> CallToolResult {
        CallToolResult::success(content)
    }

    /// The rendering before E17, kept as the oracle: every block is cloned and
    /// joined, and only then is the size bound applied.
    fn unbounded_render(result: &CallToolResult) -> String {
        let mut parts = Vec::new();

        for content in &result.content {
            match content {
                ContentBlock::Text(text) => parts.push(text.text.clone()),
                ContentBlock::Image(image) => parts.push(format!(
                    "[image content: {}; {}]",
                    image.mime_type,
                    human_bytes(image.data.len())
                )),
                ContentBlock::Audio(audio) => parts.push(format!(
                    "[audio content: {}; {}]",
                    audio.mime_type,
                    human_bytes(audio.data.len())
                )),
                ContentBlock::Resource(resource) => match &resource.resource {
                    ResourceContents::TextResourceContents { uri, text, .. } => {
                        parts.push(format!("{uri}\n{text}"))
                    }
                    ResourceContents::BlobResourceContents { uri, blob, .. } => parts.push(
                        format!("{uri}\n[binary content; {}]", human_bytes(blob.len())),
                    ),
                    _ => {}
                },
                ContentBlock::ResourceLink(link) => parts.push(link.uri.clone()),
                _ => {}
            }
        }

        if parts.is_empty()
            && let Some(structured) = &result.structured_content
        {
            parts.push(match serde_json::to_string_pretty(structured) {
                Ok(json) => json,
                Err(error) => format!("[unrenderable structured content: {error}]"),
            });
        }

        parts.join("\n")
    }

    /// Results whose rendering exercises every block shape and separator.
    fn fixtures() -> Vec<(&'static str, CallToolResult)> {
        let mut structured_only = CallToolResult::success(Vec::new());
        structured_only.structured_content = Some(serde_json::json!({ "answer": 42 }));

        let mut empty_text_and_structured = CallToolResult::success(vec![text("")]);
        empty_text_and_structured.structured_content = Some(serde_json::json!({ "answer": 42 }));

        let embedded_text = ContentBlock::resource(ResourceContents::text("body", "file:///a.txt"));
        let embedded_blob =
            ContentBlock::resource(ResourceContents::blob("YQ==".repeat(1024), "file:///b.bin"));

        vec![
            ("empty", CallToolResult::success(Vec::new())),
            ("structured only", structured_only),
            ("empty text plus structured", empty_text_and_structured),
            ("one text block", result(vec![text("short")])),
            (
                "many text blocks",
                result((0..40).map(|i| text(&format!("block {i}"))).collect()),
            ),
            (
                "empty block between text",
                result(vec![text("first"), text(""), text("third")]),
            ),
            (
                "multibyte text",
                result(vec![text("日本語のテキスト"), text("ééé")]),
            ),
            ("one huge block", result(vec![text(&"日本語".repeat(2000))])),
            (
                "non-text blocks",
                result(vec![
                    image("image/png", &"a".repeat(12 * 1024)),
                    link("file:///work/notes.md"),
                    ContentBlock::Audio(AudioContent::new("YQ==", "audio/wav")),
                    embedded_text,
                    embedded_blob,
                    text("tail"),
                ]),
            ),
        ]
    }

    #[test]
    fn bounded_rendering_is_byte_identical_to_the_unbounded_rendering() {
        // Limits around the block boundaries, the truncation notice, and the
        // multibyte boundaries of the fixtures.
        let limits = [
            0, 1, 2, 3, 5, 8, 13, 32, 33, 34, 64, 200, 1000, 3000, 9000, 100_000,
        ];

        for (name, result) in fixtures() {
            let joined = unbounded_render(&result);

            for limit in limits {
                let expected = truncate_output(joined.clone(), limit);

                assert_eq!(render(&result, limit), expected, "{name} at {limit} bytes");
            }

            // The exact-fit boundary: one byte over must truncate, the exact
            // length must not.
            let exact = truncate_output(joined.clone(), joined.len());

            assert_eq!(
                render(&result, joined.len()),
                exact,
                "{name} exactly at its length"
            );

            if !joined.is_empty() {
                let under = truncate_output(joined.clone(), joined.len() - 1);

                assert_eq!(
                    render(&result, joined.len() - 1),
                    under,
                    "{name} one byte under its length"
                );
            }
        }
    }

    #[test]
    fn a_result_over_budget_stops_consuming_blocks() {
        // The one documented performance counter in this module: the renderer
        // must not visit the blocks after the budget is spent, so a huge result
        // is never copied in full.
        let blocks = [
            text(&"x".repeat(4096)),
            text("never rendered"),
            text("never rendered either"),
        ];
        let mut visited = 0;
        let (buffer, rendered) = render_blocks(blocks.iter().inspect(|_| visited += 1), 64);

        assert!(rendered);
        assert_eq!(visited, 1, "{visited} blocks were visited");
        assert!(buffer.len() > 64 && buffer.len() <= 68, "{}", buffer.len());
    }

    #[test]
    fn text_blocks_are_joined_in_order() {
        let (rendered, truncated) = render(&result(vec![text("first"), text("second")]), ROOMY);

        assert_eq!(rendered, "first\nsecond");
        assert!(!truncated);
    }

    #[test]
    fn image_and_link_blocks_become_placeholders() {
        let (rendered, _) = render(
            &result(vec![
                image("image/png", &"a".repeat(12 * 1024)),
                link("file:///work/notes.md"),
            ]),
            ROOMY,
        );

        assert!(
            rendered.contains("[image content: image/png; 12 KiB]"),
            "{rendered}"
        );
        assert!(rendered.contains("file:///work/notes.md"), "{rendered}");
    }

    #[test]
    fn structured_content_is_only_used_when_no_block_was_rendered() {
        let with_text = CallToolResult::success(vec![text("prose")]);
        let (rendered, _) = render(&with_text, ROOMY);

        assert_eq!(rendered, "prose");

        // `CallToolResult::structured` also fills `content` with the compact
        // JSON, so the empty-text fallback is set up explicitly here.
        let mut structured = CallToolResult::success(Vec::new());
        structured.structured_content = Some(serde_json::json!({ "answer": 42 }));

        let (rendered, _) = render(&structured, ROOMY);

        assert!(rendered.contains("answer"), "{rendered}");
        assert!(rendered.contains("42"), "{rendered}");
    }

    #[test]
    fn an_empty_result_renders_empty_text() {
        let (rendered, truncated) = render(&result(Vec::new()), ROOMY);

        assert!(rendered.is_empty());
        assert!(!truncated);
    }
}
