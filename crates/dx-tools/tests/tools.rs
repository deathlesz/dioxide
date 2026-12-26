use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dx_core::content::ImageInput;
use dx_core::subagent::AgentId;
use dx_core::tool::{
    Availability, Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolRegistry,
};
use dx_tools::{
    AttachmentStore, BashTool, ManagedProcesses, NoSkills, SniffedImage, builtin_registry,
};
use serde_json::{Value, json};

/// A store that keeps the bytes in the fixture directory.
///
/// The real store copies into session-owned state; for a tool test the only
/// required behavior is that the reference outlives the call.
#[derive(Debug, Default)]
struct TempAttachments {
    dir: PathBuf,
    next: std::sync::atomic::AtomicU64,
}

impl AttachmentStore for TempAttachments {
    fn store(
        &self,
        image: &SniffedImage,
        bytes: &[u8],
        max_encoded_bytes: usize,
    ) -> Result<ImageInput, ToolError> {
        if dx_tools::encoded_size(bytes.len() as u64) > max_encoded_bytes as u64 {
            return Err(ToolError::Failed(format!(
                "the base64-encoded image would exceed {max_encoded_bytes} bytes"
            )));
        }

        let extension = match image.media_type() {
            "image/png" => "png",
            "image/gif" => "gif",
            "image/webp" => "webp",
            _ => "jpg",
        };
        let name = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = self.dir.join(format!("stored-{name}.{extension}"));

        std::fs::write(&path, bytes).expect("store image");

        let (width, height) = image.dimensions();

        Ok(ImageInput::new(
            image.media_type(),
            path,
            width,
            height,
            bytes.len() as u64,
        ))
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    registry: ToolRegistry,
    processes: Arc<ManagedProcesses>,
    context: ToolContext,
}

impl Fixture {
    fn new() -> Self {
        Self::with_capacity(256 * 1024)
    }

    fn with_capacity(capacity: usize) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let processes = Arc::new(ManagedProcesses::new(capacity));
        let attachments = Arc::new(TempAttachments {
            dir: dir.path().to_path_buf(),
            next: std::sync::atomic::AtomicU64::new(0),
        });
        let registry = builtin_registry(Arc::clone(&processes), Arc::new(NoSkills), attachments);
        let mut context = ToolContext::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        context.default_timeout = Duration::from_secs(20);
        context.max_output_bytes = capacity;
        context.deny_env = vec!["DX_TEST_SECRET".to_owned()];

        Self {
            dir,
            registry,
            processes,
            context,
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    fn write(&self, relative: &str, contents: &str) {
        let path = self.path(relative);

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parents");
        }

        std::fs::write(path, contents).expect("write fixture file");
    }

    fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.path(relative)).expect("read fixture file")
    }

    async fn call(&self, tool: &str, arguments: Value) -> Result<Value, String> {
        self.call_with_context(&self.context, tool, arguments).await
    }

    async fn call_with_context(
        &self,
        context: &ToolContext,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, String> {
        let call = ToolCall::new("call-1", tool, arguments);
        let tool = self.registry.get(tool).expect("tool registered");

        match tool.execute(&call, context).await {
            Ok(output) => Ok(json!({
                "content": output.content,
                "truncated": output.truncated,
                "metadata": output.metadata,
                "images": output.images,
                "facts": output.facts,
            })),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn ok(&self, tool: &str, arguments: Value) -> Value {
        self.call(tool, arguments)
            .await
            .unwrap_or_else(|error| panic!("{tool} failed: {error}"))
    }

    async fn ok_with_context(&self, context: &ToolContext, tool: &str, arguments: Value) -> Value {
        self.call_with_context(context, tool, arguments)
            .await
            .unwrap_or_else(|error| panic!("{tool} failed: {error}"))
    }

    async fn fail(&self, tool: &str, arguments: Value) -> String {
        self.call(tool, arguments)
            .await
            .expect_err("tool call should fail")
    }
}

fn content(value: &Value) -> &str {
    value["content"].as_str().expect("content string")
}

/// A FIFO blocks in `open` until a writer appears, so a read that does not
/// check the file type first never returns.
#[cfg(unix)]
fn make_fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("run mkfifo");

    assert!(status.success(), "mkfifo failed for {}", path.display());
}

// ---------------------------------------------------------------------------
// read_file
// ---------------------------------------------------------------------------

#[tokio::test]
async fn read_file_returns_an_inclusive_range() {
    let fixture = Fixture::new();

    fixture.write("notes.txt", "one\ntwo\nthree\nfour\n");

    let output = fixture
        .ok(
            "read_file",
            json!({ "path": "notes.txt", "start_line": 2, "end_line": 3 }),
        )
        .await;

    assert_eq!(content(&output), "two\nthree\n");
    assert_eq!(output["metadata"]["total_lines"], json!(4));
    assert_eq!(output["truncated"], json!(false));
}

#[tokio::test]
async fn read_file_reports_truncation_for_large_ranges() {
    let fixture = Fixture::new();
    let lines = (1..=2500)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n");

    fixture.write("big.txt", &lines);

    let output = fixture.ok("read_file", json!({ "path": "big.txt" })).await;

    assert_eq!(output["truncated"], json!(true));
    assert_eq!(output["metadata"]["lines_returned"], json!(2000));
    assert!(content(&output).contains("[truncated:"));
}

#[tokio::test]
async fn read_file_respects_a_smaller_output_limit() {
    let mut fixture = Fixture::new();

    fixture.context.max_output_bytes = 1_024;

    let body = (1..=500)
        .map(|line| format!("line {line} é\n"))
        .collect::<String>();

    fixture.write("many.txt", &body);

    let lines = fixture.ok("read_file", json!({ "path": "many.txt" })).await;
    let text = content(&lines);

    assert!(text.len() <= 1_024, "{} bytes", text.len());
    assert!(text.is_char_boundary(text.len()));
    assert_eq!(lines["truncated"], json!(true));
    assert!(text.contains("line 1"), "{text}");

    let bytes = fixture
        .ok("read_file", json!({ "path": "many.txt", "byte_offset": 0 }))
        .await;
    let text = content(&bytes);

    assert!(text.len() <= 1_024, "{} bytes", text.len());
    assert!(text.is_char_boundary(text.len()));
    assert_eq!(bytes["truncated"], json!(true));
}

#[tokio::test]
async fn read_file_reports_missing_paths_and_directories() {
    let fixture = Fixture::new();

    let missing = fixture
        .fail("read_file", json!({ "path": "nope.txt" }))
        .await;

    assert!(missing.contains("does not exist"), "{missing}");

    std::fs::create_dir(fixture.path("dir")).unwrap();

    let directory = fixture.fail("read_file", json!({ "path": "dir" })).await;

    assert!(directory.contains("is a directory"), "{directory}");
}

#[tokio::test]
async fn read_file_returns_empty_content_for_an_empty_file() {
    let fixture = Fixture::new();

    fixture.write("empty.txt", "");

    let output = fixture
        .ok("read_file", json!({ "path": "empty.txt" }))
        .await;

    assert_eq!(content(&output), "");
    assert_eq!(output["truncated"], json!(false));
    assert_eq!(output["metadata"]["total_lines"], json!(0));
}

#[tokio::test]
async fn read_file_byte_offset_continues_a_long_line() {
    let fixture = Fixture::new();
    let body = "x".repeat(60 * 1024);

    fixture.write("long.txt", &body);

    let first = fixture.ok("read_file", json!({ "path": "long.txt" })).await;

    assert_eq!(first["truncated"], json!(true));
    assert_eq!(first["metadata"]["next_byte_offset"], json!(0));
    assert!(
        content(&first).contains("byte_offset=0"),
        "{}",
        content(&first)
    );
    // Nothing was returned for the selected line, so repeating the same
    // start_line would give the same emptiness; only the byte offset helps.
    assert_eq!(first["metadata"]["next_line"], Value::Null);
    assert!(
        !content(&first).contains("start_line="),
        "the hint repeated the start it could not use: {}",
        content(&first)
    );
    assert!(
        content(&first).contains("which line mode cannot return"),
        "{}",
        content(&first)
    );

    let second = fixture
        .ok("read_file", json!({ "path": "long.txt", "byte_offset": 0 }))
        .await;

    assert_eq!(second["metadata"]["bytes_returned"], json!(50 * 1024));
    assert_eq!(second["metadata"]["next_byte_offset"], json!(50 * 1024));
    assert_eq!(second["truncated"], json!(true));
    assert!(
        content(&second).contains("continue with byte_offset=51200"),
        "{}",
        content(&second)
    );

    let third = fixture
        .ok(
            "read_file",
            json!({ "path": "long.txt", "byte_offset": 50 * 1024 }),
        )
        .await;

    assert_eq!(third["truncated"], json!(false));
    assert_eq!(content(&third), "x".repeat(10 * 1024));
    assert_eq!(third["metadata"]["next_byte_offset"], json!(Value::Null));
}

/// A path that produces bytes forever must not be buffered or scanned forever.
///
/// Regression: `read_until` collected the whole line before the size check, so
/// a line that never ends (a readable non-regular path such as `/dev/zero`)
/// allocated without bound and never returned.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn read_file_refuses_a_non_regular_file_instead_of_reading_forever() {
    let fixture = Fixture::new();
    // A character device never reaches end-of-file, and a FIFO blocks in open
    // until a writer appears, so a byte budget cannot bound either one.
    let error = tokio::time::timeout(
        Duration::from_secs(10),
        fixture.fail("read_file", json!({ "path": "/dev/zero" })),
    )
    .await
    .expect("read_file blocked on a character device");

    assert!(
        error.contains("not a regular file"),
        "unexpected error: {error}"
    );
}

/// One line far larger than the output budget is reported at its byte offset
/// rather than materialized in full.
#[tokio::test]
async fn read_file_reports_an_oversized_line_at_its_offset() {
    let fixture = Fixture::new();
    let body = format!("first line\n{}\nlast line", "y".repeat(4 * 1024 * 1024));

    fixture.write("huge.txt", &body);

    let output = fixture
        .ok("read_file", json!({ "path": "huge.txt", "start_line": 2 }))
        .await;

    assert_eq!(output["truncated"], json!(true));
    assert_eq!(output["metadata"]["next_byte_offset"], json!(11));
    assert_eq!(output["metadata"]["lines_returned"], json!(0));
    assert!(
        content(&output).contains("byte_offset=11"),
        "{}",
        content(&output)
    );
}

#[tokio::test]
async fn read_file_byte_offsets_do_not_split_utf8_characters() {
    let fixture = Fixture::new();
    let body = "€".repeat(20_000);

    fixture.write("euro.txt", &body);

    let first = fixture
        .ok("read_file", json!({ "path": "euro.txt", "byte_offset": 0 }))
        .await;

    assert_eq!(first["metadata"]["bytes_returned"], json!(51_198));
    assert_eq!(first["metadata"]["next_byte_offset"], json!(51_198));
    assert!(!content(&first).contains('�'), "{}", &content(&first)[..64]);

    let inside = fixture
        .fail("read_file", json!({ "path": "euro.txt", "byte_offset": 1 }))
        .await;

    assert!(inside.contains("UTF-8 character"), "{inside}");

    let boundary = fixture
        .ok("read_file", json!({ "path": "euro.txt", "byte_offset": 3 }))
        .await;

    assert!(content(&boundary).starts_with('€'));
}

#[tokio::test]
async fn read_file_rejects_invalid_byte_offsets() {
    let fixture = Fixture::new();

    fixture.write("small.txt", "abc\n");

    let beyond = fixture
        .fail(
            "read_file",
            json!({ "path": "small.txt", "byte_offset": 10 }),
        )
        .await;

    assert!(beyond.contains("beyond the end"), "{beyond}");

    let at_end = fixture
        .ok(
            "read_file",
            json!({ "path": "small.txt", "byte_offset": 4 }),
        )
        .await;

    assert_eq!(content(&at_end), "");
    assert_eq!(at_end["truncated"], json!(false));
}

#[tokio::test]
async fn read_file_rejects_byte_offset_with_a_line_range() {
    let fixture = Fixture::new();

    fixture.write("small.txt", "one\ntwo\n");

    let error = fixture
        .fail(
            "read_file",
            json!({ "path": "small.txt", "byte_offset": 0, "start_line": 1 }),
        )
        .await;

    assert!(
        error.contains("cannot be combined") || error.contains("mutually exclusive"),
        "{error}"
    );
}

#[tokio::test]
async fn read_file_scans_large_files_without_collecting_every_line() {
    let fixture = Fixture::new();
    let body = (1..=20_000)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();

    fixture.write("many.txt", &body);

    let output = fixture.ok("read_file", json!({ "path": "many.txt" })).await;

    assert_eq!(output["truncated"], json!(true));
    assert_eq!(output["metadata"]["lines_returned"], json!(2000));
    assert_eq!(output["metadata"]["total_lines"], json!(20_000));
    assert_eq!(output["metadata"]["next_line"], json!(2001));
    assert!(
        output["metadata"]["next_byte_offset"].as_u64().unwrap() > 0,
        "{}",
        content(&output)
    );
}

/// Counting every line of a file that never ends is the same unbounded scan the
/// output budget exists to prevent, so a huge file reports a lower bound.
#[tokio::test]
async fn read_file_reports_a_lower_bound_for_a_count_budget_it_did_not_finish() {
    let fixture = Fixture::new();
    let body = "a line of ordinary padding\n".repeat(400_000);

    fixture.write("enormous.log", &body);

    let output = fixture
        .ok("read_file", json!({ "path": "enormous.log" }))
        .await;

    assert_eq!(output["truncated"], json!(true));
    assert_eq!(output["metadata"]["total_lines_at_least"], json!(true));

    let counted = output["metadata"]["total_lines"]
        .as_u64()
        .expect("line count");

    assert!(counted < 400_000, "counted every line: {counted}");
    assert!(
        content(&output).contains(&format!("at least {counted} selected lines")),
        "{}",
        content(&output)
    );

    let first_omitted = output["metadata"]["next_byte_offset"]
        .as_u64()
        .expect("first omitted offset");
    let returned = output["metadata"]["bytes_returned"]
        .as_u64()
        .expect("bytes returned");

    assert_eq!(
        first_omitted, returned,
        "the first omitted line is the continuation"
    );
    assert_eq!(first_omitted, 1_896 * 27, "the earliest unread offset");

    let tail = fixture
        .ok(
            "read_file",
            json!({ "path": "enormous.log", "byte_offset": first_omitted }),
        )
        .await;

    assert!(
        content(&tail).starts_with("a line of ordinary padding\n"),
        "{}",
        &content(&tail)[..64.min(content(&tail).len())]
    );
}

