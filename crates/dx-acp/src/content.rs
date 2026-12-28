//! Prompt content conversion and image encoding shared by both protocol versions.

use std::io::Read;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use agent_client_protocol::v1::schema as v1;
use agent_client_protocol::v2::schema as v2;

/// One prompt image decoded from a client content block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PromptImage {
    pub bytes: Vec<u8>,
    pub media_type: String,
}

/// One prompt converted to the text and images dx accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedPrompt {
    pub text: String,
    pub images: Vec<PromptImage>,
}

/// One image encoded for a session update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DisplayImage {
    pub data: String,
    pub media_type: String,
}

/// A protocol-neutral prompt content block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IncomingBlock<'a> {
    Text(&'a str),
    Image {
        data: &'a str,
        mime_type: &'a str,
    },
    ResourceLink {
        name: &'a str,
        uri: &'a str,
        title: Option<&'a str>,
        description: Option<&'a str>,
        mime_type: Option<&'a str>,
    },
    Audio,
    EmbeddedResource,
    Unsupported,
}

pub(crate) fn incoming_v1(block: &v1::ContentBlock) -> IncomingBlock<'_> {
    match block {
        v1::ContentBlock::Text(text) => IncomingBlock::Text(&text.text),
        v1::ContentBlock::Image(image) => IncomingBlock::Image {
            data: &image.data,
            mime_type: &image.mime_type,
        },
        v1::ContentBlock::ResourceLink(link) => IncomingBlock::ResourceLink {
            name: &link.name,
            uri: &link.uri,
            title: link.title.as_deref(),
            description: link.description.as_deref(),
            mime_type: link.mime_type.as_deref(),
        },
        v1::ContentBlock::Audio(_) => IncomingBlock::Audio,
        v1::ContentBlock::Resource(_) => IncomingBlock::EmbeddedResource,
        _ => IncomingBlock::Unsupported,
    }
}

pub(crate) fn incoming_v2(block: &v2::ContentBlock) -> IncomingBlock<'_> {
    match block {
        v2::ContentBlock::Text(text) => IncomingBlock::Text(&text.text),
        v2::ContentBlock::Image(image) => IncomingBlock::Image {
            data: &image.data,
            mime_type: image.mime_type.as_ref(),
        },
        v2::ContentBlock::ResourceLink(link) => IncomingBlock::ResourceLink {
            name: &link.name,
            uri: &link.uri,
            title: link.title.as_deref(),
            description: link.description.as_deref(),
            mime_type: link.mime_type.as_ref().map(AsRef::as_ref),
        },
        v2::ContentBlock::Audio(_) => IncomingBlock::Audio,
        v2::ContentBlock::Resource(_) => IncomingBlock::EmbeddedResource,
        _ => IncomingBlock::Unsupported,
    }
}

const QUEUE_FULL: &str = "prompt queue size limit exceeded";

pub(crate) struct PromptBudget {
    max_image_bytes: usize,
    image_bytes: usize,
    images: usize,
    text_bytes: usize,
}

impl PromptBudget {
    pub(crate) fn new(max_image_bytes: usize) -> Self {
        Self {
            max_image_bytes,
            image_bytes: max_image_bytes.saturating_mul(4),
            images: 64,
            text_bytes: 64 * 1024 * 1024,
        }
    }

    pub(crate) fn charge_text(&mut self, len: usize) -> Result<(), String> {
        self.text_bytes = self.text_bytes.checked_sub(len).ok_or(QUEUE_FULL)?;
        Ok(())
    }

    pub(crate) fn charge_image(&mut self, len: usize, mime_type: &str) -> Result<(), String> {
        if len > self.max_image_bytes {
            return Err("image exceeds the configured size limit".to_owned());
        }
        self.images = self.images.checked_sub(1).ok_or(QUEUE_FULL)?;
        self.image_bytes = self.image_bytes.checked_sub(len).ok_or(QUEUE_FULL)?;
        self.charge_text(mime_type.len())
    }
}

