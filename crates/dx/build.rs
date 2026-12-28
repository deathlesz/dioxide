//! Embed the source revision for `dx --version --verbose`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=DX_BUILD_REVISION");
    println!("cargo:rerun-if-changed=build.rs");

    let revision = std::env::var("DX_BUILD_REVISION")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let root = workspace_root();
            watch_git_revision(&root);
            git_revision(&root)
        })
        .unwrap_or_else(|| "unknown".to_owned());

    println!("cargo:rustc-env=DX_EMBEDDED_REVISION={revision}");
}

fn workspace_root() -> PathBuf {
    let manifest = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo sets CARGO_MANIFEST_DIR"),
    );

    manifest
        .ancestors()
        .nth(2)
        .expect("crates/dx sits two levels below the workspace root")
        .to_owned()
}

fn git_revision(root: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--short=12", "HEAD"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let revision = String::from_utf8(output.stdout).ok()?.trim().to_owned();

    (!revision.is_empty()).then_some(revision)
}

fn watch_git_revision(root: &Path) {
    let Some(git_dir) = git_path(root, "--absolute-git-dir") else {
        return;
    };
    let head = git_dir.join("HEAD");
    println!("cargo:rerun-if-changed={}", head.display());

    if let Ok(head) = std::fs::read_to_string(head)
        && let Some(reference) = head.trim().strip_prefix("ref:")
    {
        let reference = reference.trim();
        let relative = !reference.is_empty()
            && !reference.starts_with('/')
            && !reference.split('/').any(|part| part == "..");

        if relative {
            let common = git_path(root, "--git-common-dir")
                .map(|path| root.join(path))
                .unwrap_or(git_dir);
            let loose = common.join(reference);

            // A commit on a packed branch creates a loose ref without changing packed-refs.
            if !loose.is_file() {
                let packed = common.join("packed-refs");
                if packed.is_file() {
                    println!("cargo:rerun-if-changed={}", packed.display());
                }
            }

            if let Some(path) = loose.ancestors().find(|path| path.exists()) {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
}

fn git_path(root: &Path, path: &str) -> Option<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", path])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let path = String::from_utf8(output.stdout).ok()?;
    let path = path.trim();

    (!path.is_empty()).then(|| PathBuf::from(path))
}
