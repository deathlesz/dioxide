//! Bounded, UTF-8-safe file reading, and image reading.
//!
//! Line ranges keep their 1-based inclusive behavior. A byte offset reads a
//! bounded window for files that are one enormous line, where line ranges
//! cannot make progress. A PNG, JPEG, WebP, or GIF is recognized from its magic
//! bytes and returned as an image reference instead of text, because a
//! chat-completions tool message cannot carry pixels.

use dx_core::tool::{BuiltinTool, ToolAction, ToolMetadata};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use dx_core::tool::{
    LineRange, Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput, ToolSpec,
    truncate_output,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::attachments::{
    AttachmentStore, caption, check_raw_size_fits, encoded_limit_message, encoded_size,
    image_magic, sniff_image,
};
use crate::fsutil::{BoundedReadError, blocking, read_bounded, regular_file_metadata};
use crate::paths;

pub const MAX_LINES: usize = 2000;
pub const MAX_BYTES: usize = 50 * 1024;

/// Bytes read to recognize an image before the text path opens the file.
///
/// Every container states its dimensions in a leading header, but a JPEG may
/// carry a large EXIF/ICC segment before its frame header, so the window is
/// generous rather than minimal.
const SNIFF_BYTES: usize = 64 * 1024;

/// Bytes one line may occupy before line mode gives up on it.
///
/// A line larger than the whole output budget cannot be returned by a line
/// range in any useful way, so it is never buffered in full: the read stops at
/// the budget and reports the byte offset where the line starts.
const MAX_LINE_BYTES: usize = MAX_BYTES;

/// Bytes a whole-file scan may read before line counting stops.
///
/// Counting the lines after the output budget is full is what lets a caller
/// continue from `start_line`, but it must not walk a huge file to its end. Past
/// this budget the count is reported as a lower bound.
const MAX_SCAN_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct ReadArgs {
    path: String,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
    #[serde(default)]
    byte_offset: Option<usize>,
}

#[derive(Debug)]
pub struct ReadFileTool {
    attachments: Arc<dyn AttachmentStore>,
}

impl ReadFileTool {
    pub fn new(attachments: Arc<dyn AttachmentStore>) -> Self {
        Self { attachments }
    }
}

impl BuiltinTool for ReadFileTool {
    const META: ToolMetadata = ToolMetadata {
        name: "read_file",
        label: "Read",
        action: Some(&ToolAction::Read),
        guidance: Some((10, "Read a text file")),
        log_name: true,
    };
}

#[async_trait]
impl Tool for ReadFileTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Read a bounded range of a UTF-8 text file. Lines are 1-based and the \
                          range is inclusive. For a file that is one long line, pass byte_offset \
                          (zero-based) instead; the response reports the next offset when \
                          truncated. A PNG, JPEG, WebP, or GIF is returned as an image you can \
                          see, with a caption naming its dimensions."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, absolute or relative to the launch directory" },
                    "start_line": { "type": "integer", "minimum": 1, "description": "First line to read (default 1)" },
                    "end_line": { "type": "integer", "minimum": 1, "description": "Last line to read (default end of file)" },
                    "byte_offset": { "type": "integer", "minimum": 0, "description": "Zero-based byte offset; cannot be combined with start_line or end_line" }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: ReadArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;

        let path = paths::resolve(&ctx.launch_dir, &args.path);
        let scope = paths::PathScope::from_context(ctx);
        let attachments = Arc::clone(&self.attachments);
        let max_image_encoded_bytes = ctx.max_image_encoded_bytes;
        let max_output_bytes = ctx.max_output_bytes;

        // Every read is blocking filesystem work, so it runs off the runtime and
        // a cancelled call can report as indeterminate instead of pinning a
        // worker thread.
        blocking(move || {
            read(
                &path,
                &args,
                max_image_encoded_bytes,
                max_output_bytes,
                &*attachments,
                &scope,
            )
        })
        .await
    }
}

