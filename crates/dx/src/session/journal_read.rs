//! Reading the session journal's newline-delimited records.
//!
//! Resume, session listing, recall, and prompt history all read the same JSONL
//! file under a byte bound. Framing — what counts as a complete record — and
//! prompt classification — which user messages are prompts — live here so every
//! reader agrees on them. What a reader does with a record it cannot decode
//! stays with the reader: resume fails, search skips.

use std::io::{self, BufRead, BufReader, Read};

use dx_core::message::{Message, Role};
use serde::Deserialize;

/// The opening of the skill wrapper the skill tool journals as a user message.
const SKILL_MESSAGE_PREFIX: &str = "<skill name=\"";

/// The openings of the notices dx queues as user messages.
const AGENT_NOTICE_PREFIX: &str = "<agent_notice ";
const PROCESS_NOTICE_PREFIX: &str = "<process_notice ";

/// Records in a journal already read into memory, numbered from one.
///
/// Blank lines are skipped. A final record does not need to be newline
/// terminated here: a resume decides whether to keep or cut the one it finds.
pub(crate) fn records(bytes: &[u8]) -> impl Iterator<Item = (usize, &[u8])> {
    bytes
        .split(|byte| *byte == b'\n')
        .enumerate()
        .filter(|(_, raw)| !raw.is_empty())
        .map(|(index, raw)| (index + 1, raw))
}

/// One non-empty line from a journal-like file, including whether it ended
/// with a newline.
///
/// A final unterminated line is still yielded: tolerant historical readers
/// decode it as a record when it is whole JSON and report a torn tail when it
/// is not. Strict session resume keeps using [`records`] and
/// [`unterminated_record`] instead.
pub(crate) struct LenientRecord<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) terminated: bool,
}

/// Every non-empty line in `bytes`, including a final unterminated record.
pub(crate) fn lenient_records(bytes: &[u8]) -> impl Iterator<Item = LenientRecord<'_>> {
    let mut parts = bytes.split(|byte| *byte == b'\n').peekable();

    std::iter::from_fn(move || {
        loop {
            let line = parts.next()?;
            let terminated = parts.peek().is_some();

            if line.is_empty() {
                continue;
            }

            return Some(LenientRecord {
                bytes: line,
                terminated,
            });
        }
    })
}

/// The unterminated record a buffer ends with, and the offset it starts at.
///
/// `None` when the buffer is empty or ends on a record boundary.
pub(crate) fn unterminated_record(bytes: &[u8]) -> Option<(usize, &[u8])> {
    if bytes.is_empty() || bytes.last() == Some(&b'\n') {
        return None;
    }

    let start = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |position| position + 1);

    Some((start, &bytes[start..]))
}

/// Complete records read from the front of a journal, under a byte bound.
///
/// Reading stops at the bound or at a record that the bound or a crash left
/// unterminated: a partial line says nothing about the rest of the journal, so
/// it is never a record.
pub(crate) struct RecordScan<R> {
    reader: BufReader<std::io::Take<R>>,
    read: u64,
    truncated: bool,
}

impl<R: Read> RecordScan<R> {
    /// Read at most `limit` bytes of `reader`.
    pub(crate) fn new(reader: R, limit: u64) -> Self {
        Self {
            reader: BufReader::new(reader.take(limit)),
            read: 0,
            truncated: false,
        }
    }

    /// Read the next complete record into `line`, without its newline.
    ///
    /// `Ok(false)` ends the journal: end of input, the byte bound, or a torn
    /// tail. An error also ends it, and the caller decides whether that fails
    /// the whole read.
    pub(crate) fn read_record(&mut self, line: &mut Vec<u8>) -> io::Result<bool> {
        if self.truncated {
            return Ok(false);
        }

        line.clear();

        let read = self.reader.read_until(b'\n', line)?;

        if read == 0 {
            return Ok(false);
        }

        self.read += read as u64;

        if !line.ends_with(b"\n") {
            self.truncated = true;

            return Ok(false);
        }

        line.pop();

        Ok(true)
    }

