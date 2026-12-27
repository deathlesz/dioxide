//! Embed the source revision for `dx --version --verbose`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=DX_BUILD_REVISION");
    println!("cargo:rerun-if-changed=build.rs");

    let root = workspace_root();
    watch_git_revision(&root);

    let revision = std::env::var("DX_BUILD_REVISION")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| git_revision(&root))
        .unwrap_or_else(|| "unknown".to_owned());

    println!("cargo:rustc-env=DX_BUILD_REVISION={revision}");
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
    let git_dir = git_path(root, "--absolute-git-dir");
    let common_dir = git_path(root, "--git-common-dir").map(|path| {
        if path.is_absolute() {
            path
        } else {
            root.join(path)
        }
    });

    let Some(git_dir) = git_dir else {
        return;
    };

    for dir in std::iter::once(&git_dir).chain(common_dir.iter()) {
        println!("cargo:rerun-if-changed={}", dir.join("HEAD").display());
        println!(
            "cargo:rerun-if-changed={}",
            dir.join("packed-refs").display()
        );
    }

    if let Ok(head) = std::fs::read_to_string(git_dir.join("HEAD"))
        && let Some(reference) = head.trim().strip_prefix("ref:")
    {
        let reference = reference.trim();
        let relative = !reference.is_empty()
            && !reference.starts_with('/')
            && !reference.split('/').any(|part| part == "..");

        if relative {
            for dir in std::iter::once(&git_dir).chain(common_dir.iter()) {
                println!("cargo:rerun-if-changed={}", dir.join(reference).display());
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