fn read(
    path: &Path,
    args: &ReadArgs,
    max_image_encoded_bytes: usize,
    max_output_bytes: usize,
    attachments: &dyn AttachmentStore,
    scope: &paths::PathScope,
) -> Result<ToolOutput, ToolError> {
    if path.is_dir() {
        return Err(ToolError::Failed(format!(
            "{} is a directory",
            path.display()
        )));
    }

    if args.byte_offset.is_none()
        && args.start_line.is_none()
        && args.end_line.is_none()
        && let Some(image) = read_image(path, max_image_encoded_bytes, attachments, scope)?
    {
        return Ok(image);
    }

    if let Some(offset) = args.byte_offset {
        if args.start_line.is_some() || args.end_line.is_some() {
            return Err(ToolError::InvalidArguments(
                "byte_offset cannot be combined with start_line or end_line".to_owned(),
            ));
        }

        return read_bytes(path, offset, max_output_bytes, scope);
    }

    read_lines(path, args, max_output_bytes, scope)
}

/// Room reserved for continuation and line-ending notes inside the configured
/// output limit. With the default limit the read budget remains [`MAX_BYTES`].
const NOTE_RESERVE: usize = 512;

/// Note `truncate_output` appends when clipping to the configured limit.
const TRUNCATE_NOTE: &str = "\n(truncated to fit the output limit)";

/// Bytes `truncate_output` reserves when clipping to the configured limit.
///
/// Reserving them for line reads keeps every complete content line the read
/// represented from being cut by that final clip, so the reported range
/// matches what is shown.
const TRUNCATE_NOTE_RESERVE: usize = TRUNCATE_NOTE.len();

/// Content bytes a byte-offset read may return inside the output limit.
fn content_budget(max_output_bytes: usize) -> usize {
    let limit = max_output_bytes.max(1);
    let reserve = if limit > TRUNCATE_NOTE_RESERVE {
        NOTE_RESERVE.min(limit / 2)
    } else {
        0
    };

    (limit - reserve).min(MAX_BYTES)
}

/// Content bytes a line read may return inside the output limit.
fn line_content_budget(max_output_bytes: usize) -> usize {
    let limit = max_output_bytes.max(1);
    let mut reserve = NOTE_RESERVE.min(limit / 2);

    if limit > TRUNCATE_NOTE_RESERVE {
        reserve = reserve.max(TRUNCATE_NOTE_RESERVE);
    }

    (limit - reserve).min(MAX_BYTES)
}

