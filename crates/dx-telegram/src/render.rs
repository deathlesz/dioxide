use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use teloxide_core::types::{MessageEntity, MessageEntityKind as Kind};

#[derive(Default)]
pub(crate) struct Chunk {
    pub text: String,
    pub entities: Vec<MessageEntity>,
}

// Telegram counts both entity offsets and lengths in UTF-16 code units.
#[derive(Default)]
struct Writer {
    chunks: Vec<Chunk>,
    used: usize,
    styles: Vec<Kind>,
}

impl Writer {
    fn push(&mut self, text: &str) {
        for c in text.chars() {
            if self.chunks.is_empty() || self.used + c.len_utf16() > 4096 {
                self.chunks.push(Chunk::default());
                self.used = 0;
            }
            let chunk = self.chunks.last_mut().expect("chunk created");
            chunk.text.push(c);
            if let Some(style) = self.styles.last() {
                if let Some(last) = chunk.entities.last_mut()
                    && &last.kind == style
                    && last.offset + last.length == self.used
                {
                    last.length += c.len_utf16();
                } else {
                    chunk.entities.push(MessageEntity::new(
                        style.clone(),
                        self.used,
                        c.len_utf16(),
                    ));
                }
            }
            self.used += c.len_utf16();
        }
    }

    fn newline(&mut self) {
        if self.chunks.last().is_some_and(|c| !c.text.ends_with('\n')) {
            self.push("\n");
        }
    }
}

pub(crate) fn plain(text: &str) -> Vec<Chunk> {
    let mut out = Writer::default();
    out.push(text);
    out.chunks
}

pub(crate) fn format(text: &str) -> Vec<Chunk> {
    let mut out = Writer::default();
    for event in Parser::new(text) {
        match event {
            Event::Start(Tag::Strong | Tag::Heading { .. }) => out.styles.push(Kind::Bold),
            Event::Start(Tag::Emphasis) => out.styles.push(Kind::Italic),
            Event::Start(Tag::CodeBlock(_)) => out.styles.push(Kind::Pre { language: None }),
            Event::Start(Tag::Link { dest_url, .. }) => {
                let style = dest_url
                    .parse::<url::Url>()
                    .ok()
                    .filter(|url| matches!(url.scheme(), "http" | "https"))
                    .map_or(Kind::Underline, |url| Kind::TextLink { url });
                out.styles.push(style);
            }
            Event::Start(Tag::Item) => out.push("• "),
            Event::End(tag) => {
                if matches!(
                    tag,
                    TagEnd::Strong
                        | TagEnd::Emphasis
                        | TagEnd::CodeBlock
                        | TagEnd::Link
                        | TagEnd::Heading(_)
                ) {
                    out.styles.pop();
                }
                if matches!(
                    tag,
                    TagEnd::Item | TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::CodeBlock
                ) {
                    out.newline();
                }
            }
            Event::Code(code) => {
                out.styles.push(Kind::Code);
                out.push(&code);
                out.styles.pop();
            }
            Event::Text(s) | Event::Html(s) | Event::InlineHtml(s) => out.push(&s),
            Event::SoftBreak | Event::HardBreak => out.push("\n"),
            Event::Rule => out.push("——\n"),
            _ => {}
        }
    }
    out.chunks
}