/// A `start_line` the scan budget never reached is reported as a budget stop,
/// not as "beyond the end of the file".
#[tokio::test]
async fn read_file_reports_a_start_line_beyond_the_scan_budget() {
    let fixture = Fixture::new();
    let body = "a line of ordinary padding\n".repeat(400_000);

    fixture.write("enormous.log", &body);

    let output = fixture
        .ok(
            "read_file",
            json!({ "path": "enormous.log", "start_line": 350_000 }),
        )
        .await;

    assert_eq!(output["truncated"], json!(true));
    assert!(
        content(&output).contains("the scan stopped after"),
        "{}",
        content(&output)
    );
    assert!(
        content(&output).contains("before reaching start_line=350000"),
        "{}",
        content(&output)
    );
}

#[tokio::test]
async fn read_file_rejects_a_start_beyond_the_file() {
    let fixture = Fixture::new();

    fixture.write("small.txt", "only\n");

    let error = fixture
        .fail(
            "read_file",
            json!({ "path": "small.txt", "start_line": 10 }),
        )
        .await;

    assert!(error.contains("beyond the end"), "{error}");
}

#[tokio::test]
async fn read_file_reports_only_the_line_endings_it_shows() {
    let fixture = Fixture::new();

    // Line 3 is the only LF line, and it is the only line the range shows.
    fixture.write("half.txt", "a\r\nb\r\nc\n");

    let output = fixture
        .ok(
            "read_file",
            json!({ "path": "half.txt", "start_line": 3, "end_line": 3 }),
        )
        .await;

    assert_eq!(
        output["metadata"]["line_endings"],
        json!("LF"),
        "the report must describe the shown line, not the whole file: {}",
        content(&output)
    );
    assert!(
        !content(&output).contains("[line endings: CRLF;")
            && !content(&output).contains("[line endings: mixed;"),
        "a CRLF line outside the range must not guide the edit: {}",
        content(&output)
    );
}

#[tokio::test]
async fn read_file_reports_crlf_line_endings_so_a_multiline_edit_can_match() {
    let fixture = Fixture::new();

    fixture.write("windows.txt", "one\r\ntwo\r\nthree\r\n");

    let output = fixture
        .ok("read_file", json!({ "path": "windows.txt" }))
        .await;

    assert_eq!(output["metadata"]["line_endings"], json!("CRLF"));
    assert!(
        content(&output).contains("[line endings: CRLF;"),
        "the reader must report the style it stripped: {}",
        content(&output)
    );

    // An old_text copied from the displayed lines cannot match a CRLF file,
    // which is exactly the failure the report has to explain.
    let mismatch = fixture
        .fail(
            "edit_file",
            json!({ "path": "windows.txt", "edits": [
                { "old_text": "one\ntwo", "new_text": "1\n2" },
            ] }),
        )
        .await;

    assert!(mismatch.contains("no exact match"), "{mismatch}");

    // Guided by the report, the edit includes the carriage returns.
    fixture
        .ok(
            "edit_file",
            json!({ "path": "windows.txt", "edits": [
                { "old_text": "one\r\ntwo", "new_text": "1\r\n2" },
            ] }),
        )
        .await;

    assert_eq!(fixture.read("windows.txt"), "1\r\n2\r\nthree\r\n");
}

#[tokio::test]
async fn read_file_reports_mixed_line_endings() {
    let fixture = Fixture::new();

    fixture.write("mixed.txt", "one\r\ntwo\nthree\r\n");

    let output = fixture
        .ok("read_file", json!({ "path": "mixed.txt" }))
        .await;

    assert_eq!(output["metadata"]["line_endings"], json!("mixed"));
    assert!(
        content(&output).contains("[line endings: mixed;"),
        "{}",
        content(&output)
    );
}

// ---------------------------------------------------------------------------
// read_file: images
// ---------------------------------------------------------------------------

/// A small valid PNG of the given size.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();

    bytes.extend_from_slice(&13_u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(b"IEND");

    bytes
}

#[tokio::test]
async fn read_file_returns_a_screenshot_as_an_image_with_a_caption() {
    let fixture = Fixture::new();
    let bytes = png(1200, 800);

    std::fs::write(fixture.path("shot.png"), &bytes).expect("write png");

    let output = fixture.ok("read_file", json!({ "path": "shot.png" })).await;
    let images = output["images"].as_array().expect("images");

    assert_eq!(images.len(), 1, "{output}");
    assert_eq!(images[0]["media_type"], json!("image/png"));
    assert_eq!(images[0]["width"], json!(1200));
    assert_eq!(images[0]["height"], json!(800));
    assert_eq!(
        std::fs::read(images[0]["path"].as_str().expect("path")).expect("stored image"),
        bytes,
        "the stored attachment must keep the exact bytes"
    );
    assert_eq!(output["metadata"]["image"], json!(true));
    assert!(
        content(&output).starts_with("shot.png · image/png · 1200x800 · "),
        "the model needs a caption it can reason about: {}",
        content(&output)
    );
}

#[tokio::test]
async fn read_file_keeps_the_text_error_for_a_foreign_binary() {
    let fixture = Fixture::new();

    std::fs::write(fixture.path("blob.bin"), b"\x7fELF\x02\x01\x01\x00\xff\xfe")
        .expect("write binary");

    let error = fixture
        .fail("read_file", json!({ "path": "blob.bin" }))
        .await;

    assert!(error.contains("not valid UTF-8"), "{error}");
}

#[tokio::test]
async fn a_truncated_image_header_is_reported_as_an_image_not_as_text() {
    // A PNG whose IHDR is cut off is not text, and saying it is "not valid
    // UTF-8" would send the caller looking for the wrong problem.
    let fixture = Fixture::new();

    std::fs::write(fixture.path("broken.png"), b"\x89PNG\r\n\x1a\n").expect("write png");

    let error = fixture
        .fail("read_file", json!({ "path": "broken.png" }))
        .await;

    assert!(error.contains("looks like a PNG image"), "{error}");
    assert!(!error.contains("UTF-8"), "{error}");
}

#[tokio::test]
async fn read_file_refuses_an_image_above_the_attachment_limit() {
    let fixture = Fixture::new();

    std::fs::write(fixture.path("big.png"), png(4, 4)).expect("write png");

    // The limit bounds the encoded form the provider will build, so it is
    // refused here as well as by the store: one rule, checked where the bytes
    // would be read.
    let call = ToolCall::new("call-1", "read_file", json!({ "path": "big.png" }));
    let tool = fixture.registry.get("read_file").expect("tool registered");
    let mut context = fixture.context.clone();

    context.max_image_encoded_bytes = 4;

    let error = tool
        .execute(&call, &context)
        .await
        .expect_err("over the limit")
        .to_string();

    assert!(error.contains("base64-encoded image"), "{error}");
}

#[tokio::test]
async fn read_file_refuses_an_oversized_image_before_buffering_it() {
    // The file is larger than the sniff window, so the size check has to use the
    // file length rather than what was already read.
    let fixture = Fixture::new();
    let mut bytes = png(64, 64);

    bytes.resize(128 * 1024, 0);
    std::fs::write(fixture.path("huge.png"), &bytes).expect("write png");

    let call = ToolCall::new("call-1", "read_file", json!({ "path": "huge.png" }));
    let tool = fixture.registry.get("read_file").expect("tool registered");
    let mut context = fixture.context.clone();

    context.max_image_encoded_bytes = 64 * 1024;

    let error = tool
        .execute(&call, &context)
        .await
        .expect_err("over the limit")
        .to_string();

    assert!(error.contains("above the configured limit"), "{error}");
}

#[tokio::test]
async fn an_image_path_is_still_read_as_text_through_a_byte_offset() {
    // A caller that explicitly asks for bytes gets bytes: the image path is a
    // convenience for the common case, not a filter on the tool.
    let fixture = Fixture::new();

    std::fs::write(fixture.path("shot.png"), png(1, 1)).expect("write png");

    let error = fixture
        .fail("read_file", json!({ "path": "shot.png", "byte_offset": 0 }))
        .await;

    assert!(error.contains("not valid UTF-8"), "{error}");
}

// ---------------------------------------------------------------------------
// write_file
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn write_file_preserves_ipc_endpoints() {
    use std::os::unix::fs::MetadataExt;

    let fixture = Fixture::new();
    make_fifo(&fixture.path("pipe"));
    let _listener = std::os::unix::net::UnixListener::bind(fixture.path("socket")).unwrap();

    for path in ["pipe", "socket"] {
        let inode = std::fs::metadata(fixture.path(path)).unwrap().ino();
        let error = fixture
            .fail("write_file", json!({"path":path,"content":"new"}))
            .await;
        assert!(error.contains("not a regular file"), "{error}");
        assert_eq!(std::fs::metadata(fixture.path(path)).unwrap().ino(), inode);
    }
}

#[tokio::test]
async fn write_file_creates_and_replaces() {
    let fixture = Fixture::new();

    let created = fixture
        .ok("write_file", json!({ "path": "a.txt", "content": "first" }))
        .await;

    assert!(content(&created).contains("created"));
    assert_eq!(fixture.read("a.txt"), "first");

    let replaced = fixture
        .ok(
            "write_file",
            json!({ "path": "a.txt", "content": "second" }),
        )
        .await;

    assert!(content(&replaced).contains("replaced"));
    assert_eq!(fixture.read("a.txt"), "second");
}

#[tokio::test]
async fn write_file_requires_create_parents_for_missing_directories() {
    let fixture = Fixture::new();

    let error = fixture
        .fail(
            "write_file",
            json!({ "path": "nested/a.txt", "content": "x" }),
        )
        .await;

    assert!(error.contains("does not exist"), "{error}");
    // The refusal names the way out: models retried the same call without it.
    assert!(error.contains("create_parents: true"), "{error}");
    assert!(!fixture.path("nested/a.txt").exists());

    fixture
        .ok(
            "write_file",
            json!({ "path": "nested/a.txt", "content": "x", "create_parents": true }),
        )
        .await;

    assert_eq!(fixture.read("nested/a.txt"), "x");
}

