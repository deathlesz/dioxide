//! Open validated project-relative paths without following replacement links.

use std::io;
use std::os::fd::OwnedFd;
use std::path::{Component, Path};

use nix::errno::Errno;
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::Mode;

pub const DIR_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);
pub const FILE_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_NONBLOCK)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);

pub fn pin(path: &Path) -> nix::Result<OwnedFd> {
    let filesystem_root = Path::new("/");
    let relative = path
        .strip_prefix(filesystem_root)
        .map_err(|_| Errno::EINVAL)?;
    let root = open(filesystem_root, DIR_FLAGS, Mode::empty())?;

    // A formerly canonical absolute path can acquire symlinks in any of its
    // components before startup opens it, not just at the final component.
    open_beneath(&root, relative, DIR_FLAGS)
}

/// Canonicalization permits safe in-project links; this opens the resolved
/// path from a pinned root rather than following the original link again.
pub fn open_contained(
    root: &Path,
    pinned: &OwnedFd,
    path: &Path,
    flags: OFlag,
) -> io::Result<OwnedFd> {
    let target = path.canonicalize()?;
    let relative = target.strip_prefix(root).map_err(|_| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "target is outside the project root",
        )
    })?;

    Ok(open_beneath(pinned, relative, flags)?)
}

pub fn open_beneath(root: &OwnedFd, relative: &Path, flags: OFlag) -> nix::Result<OwnedFd> {
    let mut components = relative.components().peekable();
    let mut directory = None;

    if components.peek().is_none() {
        return openat(root, ".", flags, Mode::empty());
    }

    while let Some(Component::Normal(name)) = components.next() {
        let parent = directory.as_ref().unwrap_or(root);
        if components.peek().is_none() {
            return openat(parent, name, flags, Mode::empty());
        }
        directory = Some(openat(parent, name, DIR_FLAGS, Mode::empty())?);
    }

    Err(Errno::EINVAL)
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::*;

    #[test]
    fn pin_refuses_an_intermediate_symlink_in_a_previously_canonical_root() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let parent = base.join("parent");
        let root = parent.join("worktree");
        let replacement = base.join("replacement");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(replacement.join("worktree")).unwrap();
        let canonical = root.canonicalize().unwrap();
        assert!(pin(&canonical).is_ok());

        fs::rename(&parent, base.join("old-parent")).unwrap();
        symlink(&replacement, parent).unwrap();
        assert!(pin(&canonical).is_err());
    }
}