    /// Bytes read so far, including a record the scan could not complete.
    pub(crate) fn bytes_read(&self) -> u64 {
        self.read
    }

    /// Whether the scan stopped at an unterminated record.
    pub(crate) fn truncated(&self) -> bool {
        self.truncated
    }
}

/// What a journaled user message holds for a reader deciding whether it is a
/// prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptClass {
    /// Text the user typed.
    Typed,
    /// A loaded skill body, journaled as a user message by the skill tool.
    Skill,
    /// A queued child-agent or managed-process notice.
    Notice,
    /// No text a reader can use.
    Empty,
}

/// Classify `message` as a prompt, an injected wrapper, or nothing.
///
/// `None` means the message is not from the user at all.
pub(crate) fn prompt_class(message: &Message) -> Option<PromptClass> {
    if message.role != Role::User {
        return None;
    }

    let text = message.text();

    if text.trim().is_empty() {
        return Some(PromptClass::Empty);
    }

    if text.starts_with(SKILL_MESSAGE_PREFIX) {
        return Some(PromptClass::Skill);
    }

    if text.starts_with(AGENT_NOTICE_PREFIX) || text.starts_with(PROCESS_NOTICE_PREFIX) {
        return Some(PromptClass::Notice);
    }

    Some(PromptClass::Typed)
}

/// Whether `message` is a prompt a session listing and recall count.
///
/// A loaded skill wrapper does not count: resuming a session holding only one
/// would show no request. A queued notice does, because it woke the agent and
/// produced a reply.
pub(crate) fn is_prompt(message: &Message) -> bool {
    matches!(
        prompt_class(message),
        Some(PromptClass::Typed | PromptClass::Notice)
    )
}

/// The newest `message` record's timestamp in a window of a journal's tail.
///
/// `starts_mid_record` says the window begins inside a record, so its first
/// line is a partial record and says nothing. Only the fields a timestamp needs
/// are decoded, so a record written by a newer dx still contributes one.
pub(crate) fn newest_message_at(bytes: &[u8], starts_mid_record: bool) -> Option<u64> {
    let lines = bytes.split(|byte| *byte == b'\n').collect::<Vec<_>>();

    for (position, raw) in lines.iter().enumerate().rev() {
        if starts_mid_record && position == 0 {
            break;
        }

        let Ok(shim) = serde_json::from_slice::<TimestampShim>(raw) else {
            continue;
        };

        if shim.kind == "message" && shim.at > 0 {
            return Some(shim.at);
        }
    }

    None
}

/// The subset of a journal record the newest-message scan needs.
#[derive(Deserialize)]
struct TimestampShim {
    #[serde(default)]
    at: u64,
    kind: String,
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use dx_core::message::Message;

    use super::{
        PromptClass, RecordScan, is_prompt, lenient_records, newest_message_at, prompt_class,
        records, unterminated_record,
    };

    #[test]
    fn in_memory_records_skip_blank_lines_and_number_from_one() {
        let bytes = b"first\n\nsecond\nthird";

        assert_eq!(
            records(bytes).collect::<Vec<_>>(),
            vec![
                (1, b"first".as_slice()),
                (3, b"second".as_slice()),
                (4, b"third".as_slice())
            ]
        );
        assert_eq!(records(b"").count(), 0);
        assert_eq!(records(b"\n\n").count(), 0);
    }

    #[test]
    fn lenient_records_keep_the_final_unterminated_record_marked() {
        let records = lenient_records(b"one\n\ntwo\nthree")
            .map(|record| (record.bytes.to_vec(), record.terminated))
            .collect::<Vec<_>>();

        assert_eq!(
            records,
            vec![
                (b"one".to_vec(), true),
                (b"two".to_vec(), true),
                (b"three".to_vec(), false)
            ]
        );
        assert!(lenient_records(b"one\n").all(|record| record.terminated));
        assert_eq!(lenient_records(b"").count(), 0);
    }

