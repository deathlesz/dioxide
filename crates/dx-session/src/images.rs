//! Image validation and session-owned attachment storage.

use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use dx_core::content::ImageInput;
use dx_tools::{ImageContainer, Sniff, SniffedImage, check_raw_size_fits};

use crate::session::SessionId;
use crate::state::{StatePaths, ensure_private_dir};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
    Gif,
}

impl ImageFormat {
    pub fn media_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Gif => "image/gif",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Gif => "gif",
        }
    }

    pub fn from_media_type(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "image/png" => Some(Self::Png),
            "image/jpeg" | "image/jpg" => Some(Self::Jpeg),
            "image/webp" => Some(Self::Webp),
            "image/gif" => Some(Self::Gif),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedImage {
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
}

/// The refusal for a payload with no bytes at all.
///
/// One spelling for both paths: [`validate`] sees empty input before it can
/// sniff it, and [`validate_sniffed`] sees it when a tool reports a sniff for
/// bytes that turned out to be empty.
const EMPTY_IMAGE: &str = "the image file is empty";

/// Validate a PNG, JPEG, WebP, or GIF image and enforce the encoded-size limit.
pub fn validate(
    bytes: &[u8],
    declared_media_type: Option<&str>,
    max_encoded_bytes: usize,
) -> Result<ValidatedImage, String> {
    if bytes.is_empty() {
        return Err(EMPTY_IMAGE.to_owned());
    }

    // Checked before the sniff so an oversized payload reports the size instead
    // of a format: the limit is the problem the caller can act on.
    check_raw_size_fits(bytes.len() as u64, max_encoded_bytes)?;

    let image = detect(bytes)?;

    validate_sniffed(image, bytes, declared_media_type, max_encoded_bytes)
}

/// Validate an image that has already been sniffed and enforce the encoded-size limit.
///
/// Both attachment paths end here: submitted images arrive as bytes and are
/// sniffed by [`validate`], while a tool attachment arrives with the
/// [`SniffedImage`] `read_file` already produced. Every rule is enforced here,
/// so both paths refuse an image for the same reasons, empty bytes included.
/// [`validate`] only rejects an empty or oversized payload before it sniffs, so
/// those report their own reason instead of a format error.
fn validate_sniffed(
    image: SniffedImage,
    bytes: &[u8],
    declared_media_type: Option<&str>,
    max_encoded_bytes: usize,
) -> Result<ValidatedImage, String> {
    if bytes.is_empty() {
        return Err(EMPTY_IMAGE.to_owned());
    }

    check_raw_size_fits(bytes.len() as u64, max_encoded_bytes)?;

    let (format, width, height) = format_and_dimensions(image);

    if let Some(declared) = declared_media_type {
        match ImageFormat::from_media_type(declared) {
            Some(declared) if declared == format => {}
            Some(_) => {
                return Err(format!(
                    "the image data is {}, but the declared type is {declared}",
                    format.media_type()
                ));
            }
            None => {
                return Err(format!("unsupported declared image type `{declared}`"));
            }
        }
    }

    if width == 0 || height == 0 {
        return Err("the image has zero width or height".to_owned());
    }

    Ok(ValidatedImage {
        format,
        width,
        height,
    })
}

/// The sniffed image, or why it was refused.
///
/// The sniffing itself lives in `dx-tools` so `read_file` and attachment
/// validation cannot disagree about which formats exist; only the wording of the
/// refusal is the app's own.
fn detect(bytes: &[u8]) -> Result<SniffedImage, String> {
    match dx_tools::sniff(bytes) {
        Sniff::Image(image) => Ok(image),
        Sniff::Malformed(ImageContainer::Png) => Err("malformed PNG header".to_owned()),
        Sniff::Malformed(ImageContainer::Gif) => Err("malformed GIF header".to_owned()),
        Sniff::Malformed(ImageContainer::Jpeg) => {
            Err("malformed JPEG image: no frame header".to_owned())
        }
        // One message covers both of the old WebP ones ("malformed" for a
        // truncated chunk, "unsupported variant" for an unknown fourcc): the
        // sniffer reports the container, not the reason.
        Sniff::Malformed(ImageContainer::Webp) => Err("malformed WebP image".to_owned()),
        Sniff::Unknown => {
            Err("unsupported image format: expected PNG, JPEG, WebP, or GIF".to_owned())
        }
    }
}

/// The app's own format enum and the dimensions of one sniffed image.
fn format_and_dimensions(image: SniffedImage) -> (ImageFormat, u32, u32) {
    match image {
        SniffedImage::Png { width, height } => (ImageFormat::Png, width, height),
        SniffedImage::Jpeg { width, height } => (ImageFormat::Jpeg, width, height),
        SniffedImage::Webp { width, height } => (ImageFormat::Webp, width, height),
        SniffedImage::Gif { width, height } => (ImageFormat::Gif, width, height),
    }
}

/// Copy validated image bytes into private session storage.
pub fn store(
    paths: &StatePaths,
    session: &SessionId,
    bytes: &[u8],
    image: &ValidatedImage,
) -> Result<ImageInput, String> {
    let dir = paths.attachment_dir(session.as_str());

    ensure_private_dir(&dir).map_err(|error| {
        format!(
            "cannot create the session attachment directory {}: {error}",
            dir.display()
        )
    })?;

    // A random same-directory name avoids two stores in one millisecond
    // aliasing one file. `tempfile` creates the file exclusively at 0600.
    let mut temp = tempfile::Builder::new()
        .prefix("image-")
        .suffix(&format!(".{}", image.format.extension()))
        .tempfile_in(&dir)
        .map_err(|error| format!("cannot create the attachment directory entry: {error}"))?;

    temp.write_all(bytes)
        .map_err(|error| format!("cannot write the attachment: {error}"))?;
    temp.flush()
        .map_err(|error| format!("cannot flush the attachment: {error}"))?;

    let path = temp
        .into_temp_path()
        .keep()
        .map_err(|error| format!("cannot persist the attachment: {error}"))?;

    crate::state::ensure_private_file(&path)
        .map_err(|error| format!("cannot secure the attachment {}: {error}", path.display()))?;

    Ok(ImageInput::new(
        image.format.media_type(),
        path,
        image.width,
        image.height,
        bytes.len() as u64,
    ))
}

pub fn attach_path(
    paths: &StatePaths,
    session: &SessionId,
    path: &Path,
    max_encoded_bytes: usize,
) -> Result<ImageInput, String> {
    let bytes = read_bounded(path, max_encoded_bytes)?;
    let image = validate(&bytes, None, max_encoded_bytes)?;

    store(paths, session, &bytes, &image)
}

/// The most raw bytes whose base64 form still fits `limit`.
///
/// [`dx_tools::encoded_size`] rounds up to whole groups of three bytes, so
/// this is its exact inverse: a bounded read never stops short of a payload the
/// limit would have accepted.
fn raw_size_ceiling(limit: usize) -> u64 {
    (limit as u64 / 4) * 3
}

/// Read one attachment from disk under the encoded-size limit.
///
/// The file is opened and then inspected through the descriptor that is read, so
/// the path cannot be swapped for another file between the check and the read.
/// Only a regular file is read at all: opening a FIFO for reading waits for a
/// writer and a device can produce bytes forever, so neither can be made safe by
/// a byte budget. A symlink is still followed, as before.
fn read_bounded(path: &Path, max_encoded_bytes: usize) -> Result<Vec<u8>, String> {
    let read_error =
        |error: std::io::Error| format!("cannot read the image {}: {error}", path.display());
    let file = std::fs::OpenOptions::new()
        .read(true)
        // Opening a FIFO for reading blocks until a writer appears, so the
        // descriptor is opened non-blocking and the type check below decides.
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(path)
        .map_err(read_error)?;
    let metadata = file.metadata().map_err(read_error)?;

    if !metadata.is_file() {
        return Err(format!(
            "cannot read the image {}: not a regular file",
            path.display()
        ));
    }

    // Refused from the length the descriptor reports, before a byte of it is
    // buffered, and the refusal names that length as a whole-file read would.
    check_raw_size_fits(metadata.len(), max_encoded_bytes)?;

    // A file that grows after that check still cannot push the read past the
    // budget: the ceiling is the last length the limit accepts, so the single
    // byte past it always refuses here.
    let ceiling = raw_size_ceiling(max_encoded_bytes);
    let mut bytes = Vec::new();

    file.take(ceiling + 1)
        .read_to_end(&mut bytes)
        .map_err(read_error)?;

    if bytes.len() as u64 > ceiling {
        return Err(dx_tools::encoded_limit_message(
            dx_tools::encoded_size(bytes.len() as u64),
            max_encoded_bytes,
        ));
    }

    Ok(bytes)
}

pub fn attach_bytes(
    paths: &StatePaths,
    session: &SessionId,
    bytes: &[u8],
    media_type: Option<&str>,
    max_encoded_bytes: usize,
) -> Result<ImageInput, String> {
    let image = validate(bytes, media_type, max_encoded_bytes)?;

    store(paths, session, bytes, &image)
}

/// Validate and store an image a tool already sniffed.
///
/// `read_file` parses an attachment once to decide it is an image; handing that
/// result here keeps the store from parsing the same bytes again.
pub fn attach_sniffed(
    paths: &StatePaths,
    session: &SessionId,
    image: SniffedImage,
    bytes: &[u8],
    max_encoded_bytes: usize,
) -> Result<ImageInput, String> {
    let image = validate_sniffed(image, bytes, None, max_encoded_bytes)?;

    store(paths, session, bytes, &image)
}

/// Copy a stored image into another session's attachment directory.
///
/// A fork gives its copied conversation its own image files, so the fork stays
/// readable after the source session is removed. The bytes are read under the
/// same encoded-size limit as any other attachment and stored with private
/// permissions in the target session.
pub fn copy_for_session(
    paths: &StatePaths,
    session: &SessionId,
    source: &ImageInput,
    max_encoded_bytes: usize,
) -> Result<ImageInput, String> {
    let bytes = read_bounded(&source.path, max_encoded_bytes)?;
    let image = validate(&bytes, Some(&source.media_type), max_encoded_bytes)?;

    store(paths, session, &bytes, &image)
}

#[cfg(test)]
mod tests {
    use super::{EMPTY_IMAGE, ImageFormat, validate};

    pub(super) fn png(width: u32, height: u32) -> Vec<u8> {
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

    #[test]
    fn validates_png_dimensions_and_media_type() {
        let image = validate(&png(640, 480), None, usize::MAX).unwrap();

        assert_eq!(image.format, ImageFormat::Png);
        assert_eq!((image.width, image.height), (640, 480));
        assert!(validate(&png(1, 1), Some("image/jpeg"), usize::MAX).is_err());
    }

    #[test]
    fn enforces_the_encoded_size_limit() {
        let bytes = png(1, 1);
        let limit = dx_tools::encoded_size(bytes.len() as u64) as usize;

        assert!(validate(&bytes, None, limit).is_ok());
        assert!(validate(&bytes, None, limit - 1).is_err());
    }

    #[test]
    fn an_oversized_payload_is_refused_before_its_format_is_judged() {
        // The size a caller can act on has to win over "unrecognised format", and
        // the same message has to come out whichever payload hit the limit.
        let unknown = b"not an image".to_vec();
        let valid = png(1, 1);
        let limit = 4_usize;
        let oversized: [(&str, &[u8]); 2] = [("unknown", &unknown), ("valid", &valid)];

        for (name, bytes) in oversized {
            let expected =
                dx_tools::encoded_limit_message(dx_tools::encoded_size(bytes.len() as u64), limit);

            assert_eq!(
                validate(bytes, None, limit).map(|_| ()),
                Err(expected),
                "oversized {name}"
            );
        }

        // Inside the limit the payload decides, and empty bytes keep their own
        // refusal: both only because `validate` guards before it sniffs.
        assert_eq!(
            validate(&[], None, usize::MAX),
            Err(EMPTY_IMAGE.to_owned()),
            "empty"
        );

        let error = validate(&unknown, None, usize::MAX).expect_err("small unknown");

        assert!(
            error.contains("unsupported image format"),
            "small unknown: {error}"
        );
        assert!(validate(&valid, None, usize::MAX).is_ok(), "small valid");
    }

    #[test]
    fn rejects_unknown_and_malformed_data() {
        assert!(validate(b"not an image", None, usize::MAX).is_err());
        assert!(validate(&[], None, usize::MAX).is_err());
        assert!(validate(b"\x89PNG\r\n\x1a\n", None, usize::MAX).is_err());
    }

    #[test]
    fn a_recognised_container_with_an_unreadable_header_is_named_in_the_error() {
        // A truncated header is not the same failure as an unknown format: the
        // caller has to be told which container it was.
        let mut jpeg_without_a_frame = b"\xff\xd8".to_vec();

        jpeg_without_a_frame.extend_from_slice(&[0xff, 0xe0, 0x00, 0x10]);
        jpeg_without_a_frame.extend_from_slice(&[0; 14]);

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("PNG", b"\x89PNG\r\n\x1a\n".to_vec()),
            ("GIF", b"GIF89a".to_vec()),
            ("JPEG", jpeg_without_a_frame),
            ("WebP", b"RIFF\x00\x00\x00\x00WEBPVP8X".to_vec()),
        ];

        for (container, bytes) in cases {
            let error = validate(&bytes, None, usize::MAX).expect_err(container);

            assert!(error.contains(container), "{container}: {error}");
            assert!(
                !error.contains("unsupported image format"),
                "{container}: {error}"
            );
        }
    }
}

#[cfg(test)]
mod path_tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use dx_core::content::ImageInput;
    use nix::sys::stat::Mode;

    use super::attach_path;
    use crate::session::SessionId;
    use crate::state::StatePaths;

    fn paths(dir: &std::path::Path) -> StatePaths {
        StatePaths {
            root: dir.join("state"),
            sessions: dir.join("state/sessions"),
            usage: dir.join("state/usage"),
        }
    }

    fn session() -> SessionId {
        SessionId::parse("session-1").unwrap()
    }

    /// Attach `path` on a worker thread, so a guard that regresses into waiting
    /// on the file fails this test instead of hanging the whole suite.
    fn attach_within_a_timeout(
        path: &std::path::Path,
        dir: &std::path::Path,
    ) -> Result<ImageInput, String> {
        let (sender, receiver) = mpsc::channel();
        let paths = paths(dir);
        let session = session();
        let path = path.to_path_buf();

        std::thread::spawn(move || {
            let _ = sender.send(attach_path(&paths, &session, &path, 4096));
        });

        receiver
            .recv_timeout(Duration::from_secs(20))
            .expect("attaching this file waited on it instead of refusing it")
    }

    #[test]
    fn a_fifo_is_refused_instead_of_waiting_for_a_writer() {
        let dir = tempfile::TempDir::new().unwrap();
        let fifo = dir.path().join("pipe.png");

        nix::unistd::mkfifo(&fifo, Mode::S_IRWXU).expect("mkfifo");

        let error = attach_within_a_timeout(&fifo, dir.path()).expect_err("a FIFO is not an image");

        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn a_directory_is_refused_as_not_a_regular_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let nested = dir.path().join("nested");

        std::fs::create_dir(&nested).unwrap();

        let error = attach_within_a_timeout(&nested, dir.path()).expect_err("a directory");

        assert!(error.contains("not a regular file"), "{error}");
        assert!(!paths(dir.path()).root.exists(), "nothing was created");
    }

    #[test]
    fn a_file_over_the_limit_is_refused_from_its_size_alone() {
        let dir = tempfile::TempDir::new().unwrap();
        let big = dir.path().join("big.png");
        let file = std::fs::File::create(&big).unwrap();

        // Sparse, so this costs no disk: the file claims a length no read should
        // ever try to buffer. `std::fs::read` reserves the length before it
        // reads, so a regression fails here instead of exhausting memory.
        file.set_len(8 << 40).expect("set_len");
        drop(file);

        let error = attach_within_a_timeout(&big, dir.path()).expect_err("over the limit");

        assert!(error.contains("above the configured limit"), "{error}");
    }

    #[test]
    fn the_size_refusal_names_the_whole_file() {
        // The refusal has to describe the file, not the internal read budget, so
        // the message is the one a whole-file read would have produced.
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("large.png");
        let limit = 4096;
        let length = 1024 * 1024;

        std::fs::File::create(&file)
            .unwrap()
            .set_len(length)
            .unwrap();

        let error =
            attach_path(&paths(dir.path()), &session(), &file, limit).expect_err("over the limit");

        assert_eq!(
            error,
            dx_tools::encoded_limit_message(dx_tools::encoded_size(length), limit)
        );
    }

    #[test]
    fn the_size_gate_stops_exactly_at_the_encoded_limit() {
        // `raw_size_ceiling` has to be the exact inverse of the encoded size, or
        // a payload the limit would have accepted is cut off mid-read.
        let dir = tempfile::TempDir::new().unwrap();
        let limit = 4096;
        let ceiling = super::raw_size_ceiling(limit) as usize;
        let mut bytes = super::tests::png(2, 2);

        // Padding after IEND leaves the header and its dimensions alone; only the
        // length matters to the size gate.
        bytes.resize(ceiling, 0);

        let at_limit = dir.path().join("at-limit.png");

        std::fs::write(&at_limit, &bytes).unwrap();

        let image = attach_path(&paths(dir.path()), &session(), &at_limit, limit)
            .expect("a payload that encodes to exactly the limit");

        assert_eq!(image.bytes, ceiling as u64);

        let over = dir.path().join("over.png");

        std::fs::write(&over, [bytes.as_slice(), &[0]].concat()).unwrap();

        let error = attach_path(&paths(dir.path()), &session(), &over, limit)
            .expect_err("one byte past the ceiling");

        assert_eq!(
            error,
            dx_tools::encoded_limit_message(dx_tools::encoded_size(ceiling as u64 + 1), limit)
        );
    }

    #[test]
    fn a_symlink_to_a_regular_image_still_attaches() {
        let dir = tempfile::TempDir::new().unwrap();
        let source = dir.path().join("source.png");
        let link = dir.path().join("link.png");
        let bytes = super::tests::png(4, 3);

        std::fs::write(&source, &bytes).unwrap();
        std::os::unix::fs::symlink(&source, &link).unwrap();

        let image =
            attach_path(&paths(dir.path()), &session(), &link, usize::MAX).expect("attached");

        assert_eq!(image.media_type, "image/png");
        assert_eq!((image.width, image.height), (4, 3));
        assert_eq!(std::fs::read(&image.path).unwrap(), bytes);
    }
}