/// Return the file as an image when it is one, otherwise `None`.
///
/// Only the leading bytes are read first, so a text file costs one small read.
/// The bytes are then committed to session storage through [`AttachmentStore`],
/// which is what makes the reference survive resume: the provider reads the file
/// at request time.
fn read_image(
    path: &Path,
    max_encoded_bytes: usize,
    attachments: &dyn AttachmentStore,
    scope: &paths::PathScope,
) -> Result<Option<ToolOutput>, ToolError> {
    let mut file = open(path)?;
    let mut bytes = Vec::new();

    (&mut file)
        .take(SNIFF_BYTES as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| ToolError::Failed(format!("cannot read {}: {error}", path.display())))?;

    let Some(sniffed) = sniff_image(&bytes) else {
        if let Some(container) = image_magic(&bytes) {
            return Err(ToolError::Failed(format!(
                "{} looks like a {container} image, but its dimensions could not be read from the \
                 file header",
                path.display()
            )));
        }

        return Ok(None);
    };

    // The encoded form is what the provider sends, so a file that cannot fit the
    // limit is refused before it is buffered: the same base64 size rule the
    // attachment path applies, checked on the length alone.
    let file_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let total = if bytes.len() == SNIFF_BYTES {
        file.metadata()
            .map_err(|error| {
                ToolError::Failed(format!("cannot inspect {}: {error}", path.display()))
            })?
            .len()
            .max(file_bytes)
    } else {
        file_bytes
    };

    check_raw_size_fits(total, max_encoded_bytes).map_err(ToolError::Failed)?;

    let max_raw = (u64::try_from(max_encoded_bytes).unwrap_or(u64::MAX) / 4).saturating_mul(3);
    let remaining_limit = max_raw.saturating_sub(file_bytes);

    // The whole file is needed for the stored bytes, so the sniff only decides
    // whether a second read happens. The store receives that same sniff result
    // instead of parsing the header again.
    let rest = read_bounded(&mut file, remaining_limit).map_err(|error| match error {
        BoundedReadError::TooLarge => ToolError::Failed(encoded_limit_message(
            encoded_size(max_raw.saturating_add(1)),
            max_encoded_bytes,
        )),
        BoundedReadError::Io(error) => {
            ToolError::Failed(format!("cannot read {}: {error}", path.display()))
        }
    })?;

    bytes.extend_from_slice(&rest);

    let image = attachments.store(&sniffed, &bytes, max_encoded_bytes)?;
    let caption = caption(path, &image);
    let metadata = json!({
        "path": path.display().to_string(),
        "media_type": image.media_type.clone(),
        "width": image.width,
        "height": image.height,
        "bytes": image.bytes,
        "image": true,
    });

    let facts = scope.facts(vec![scope.file(path)]);

    Ok(Some(ToolOutput {
        content: caption,
        truncated: false,
        metadata: Some(metadata),
        images: vec![image],
        facts: Some(facts),
    }))
}