pub(crate) fn prepare_prompt<'a>(
    blocks: impl Iterator<Item = IncomingBlock<'a>>,
    mut budget: PromptBudget,
) -> Result<PreparedPrompt, String> {
    let mut text = String::new();
    let mut append = |budget: &mut PromptBudget, part: &str| -> Result<(), String> {
        if !part.is_empty() {
            if !text.is_empty() {
                budget.charge_text(2)?;
                text.push_str("\n\n");
            }
            budget.charge_text(part.len())?;
            text.push_str(part);
        }
        Ok(())
    };
    let mut images = Vec::new();

    for block in blocks {
        match block {
            IncomingBlock::Text(part) => append(&mut budget, part)?,
            IncomingBlock::Image { data, mime_type } => {
                budget.charge_image(data.len(), mime_type)?;
                if mime_type.trim().is_empty() {
                    return Err("image content must carry a media type".to_owned());
                }
                let bytes = STANDARD
                    .decode(data.as_bytes())
                    .map_err(|_| "image content is not valid base64".to_owned())?;
                if bytes.is_empty() {
                    return Err("image content must not be empty".to_owned());
                }
                images.push(PromptImage {
                    bytes,
                    media_type: mime_type.to_owned(),
                });
            }
            IncomingBlock::ResourceLink {
                name,
                uri,
                title,
                description,
                mime_type,
            } => {
                let reference = format_resource_link(name, uri, title, description, mime_type);
                append(&mut budget, &reference)?;
            }
            IncomingBlock::Audio => {
                return Err("audio prompt content is not supported".to_owned());
            }
            IncomingBlock::EmbeddedResource => {
                return Err("embedded resource prompt content is not supported".to_owned());
            }
            IncomingBlock::Unsupported => {
                return Err("unsupported prompt content block".to_owned());
            }
        }
    }

    if text.trim().is_empty() {
        if images.is_empty() {
            return Err("prompt must not be empty".to_owned());
        }

        let replaced = text.len();
        text = if images.len() == 1 {
            "See the attached image.".to_owned()
        } else {
            "See the attached images.".to_owned()
        };
        budget.charge_text(text.len().saturating_sub(replaced))?;
    }

    Ok(PreparedPrompt { text, images })
}

/// Render one resource link as readable prompt text without fetching it.
pub(crate) fn format_resource_link(
    name: &str,
    uri: &str,
    title: Option<&str>,
    description: Option<&str>,
    mime_type: Option<&str>,
) -> String {
    let label = title
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .or_else(|| {
            let name = name.trim();
            (!name.is_empty()).then_some(name)
        })
        .unwrap_or(uri);
    let mut out = format!("Resource: {label}");

    if let Some(name) = Some(name.trim()).filter(|name| !name.is_empty())
        && name != label
    {
        out.push_str(&format!("\nName: {name}"));
    }

    out.push_str(&format!("\nURI: {uri}"));

    if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty())
        && title != label
    {
        out.push_str(&format!("\nTitle: {title}"));
    }

    if let Some(description) = description
        .map(str::trim)
        .filter(|description| !description.is_empty())
    {
        out.push_str(&format!("\nDescription: {description}"));
    }

    if let Some(mime_type) = mime_type
        .map(str::trim)
        .filter(|mime_type| !mime_type.is_empty())
    {
        out.push_str(&format!("\nMIME type: {mime_type}"));
    }

    out
}

/// Read and encode one session image for display, respecting the configured limit.
pub(crate) fn encode_image_file(
    path: &Path,
    max_encoded_bytes: usize,
) -> Result<DisplayImage, String> {
    let bytes = read_bounded_image(path, max_encoded_bytes)?;
    let data = STANDARD.encode(&bytes);

    if data.len() > max_encoded_bytes {
        return Err("image exceeds the configured size limit".to_owned());
    }

    let media_type = image_mime_type(path);

    Ok(DisplayImage { data, media_type })
}

fn image_mime_type(path: &Path) -> String {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png".to_owned(),
        Some("jpg" | "jpeg") => "image/jpeg".to_owned(),
        Some("gif") => "image/gif".to_owned(),
        Some("webp") => "image/webp".to_owned(),
        _ => "application/octet-stream".to_owned(),
    }
}

fn read_bounded_image(path: &Path, max_encoded_bytes: usize) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|_| "image is unavailable".to_owned())?;
    let metadata = file
        .metadata()
        .map_err(|_| "image is unavailable".to_owned())?;

    if !metadata.is_file() {
        return Err("image is unavailable".to_owned());
    }

    let raw_limit = (max_encoded_bytes / 4).saturating_mul(3).max(3);
    let mut bytes = Vec::new();
    file.take(raw_limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "image is unavailable".to_owned())?;

    if bytes.len() > raw_limit {
        return Err("image exceeds the configured size limit".to_owned());
    }

    let encoded = encoded_size(bytes.len());
    if encoded > max_encoded_bytes {
        return Err("image exceeds the configured size limit".to_owned());
    }

    Ok(bytes)
}