#[cfg(test)]
mod storage_tests {
    use std::os::unix::fs::PermissionsExt;

    use tempfile::TempDir;

    use super::{attach_bytes, attach_path, validate};
    use crate::session::SessionId;
    use crate::state::StatePaths;

    #[test]
    fn attachments_are_copied_into_private_session_storage() {
        let dir = TempDir::new().unwrap();
        let paths = StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        };
        let source = dir.path().join("source.png");
        let bytes = super::tests::png(3, 2);

        std::fs::write(&source, &bytes).unwrap();
        let session = SessionId::parse("session-1").unwrap();
        let image = attach_path(&paths, &session, &source, usize::MAX).unwrap();

        assert_eq!(image.width, 3);
        assert_eq!(image.height, 2);
        assert_eq!(std::fs::read(&image.path).unwrap(), bytes);
        assert_eq!(
            std::fs::metadata(&image.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(validate(&bytes, Some("image/png"), usize::MAX).is_ok());
    }

    #[test]
    fn rapid_attachments_get_distinct_files_and_keep_their_bytes() {
        let dir = TempDir::new().unwrap();
        let paths = StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        };
        let session = SessionId::parse("session-1").unwrap();
        let first_bytes = super::tests::png(1, 1);
        let second_bytes = super::tests::png(2, 2);
        let mut seen = std::collections::BTreeSet::new();

        for index in 0..32 {
            let bytes = if index % 2 == 0 {
                &first_bytes
            } else {
                &second_bytes
            };
            let image = attach_bytes(&paths, &session, bytes, Some("image/png"), usize::MAX)
                .expect("attach");

            assert!(
                seen.insert(image.path.clone()),
                "two attachments aliased {}",
                image.path.display()
            );
            assert_eq!(std::fs::read(&image.path).unwrap(), *bytes);
        }
    }
}