#[cfg(unix)]
#[tokio::test]
async fn write_file_preserves_the_existing_mode() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();

    fixture.write("script.sh", "#!/bin/sh\n");
    std::fs::set_permissions(
        fixture.path("script.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    fixture
        .ok(
            "write_file",
            json!({ "path": "script.sh", "content": "#!/bin/sh\necho hi\n" }),
        )
        .await;

    let mode = std::fs::metadata(fixture.path("script.sh"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;

    assert_eq!(mode, 0o755);
}

// ---------------------------------------------------------------------------
// edit_file
// ---------------------------------------------------------------------------

#[tokio::test]
async fn edit_file_replaces_a_unique_match() {
    let fixture = Fixture::new();

    fixture.write("lib.rs", "fn main() {\n    println!(\"old\");\n}\n");

    let output = fixture
        .ok(
            "edit_file",
            json!({
                "path": "lib.rs",
                "edits": [{
                    "old_text": "println!(\"old\");",
                    "new_text": "println!(\"new\");"
                }]
            }),
        )
        .await;

    assert!(
        content(&output).contains("applied 1 edit (1 replacement)"),
        "{}",
        content(&output)
    );
    assert!(fixture.read("lib.rs").contains("println!(\"new\");"));
}

#[tokio::test]
async fn edit_file_refuses_ambiguous_matches_without_writing() {
    let fixture = Fixture::new();
    let original = "value();\nvalue();\n";

    fixture.write("lib.rs", original);

    let error = fixture
        .fail(
            "edit_file",
            json!({
                "path": "lib.rs",
                "edits": [{ "old_text": "value();", "new_text": "other();" }]
            }),
        )
        .await;

    assert!(error.contains("edits[0]:"), "{error}");
    assert!(error.contains("matches 2 times"), "{error}");
    assert!(error.contains("1, 2"), "{error}");
    assert_eq!(fixture.read("lib.rs"), original);
}

#[tokio::test]
async fn edit_file_bounds_ambiguous_match_report_for_repeated_text() {
    let fixture = Fixture::new();
    let original = "needle\n".repeat(50_000);

    fixture.write("big.txt", &original);

    let error = fixture
        .fail(
            "edit_file",
            json!({
                "path": "big.txt",
                "edits": [{ "old_text": "needle", "new_text": "x" }]
            }),
        )
        .await;

    assert!(error.contains("matches 50000 times"), "{error}");
    assert!(error.contains("lines 1, 2, 3"), "{error}");
    assert!(error.contains("... and 49990 more"), "{error}");
    assert!(
        error.len() < 1_000,
        "unbounded error: {} bytes",
        error.len()
    );
    assert_eq!(fixture.read("big.txt"), original);
}

#[tokio::test]
async fn edit_file_refuses_a_missing_match_without_writing() {
    let fixture = Fixture::new();

    fixture.write("lib.rs", "fn main() {}\n");

    let error = fixture
        .fail(
            "edit_file",
            json!({
                "path": "lib.rs",
                "edits": [{ "old_text": "nothing like this", "new_text": "x" }]
            }),
        )
        .await;

    assert!(error.contains("edits[0]:"), "{error}");
    assert!(error.contains("no exact match"), "{error}");
    assert_eq!(fixture.read("lib.rs"), "fn main() {}\n");
}

#[tokio::test]
async fn edit_file_can_replace_every_occurrence() {
    let fixture = Fixture::new();

    fixture.write("lib.rs", "a();\na();\n");

    let output = fixture
        .ok(
            "edit_file",
            json!({
                "path": "lib.rs",
                "edits": [{
                    "old_text": "a();",
                    "new_text": "b();",
                    "replace_all": true
                }]
            }),
        )
        .await;

    assert!(
        content(&output).contains("applied 1 edit (2 replacements)"),
        "{}",
        content(&output)
    );
    assert_eq!(fixture.read("lib.rs"), "b();\nb();\n");
}

#[tokio::test]
async fn edit_file_refuses_a_replace_all_that_expands_past_the_whole_file_limit() {
    let fixture = Fixture::new();
    let original = "a".repeat(300_000);

    fixture.write("big.txt", &original);

    let error = fixture
        .fail(
            "edit_file",
            json!({
                "path": "big.txt",
                "edits": [{
                    "old_text": "a",
                    "new_text": "x".repeat(64),
                    "replace_all": true
                }]
            }),
        )
        .await;

    assert!(error.contains("limited to"), "{error}");
    assert!(error.contains("19200000"), "{error}");
    assert_eq!(fixture.read("big.txt"), original);
}

#[tokio::test]
async fn edit_file_counts_overlapping_matches() {
    let fixture = Fixture::new();

    fixture.write("overlap.txt", "aaa");

    let error = fixture
        .fail(
            "edit_file",
            json!({
                "path": "overlap.txt",
                "edits": [{ "old_text": "aa", "new_text": "b" }]
            }),
        )
        .await;

    assert!(error.contains("edits[0]:"), "{error}");
    assert!(error.contains("matches 2 times"), "{error}");
    assert_eq!(fixture.read("overlap.txt"), "aaa");
}

#[tokio::test]
async fn edit_file_refuses_overlapping_replace_all() {
    let fixture = Fixture::new();

    fixture.write("overlap.txt", "aaa");

    let error = fixture
        .fail(
            "edit_file",
            json!({
                "path": "overlap.txt",
                "edits": [{
                    "old_text": "aa",
                    "new_text": "b",
                    "replace_all": true
                }]
            }),
        )
        .await;

    assert!(error.contains("edits[0]:"), "{error}");
    assert!(error.contains("overlap"), "{error}");
    assert_eq!(fixture.read("overlap.txt"), "aaa");
}

#[tokio::test]
async fn edit_file_applies_several_edits_in_one_write() {
    let fixture = Fixture::new();

    fixture.write("lib.rs", "one\ntwo\nthree\n");

    let output = fixture
        .ok(
            "edit_file",
            json!({
                "path": "lib.rs",
                "edits": [
                    { "old_text": "one", "new_text": "1" },
                    { "old_text": "three", "new_text": "3" }
                ]
            }),
        )
        .await;

    assert!(
        content(&output).contains("applied 2 edits (2 replacements)"),
        "{}",
        content(&output)
    );
    assert_eq!(fixture.read("lib.rs"), "1\ntwo\n3\n");

    assert_eq!(output["metadata"]["edits"], serde_json::json!(2));
    assert_eq!(output["metadata"]["replacements"], serde_json::json!(2));
}

#[tokio::test]
async fn edit_file_matches_every_edit_against_the_original_text() {
    let fixture = Fixture::new();

    fixture.write("lib.rs", "a b");

    fixture
        .ok(
            "edit_file",
            json!({
                "path": "lib.rs",
                "edits": [
                    { "old_text": "a", "new_text": "b" },
                    { "old_text": "b", "new_text": "c" }
                ]
            }),
        )
        .await;

    assert_eq!(fixture.read("lib.rs"), "b c");
}

#[tokio::test]
async fn edit_file_applies_edits_listed_in_reverse_file_order() {
    let fixture = Fixture::new();

    fixture.write("lib.rs", "first second");

    fixture
        .ok(
            "edit_file",
            json!({
                "path": "lib.rs",
                "edits": [
                    { "old_text": "second", "new_text": "B" },
                    { "old_text": "first", "new_text": "A" }
                ]
            }),
        )
        .await;

    assert_eq!(fixture.read("lib.rs"), "A B");
}

#[tokio::test]
async fn a_later_bad_edit_leaves_the_file_untouched() {
    let fixture = Fixture::new();
    let original = "one two\n";

    fixture.write("lib.rs", original);

    let error = fixture
        .fail(
            "edit_file",
            json!({
                "path": "lib.rs",
                "edits": [
                    { "old_text": "one", "new_text": "1" },
                    { "old_text": "missing", "new_text": "2" }
                ]
            }),
        )
        .await;

    assert!(error.contains("edits[1]:"), "{error}");
    assert_eq!(fixture.read("lib.rs"), original);
}

#[tokio::test]
async fn overlapping_edits_are_rejected() {
    let fixture = Fixture::new();
    let original = "abcdef";

    fixture.write("lib.rs", original);

    let error = fixture
        .fail(
            "edit_file",
            json!({
                "path": "lib.rs",
                "edits": [
                    { "old_text": "abcd", "new_text": "x" },
                    { "old_text": "cdef", "new_text": "y" }
                ]
            }),
        )
        .await;

    assert!(error.contains("edits[1]:"), "{error}");
    assert!(error.contains("overlaps edits[0]"), "{error}");
    assert_eq!(fixture.read("lib.rs"), original);
}

#[tokio::test]
async fn duplicate_old_text_is_an_overlap() {
    let fixture = Fixture::new();
    let original = "same";

    fixture.write("lib.rs", original);

    let error = fixture
        .fail(
            "edit_file",
            json!({
                "path": "lib.rs",
                "edits": [
                    { "old_text": "same", "new_text": "a" },
                    { "old_text": "same", "new_text": "b" }
                ]
            }),
        )
        .await;

    assert!(error.contains("overlaps"), "{error}");
    assert_eq!(fixture.read("lib.rs"), original);
}

#[tokio::test]
async fn each_edit_has_its_own_replace_all_flag() {
    let fixture = Fixture::new();

    fixture.write("lib.rs", "a x x\n");

    fixture
        .ok(
            "edit_file",
            json!({
                "path": "lib.rs",
                "edits": [
                    { "old_text": "a", "new_text": "A" },
                    { "old_text": "x", "new_text": "X", "replace_all": true }
                ]
            }),
        )
        .await;

    assert_eq!(fixture.read("lib.rs"), "A X X\n");
}

#[tokio::test]
async fn an_empty_edits_array_is_rejected() {
    let fixture = Fixture::new();

    fixture.write("lib.rs", "unchanged");

    let error = fixture
        .fail("edit_file", json!({ "path": "lib.rs", "edits": [] }))
        .await;

    assert!(error.contains("at least one edit"), "{error}");
    assert_eq!(fixture.read("lib.rs"), "unchanged");
}

#[cfg(unix)]
#[cfg(unix)]
#[tokio::test]
async fn edit_file_refuses_a_fifo_instead_of_blocking_on_it() {
    let fixture = Fixture::new();

    make_fifo(&fixture.path("pipe.txt"));

    let error = tokio::time::timeout(
        Duration::from_secs(10),
        fixture.fail(
            "edit_file",
            json!({ "path": "pipe.txt", "edits": [{ "old_text": "a", "new_text": "b" }] }),
        ),
    )
    .await
    .expect("edit_file blocked on a FIFO");

    assert!(error.contains("not a regular file"), "{error}");
}

/// The whole file is loaded to rewrite it, so its length is refused before a
/// byte is buffered.
#[tokio::test]
async fn edit_file_refuses_a_file_beyond_the_whole_file_limit() {
    let fixture = Fixture::new();
    let path = fixture.path("huge.txt");

    std::fs::File::create(&path)
        .expect("create sparse file")
        .set_len(64 * 1024 * 1024)
        .expect("size sparse file");

    let error = fixture
        .fail(
            "edit_file",
            json!({ "path": "huge.txt", "edits": [{ "old_text": "a", "new_text": "b" }] }),
        )
        .await;

    assert!(error.contains("67108864"), "{error}");
    assert!(error.contains("limited to"), "{error}");
}

fn make_symlink(target: &str, link: &Path) {
    std::os::unix::fs::symlink(target, link).expect("create symlink");
}

#[cfg(unix)]
#[tokio::test]
async fn write_file_rejects_existing_and_dangling_leaf_symlinks() {
    let fixture = Fixture::new();

    fixture.write("target.txt", "original");
    make_symlink("target.txt", &fixture.path("existing-link.txt"));
    make_symlink("missing.txt", &fixture.path("dangling-link.txt"));

    let existing = fixture
        .fail(
            "write_file",
            json!({ "path": "existing-link.txt", "content": "changed" }),
        )
        .await;

    assert!(existing.contains("symbolic link"), "{existing}");
    assert_eq!(fixture.read("target.txt"), "original");
    assert!(
        std::fs::symlink_metadata(fixture.path("existing-link.txt"))
            .unwrap()
            .file_type()
            .is_symlink()
    );

    let dangling = fixture
        .fail(
            "write_file",
            json!({ "path": "dangling-link.txt", "content": "created" }),
        )
        .await;

    assert!(dangling.contains("symbolic link"), "{dangling}");
    assert!(!fixture.path("missing.txt").exists());
    assert!(
        std::fs::symlink_metadata(fixture.path("dangling-link.txt"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn edit_file_rejects_leaf_symlinks() {
    let fixture = Fixture::new();

    fixture.write("target.txt", "old\n");
    make_symlink("target.txt", &fixture.path("link.txt"));

    let error = fixture
        .fail(
            "edit_file",
            json!({
                "path": "link.txt",
                "edits": [{ "old_text": "old", "new_text": "new" }]
            }),
        )
        .await;

    assert!(error.contains("symbolic link"), "{error}");
    assert_eq!(fixture.read("target.txt"), "old\n");

    make_symlink("missing.txt", &fixture.path("dangling.txt"));

    let dangling = fixture
        .fail(
            "edit_file",
            json!({
                "path": "dangling.txt",
                "edits": [{ "old_text": "old", "new_text": "new" }]
            }),
        )
        .await;

    assert!(dangling.contains("symbolic link"), "{dangling}");
    assert!(!fixture.path("missing.txt").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn apply_patch_rejects_leaf_symlinks() {
    let fixture = Fixture::new();

    fixture.write("target.txt", "old\n");
    make_symlink("target.txt", &fixture.path("link.txt"));

    let patch = "--- a/link.txt\n+++ b/link.txt\n@@ -1 +1 @@\n-old\n+new\n";
    let error = fixture.fail("apply_patch", json!({ "patch": patch })).await;

    assert!(error.contains("symbolic link"), "{error}");
    assert_eq!(fixture.read("target.txt"), "old\n");

    make_symlink("missing.txt", &fixture.path("dangling.txt"));

    let create = "--- /dev/null\n+++ b/dangling.txt\n@@ -0,0 +1 @@\n+created\n";
    let dangling = fixture
        .fail("apply_patch", json!({ "patch": create }))
        .await;

    assert!(dangling.contains("symbolic link"), "{dangling}");
    assert!(!fixture.path("missing.txt").exists());
}

// ---------------------------------------------------------------------------
// apply_patch
// ---------------------------------------------------------------------------

const PATCH: &str = "--- a/app.txt\n+++ b/app.txt\n@@ -1,2 +1,2 @@\n alpha\n-beta\n+gamma\n";

#[tokio::test]
async fn apply_patch_updates_a_file() {
    let fixture = Fixture::new();

    fixture.write("app.txt", "alpha\nbeta\n");

    let output = fixture.ok("apply_patch", json!({ "patch": PATCH })).await;

    assert!(content(&output).contains("app.txt"));
    assert_eq!(fixture.read("app.txt"), "alpha\ngamma\n");
}

#[tokio::test]
async fn apply_patch_creates_new_files() {
    let fixture = Fixture::new();

    let patch = "--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,2 @@\n+first\n+second\n";
    let output = fixture.ok("apply_patch", json!({ "patch": patch })).await;

    assert!(content(&output).contains("new.txt"));
    assert_eq!(fixture.read("new.txt"), "first\nsecond\n");
}

#[tokio::test]
async fn apply_patch_applies_multiple_files_together() {
    let fixture = Fixture::new();

    fixture.write("one.txt", "one\n");
    fixture.write("two.txt", "two\n");

    let patch = "--- a/one.txt\n+++ b/one.txt\n@@ -1 +1 @@\n-one\n+ONE\n\
                 --- a/two.txt\n+++ b/two.txt\n@@ -1 +1 @@\n-two\n+TWO\n";

    fixture.ok("apply_patch", json!({ "patch": patch })).await;

    assert_eq!(fixture.read("one.txt"), "ONE\n");
    assert_eq!(fixture.read("two.txt"), "TWO\n");
}

#[tokio::test]
async fn apply_patch_writes_nothing_when_any_file_conflicts() {
    let fixture = Fixture::new();

    fixture.write("one.txt", "one\n");
    fixture.write("two.txt", "something else\n");

    let patch = "--- a/one.txt\n+++ b/one.txt\n@@ -1 +1 @@\n-one\n+ONE\n\
                 --- a/two.txt\n+++ b/two.txt\n@@ -1 +1 @@\n-two\n+TWO\n";

    let error = fixture.fail("apply_patch", json!({ "patch": patch })).await;

    assert!(error.contains("no files were written"), "{error}");
    assert_eq!(fixture.read("one.txt"), "one\n");
    assert_eq!(fixture.read("two.txt"), "something else\n");
}

#[tokio::test]
async fn apply_patch_create_rejects_an_existing_destination() {
    let fixture = Fixture::new();

    fixture.write("existing.txt", "old\n");

    let patch = "--- /dev/null\n+++ b/existing.txt\n@@ -0,0 +1 @@\n+new\n";
    let error = fixture.fail("apply_patch", json!({ "patch": patch })).await;

    assert!(error.contains("already exists"), "{error}");
    assert_eq!(fixture.read("existing.txt"), "old\n");
}

#[tokio::test]
async fn apply_patch_rejects_repeated_and_aliased_targets() {
    let fixture = Fixture::new();

    fixture.write("target.txt", "old\n");

    let patch = "--- a/target.txt\n+++ b/target.txt\n@@ -1 +1 @@\n-old\n+new\n\
                 --- a/./target.txt\n+++ b/./target.txt\n@@ -1 +1 @@\n-old\n+new\n";
    let error = fixture.fail("apply_patch", json!({ "patch": patch })).await;

    assert!(error.contains("more than once"), "{error}");
    assert_eq!(fixture.read("target.txt"), "old\n");
}

#[cfg(unix)]
#[tokio::test]
async fn apply_patch_rejects_a_symlinked_parent_alias() {
    let fixture = Fixture::new();

    fixture.write("dir/f.txt", "old\n");
    std::os::unix::fs::symlink("dir", fixture.path("link")).unwrap();

    let patch = "--- a/dir/f.txt\n+++ b/dir/f.txt\n@@ -1 +1 @@\n-old\n+first\n\
                 --- a/link/f.txt\n+++ b/link/f.txt\n@@ -1 +1 @@\n-old\n+second\n";

    let error = fixture.fail("apply_patch", json!({ "patch": patch })).await;

    assert!(error.contains("more than once"), "{error}");
    assert_eq!(fixture.read("dir/f.txt"), "old\n");
}

#[cfg(unix)]
#[tokio::test]
async fn apply_patch_rejects_aliased_creates_before_any_write() {
    let fixture = Fixture::new();
    fixture.write("dir/f.txt", "old\n");
    std::os::unix::fs::symlink("dir", fixture.path("link")).unwrap();

    for name in ["new", "nested/new"] {
        let patch = format!(
            "--- a/dir/f.txt\n+++ b/dir/f.txt\n@@ -1 +1 @@\n-old\n+changed\n\
                 --- /dev/null\n+++ b/dir/{name}\n@@ -0,0 +1 @@\n+first\n\
                 --- /dev/null\n+++ b/link/{name}\n@@ -0,0 +1 @@\n+second\n"
        );
        let error = fixture.fail("apply_patch", json!({ "patch": patch })).await;

        assert!(error.contains("more than once"), "{error}");
        assert_eq!(fixture.read("dir/f.txt"), "old\n");
        assert!(!fixture.path(&format!("dir/{name}")).exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn apply_patch_rejects_a_hard_link_alias() {
    let fixture = Fixture::new();

    fixture.write("dir/f.txt", "old\n");
    std::fs::hard_link(fixture.path("dir/f.txt"), fixture.path("dir/hard.txt")).unwrap();

    let patch = "--- a/dir/f.txt\n+++ b/dir/f.txt\n@@ -1 +1 @@\n-old\n+first\n\
                 --- a/dir/hard.txt\n+++ b/dir/hard.txt\n@@ -1 +1 @@\n-old\n+second\n";

    let error = fixture.fail("apply_patch", json!({ "patch": patch })).await;

    assert!(error.contains("more than once"), "{error}");
    assert_eq!(fixture.read("dir/f.txt"), "old\n");
    assert_eq!(fixture.read("dir/hard.txt"), "old\n");
}

#[tokio::test]
async fn apply_patch_rejects_collisions_before_any_write() {
    let fixture = Fixture::new();

    fixture.write("one.txt", "one\n");
    fixture.write("two.txt", "already here\n");

    let patch = "--- a/one.txt\n+++ b/one.txt\n@@ -1 +1 @@\n-one\n+ONE\n\
                 --- /dev/null\n+++ b/two.txt\n@@ -0,0 +1 @@\n+new\n";
    let error = fixture.fail("apply_patch", json!({ "patch": patch })).await;

    assert!(error.contains("already exists"), "{error}");
    assert_eq!(fixture.read("one.txt"), "one\n");
    assert_eq!(fixture.read("two.txt"), "already here\n");
}

#[tokio::test]
async fn apply_patch_rejects_garbage() {
    let fixture = Fixture::new();

    let error = fixture
        .fail("apply_patch", json!({ "patch": "this is not a patch" }))
        .await;

    assert!(
        error.contains("patch") || error.contains("change"),
        "{error}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn apply_patch_refuses_a_fifo_instead_of_blocking_on_it() {
    let fixture = Fixture::new();

    make_fifo(&fixture.path("pipe.txt"));

    let patch = "--- a/pipe.txt\n+++ b/pipe.txt\n@@ -1 +1 @@\n-old\n+new\n";
    let error = tokio::time::timeout(
        Duration::from_secs(10),
        fixture.fail("apply_patch", json!({ "patch": patch })),
    )
    .await
    .expect("apply_patch blocked on a FIFO");

    assert!(error.contains("not a regular file"), "{error}");
}

#[tokio::test]
async fn apply_patch_refuses_a_file_beyond_the_whole_file_limit() {
    let fixture = Fixture::new();
    let path = fixture.path("huge.txt");

    std::fs::File::create(&path)
        .expect("create sparse file")
        .set_len(64 * 1024 * 1024)
        .expect("size sparse file");

    let patch = "--- a/huge.txt\n+++ b/huge.txt\n@@ -1 +1 @@\n-old\n+new\n";
    let error = fixture.fail("apply_patch", json!({ "patch": patch })).await;

    assert!(error.contains("67108864"), "{error}");
    assert!(error.contains("limited to"), "{error}");
}

#[tokio::test]
async fn apply_patch_rejects_deletions() {
    let fixture = Fixture::new();

    fixture.write("gone.txt", "bye\n");

    let patch = "--- a/gone.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-bye\n";
    let error = fixture.fail("apply_patch", json!({ "patch": patch })).await;

    assert!(error.contains("deleting"), "{error}");
    assert_eq!(fixture.read("gone.txt"), "bye\n");
}

// ---------------------------------------------------------------------------
// bash and processes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_process_inspection_tools_are_offered_only_while_a_process_is_listable() {
    let fixture = Fixture::new();
    let caller = AgentId::root();

    // `process_list` and `process_status` stay static: they are how the model
    // asks the question before any process exists.
    let always = ["process_list", "process_status"];
    let conditional = ["process_output", "process_wait", "process_stop"];

    for name in conditional {
        let tool = fixture.registry.get(name).expect("tool registered");

        assert_eq!(
            tool.availability(&caller),
            Availability::Unavailable("no managed processes in this dx instance".to_owned()),
            "{name} before any process"
        );
    }

    for name in always {
        let tool = fixture.registry.get(name).expect("tool registered");

        assert_eq!(tool.availability(&caller), Availability::Always, "{name}");
    }

    fixture
        .ok("bash", json!({ "command": "sleep 30", "background": true }))
        .await;

    for name in conditional {
        let tool = fixture.registry.get(name).expect("tool registered");

        assert_eq!(
            tool.availability(&caller),
            Availability::Offered,
            "{name} after a process started"
        );
    }

    for name in always {
        let tool = fixture.registry.get(name).expect("tool registered");

        assert_eq!(tool.availability(&caller), Availability::Always, "{name}");
    }

    fixture.processes.shutdown().await;
}

#[tokio::test]
async fn bash_runs_in_the_launch_directory_and_does_not_persist_state() {
    let fixture = Fixture::new();

    let pwd = fixture.ok("bash", json!({ "command": "pwd" })).await;

    assert!(
        content(&pwd).contains(&fixture.dir.path().display().to_string()),
        "{}",
        content(&pwd)
    );

    fixture
        .ok("bash", json!({ "command": "cd /tmp && export DX_LEAK=1" }))
        .await;

    let check = fixture
        .ok(
            "bash",
            json!({ "command": "echo \"${DX_LEAK:-unset}\"; pwd" }),
        )
        .await;

    assert!(content(&check).contains("unset"));
    assert!(content(&check).contains(&fixture.dir.path().display().to_string()));
}

#[tokio::test]
async fn bash_inherits_path_and_reports_exit_codes() {
    let fixture = Fixture::new();

    let path = fixture.ok("bash", json!({ "command": "echo $PATH" })).await;

    assert!(content(&path).contains('/'));
    let facts = display_facts(&path);
    let shell = facts.shell.expect("shell facts");
    assert_eq!(shell.exit_code, Some(0));
    assert!(shell.succeeded());

    let failure = fixture
        .ok("bash", json!({ "command": "echo boom >&2; exit 7" }))
        .await;

    assert!(
        content(&failure).contains("[exit code 7"),
        "{}",
        content(&failure)
    );
    assert!(content(&failure).contains("boom"));
    assert_eq!(failure["metadata"]["exit_code"], json!(7));
    let facts = display_facts(&failure);
    let shell = facts.shell.expect("shell facts");
    assert_eq!(shell.exit_code, Some(7));
    assert!(shell.failed());
    assert!(!shell.succeeded());
}

#[tokio::test]
async fn bash_withholds_known_credentials() {
    let fixture = Fixture::new();

    let parent_key = std::env::var("OPENROUTER_API_KEY").ok();
    let command = "printf '%s|%s|%s' \"${OPENROUTER_API_KEY:-missing}\" \
        \"${OPENCODE_GO_API_KEY:-missing}\" \"${DX_TEST_SECRET:-missing}\"";
    let output = fixture.ok("bash", json!({ "command": command })).await;
    let rendered = content(&output);

    assert!(rendered.contains("missing|missing|missing"), "{rendered}");

    if let Some(key) = parent_key.filter(|key| !key.is_empty()) {
        assert!(
            !rendered.contains(&key),
            "the provider key reached the shell"
        );
    }
}

#[tokio::test]
async fn foreground_bash_output_is_bounded_by_the_context_limit() {
    let mut fixture = Fixture::new();

    fixture.context.max_output_bytes = 1_024;

    let output = fixture
        .ok(
            "bash",
            json!({ "command": "for i in $(seq 1 5000); do printf 'é'; done" }),
        )
        .await;
    let text = content(&output);

    assert!(text.len() <= 1_024, "{} bytes", text.len());
    assert!(text.is_char_boundary(text.len()));
    assert_eq!(output["truncated"], json!(true));
    assert!(text.contains("output truncated"), "{text}");
}

#[tokio::test]
async fn foreground_bash_invalid_utf8_output_is_bounded() {
    let fixture = Fixture::with_capacity(1_024);

    let output = fixture
        .ok(
            "bash",
            json!({ "command": "for i in $(seq 1 5000); do printf '\\377'; done" }),
        )
        .await;
    let text = content(&output);

    // Each invalid byte expands to a three-byte replacement character; the
    // result must still stay inside the configured output limit.
    assert!(text.len() <= 1_024, "{} bytes", text.len());
    assert_eq!(output["truncated"], json!(true));
    assert!(text.contains("output truncated"), "{text}");
}

#[tokio::test]
async fn plan_shell_output_is_bounded_across_stdout_and_stderr() {
    let mut fixture = Fixture::new();

    fixture.context.mode = dx_core::policy::Mode::Plan;
    fixture.context.sandbox = Some(Arc::new(FakeSandbox));
    fixture.context.read_scope = Some(dx_core::readscope::ReadScope::new([fixture
        .dir
        .path()
        .to_path_buf()]));
    fixture.context.max_output_bytes = 4_096;

    let tool = fixture.registry.get("bash").expect("bash tool");
    let call = ToolCall::new(
        "call-huge-plan",
        "bash",
        json!({
            "command": "head -c 200000 /dev/zero | tr '\\0' 'x'; \
                          head -c 200000 /dev/zero | tr '\\0' 'y' >&2"
        }),
    );
    let output = tool
        .execute(&call, &fixture.context)
        .await
        .expect("sandboxed run");

    assert!(
        output.content.len() <= 4_096,
        "{} bytes",
        output.content.len()
    );
    assert!(output.truncated);
    assert!(
        output.content.contains("[exit code 0"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("output truncated"),
        "{}",
        output.content
    );
}

#[tokio::test]
async fn bash_reports_truncation() {
    let fixture = Fixture::with_capacity(64);

    let output = fixture
        .ok(
            "bash",
            json!({ "command": "for i in $(seq 1 200); do echo line-$i; done" }),
        )
        .await;

    assert_eq!(output["truncated"], json!(true));
    assert!(
        content(&output).contains("[output truncated:"),
        "{}",
        content(&output)
    );
}

#[tokio::test]
async fn bash_times_out_and_terminates_the_command() {
    let fixture = Fixture::new();

    let output = fixture
        .ok("bash", json!({ "command": "sleep 30", "timeout_ms": 150 }))
        .await;

    assert_eq!(output["metadata"]["timed_out"], json!(true));
    assert!(content(&output).contains("[timed out after"));
    let facts = display_facts(&output);
    let shell = facts.shell.expect("shell facts");
    assert!(shell.timed_out);
    assert!(shell.failed());
}

#[cfg(unix)]
#[tokio::test]
async fn bash_signal_outcome_is_reported_as_typed_facts() {
    let fixture = Fixture::new();
    let output = fixture
        .ok("bash", json!({ "command": "kill -TERM $$" }))
        .await;

    assert!(
        content(&output).contains("[terminated by signal 15"),
        "{}",
        content(&output)
    );
    let facts = display_facts(&output);
    let shell = facts.shell.expect("shell facts");
    assert_eq!(shell.signal, Some(15));
    assert!(shell.failed());
}

#[tokio::test]
async fn cancelling_a_foreground_command_kills_its_process_group() {
    let fixture = Fixture::new();
    let pid_file = fixture.path("pid");

    let tool = fixture.registry.get("bash").expect("bash tool");
    let call = ToolCall::new(
        "call-1",
        "bash",
        json!({ "command": format!("echo $$ > {}; sleep 30", pid_file.display()) }),
    );
    let context = fixture.context.clone();

    let cancelled =
        tokio::time::timeout(Duration::from_millis(400), tool.execute(&call, &context)).await;

    assert!(cancelled.is_err(), "the command should still be running");

    // `kill_on_drop` must have terminated the process.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let pid = std::fs::read_to_string(&pid_file).expect("pid file");
    let alive = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .expect("run kill")
        .success();

    assert!(!alive, "process {} survived cancellation", pid.trim());
}

#[tokio::test]
async fn named_bash_background_processes_can_be_inspected_and_stopped() {
    let fixture = Fixture::new();
    let pid_file = fixture.path("bg-pid");
    let error = fixture
        .fail(
            "bash",
            json!({"command":"true","background":true,"name":"bad\nname"}),
        )
        .await;
    assert!(error.contains("name"));

    let started = fixture
        .ok(
            "bash",
            json!({
                "command": format!("echo $$ > {}; sleep 30", pid_file.display()),
                "name": "integration tests",
                "background": true
            }),
        )
        .await;

    let process_id = started["metadata"]["process_id"]
        .as_str()
        .expect("process id")
        .to_owned();

    tokio::time::sleep(Duration::from_millis(100)).await;

    let status = fixture
        .ok("process_status", json!({ "process_id": process_id }))
        .await;

    assert!(content(&status).contains("running"), "{}", content(&status));

    let listed = fixture.ok("process_list", json!({})).await;

    assert!(content(&listed).contains(&process_id));
    for result in [&status, &listed] {
        assert!(content(result).contains("integration tests"));
        assert!(content(result).contains("sleep 30"));
    }

    let output = fixture
        .ok("process_output", json!({ "process_id": process_id }))
        .await;

    assert_eq!(output["truncated"], json!(false));

    let stopped = fixture
        .ok("process_stop", json!({ "process_id": process_id }))
        .await;

    assert!(
        !content(&stopped).contains("running"),
        "{}",
        content(&stopped)
    );
    assert!(
        content(&stopped).contains("setsid"),
        "a clean stop must report the detached-descendant limitation: {}",
        content(&stopped)
    );

    let pid = std::fs::read_to_string(&pid_file).expect("pid file");
    let alive = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .expect("run kill")
        .success();

    assert!(!alive, "background process survived stop");

    fixture.processes.shutdown().await;
}

#[tokio::test]
async fn process_output_keeps_the_newest_retained_bytes_within_the_reply_limit() {
    let mut fixture = Fixture::new();
    let retained = format!("first line\n{}\nlast line ★\n", "é".repeat(20_000));
    fixture.write("retained.txt", &retained);
    let started = fixture
        .ok(
            "bash",
            json!({"command": "cat retained.txt", "background": true}),
        )
        .await;
    let process_id = &started["metadata"]["process_id"];
    fixture
        .ok(
            "process_wait",
            json!({"process_id": process_id, "timeout_s": 20}),
        )
        .await;

    let full = fixture
        .ok("process_output", json!({"process_id": process_id}))
        .await;
    assert!(content(&full).ends_with(&retained));
    assert_eq!(full["truncated"], false);

    fixture.context.max_output_bytes = dx_core::codemode::OUTPUT_LIMIT;
    let clipped = fixture
        .ok("process_output", json!({"process_id": process_id}))
        .await;
    let text = content(&clipped);
    assert!(
        text.len() <= fixture.context.max_output_bytes,
        "{} bytes",
        text.len()
    );
    assert!(text.ends_with("last line ★\n"));
    assert!(!text.contains("first line"));
    assert_eq!(clipped["truncated"], true);

    fixture.processes.shutdown().await;
}

#[cfg(target_os = "linux")]
fn pid_alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
async fn wait_for_pid_file(path: &Path) -> String {
    for _ in 0..200 {
        if let Ok(text) = std::fs::read_to_string(path) {
            let pid = text.trim().to_owned();

            if !pid.is_empty() {
                return pid;
            }
        }

        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    panic!("pid file {} was never written", path.display());
}

#[cfg(target_os = "linux")]
async fn wait_until_dead(pid: &str) {
    for _ in 0..200 {
        if !pid_alive(pid) {
            return;
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    panic!("process {pid} is still alive");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn managed_foreground_cancellation_kills_descendants() {
    let fixture = Fixture::new();
    let leader_file = fixture.path("leader.pid");
    let child_file = fixture.path("child.pid");

    let tool = fixture.registry.get("bash").expect("bash tool");
    let call = ToolCall::new(
        "call-1",
        "bash",
        json!({
            "command": format!(
                "echo $$ > {}; sleep 30 & echo $! > {}; wait",
                leader_file.display(),
                child_file.display()
            )
        }),
    );
    let context = fixture.context.clone();

    let cancelled =
        tokio::time::timeout(Duration::from_millis(400), tool.execute(&call, &context)).await;

    assert!(cancelled.is_err(), "the command should still be running");

    let leader = wait_for_pid_file(&leader_file).await;
    let child = wait_for_pid_file(&child_file).await;

    wait_until_dead(&leader).await;
    wait_until_dead(&child).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn managed_timeout_kills_a_child_that_holds_stdout() {
    let fixture = Fixture::new();
    let child_file = fixture.path("timeout-child.pid");

    let output = fixture
        .ok(
            "bash",
            json!({
                "command": format!(
                    "sleep 30 & echo $! > {}; wait",
                    child_file.display()
                ),
                "timeout_ms": 200
            }),
        )
        .await;

    assert_eq!(output["metadata"]["timed_out"], json!(true));
    assert!(
        content(&output).contains("[timed out after"),
        "{}",
        content(&output)
    );

    let child = wait_for_pid_file(&child_file).await;

    wait_until_dead(&child).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn managed_normal_completion_kills_a_descendant_that_holds_stdout() {
    let fixture = Fixture::new();
    let child_file = fixture.path("normal-child.pid");

    let output = tokio::time::timeout(
        Duration::from_secs(3),
        fixture.ok(
            "bash",
            json!({
                "command": format!(
                    "sleep 30 & echo $! > {}; exit 0",
                    child_file.display()
                )
            }),
        ),
    )
    .await
    .expect("a descendant must not keep the call open");

    assert!(
        content(&output).contains("[exit code 0"),
        "{}",
        content(&output)
    );

    let child = wait_for_pid_file(&child_file).await;

    wait_until_dead(&child).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn managed_background_cleanup_finishes_after_the_leader_exits() {
    let fixture = Fixture::new();
    let child_file = fixture.path("background-child.pid");

    let started = fixture
        .ok(
            "bash",
            json!({
                "command": format!(
                    "sleep 30 > /dev/null 2>&1 & echo $! > {}; echo leader done",
                    child_file.display()
                ),
                "background": true
            }),
        )
        .await;
    let process_id = started["metadata"]["process_id"]
        .as_str()
        .expect("process id")
        .to_owned();
    let child = wait_for_pid_file(&child_file).await;

    let mut state = String::new();

    for _ in 0..200 {
        let status = fixture
            .ok("process_status", json!({ "process_id": process_id }))
            .await;

        state = content(&status).to_owned();

        if state.contains("exited") {
            break;
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert!(state.contains("exited"), "{state}");

    wait_until_dead(&child).await;

    let stopped = fixture
        .ok("process_stop", json!({ "process_id": process_id }))
        .await;

    assert!(
        !content(&stopped).contains("running"),
        "{}",
        content(&stopped)
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn managed_term_resistant_children_are_killed() {
    let fixture = Fixture::new();
    let child_file = fixture.path("stubborn.pid");

    let started = std::time::Instant::now();
    let output = fixture
        .ok(
            "bash",
            json!({
                "command": format!(
                    "bash -c 'trap \"\" TERM; while :; do sleep 0.1; done' & \
                     echo $! > {}; wait",
                    child_file.display()
                ),
                "timeout_ms": 150
            }),
        )
        .await;

    assert_eq!(output["metadata"]["timed_out"], json!(true));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "cleanup took {:?}",
        started.elapsed()
    );

    let child = wait_for_pid_file(&child_file).await;

    wait_until_dead(&child).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn managed_cleanup_does_not_signal_an_unrelated_process_group() {
    let fixture = Fixture::new();
    let mut unrelated = std::process::Command::new("bash")
        .args(["-c", "set -m; exec sleep 5"])
        .spawn()
        .expect("start unrelated process group");
    let unrelated_pid = unrelated.id();

    tokio::time::sleep(Duration::from_millis(100)).await;

    fixture.ok("bash", json!({ "command": "true" })).await;

    assert!(
        pid_alive(&unrelated_pid.to_string()),
        "cleanup signalled an unrelated process group"
    );

    let _ = unrelated.kill();
    let _ = unrelated.wait();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn process_wait_reports_an_exit_with_its_output_tail() {
    let fixture = Fixture::new();
    let started = fixture
        .ok(
            "bash",
            json!({ "command": "sleep 0.1; printf 'tail-marker'", "background": true }),
        )
        .await;
    let process_id = started["metadata"]["process_id"]
        .as_str()
        .expect("process id")
        .to_owned();

    let waited = fixture
        .ok(
            "process_wait",
            json!({ "process_id": process_id, "timeout_s": 20 }),
        )
        .await;
    let text = content(&waited);

    assert!(text.contains("exited"), "{text}");
    assert!(text.contains("exit code 0"), "{text}");
    assert!(text.contains("tail-marker"), "{text}");
    assert!(
        !text.contains("setsid"),
        "a natural exit is not a stop: {text}"
    );
    assert_eq!(waited["metadata"]["timed_out"], json!(false));
    assert!(waited["metadata"]["waited_ms"].is_number(), "{waited}");

    fixture.processes.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_process_wait_timeout_reports_the_process_still_running() {
    let fixture = Fixture::new();
    let started = fixture
        .ok("bash", json!({ "command": "sleep 30", "background": true }))
        .await;
    let process_id = started["metadata"]["process_id"]
        .as_str()
        .expect("process id")
        .to_owned();

    let waited = fixture
        .ok(
            "process_wait",
            json!({ "process_id": process_id, "timeout_s": 1 }),
        )
        .await;
    let text = content(&waited);

    assert!(text.contains("still running after 1 s"), "{text}");
    assert!(text.contains("process_wait again"), "{text}");
    assert_eq!(waited["metadata"]["timed_out"], json!(true));

    let stopped = fixture
        .ok("process_stop", json!({ "process_id": process_id }))
        .await;

    assert!(!content(&stopped).contains("running"), "{stopped}");

    fixture.processes.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn process_stop_after_pipes_close_reports_complete_output() {
    let fixture = Fixture::new();
    let marker = fixture.path("pipes-closed");

    let started = fixture
        .ok(
            "bash",
            json!({
                "command": format!(
                    "printf 'OUT-MARK'; printf 'ERR-MARK' >&2; exec 1>&- 2>&-; echo closed > '{}'; sleep 30",
                    marker.display()
                ),
                "background": true
            }),
        )
        .await;
    let process_id = started["metadata"]["process_id"]
        .as_str()
        .expect("process id")
        .to_owned();

    for _ in 0..500 {
        if marker.exists() {
            break;
        }

        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(marker.exists(), "the command closed its pipes");

    let mut buffered = false;

    for _ in 0..500 {
        let current = fixture
            .ok("process_output", json!({ "process_id": process_id }))
            .await;

        if content(&current).contains("OUT-MARK") && content(&current).contains("ERR-MARK") {
            buffered = true;
            break;
        }

        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(buffered, "both pipe readers collected output before stop");

    let stopped = fixture
        .ok("process_stop", json!({ "process_id": process_id }))
        .await;

    assert_eq!(
        stopped["metadata"]["output_incomplete"],
        json!(false),
        "{stopped}"
    );

    let output = fixture
        .ok("process_output", json!({ "process_id": process_id }))
        .await;

    assert_eq!(output["metadata"]["output_incomplete"], json!(false));
    assert_eq!(output["metadata"]["total_bytes"], json!(16));
    assert!(content(&output).contains("OUT-MARK"));
    assert!(content(&output).contains("ERR-MARK"));
    assert!(!content(&output).contains("output may be incomplete"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn managed_stop_is_idempotent() {
    let fixture = Fixture::new();

    let started = fixture
        .ok("bash", json!({ "command": "sleep 30", "background": true }))
        .await;
    let process_id = started["metadata"]["process_id"]
        .as_str()
        .expect("process id")
        .to_owned();

    let first = fixture
        .ok("process_stop", json!({ "process_id": process_id }))
        .await;
    let second = fixture
        .ok("process_stop", json!({ "process_id": process_id }))
        .await;

    assert!(!content(&first).contains("running"), "{}", content(&first));
    assert!(
        !content(&second).contains("running"),
        "{}",
        content(&second)
    );
}

#[tokio::test]
async fn unknown_process_ids_are_reported() {
    let fixture = Fixture::new();

    for tool in [
        "process_status",
        "process_output",
        "process_stop",
        "process_wait",
    ] {
        let error = fixture
            .fail(tool, json!({ "process_id": "process-999" }))
            .await;

        assert!(error.contains("unknown process id"), "{tool}: {error}");
    }
}

#[tokio::test]
async fn invalid_arguments_are_rejected() {
    let fixture = Fixture::new();

    let error = fixture.fail("read_file", json!({ "path": 42 })).await;

    assert!(error.contains("invalid arguments"), "{error}");
}

#[tokio::test]
async fn presenting_a_plan_reports_that_it_neither_switches_modes_nor_approves_it() {
    let fixture = Fixture::new();
    let output = fixture
        .ok("present_plan", json!({ "plan": "# Plan\n\nDo the thing." }))
        .await;
    let content = output["content"].as_str().expect("content");

    assert!(content.contains("stored for review"), "{content}");
    assert!(content.contains("did not change the mode"), "{content}");
    assert!(content.contains("did not approve the plan"), "{content}");
    assert!(
        content.contains("next message is the instruction"),
        "{content}"
    );
    assert_eq!(output["metadata"], json!({ "present_plan": true }));

    let error = fixture.fail("present_plan", json!({ "plan": "   " })).await;

    assert!(error.contains("must not be empty"), "{error}");
}

#[tokio::test]
async fn plan_reads_are_not_confined_to_the_mount_roots() {
    let mut fixture = Fixture::new();
    let outside = tempfile::tempdir().expect("outside");
    let outside_file = outside.path().join("secret.txt");

    std::fs::write(&outside_file, "secret").unwrap();
    fixture.context.mode = dx_core::policy::Mode::Plan;
    fixture.context.read_scope = Some(dx_core::readscope::ReadScope::new([fixture
        .dir
        .path()
        .to_path_buf()]));
    let tool = fixture.registry.get("read_file").expect("read tool");

    let call = ToolCall::new(
        "call-outside",
        "read_file",
        json!({ "path": outside_file.display().to_string() }),
    );
    let output = tool
        .execute(&call, &fixture.context)
        .await
        .expect("outside read is allowed");

    assert!(output.content.contains("secret"));

    #[cfg(unix)]
    {
        let link = fixture.dir.path().join("escape.txt");
        std::os::unix::fs::symlink(&outside_file, &link).unwrap();

        let call = ToolCall::new("call-link", "read_file", json!({ "path": "escape.txt" }));
        let output = tool
            .execute(&call, &fixture.context)
            .await
            .expect("symlink read is allowed");

        assert!(output.content.contains("secret"));
    }

    std::fs::write(fixture.dir.path().join("inside.txt"), "inside").unwrap();

    let call = ToolCall::new("call-inside", "read_file", json!({ "path": "inside.txt" }));
    let output = tool.execute(&call, &fixture.context).await.unwrap();

    assert!(output.content.contains("inside"));
}

#[test]
fn bash_schema_has_no_risk_or_read_only_paths() {
    let fixture = Fixture::new();
    let tool = fixture.registry.get("bash").expect("bash tool");
    let properties = &tool.spec().parameters["properties"];

    assert!(properties.get("risk").is_none());
    assert!(properties.get("read_only_paths").is_none());
}

/// Runs the command for real, without isolation. Only used to check what the
/// tool reports; the boundary itself is tested against Bubblewrap in
/// `crates/dx-sandbox/tests/bwrap.rs`.
struct FakeSandbox;

#[async_trait::async_trait]
impl dx_core::sandbox::Sandbox for FakeSandbox {
    fn name(&self) -> &'static str {
        "fake"
    }

    async fn spawn(
        &self,
        command: dx_core::sandbox::SandboxedCommand,
    ) -> Result<dx_core::sandbox::SandboxedProcess, dx_core::sandbox::SandboxError> {
        let mut process = tokio::process::Command::new(&command.program);

        process
            .args(&command.args)
            .current_dir(&command.cwd)
            .env_clear()
            .envs(&command.env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        // The real Bubblewrap backend starts the command as its own process
        // group leader, which is what plan-mode cleanup relies on.
        #[cfg(unix)]
        process.process_group(0);

        let child = process
            .spawn()
            .map_err(|error| dx_core::sandbox::SandboxError::Launch(error.to_string()))?;

        Ok(dx_core::sandbox::SandboxedProcess { child })
    }
}

/// A capacity-one progress consumer that starts full, so the first report waits.
async fn stalled_progress_reporter() -> (
    dx_core::tool::ProgressReporter,
    tokio::sync::mpsc::Receiver<Vec<u8>>,
    Arc<tokio::sync::Notify>,
) {
    let (sender, receiver) = tokio::sync::mpsc::channel::<Vec<u8>>(1);

    sender
        .send(b"PRIME".to_vec())
        .await
        .expect("prime the capacity-one channel");

    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_reporter = Arc::clone(&entered);
    let reporter = dx_core::tool::ProgressReporter::new(move |bytes: Vec<u8>| {
        let sender = sender.clone();
        let entered = Arc::clone(&entered_reporter);

        async move {
            entered.notify_one();
            let _ = sender.send(bytes).await;
        }
    });

    (reporter, receiver, entered)
}

/// Drain a primed reporter channel once consumption resumes.
async fn collect_stalled_progress(mut receiver: tokio::sync::mpsc::Receiver<Vec<u8>>) -> Vec<u8> {
    let mut reported = Vec::new();
    let mut primed = false;

    while let Some(chunk) = receiver.recv().await {
        if !primed {
            assert_eq!(chunk, b"PRIME");
            primed = true;
            continue;
        }

        reported.extend(chunk);
    }

    reported
}

#[tokio::test]
async fn plan_shell_reports_that_the_command_was_sandboxed() {
    let mut fixture = Fixture::new();
    fixture.context.mode = dx_core::policy::Mode::Plan;
    fixture.context.sandbox = Some(Arc::new(FakeSandbox));
    fixture.context.read_scope = Some(dx_core::readscope::ReadScope::new([fixture
        .dir
        .path()
        .to_path_buf()]));
    let tool = fixture.registry.get("bash").expect("bash tool");
    let call = ToolCall::new("call-sandboxed", "bash", json!({ "command": "echo hello" }));
    let output = tool
        .execute(&call, &fixture.context)
        .await
        .expect("sandboxed run");

    assert!(output.content.contains("hello"), "{}", output.content);
    assert!(output.content.contains("sandbox"), "{}", output.content);
    assert!(
        output.content.contains("host is readable and read-only"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("private /tmp"),
        "{}",
        output.content
    );
    assert!(output.content.contains("discarded"), "{}", output.content);
}

#[test]
fn plan_mode_refuses_a_background_shell_call_though_the_effect_is_allowed() {
    let fixture = Fixture::new();
    let tool = fixture.registry.get("bash").expect("bash tool");

    // The gate allows `Process` statically, so this rule has to come from the
    // arguments or the sandbox would be the only thing standing between a
    // managed process and plan mode.
    assert_eq!(tool.effect(), ToolEffect::Process);

    let background = ToolCall::new(
        "call-background",
        "bash",
        json!({ "command": "sleep 30", "background": true }),
    );
    let reason = tool
        .plan_mode_denial(&background)
        .expect("a background command is refused while planning");

    assert!(
        reason.contains("background managed processes are not available in plan mode"),
        "{reason}"
    );

    let foreground = ToolCall::new("call-foreground", "bash", json!({ "command": "ls" }));

    assert!(
        tool.plan_mode_denial(&foreground).is_none(),
        "a foreground command is a plan-mode shell command"
    );

    let unreadable = ToolCall::new("call-invalid", "bash", json!({}));

    assert!(
        tool.plan_mode_denial(&unreadable).is_none(),
        "invalid arguments are reported by execute, not the gate"
    );
}

#[tokio::test]
async fn plan_mode_runs_a_background_call_in_the_sandbox_and_starts_no_managed_process() {
    // The gate refuses `background: true` in plan mode. This locks the layer
    // below it: should that rule ever be deleted by accident, `execute` must
    // still route the command through the sandbox in the foreground instead of
    // starting a managed process, so the plan boundary never rests on the gate
    // alone. The call goes straight to `BashTool::execute`; no agent loop and
    // no policy gate are involved.
    let mut fixture = Fixture::new();

    fixture.context.mode = dx_core::policy::Mode::Plan;
    fixture.context.sandbox = Some(Arc::new(FakeSandbox));
    fixture.context.read_scope = Some(dx_core::readscope::ReadScope::new([fixture
        .dir
        .path()
        .to_path_buf()]));
    fixture.write("marker.txt", "inside-the-project");

    let tool = BashTool::new(Arc::clone(&fixture.processes));
    let call = ToolCall::new(
        "call-background",
        "bash",
        json!({
            "command": "printf 'foreground-output\\n'; cat marker.txt",
            "background": true
        }),
    );
    let output = tool
        .execute(&call, &fixture.context)
        .await
        .expect("plan mode runs the command through the sandbox");

    // It ran, in the foreground, with the project as its working directory.
    assert!(
        output.content.contains("foreground-output"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("inside-the-project"),
        "{}",
        output.content
    );
    assert!(output.content.contains("[sandbox:"), "{}", output.content);

    let metadata = output.metadata.expect("plan-mode output carries metadata");

    assert_eq!(metadata["sandboxed"], json!(true), "{metadata}");
    assert!(
        metadata.get("process_id").is_none(),
        "a plan-mode call must not return a managed process id: {metadata}"
    );
    assert!(
        metadata.get("background").is_none(),
        "a plan-mode call must not start a background process: {metadata}"
    );
    assert!(
        fixture.processes.is_empty(),
        "the process manager must stay untouched: {:?}",
        fixture.processes.list()
    );
}

#[tokio::test]
async fn plan_shell_streams_progress_before_the_command_exits() {
    let mut fixture = Fixture::new();
    fixture.context.mode = dx_core::policy::Mode::Plan;
    fixture.context.sandbox = Some(Arc::new(FakeSandbox));
    fixture.context.read_scope = Some(dx_core::readscope::ReadScope::new([fixture
        .dir
        .path()
        .to_path_buf()]));
    let gate = fixture.path("plan-release");
    let seen = Arc::new(std::sync::Mutex::new(String::new()));
    let sink = Arc::clone(&seen);

    fixture.context.progress = Some(dx_core::tool::ProgressReporter::new(
        move |bytes: Vec<u8>| {
            let sink = Arc::clone(&sink);

            async move {
                sink.lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push_str(&String::from_utf8_lossy(&bytes));
            }
        },
    ));

    let tool = fixture.registry.get("bash").expect("bash tool").clone();
    let context = fixture.context.clone();
    let command = format!(
        "printf 'sandbox-live\\n'; while [ ! -e '{}' ]; do sleep 0.02; done; printf 'sandbox-done\\n'",
        gate.display()
    );
    let call = ToolCall::new("call-progress", "bash", json!({ "command": command }));
    let handle = tokio::spawn(async move { tool.execute(&call, &context).await });

    let mut observed = String::new();

    for _ in 0..250 {
        observed = seen
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();

        if observed.contains("sandbox-live") {
            break;
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert!(observed.contains("sandbox-live"), "{observed}");
    assert!(
        !handle.is_finished(),
        "the command exited before the gate was released: {observed}"
    );

    std::fs::write(&gate, "go").expect("release the command");

    let output = handle.await.expect("task joins").expect("sandboxed run");

    assert!(
        output.content.contains("sandbox-done"),
        "{}",
        output.content
    );
}

#[tokio::test]
async fn coding_shell_streams_progress_before_the_command_exits() {
    let mut fixture = Fixture::new();
    let gate = fixture.path("coding-release");
    let seen = Arc::new(std::sync::Mutex::new(String::new()));
    let sink = Arc::clone(&seen);

    fixture.context.progress = Some(dx_core::tool::ProgressReporter::new(
        move |bytes: Vec<u8>| {
            let sink = Arc::clone(&sink);

            async move {
                sink.lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push_str(&String::from_utf8_lossy(&bytes));
            }
        },
    ));

    let tool = fixture.registry.get("bash").expect("bash tool").clone();
    let context = fixture.context.clone();
    let command = format!(
        "printf 'live-output\\n'; while [ ! -e '{}' ]; do sleep 0.02; done; printf 'done\\n'",
        gate.display()
    );
    let call = ToolCall::new("call-progress", "bash", json!({ "command": command }));
    let handle = tokio::spawn(async move { tool.execute(&call, &context).await });

    let mut observed = String::new();

    for _ in 0..250 {
        observed = seen
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();

        if observed.contains("live-output") {
            break;
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert!(observed.contains("live-output"), "{observed}");
    assert!(
        !handle.is_finished(),
        "the command exited before the gate was released: {observed}"
    );

    std::fs::write(&gate, "go").expect("release the command");

    let output = handle.await.expect("task joins").expect("foreground run");

    assert!(output.content.contains("done"), "{}", output.content);
}

#[tokio::test]
async fn coding_shell_delivers_pending_progress_and_output_after_the_drain_grace() {
    let mut fixture = Fixture::new();
    let expected = format!("{}TAIL", "a".repeat(9000));
    let (reporter, receiver, entered) = stalled_progress_reporter().await;

    fixture.context.progress = Some(reporter);

    let tool = fixture.registry.get("bash").expect("bash tool").clone();
    let context = fixture.context.clone();
    fixture.context.progress = None;
    let command = "head -c 9000 /dev/zero | tr '\\0' 'a'; printf 'TAIL'";
    let call = ToolCall::new("call-progress", "bash", json!({ "command": command }));
    let handle = tokio::spawn(async move { tool.execute(&call, &context).await });

    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("the reader reaches the blocked report");
    tokio::time::sleep(Duration::from_millis(600)).await;

    assert!(
        !handle.is_finished(),
        "a pending report must survive the managed drain grace"
    );

    let reported = tokio::time::timeout(Duration::from_secs(5), collect_stalled_progress(receiver))
        .await
        .expect("progress completes after the consumer resumes");
    let output = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("the shell call completes after the consumer resumes")
        .expect("the tool task joins")
        .expect("foreground run");

    assert_eq!(String::from_utf8(reported).expect("UTF-8"), expected);
    assert!(output.content.contains(&expected), "{}", output.content);
    assert!(
        output.content.contains("[exit code 0"),
        "{}",
        output.content
    );
    assert!(
        !output.content.contains("output may be incomplete"),
        "{}",
        output.content
    );
    assert_eq!(output.metadata.as_ref().unwrap()["timed_out"], json!(false));
    assert_eq!(
        output.metadata.as_ref().unwrap()["output_incomplete"],
        json!(false)
    );
}

#[tokio::test]
async fn plan_shell_delivers_pending_progress_and_output_after_the_drain_grace() {
    let mut fixture = Fixture::new();

    fixture.context.mode = dx_core::policy::Mode::Plan;
    fixture.context.sandbox = Some(Arc::new(FakeSandbox));
    fixture.context.read_scope = Some(dx_core::readscope::ReadScope::new([fixture
        .dir
        .path()
        .to_path_buf()]));

    let expected = format!("{}TAIL", "a".repeat(9000));
    let (reporter, receiver, entered) = stalled_progress_reporter().await;

    fixture.context.progress = Some(reporter);

    let tool = fixture.registry.get("bash").expect("bash tool").clone();
    let context = fixture.context.clone();
    fixture.context.progress = None;
    let command = "head -c 9000 /dev/zero | tr '\\0' 'a'; printf 'TAIL'";
    let call = ToolCall::new("call-progress", "bash", json!({ "command": command }));
    let handle = tokio::spawn(async move { tool.execute(&call, &context).await });

    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("the reader reaches the blocked report");
    tokio::time::sleep(Duration::from_millis(600)).await;

    assert!(
        !handle.is_finished(),
        "a pending report must survive the sandbox drain grace"
    );

    let reported = tokio::time::timeout(Duration::from_secs(5), collect_stalled_progress(receiver))
        .await
        .expect("progress completes after the consumer resumes");
    let output = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("the shell call completes after the consumer resumes")
        .expect("the tool task joins")
        .expect("sandboxed run");

    assert_eq!(String::from_utf8(reported).expect("UTF-8"), expected);
    assert!(output.content.contains(&expected), "{}", output.content);
    assert!(
        output.content.contains("[exit code 0"),
        "{}",
        output.content
    );
    assert!(
        !output.content.contains("output may be incomplete"),
        "{}",
        output.content
    );
    assert_eq!(output.metadata.as_ref().unwrap()["timed_out"], json!(false));
    assert_eq!(
        output.metadata.as_ref().unwrap()["output_incomplete"],
        json!(false)
    );
}

#[tokio::test]
async fn cancelling_plan_shell_releases_readers_blocked_on_progress() {
    let mut fixture = Fixture::new();

    fixture.context.mode = dx_core::policy::Mode::Plan;
    fixture.context.sandbox = Some(Arc::new(FakeSandbox));
    fixture.context.read_scope = Some(dx_core::readscope::ReadScope::new([fixture
        .dir
        .path()
        .to_path_buf()]));

    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let release_slot = Arc::new(std::sync::Mutex::new(Some(release_tx)));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release_reporter = Arc::clone(&release_slot);
    let entered_reporter = Arc::clone(&entered);

    fixture.context.progress = Some(dx_core::tool::ProgressReporter::new(
        move |_bytes: Vec<u8>| {
            let pending_sender = release_reporter
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take();
            let entered = Arc::clone(&entered_reporter);

            async move {
                let _pending_sender = pending_sender;
                entered.notify_one();
                std::future::pending::<()>().await;
            }
        },
    ));

    let tool = fixture.registry.get("bash").expect("bash tool").clone();
    let context = fixture.context.clone();
    fixture.context.progress = None;
    let call = ToolCall::new(
        "call-cancel",
        "bash",
        json!({ "command": "printf 'blocked'; read" }),
    );
    let handle = tokio::spawn(async move { tool.execute(&call, &context).await });

    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("the reader reaches the pending progress callback");

    handle.abort();
    let _ = handle.await;

    let released = tokio::time::timeout(Duration::from_secs(1), release_rx).await;

    assert!(
        released.is_ok(),
        "cancelling the sandbox execution must release readers blocked on progress"
    );
}

#[tokio::test]
async fn plan_shell_timeout_stops_the_whole_process_group() {
    let mut fixture = Fixture::new();
    fixture.context.mode = dx_core::policy::Mode::Plan;
    fixture.context.sandbox = Some(Arc::new(FakeSandbox));
    fixture.context.read_scope = Some(dx_core::readscope::ReadScope::new([fixture
        .dir
        .path()
        .to_path_buf()]));
    let tool = fixture.registry.get("bash").expect("bash tool");
    let call = ToolCall::new(
        "call-timeout",
        "bash",
        json!({ "command": "printf 'started\\n'; sleep 5", "timeout_ms": 200 }),
    );
    let output = tokio::time::timeout(
        Duration::from_secs(3),
        tool.execute(&call, &fixture.context),
    )
    .await
    .expect("a plan-mode timeout must not wait for the command")
    .expect("sandboxed run");

    assert_eq!(output.metadata.as_ref().unwrap()["timed_out"], json!(true));
    assert!(
        output.content.contains("[timed out after"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("started"),
        "output read before the timeout must survive: {}",
        output.content
    );
    // The group died with the command, so both pipes reached EOF.
    assert_eq!(
        output.metadata.as_ref().unwrap()["output_incomplete"],
        json!(false)
    );
}

#[tokio::test]
async fn plan_shell_bounds_the_drain_when_a_descendant_holds_the_pipe() {
    let mut fixture = Fixture::new();
    fixture.context.mode = dx_core::policy::Mode::Plan;
    fixture.context.sandbox = Some(Arc::new(FakeSandbox));
    fixture.context.read_scope = Some(dx_core::readscope::ReadScope::new([fixture
        .dir
        .path()
        .to_path_buf()]));
    let tool = fixture.registry.get("bash").expect("bash tool");
    let call = ToolCall::new(
        "call-lingering",
        "bash",
        json!({ "command": "sleep 2 & printf 'kept\\n'" }),
    );
    let output = tokio::time::timeout(
        Duration::from_secs(1),
        tool.execute(&call, &fixture.context),
    )
    .await
    .expect("the tool must not wait for a descendant holding the output pipe")
    .expect("sandboxed run");

    assert!(output.content.contains("kept"), "{}", output.content);
    assert_eq!(
        output.metadata.as_ref().unwrap()["output_incomplete"],
        json!(true)
    );
    assert!(
        output.content.contains("output may be incomplete"),
        "{}",
        output.content
    );
}

#[tokio::test]
async fn plan_shell_explains_a_missing_command() {
    let mut fixture = Fixture::new();
    fixture.context.mode = dx_core::policy::Mode::Plan;
    fixture.context.sandbox = Some(Arc::new(FakeSandbox));
    fixture.context.read_scope = Some(dx_core::readscope::ReadScope::new([fixture
        .dir
        .path()
        .to_path_buf()]));
    let tool = fixture.registry.get("bash").expect("bash tool");
    let call = ToolCall::new(
        "call-missing",
        "bash",
        json!({ "command": "dx-definitely-not-on-path" }),
    );
    let output = tool
        .execute(&call, &fixture.context)
        .await
        .expect("sandboxed run");

    assert!(
        output
            .content
            .contains("[plan mode: the command is not on PATH]"),
        "{}",
        output.content
    );
}

#[tokio::test]
async fn plan_shell_cwd_must_stay_inside_the_mounts() {
    let mut fixture = Fixture::new();
    let outside = tempfile::tempdir().expect("outside");

    fixture.context.mode = dx_core::policy::Mode::Plan;
    fixture.context.sandbox = Some(Arc::new(FakeSandbox));
    fixture.context.read_scope = Some(dx_core::readscope::ReadScope::new([fixture
        .dir
        .path()
        .to_path_buf()]));
    let tool = fixture.registry.get("bash").expect("bash tool");
    let call = ToolCall::new(
        "call-bash",
        "bash",
        json!({
            "command": "pwd",
            "cwd": outside.path().display().to_string()
        }),
    );
    let error = tool
        .execute(&call, &fixture.context)
        .await
        .expect_err("cwd outside the mounts");

    assert!(
        error
            .to_string()
            .contains("outside the plan-mode read boundary"),
        "{error}"
    );
}

#[tokio::test]
async fn plan_shell_without_a_sandbox_fails_closed() {
    let mut fixture = Fixture::new();
    fixture.context.mode = dx_core::policy::Mode::Plan;
    fixture.context.sandbox = None;
    let tool = fixture.registry.get("bash").expect("bash tool");
    let call = ToolCall::new(
        "call-bash",
        "bash",
        json!({ "command": "echo escaped > host-write.txt" }),
    );
    let error = tool
        .execute(&call, &fixture.context)
        .await
        .expect_err("sandbox missing");

    assert!(error.to_string().contains("sandbox"), "{error}");
    assert!(!fixture.dir.path().join("host-write.txt").exists());
}

#[tokio::test]
async fn questions_report_input_required_without_a_router() {
    let fixture = Fixture::new();
    let tool = fixture
        .registry
        .get("ask_user_question")
        .expect("question tool");
    let call = ToolCall::new(
        "call-question",
        "ask_user_question",
        serde_json::json!({
            "questions": [{
                "header": "Scope",
                "question": "Which file?",
                "options": [
                    { "label": "a.rs", "description": "first" },
                    { "label": "b.rs", "description": "second" }
                ]
            }]
        }),
    );
    let error = tool
        .execute(&call, &fixture.context)
        .await
        .expect_err("no UI");

    assert!(
        matches!(error, dx_core::ToolError::InputRequired(_)),
        "{error}"
    );
}

struct CaptureRouter {
    request: std::sync::Mutex<Option<dx_core::QuestionRequest>>,
    answers: Vec<dx_core::QuestionAnswer>,
}

#[async_trait::async_trait]
impl dx_core::QuestionRouter for CaptureRouter {
    async fn ask(&self, request: dx_core::QuestionRequest) -> dx_core::QuestionOutcome {
        *self.request.lock().expect("request lock") = Some(request);

        dx_core::QuestionOutcome::Answered(self.answers.clone())
    }
}

fn capturing_router(selected: Vec<usize>, custom: Option<&str>) -> Arc<CaptureRouter> {
    Arc::new(CaptureRouter {
        request: std::sync::Mutex::new(None),
        answers: vec![dx_core::QuestionAnswer {
            header: "Scope".to_owned(),
            question: "Which files?".to_owned(),
            selected,
            custom: custom.map(str::to_owned),
        }],
    })
}

#[tokio::test]
async fn questions_capture_multi_select_and_report_every_choice() {
    let mut fixture = Fixture::new();
    let router = capturing_router(vec![0, 1], Some("and benches"));

    fixture.context.questions = Some(router.clone());

    let output = fixture
        .ok(
            "ask_user_question",
            json!({
                "questions": [{
                    "header": "Scope",
                    "question": "Which files?",
                    "multiSelect": true,
                    "options": [
                        { "label": "a.rs", "description": "first" },
                        { "label": "b.rs", "description": "second" }
                    ]
                }]
            }),
        )
        .await;

    let request = router
        .request
        .lock()
        .expect("request lock")
        .clone()
        .expect("request");

    assert!(request.questions[0].multi_select);
    assert_eq!(output["content"], "Scope: a.rs, b.rs; wrote: and benches");
}

#[tokio::test]
async fn question_previews_are_carried_for_single_select() {
    let mut fixture = Fixture::new();
    let router = capturing_router(vec![1], None);

    fixture.context.questions = Some(router.clone());

    let output = fixture
        .ok(
            "ask_user_question",
            json!({
                "questions": [{
                    "header": "Scope",
                    "question": "Which files?",
                    "options": [
                        { "label": "a.rs", "preview": "# first" },
                        { "label": "b.rs" }
                    ]
                }]
            }),
        )
        .await;

    let request = router
        .request
        .lock()
        .expect("request lock")
        .clone()
        .expect("request");

    assert_eq!(
        request.questions[0].options[0].preview.as_deref(),
        Some("# first")
    );
    assert_eq!(output["content"], "Scope: b.rs");
}

#[tokio::test]
async fn a_custom_only_answer_keeps_the_custom_suffix() {
    let mut fixture = Fixture::new();

    fixture.context.questions = Some(capturing_router(Vec::new(), Some("hand written")));

    let output = fixture
        .ok(
            "ask_user_question",
            json!({
                "questions": [{
                    "header": "Scope",
                    "question": "Which files?",
                    "options": [
                        { "label": "a.rs" },
                        { "label": "b.rs" }
                    ]
                }]
            }),
        )
        .await;

    assert_eq!(output["content"], "Scope: hand written (custom)");
}

#[tokio::test]
async fn previews_with_multi_select_are_rejected() {
    let fixture = Fixture::new();
    let error = fixture
        .fail(
            "ask_user_question",
            json!({
                "questions": [{
                    "header": "Scope",
                    "question": "Which files?",
                    "multiSelect": true,
                    "options": [
                        { "label": "a.rs", "preview": "# first" },
                        { "label": "b.rs" }
                    ]
                }]
            }),
        )
        .await;

    assert!(error.contains("single-select"), "{error}");
}

#[tokio::test]
async fn five_questions_are_rejected() {
    let fixture = Fixture::new();
    let question = |header: &str| {
        json!({
            "header": header,
            "question": "Which file?",
            "options": [
                { "label": "a.rs" },
                { "label": "b.rs" }
            ]
        })
    };
    let error = fixture
        .fail(
            "ask_user_question",
            json!({
                "questions": [
                    question("One"),
                    question("Two"),
                    question("Three"),
                    question("Four"),
                    question("Five")
                ]
            }),
        )
        .await;

    assert!(error.contains("one to four"), "{error}");
}

// ---------------------------------------------------------------------------
// Task 09: safe display facts and path identity
// ---------------------------------------------------------------------------

fn display_facts(value: &Value) -> dx_core::tool::ToolDisplayFacts {
    serde_json::from_value(value["facts"].clone()).expect("tool display facts")
}

fn returned_range(file: &dx_core::tool::FileFacts) -> (u32, u32) {
    let range = file.read_range.expect("read range");

    (range.first_line, range.last_line)
}

#[tokio::test]
async fn tool_line_facts_from_actual_output() {
    let fixture = Fixture::new();

    // Through EOF: a full 342-line file reports its actual returned range.
    let full = (1..=342)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fixture.write("src/full.txt", &full);

    let output = fixture
        .ok("read_file", json!({ "path": "src/full.txt" }))
        .await;
    let facts = display_facts(&output);

    assert_eq!(facts.files.len(), 1);
    assert_eq!(facts.files[0].path, "src/full.txt");
    assert_eq!(returned_range(&facts.files[0]), (1, 342));
    let workdir = facts.workdir.expect("workdir token");
    let root = fixture.dir.path().to_string_lossy();
    assert!(!workdir.contains(root.as_ref()), "{workdir}");
    assert!(!facts.files[0].identity.contains(root.as_ref()));
    assert!(!facts.files[0].path.contains(root.as_ref()));

    // An explicit range returns exactly the lines shown, one-based inclusive.
    let output = fixture
        .ok(
            "read_file",
            json!({ "path": "src/full.txt", "start_line": 120, "end_line": 184 }),
        )
        .await;
    let facts = display_facts(&output);
    let range = facts.files[0].read_range.expect("range");
    assert_eq!((range.first_line, range.last_line), (120, 184));

    // One line, no final newline, CRLF, and empty files.
    fixture.write("one.txt", "only\n");
    let facts = display_facts(&fixture.ok("read_file", json!({ "path": "one.txt" })).await);
    assert_eq!(returned_range(&facts.files[0]), (1, 1));

    fixture.write("no-final.txt", "a\nb");
    let facts = display_facts(
        &fixture
            .ok("read_file", json!({ "path": "no-final.txt" }))
            .await,
    );
    assert_eq!(returned_range(&facts.files[0]), (1, 2));

    fixture.write("crlf.txt", "a\r\nb\r\n");
    let facts = display_facts(&fixture.ok("read_file", json!({ "path": "crlf.txt" })).await);
    assert_eq!(returned_range(&facts.files[0]), (1, 2));
    assert_eq!(
        fixture.ok("read_file", json!({ "path": "crlf.txt" })).await["metadata"]["line_endings"],
        json!("CRLF")
    );

    fixture.write("empty.txt", "");
    let output = fixture
        .ok("read_file", json!({ "path": "empty.txt" }))
        .await;
    let facts = display_facts(&output);
    assert_eq!(facts.files[0].path, "empty.txt");
    assert_eq!(facts.files[0].read_range, None, "never an invented :1-0");
    assert_eq!(output["truncated"], json!(false));

    // Bounded output clamps to returned lines, not the requested limit.
    let many = (1..=2500)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fixture.write("many.txt", &many);
    let output = fixture.ok("read_file", json!({ "path": "many.txt" })).await;
    assert_eq!(output["truncated"], json!(true));
    let facts = display_facts(&output);
    assert_eq!(returned_range(&facts.files[0]), (1, 2000));

    let small = Fixture::with_capacity(1024);
    small.write("many.txt", &many);
    let output = small.ok("read_file", json!({ "path": "many.txt" })).await;
    let facts = display_facts(&output);
    let (first, last) = returned_range(&facts.files[0]);
    let returned = output["metadata"]["lines_returned"]
        .as_u64()
        .expect("lines_returned");
    assert_eq!(first, 1);
    assert_eq!(u64::from(last), returned, "range matches represented lines");
    assert!(returned < 2500);

    let bytes = fixture
        .ok("read_file", json!({ "path": "many.txt", "byte_offset": 0 }))
        .await;
    let facts = display_facts(&bytes);
    assert_eq!(facts.files[0].path, "many.txt");
    assert_eq!(facts.files[0].read_range, None);

    // Image reads carry the affected path, no line range or line counts.
    std::fs::write(fixture.path("shot.png"), png(8, 8)).expect("write png");
    let output = fixture.ok("read_file", json!({ "path": "shot.png" })).await;
    assert_eq!(output["metadata"]["image"], json!(true));
    let facts = display_facts(&output);
    assert_eq!(facts.files.len(), 1);
    assert_eq!(facts.files[0].path, "shot.png");
    assert_eq!(facts.files[0].read_range, None);
    assert_eq!(facts.files[0].written_lines, None);

    // Writes count logical lines; a trailing newline is not an extra blank line.
    for (name, contents) in [("trailing.txt", "a\nb\nc\n"), ("plain.txt", "a\nb\nc")] {
        let output = fixture
            .ok("write_file", json!({ "path": name, "content": contents }))
            .await;
        let facts = display_facts(&output);
        assert_eq!(facts.files.len(), 1);
        assert_eq!(facts.files[0].path, name);
        assert_eq!(facts.files[0].written_lines, Some(3));
        assert_eq!(facts.files[0].additions, None);
        assert_eq!(facts.files[0].deletions, None);
    }

    // Edits report actual line additions and deletions from the structured diff.
    let old = "-old one\n+old two\n-old three\n+old four\n";
    let new = (1..=12)
        .map(|line| format!("+new line {line}"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fixture.write("mod.rs", &format!("head\n{old}tail\n"));
    let output = fixture
        .ok(
            "edit_file",
            json!({
                "path": "mod.rs",
                "edits": [{ "old_text": old, "new_text": new }]
            }),
        )
        .await;
    let facts = display_facts(&output);
    assert_eq!(facts.files.len(), 1);
    assert_eq!(facts.files[0].path, "mod.rs");
    assert_eq!(facts.files[0].additions, Some(12));
    assert_eq!(facts.files[0].deletions, Some(4));

    // A multi-file patch reports every affected path with its own counts.
    fixture.write("a.txt", "alpha\n");
    fixture.write("b.txt", "beta\n");
    let patch = "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-alpha\n+ALPHA\n\
                 --- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-beta\n+BETA\n";
    let output = fixture.ok("apply_patch", json!({ "patch": patch })).await;
    let facts = display_facts(&output);
    assert_eq!(facts.files.len(), 2);
    let paths = facts
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(paths, ["a.txt", "b.txt"], "no fake single filename");
    for file in &facts.files {
        assert_eq!(file.additions, Some(1), "{file:?}");
        assert_eq!(file.deletions, Some(1), "{file:?}");
    }

    // Missing facts stay optional: failures error without output, and a tool
    // with no file facts returns none.
    let error = fixture
        .fail("read_file", json!({ "path": "missing.txt" }))
        .await;
    assert!(error.contains("does not exist"), "{error}");
    let other = fixture.ok("process_list", json!({})).await;
    assert!(other["facts"].is_null(), "no fabricated facts: {other}");
}

#[tokio::test]
async fn small_read_limit_clamps_range_to_complete_lines() {
    let fixture = Fixture::with_capacity(64);
    fixture.write("lines.txt", &"aaaa\n".repeat(10));

    let output = fixture
        .ok("read_file", json!({ "path": "lines.txt" }))
        .await;
    let text = content(&output);

    assert!(text.len() <= 64, "{} bytes", text.len());
    assert_eq!(output["truncated"], json!(true));
    assert!(
        text.contains("(truncated to fit the output limit)"),
        "truncation indicator lost: {text}"
    );

    let facts = display_facts(&output);
    let (first, last) = returned_range(&facts.files[0]);
    let complete = text.lines().take_while(|line| *line == "aaaa").count();
    assert_eq!(first, 1);
    assert_eq!(
        complete, last as usize,
        "range must count only complete rendered lines: {text:?}"
    );
    assert_eq!(
        u64::from(last),
        output["metadata"]["lines_returned"]
            .as_u64()
            .expect("lines_returned"),
        "metadata and facts agree on represented lines"
    );
    assert!(complete >= 1, "some complete line should fit: {text:?}");
}

#[tokio::test]
async fn small_byte_offset_limit_keeps_capacity() {
    for (capacity, contents) in [(37, "0123456789"), (64, &"b".repeat(30))] {
        let fixture = Fixture::with_capacity(capacity);
        fixture.write("bytes.txt", contents);

        let output = fixture
            .ok(
                "read_file",
                json!({ "path": "bytes.txt", "byte_offset": 0 }),
            )
            .await;

        assert_eq!(
            content(&output),
            contents,
            "byte mode capacity shrank at limit {capacity}"
        );
        assert_eq!(output["truncated"], json!(false));
        assert_eq!(output["metadata"]["bytes_returned"], json!(contents.len()));
        assert_eq!(output["metadata"]["next_byte_offset"], Value::Null);
        let facts = display_facts(&output);
        assert_eq!(facts.files[0].path, "bytes.txt");
        assert_eq!(facts.files[0].read_range, None);
    }

    // Truncated reads must count only the bytes they actually show, even when
    // the continuation note nearly fills a tiny output limit.
    for (capacity, contents) in [(37, "0".repeat(80)), (64, "b".repeat(120))] {
        let fixture = Fixture::with_capacity(capacity);
        fixture.write("bytes.txt", &contents);

        let mut offset = 0;
        let mut rebuilt = String::new();

        loop {
            let output = fixture
                .ok(
                    "read_file",
                    json!({ "path": "bytes.txt", "byte_offset": offset }),
                )
                .await;
            let text = content(&output);
            let returned = output["metadata"]["bytes_returned"]
                .as_u64()
                .expect("bytes_returned") as usize;

            assert!(
                text.len() <= capacity,
                "{} bytes at limit {capacity}",
                text.len()
            );
            assert!(returned > 0);
            assert!(
                text.starts_with(&contents[offset..offset + returned]),
                "reported bytes were not shown at limit {capacity}, offset {offset}"
            );
            rebuilt.push_str(&contents[offset..offset + returned]);
            offset += returned;

            let next = output["metadata"]["next_byte_offset"].as_u64();
            if output["truncated"] == json!(false) {
                assert_eq!(next, None);
                assert_eq!(offset, contents.len());
                break;
            }
            assert_eq!(next, Some(offset as u64), "next offset skipped shown bytes");
        }

        assert_eq!(rebuilt, contents);
    }
}

#[tokio::test]
async fn read_file_byte_offset_rejects_incomplete_utf8_at_eof() {
    let fixture = Fixture::new();
    let mut bytes = b"ok".to_vec();
    bytes.extend_from_slice(&"\u{20ac}".as_bytes()[..2]);
    std::fs::write(fixture.path("cut.txt"), &bytes).expect("write cut file");

    let error = fixture
        .fail("read_file", json!({ "path": "cut.txt", "byte_offset": 0 }))
        .await;

    assert!(error.contains("not valid UTF-8"), "{error}");

    let tiny = Fixture::with_capacity(2);
    tiny.write("euro.txt", "\u{20ac}");

    let error = tiny
        .fail("read_file", json!({ "path": "euro.txt", "byte_offset": 0 }))
        .await;

    assert!(error.contains("cannot fit one UTF-8 character"), "{error}");
}

fn write_path(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parents");
    }

    std::fs::write(path, contents).expect("write fixture file");
}

#[tokio::test]
async fn tool_path_identity_and_relative_display() {
    let fixture = Fixture::new();
    let root = fixture.dir.path();
    let worktree_a = root.join("worktree-a");
    let worktree_b = root.join("worktree-b");
    let home = root.join("home");
    let external = root.join("external");

    write_path(&worktree_a.join("src/lib.rs"), "fn lib() {}\n");
    write_path(&worktree_b.join("src/lib.rs"), "fn lib() {}\n");
    let lines = (1..=184)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    write_path(&worktree_a.join("src/lines.txt"), &lines);
    write_path(&home.join("notes.txt"), "private notes\n");
    write_path(&external.join("outside.txt"), "outside\n");

    let mut a = fixture.context.clone();
    a.set_working_tree(worktree_a.clone(), worktree_a.clone());
    a.home_dir = Some(home.clone());
    let mut b = fixture.context.clone();
    b.set_working_tree(worktree_b.clone(), worktree_b.clone());
    b.home_dir = Some(home.clone());

    // Equivalent relative and absolute spellings in one worktree normalize to
    // the same display name and identity.
    let relative = fixture
        .ok_with_context(&a, "read_file", json!({ "path": "src/lib.rs" }))
        .await;
    let absolute = fixture
        .ok_with_context(
            &a,
            "read_file",
            json!({ "path": worktree_a.join("src/lib.rs").display().to_string() }),
        )
        .await;
    let dotted = fixture
        .ok_with_context(&a, "read_file", json!({ "path": "./src/lib.rs" }))
        .await;
    let relative = display_facts(&relative);
    let absolute = display_facts(&absolute);
    let dotted = display_facts(&dotted);
    assert_eq!(relative.files[0].path, "src/lib.rs");
    assert_eq!(absolute.files[0].path, "src/lib.rs");
    assert_eq!(dotted.files[0].path, "src/lib.rs");
    assert_eq!(relative.files[0].identity, absolute.files[0].identity);
    assert_eq!(relative.files[0].identity, dotted.files[0].identity);

    // Root, shared-member and isolated-worktree contexts agree on the token
    // whenever their launch directory matches.
    assert_eq!(relative.workdir.as_deref(), Some(a.workdir.as_str()));
    assert_eq!(a.workdir, dx_core::tool::workdir_identity(&worktree_a));
    let fresh_root = ToolContext::new(worktree_a.clone(), worktree_a.clone());
    assert_eq!(fresh_root.workdir, a.workdir);
    assert_eq!(fresh_root.clone().workdir, fresh_root.workdir);

    // A view-supplied working-directory identity is honored even when it
    // differs from the launch directory's digest.
    let mut custom = a.clone();
    custom.workdir = "view-custom".to_owned();
    let custom = display_facts(
        &fixture
            .ok_with_context(&custom, "read_file", json!({ "path": "src/lib.rs" }))
            .await,
    );
    assert_eq!(custom.workdir.as_deref(), Some("view-custom"));
    assert_eq!(custom.files[0].path, "src/lib.rs");
    assert_eq!(custom.files[0].identity, "view-custom:src/lib.rs");
    assert_ne!(custom.files[0].identity, relative.files[0].identity);

    // An empty view identity falls back to the launch directory digest.
    let mut fallback = a.clone();
    fallback.workdir.clear();
    let fallback = display_facts(
        &fixture
            .ok_with_context(&fallback, "read_file", json!({ "path": "src/lib.rs" }))
            .await,
    );
    assert_eq!(
        fallback.workdir.as_deref(),
        Some(dx_core::tool::workdir_identity(&worktree_a).as_str())
    );
    assert_eq!(fallback.files[0].identity, relative.files[0].identity);

    // The exact returned range for 120..184 is part of the same identity path.
    let ranged = fixture
        .ok_with_context(
            &a,
            "read_file",
            json!({ "path": "src/lines.txt", "start_line": 120, "end_line": 184 }),
        )
        .await;
    let ranged = display_facts(&ranged);
    assert_eq!(ranged.files[0].path, "src/lines.txt");
    let range = ranged.files[0].read_range.expect("range");
    assert_eq!((range.first_line, range.last_line), (120, 184));

    // A different member worktree has the same relative display name but its
    // own identity and working-directory token.
    let other = fixture
        .ok_with_context(&b, "read_file", json!({ "path": "src/lib.rs" }))
        .await;
    let other = display_facts(&other);
    assert_eq!(other.files[0].path, "src/lib.rs");
    assert_ne!(relative.files[0].identity, other.files[0].identity);
    assert_ne!(relative.workdir, other.workdir);

    // Paths under the user's home use the safe `~/` form and never journal the
    // absolute home root.
    let notes = fixture
        .ok_with_context(
            &a,
            "read_file",
            json!({ "path": home.join("notes.txt").display().to_string() }),
        )
        .await;
    let notes = display_facts(&notes);
    assert_eq!(notes.files[0].path, "~/notes.txt");
    assert!(notes.files[0].identity.starts_with("home:"));
    let home_text = home.to_string_lossy();
    assert!(!notes.files[0].path.contains(home_text.as_ref()));
    assert!(!notes.files[0].identity.contains(home_text.as_ref()));

    // A path outside the worktree and home keeps the absolute fallback.
    let outside_path = external.join("outside.txt");
    let outside = fixture
        .ok_with_context(
            &a,
            "read_file",
            json!({ "path": outside_path.display().to_string() }),
        )
        .await;
    let outside = display_facts(&outside);
    assert_eq!(outside.files[0].path, outside_path.display().to_string());
    assert!(outside.files[0].identity.starts_with("abs:"));
    assert!(!outside.files[0].path.starts_with('~'));

    // A file under the project root but outside the launch directory uses a
    // safe lexical `../` name when it is also outside the user's home.
    let project_outside_home = root.join("outside-project");
    let project_sub = project_outside_home.join("sub");
    write_path(&project_outside_home.join("src/lib.rs"), "fn lib() {}\n");
    let mut project_view = a.clone();
    project_view.set_working_tree(project_outside_home.clone(), project_sub.clone());
    let project_only = fixture
        .ok_with_context(
            &project_view,
            "read_file",
            json!({ "path": project_outside_home.join("src/lib.rs").display().to_string() }),
        )
        .await;
    let project_only = display_facts(&project_only);
    assert_eq!(project_only.files[0].path, "../src/lib.rs");
    assert_eq!(
        project_only.workdir.as_deref(),
        Some(project_view.workdir.as_str())
    );
    assert_eq!(
        project_only.files[0].identity,
        format!("{}:../src/lib.rs", project_view.workdir)
    );
    assert!(
        !project_only.files[0]
            .path
            .contains(root.to_string_lossy().as_ref())
    );

    // When the project root is under home, home precedence still shows `~/...`
    // rather than walking up to the project root.
    let home_project = home.join("project");
    let home_sub = home_project.join("sub");
    write_path(&home_project.join("src/lib.rs"), "fn lib() {}\n");
    let mut home_project_view = a.clone();
    home_project_view.set_working_tree(home_project.clone(), home_sub.clone());
    let home_only = fixture
        .ok_with_context(
            &home_project_view,
            "read_file",
            json!({ "path": home_project.join("src/lib.rs").display().to_string() }),
        )
        .await;
    let home_only = display_facts(&home_only);
    assert_eq!(
        home_only.files[0].path, "~/project/src/lib.rs",
        "home precedence beats the project-root relative branch"
    );
    assert_eq!(home_only.files[0].identity, "home:project/src/lib.rs");
    let home_text = home.to_string_lossy();
    assert!(!home_only.files[0].path.contains(home_text.as_ref()));
    assert!(!home_only.files[0].identity.contains(home_text.as_ref()));
}