fn read_lines(
    path: &Path,
    args: &ReadArgs,
    max_output_bytes: usize,
    scope: &paths::PathScope,
) -> Result<ToolOutput, ToolError> {
    let file = open(path)?;
    let budget = line_content_budget(max_output_bytes);
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut offset = 0_usize;
    let mut line_number = 0_usize;
    let mut total_lines = 0_usize;
    let mut selected_lines = 0_usize;
    let start = args.start_line.unwrap_or(1).max(1);
    let end = args.end_line.unwrap_or(usize::MAX);
    let mut rendered = String::new();
    let mut used = 0_usize;
    let mut written = 0_usize;
    let mut truncated = false;
    let mut overlong = false;
    let mut next_byte_offset = None;
    let mut crlf_lines = 0_usize;
    let mut lf_lines = 0_usize;
    let mut scan_stopped = false;
    let mut reached_start = false;

    if end < start {
        return Err(ToolError::InvalidArguments(format!(
            "end_line {end} is before start_line {start}"
        )));
    }

    loop {
        // Counting every line of a file that is far larger than the output is
        // the same unbounded scan the output budget exists to prevent, so the
        // count stops at a whole-file budget and is reported as a lower bound.
        if offset >= MAX_SCAN_BYTES {
            scan_stopped = true;

            break;
        }

        line.clear();

        // One byte past the budget tells "line ended at the limit" apart from
        // "the line is longer than this tool will buffer".
        let (read, ended) = read_line(&mut reader, &mut line).map_err(|error| {
            ToolError::Failed(format!("cannot read {}: {error}", path.display()))
        })?;

        if read == 0 {
            break;
        }

        line_number += 1;
        total_lines = line_number;
        if line_number == start {
            reached_start = true;
        }

        let line_start = offset;

        offset += read;

        if !ended && read > MAX_LINE_BYTES {
            // The rest of this line is not read: a single line that large is
            // only readable through byte_offset, and skipping it could walk an
            // endless non-regular file.
            if !truncated {
                overlong = true;
                truncated = true;
            }
            next_byte_offset.get_or_insert(line_start);

            break;
        }

        let text = std::str::from_utf8(&line).map_err(|_| not_utf8(path))?;
        let text = text.strip_suffix('\n').unwrap_or(text);

        // The carriage return is stripped for display, so the reader has to
        // report it: a multi-line `edit_file` old_text copied from this output
        // can never match a CRLF file byte-for-byte. Only lines the caller asked
        // for are counted, because the report tells the model how to build that
        // edit and a line it never saw cannot guide one.
        let (text, carriage_return) = match text.strip_suffix('\r') {
            Some(text) => (text, true),
            None => (text, false),
        };

        if line_number < start || line_number > end {
            continue;
        }

        if carriage_return {
            crlf_lines += 1;
        } else if ended {
            lf_lines += 1;
        }

        selected_lines += 1;

        if truncated {
            continue;
        }

        let cost = text.len() + 1;

        if written >= MAX_LINES || used + cost > budget {
            truncated = true;
            next_byte_offset.get_or_insert(line_start);

            continue;
        }

        rendered.push_str(text);
        rendered.push('\n');

        used += cost;
        written += 1;
    }

    // A scan that stopped before the requested range ended has more lines it
    // never showed, and the only useful continuation is a byte offset.
    if scan_stopped && line_number < end {
        truncated = true;
        next_byte_offset.get_or_insert(offset);
    }

    // A scan stopped at a byte budget never saw the whole file, so its counts say
    // nothing about where `start_line` falls.
    if !truncated && !scan_stopped {
        if total_lines == 0 && start > 1 {
            return Err(ToolError::Failed(format!(
                "start_line {start} is beyond the end of {} which has 0 lines",
                path.display()
            )));
        }

        if total_lines > 0 && start > total_lines {
            return Err(ToolError::Failed(format!(
                "start_line {start} is beyond the end of {} which has {total_lines} lines",
                path.display()
            )));
        }
    }

    if truncated {
        let next_offset = next_byte_offset.unwrap_or(offset);
        let selected = if scan_stopped {
            format!("at least {selected_lines}")
        } else {
            selected_lines.to_string()
        };

        if scan_stopped && !reached_start {
            rendered.push_str(&format!(
                "\n[truncated: the scan stopped after {MAX_SCAN_BYTES} bytes at line \
                 {line_number} before reaching start_line={start}; continue with \
                 byte_offset={next_offset}]\n"
            ));
        } else if written == 0 {
            // Repeating the same start_line would return the same nothing, so
            // the only useful continuation is the byte offset.
            let reason = if overlong {
                format!("the first selected line is longer than {MAX_LINE_BYTES} bytes")
            } else {
                format!("the first selected line does not fit in {budget} bytes")
            };

            rendered.push_str(&format!(
                "\n[truncated: {reason}, which line mode cannot return; continue with \
                 byte_offset={next_offset}]\n"
            ));
        } else {
            let next_line = start + written;

            rendered.push_str(&format!(
                "\n[truncated: showed {written} of {selected} selected lines; continue with \
                 start_line={next_line} or byte_offset={next_offset}]\n"
            ));
        }
    }

    let line_endings = (crlf_lines + lf_lines > 0).then(|| line_ending_style(crlf_lines, lf_lines));

    if crlf_lines > 0 {
        rendered.push_str(&format!(
            "\n[line endings: {style}; the trailing \\r of every line above was stripped \
             for display, so a multi-line edit_file old_text must contain the \\r bytes]\n",
            style = line_ending_style(crlf_lines, lf_lines)
        ));
    }

    if rendered.len() > max_output_bytes.max(1) {
        let (fitted, _) = truncate_output(rendered, max_output_bytes.max(1));

        rendered = fitted;
        truncated = true;
    }

    let next_line = (truncated && written > 0).then_some(start + written);
    let mut file = scope.file(path);
    if written > 0 {
        let first_line = u32::try_from(start).unwrap_or(u32::MAX);
        let last_line =
            u32::try_from(start.saturating_add(written.saturating_sub(1))).unwrap_or(u32::MAX);
        file.read_range = Some(LineRange {
            first_line,
            last_line,
        });
    }
    let facts = scope.facts(vec![file]);
    let metadata = json!({
        "path": path.display().to_string(),
        "start_line": start,
        "lines_returned": written,
        "total_lines": total_lines,
        "total_lines_at_least": scan_stopped,
        "truncated": truncated,
        "line_endings": line_endings,
        "next_line": next_line,
        "next_byte_offset": next_byte_offset,
        "bytes_returned": used,
    });

    Ok(ToolOutput {
        content: rendered,
        truncated,
        metadata: Some(metadata),
        images: Vec::new(),
        facts: Some(facts),
    })
}