    #[test]
    fn an_unterminated_tail_is_reported_with_its_offset() {
        assert_eq!(unterminated_record(b""), None);
        assert_eq!(unterminated_record(b"a\n"), None);
        assert_eq!(
            unterminated_record(b"a\npartial"),
            Some((2, b"partial".as_slice()))
        );
        assert_eq!(
            unterminated_record(b"partial"),
            Some((0, b"partial".as_slice()))
        );
    }

    #[test]
    fn a_scan_stops_before_an_unterminated_record() {
        let mut scan = RecordScan::new(Cursor::new(b"one\n\ntwo\nthree".to_vec()), 1024);
        let mut line = Vec::new();

        assert!(scan.read_record(&mut line).unwrap());
        assert_eq!(line, b"one");
        assert!(scan.read_record(&mut line).unwrap());
        assert_eq!(line, b"");
        assert!(scan.read_record(&mut line).unwrap());
        assert_eq!(line, b"two");
        assert!(!scan.read_record(&mut line).unwrap());
        assert!(scan.truncated());
        assert_eq!(scan.bytes_read(), b"one\n\ntwo\nthree".len() as u64);
        assert!(!scan.read_record(&mut line).unwrap());
    }

    #[test]
    fn a_scan_gives_up_at_its_byte_bound() {
        let mut scan = RecordScan::new(Cursor::new(b"one\ntwo\nthree\n".to_vec()), 6);
        let mut line = Vec::new();

        assert!(scan.read_record(&mut line).unwrap());
        assert_eq!(line, b"one");

        // The bound cuts inside the second record, which is not a record.
        assert!(!scan.read_record(&mut line).unwrap());
        assert!(scan.truncated());
        assert_eq!(scan.bytes_read(), 6);
    }

    #[test]
    fn a_scan_that_reaches_the_end_reports_no_torn_tail() {
        let mut scan = RecordScan::new(Cursor::new(b"one\ntwo\n".to_vec()), 1024);
        let mut line = Vec::new();

        while scan.read_record(&mut line).unwrap() {}

        assert!(!scan.truncated());
        assert_eq!(scan.bytes_read(), 8);
    }

    #[test]
    fn prompts_are_typed_text_and_notices_but_not_skill_wrappers() {
        let cases = [
            (
                "typed",
                "fix the failing test",
                Some(PromptClass::Typed),
                true,
            ),
            (
                "skill",
                "<skill name=\"review\">\nbody\n</skill>",
                Some(PromptClass::Skill),
                false,
            ),
            (
                "agent notice",
                "<agent_notice agent=\"a1\" status=\"completed\">\ndone\n</agent_notice>",
                Some(PromptClass::Notice),
                true,
            ),
            (
                "process notice",
                "<process_notice id=\"p1\" state=\"exited\">\nexit 0\n</process_notice>",
                Some(PromptClass::Notice),
                true,
            ),
            ("blank", " \n\t", Some(PromptClass::Empty), false),
        ];

        for (name, text, expected, prompt) in cases {
            let message = Message::user_text(text);

            assert_eq!(prompt_class(&message), expected, "{name}");
            assert_eq!(is_prompt(&message), prompt, "{name}");
        }

        assert_eq!(prompt_class(&Message::system_text("instruction")), None);
        assert!(!is_prompt(&Message::assistant(vec![
            dx_core::content::Content::text("reply")
        ])));
    }

    #[test]
    fn the_newest_message_timestamp_skips_a_partial_first_line() {
        let tail = b"{\"kind\":\"message\",\"at\":7}\n{\"kind\":\"message\",\"at\":9}\n";

        assert_eq!(newest_message_at(tail, false), Some(9));
        assert_eq!(newest_message_at(tail, true), Some(9));

        let single = b"{\"kind\":\"message\",\"at\":7}\n";

        assert_eq!(newest_message_at(single, true), None);
        assert_eq!(newest_message_at(b"{not json}\n", false), None);
        assert_eq!(
            newest_message_at(b"{\"kind\":\"header\",\"at\":9}\n", false),
            None
        );
    }
}