pub(crate) fn encoded_size(raw: usize) -> usize {
    raw.div_ceil(3).saturating_mul(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepare_prompt_v1(blocks: &[v1::ContentBlock]) -> Result<PreparedPrompt, String> {
        prepare_prompt(blocks.iter().map(incoming_v1), PromptBudget::new(1024))
    }

    fn png_bytes() -> Vec<u8> {
        b"\x89PNG\r\n\x1a\n".to_vec()
    }

    fn png_base64() -> String {
        STANDARD.encode(png_bytes())
    }

    #[test]
    fn text_blocks_are_preserved_in_order() {
        let blocks = vec![
            v1::ContentBlock::Text(v1::TextContent::new("first")),
            v1::ContentBlock::Text(v1::TextContent::new("second")),
        ];
        let prepared = prepare_prompt_v1(&blocks).expect("prompt");

        assert_eq!(prepared.text, "first\n\nsecond");
        assert!(prepared.images.is_empty());
    }

    #[test]
    fn text_and_image_blocks_are_both_kept() {
        let blocks = vec![
            v1::ContentBlock::Text(v1::TextContent::new("look")),
            v1::ContentBlock::Image(v1::ImageContent::new(png_base64(), "image/png")),
        ];
        let prepared = prepare_prompt_v1(&blocks).expect("prompt");

        assert_eq!(prepared.text, "look");
        assert_eq!(prepared.images.len(), 1);
        assert_eq!(prepared.images[0].bytes, png_bytes());
        assert_eq!(prepared.images[0].media_type, "image/png");
    }

    #[test]
    fn image_only_prompt_gets_a_placeholder_text() {
        let blocks = [v2::ContentBlock::Image(v2::ImageContent::new(
            png_base64(),
            "image/png",
        ))];
        let prepared = prepare_prompt(blocks.iter().map(incoming_v2), PromptBudget::new(1024))
            .expect("prompt");

        assert_eq!(prepared.text, "See the attached image.");
        assert_eq!(prepared.images.len(), 1);
    }

    #[test]
    fn resource_link_becomes_readable_text_without_fetching() {
        let link = v1::ResourceLink::new("notes.md", "file:///tmp/notes.md")
            .title("Design notes")
            .description("Architecture overview")
            .mime_type("text/markdown");
        let blocks = vec![v1::ContentBlock::ResourceLink(link)];
        let prepared = prepare_prompt_v1(&blocks).expect("prompt");

        assert!(prepared.text.contains("Design notes"));
        assert!(prepared.text.contains("file:///tmp/notes.md"));
        assert!(prepared.text.contains("Architecture overview"));
        assert!(prepared.text.contains("text/markdown"));
        assert!(prepared.images.is_empty());
    }

    #[test]
    fn audio_and_embedded_resources_are_rejected() {
        let audio = vec![v1::ContentBlock::Audio(v1::AudioContent::new(
            "AAAA",
            "audio/png",
        ))];
        let error = prepare_prompt_v1(&audio).expect_err("audio");
        assert!(error.contains("audio"), "{error}");

        let embedded = vec![v1::ContentBlock::Resource(v1::EmbeddedResource::new(
            v1::EmbeddedResourceResource::TextResourceContents(v1::TextResourceContents::new(
                "text",
                "file:///tmp/a.txt",
            )),
        ))];
        let error = prepare_prompt_v1(&embedded).expect_err("embedded");
        assert!(error.contains("embedded resource"), "{error}");
    }

    #[test]
    fn empty_and_invalid_base64_prompts_are_rejected() {
        assert!(prepare_prompt_v1(&[]).is_err());
        assert!(prepare_prompt_v1(&[v1::ContentBlock::Text(v1::TextContent::new("   "))]).is_err());

        let invalid = vec![v1::ContentBlock::Image(v1::ImageContent::new(
            "not base64!",
            "image/png",
        ))];
        let error = prepare_prompt_v1(&invalid).expect_err("invalid image");
        assert!(error.contains("base64"), "{error}");
    }

    #[test]
    fn oversized_image_file_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("image.png");
        std::fs::write(&path, png_bytes()).expect("write image");

        let error = encode_image_file(&path, 4).expect_err("oversized");
        assert!(error.contains("size limit"), "{error}");
    }
}
