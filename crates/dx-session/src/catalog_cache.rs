//! Bounded, private snapshots of advisory model metadata.
//!
//! The snapshot carries the schema version that wrote it. Version 3 added
//! parallel tool-call support alongside the version-2 per-model capability
//! fields, so an older file is a one-time miss: every route rediscovers its
//! catalog instead of starting warm on limits dx no longer trusts.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use dx_core::ModelInfo;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::providers::Route;

const VERSION: u32 = 3;
const MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
struct Snapshot {
    version: u32,
    models: Vec<ModelInfo>,
}

#[derive(Serialize)]
struct SnapshotRef<'a> {
    version: u32,
    models: &'a [ModelInfo],
}

pub fn scope(root: Option<&Path>, route: Route, endpoint: &str, revision: &str) -> Option<PathBuf> {
    let root = root?;
    let url = reqwest::Url::parse(endpoint).ok()?;
    let has_userinfo = endpoint.split_once("://").is_some_and(|(_, rest)| {
        rest.split('/')
            .next()
            .is_some_and(|host| host.contains('@'))
    });
    if has_userinfo
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }

    let mut digest = Sha256::new();
    for field in [route.id(), url.as_str(), revision] {
        digest.update((field.len() as u64).to_be_bytes());
        digest.update(field.as_bytes());
    }
    use std::fmt::Write as _;

    let mut filename = String::with_capacity(69);
    for byte in digest.finalize() {
        write!(&mut filename, "{byte:02x}").expect("writing to String cannot fail");
    }
    filename.push_str(".json");
    Some(root.join(filename))
}

pub fn load(path: &Path, route: Route) -> Option<Vec<ModelInfo>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
        return None;
    }

    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_BYTES {
        return None;
    }

    let snapshot: Snapshot = serde_json::from_slice(&bytes).ok()?;
    if snapshot.version != VERSION
        || snapshot.models.iter().any(|model| {
            model.provider.as_deref() != Some(route.id()) || model.id.trim().is_empty()
        })
    {
        return None;
    }
    Some(snapshot.models)
}

pub fn publish(path: &Path, models: &[ModelInfo]) -> io::Result<()> {
    let mut buffer = BoundedBuffer(Vec::new());
    serde_json::to_writer(
        &mut buffer,
        &SnapshotRef {
            version: VERSION,
            models,
        },
    )?;
    crate::private_state::publish(path, &buffer.0)
}

struct BoundedBuffer(Vec<u8>);

impl Write for BoundedBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_BYTES - self.0.len() {
            return Err(io::Error::other("model catalog snapshot exceeds 8 MiB"));
        }
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn snapshots_are_private_bounded_and_scoped_to_endpoint_and_grant() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("catalog");
        let path_for = |url, revision| scope(Some(&root), Route::ChatGpt, url, revision);
        let endpoint = "https://example.test/v1/models";
        let first = path_for(endpoint, "grant-a").unwrap();
        let new_grant = path_for(endpoint, "grant-b").unwrap();
        let new_endpoint = path_for("https://example.test/v2/models", "grant-a").unwrap();
        let model = ModelInfo {
            id: "vendor/model:tag".into(),
            provider: Some(Route::ChatGpt.id().into()),
            name: None,
            context_length: Some(64000),
            max_output_tokens: Some(1234),
            supports_images: Some(true),
            supports_reasoning: Some(true),
            supports_parallel_tool_calls: Some(true),
            reasoning: Some(dx_core::provider::ReasoningProfile::from_efforts(
                &["low".into(), "none".into()],
                false,
            )),
            prompt_price: None,
            completion_price: None,
        };
        publish(&first, std::slice::from_ref(&model)).unwrap();
        assert_eq!(load(&first, Route::ChatGpt), Some(vec![model.clone()]));
        assert!(load(&new_grant, Route::ChatGpt).is_none());
        assert!(load(&new_endpoint, Route::ChatGpt).is_none());
        assert!(load(&first, Route::OpenRouter).is_none());

        for private in [
            "https://user:secret@example.test/models",
            "https://example.test/?key=secret",
            "https://example.test/#secret",
        ] {
            assert!(path_for(private, "grant-a").is_none());
        }
        assert_eq!(root.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(
            first.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        let payload = std::fs::read_to_string(&first).unwrap();
        assert!(!payload.contains("grant-a") && !payload.contains(endpoint));

        let mut oversized = model.clone();
        oversized.name = Some("x".repeat(MAX_BYTES));
        assert!(publish(&first, &[oversized]).is_err());
        assert_eq!(load(&first, Route::ChatGpt), Some(vec![model]));
        let file = OpenOptions::new().write(true).open(&first).unwrap();
        file.set_len(MAX_BYTES as u64 + 1).unwrap();
        assert!(load(&first, Route::ChatGpt).is_none());
        for invalid in ["{", r#"{"version":1,"models":[]}"#] {
            std::fs::write(&first, invalid).unwrap();
            assert!(load(&first, Route::ChatGpt).is_none());
        }
    }

    #[test]
    fn a_snapshot_from_another_schema_version_is_a_miss() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("catalog");
        let path = scope(
            Some(&root),
            Route::ChatGpt,
            "https://example.test/v1/models",
            "grant-a",
        )
        .unwrap();
        let model = ModelInfo {
            id: "gpt-5".into(),
            provider: Some(Route::ChatGpt.id().into()),
            name: Some("GPT-5".into()),
            context_length: Some(400_000),
            max_output_tokens: None,
            supports_images: Some(true),
            supports_reasoning: Some(true),
            supports_parallel_tool_calls: Some(true),
            reasoning: Some(dx_core::provider::ReasoningProfile::from_efforts(
                &["minimal".into(), "none".into()],
                false,
            )),
            prompt_price: None,
            completion_price: None,
        };
        let write = |version: u32| {
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(
                &path,
                serde_json::json!({"version": version, "models": [model]}).to_string(),
            )
            .unwrap();
        };

        write(VERSION);
        assert_eq!(load(&path, Route::ChatGpt), Some(vec![model.clone()]));

        // A snapshot written by another schema cannot describe these fields, so
        // it is rediscovered rather than trusted.
        for version in [VERSION - 1, VERSION + 1] {
            write(version);
            assert!(
                load(&path, Route::ChatGpt).is_none(),
                "a version-{version} snapshot must not be loaded"
            );
        }
    }
}