/// The line-ending style of the lines read so far, from the stripped `\r`.
fn line_ending_style(crlf_lines: usize, lf_lines: usize) -> &'static str {
    match (crlf_lines, lf_lines) {
        (0, _) => "LF",
        (_, 0) => "CRLF",
        _ => "mixed",
    }
}

/// Read one line, stopping at the line budget.
///
/// Returns the bytes read and whether a newline ended the line within the
/// budget. A line longer than [`MAX_LINE_BYTES`] leaves the rest unread in the
/// reader; the caller stops instead of scanning it.
fn read_line(
    reader: &mut std::io::BufReader<File>,
    line: &mut Vec<u8>,
) -> std::io::Result<(usize, bool)> {
    let read = reader
        .by_ref()
        .take(MAX_LINE_BYTES as u64 + 1)
        .read_until(b'\n', line)?;

    Ok((read, line.last() == Some(&b'\n')))
}

fn read_bytes(
    path: &Path,
    offset: usize,
    max_output_bytes: usize,
    scope: &paths::PathScope,
) -> Result<ToolOutput, ToolError> {
    let mut file = open(path)?;
    let file_bytes = file
        .metadata()
        .map_err(|error| ToolError::Failed(format!("cannot inspect {}: {error}", path.display())))?
        .len() as usize;

    if offset > file_bytes {
        return Err(ToolError::Failed(format!(
            "byte_offset {offset} is beyond the end of {} ({file_bytes} bytes)",
            path.display()
        )));
    }

    if offset == file_bytes {
        let facts = scope.facts(vec![scope.file(path)]);

        return Ok(ToolOutput {
            content: String::new(),
            truncated: false,
            metadata: Some(json!({
                "path": path.display().to_string(),
                "byte_offset": offset,
                "bytes_returned": 0,
                "file_bytes": file_bytes,
                "total_lines": Value::Null,
                "truncated": false,
                "next_byte_offset": Value::Null,
            })),
            images: Vec::new(),
            facts: Some(facts),
        });
    }

    file.seek(SeekFrom::Start(offset as u64))
        .map_err(|error| ToolError::Failed(format!("cannot seek {}: {error}", path.display())))?;

    let window = content_budget(max_output_bytes).min(file_bytes - offset);
    let mut bytes = vec![0_u8; window];
    let read = file
        .read(&mut bytes)
        .map_err(|error| ToolError::Failed(format!("cannot read {}: {error}", path.display())))?;

    bytes.truncate(read);

    if offset > 0
        && bytes
            .first()
            .is_some_and(|byte| byte & 0b1100_0000 == 0b1000_0000)
    {
        return Err(inside_character(path, offset));
    }

    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) => {
            let valid = &bytes[..error.valid_up_to()];

            match error.error_len() {
                // Incomplete UTF-8 at the actual end of the file is malformed
                // input, not a window boundary to continue from.
                None if offset + bytes.len() >= file_bytes => return Err(not_utf8(path)),
                // The window ended in the middle of a character: keep the
                // complete prefix and let the next call start at a boundary.
                None => std::str::from_utf8(valid).expect("valid prefix"),
                Some(_) if error.valid_up_to() == 0 && offset > 0 => {
                    return Err(inside_character(path, offset));
                }
                Some(_) => return Err(not_utf8(path)),
            }
        }
    };

    let (content, consumed) = fit_byte_excerpt(text, offset, file_bytes, max_output_bytes.max(1))
        .map_err(ToolError::Failed)?;
    let next = offset + consumed;
    let truncated = next < file_bytes;

    let facts = scope.facts(vec![scope.file(path)]);

    Ok(ToolOutput {
        content,
        truncated,
        metadata: Some(json!({
            "path": path.display().to_string(),
            "byte_offset": offset,
            "bytes_returned": consumed,
            "file_bytes": file_bytes,
            "total_lines": Value::Null,
            "truncated": truncated,
            "next_byte_offset": truncated.then_some(next),
        })),
        images: Vec::new(),
        facts: Some(facts),
    })
}

/// Fit a byte excerpt and its continuation note inside `limit` so the reported
/// next offset never advances past bytes that were not shown.
fn fit_byte_excerpt(
    text: &str,
    offset: usize,
    file_size: usize,
    limit: usize,
) -> Result<(String, usize), String> {
    if offset + text.len() >= file_size {
        return Ok((text.to_owned(), text.len()));
    }

    if let Some(fitted) = fit_with_note(text, offset, limit, |next| {
        format!(
            "\n[truncated: showed bytes {offset}..{next} of {file_size}; continue with \
             byte_offset={next}]\n"
        )
    }) {
        return Ok(fitted);
    }

    if let Some(fitted) = fit_with_note(text, offset, limit, |next| {
        format!("\n[truncated; byte_offset={next}]\n")
    }) {
        return Ok(fitted);
    }

    if limit > TRUNCATE_NOTE_RESERVE
        && let Some(fitted) = fit_with_note(text, offset, limit, |_| TRUNCATE_NOTE.to_owned())
    {
        return Ok(fitted);
    }

    let bare = floor_char_boundary(text, limit.min(text.len()));
    if bare == 0 {
        return Err(format!(
            "the output limit of {limit} bytes cannot fit one UTF-8 character at byte_offset \
             {offset} of a file of {file_size} bytes; raise the output limit"
        ));
    }

    Ok((text[..bare].to_owned(), bare))
}

/// Fit the longest prefix of `text` whose note still fits inside `limit`.
fn fit_with_note(
    text: &str,
    offset: usize,
    limit: usize,
    note: impl Fn(usize) -> String,
) -> Option<(String, usize)> {
    let mut shown = text.len();

    while shown > 0 {
        let suffix = note(offset + shown);

        if shown + suffix.len() <= limit {
            let mut content = text[..shown].to_owned();
            content.push_str(&suffix);

            return Some((content, shown));
        }

        let next = floor_char_boundary(text, limit.saturating_sub(suffix.len()));
        if next >= shown {
            break;
        }
        shown = next;
    }

    None
}

/// Largest prefix length no longer than `max_bytes` on a character boundary.
fn floor_char_boundary(text: &str, max_bytes: usize) -> usize {
    let mut index = max_bytes.min(text.len());

    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }

    index
}

fn open(path: &Path) -> Result<File, ToolError> {
    // Refuse anything that is not a regular file before opening it; the file
    // tools share this guard. A missing path keeps the not-found wording below.
    regular_file_metadata(path).map_err(ToolError::Failed)?;

    File::open(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => {
            ToolError::Failed(format!("{} does not exist", path.display()))
        }
        std::io::ErrorKind::IsADirectory => {
            ToolError::Failed(format!("{} is a directory", path.display()))
        }
        _ => ToolError::Failed(format!("cannot read {}: {error}", path.display())),
    })
}

fn not_utf8(path: &Path) -> ToolError {
    ToolError::Failed(format!(
        "{} is not valid UTF-8; this tool only handles text files",
        path.display()
    ))
}

fn inside_character(path: &Path, offset: usize) -> ToolError {
    ToolError::Failed(format!(
        "byte_offset {offset} is inside a UTF-8 character in {}",
        path.display()
    ))
}
