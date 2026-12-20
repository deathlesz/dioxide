//! Contained, discovery-only `.agents/skills` reads.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use nix::dir::Dir;
use nix::fcntl::{AtFlags, openat};
use nix::sys::stat::{Mode, SFlag, fstatat};

use crate::project_fs::{DIR_FLAGS, FILE_FLAGS, open_contained, pin};

use super::discover::{MAX_LISTING_DEPTH, MAX_LISTING_ENTRIES};
use super::metadata::{self, SkillMetadata};

pub(super) struct ConventionalRoot<'a> {
    project: &'a Path,
    pinned: OwnedFd,
    directory: Dir,
}

impl<'a> ConventionalRoot<'a> {
    pub fn open(root: &'a Path) -> io::Result<Self> {
        let project = root.parent().and_then(Path::parent).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "missing conventional skill project root",
            )
        })?;
        let pinned = pin(project)?;
        let directory = Dir::from_fd(open_contained(project, &pinned, root, DIR_FLAGS)?)?;

        Ok(Self {
            project,
            pinned,
            directory,
        })
    }

    pub fn entries(&mut self) -> impl Iterator<Item = io::Result<OsString>> + '_ {
        self.directory.iter().map(|entry| {
            let entry = entry?;
            Ok(OsString::from_vec(entry.file_name().to_bytes().to_vec()))
        })
    }

    pub fn directory(&self, path: &Path) -> io::Result<Dir> {
        Ok(Dir::from_fd(open_contained(
            self.project,
            &self.pinned,
            path,
            DIR_FLAGS,
        )?)?)
    }

    pub fn metadata(&self, path: &Path) -> Result<Option<SkillMetadata>, String> {
        let fd = match open_contained(self.project, &self.pinned, path, FILE_FLAGS) {
            Ok(fd) => fd,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
        };

        metadata::read_opened(File::from(fd), path).map(Some)
    }
}

pub(super) fn load(directory: &Path) -> Result<(SkillMetadata, Vec<PathBuf>, bool), String> {
    let root = directory
        .parent()
        .ok_or_else(|| "missing conventional skill root".to_owned())?;
    let project = ConventionalRoot::open(root)
        .map_err(|error| format!("cannot read skill root {}: {error}", root.display()))?;
    let mut support = project.directory(directory).map_err(|error| {
        format!(
            "cannot read skill directory {}: {error}",
            directory.display()
        )
    })?;
    let md = directory.join("SKILL.md");
    let metadata = project
        .metadata(&md)?
        .ok_or_else(|| format!("missing {}", md.display()))?;
    let mut files = Vec::new();
    let truncated = collect(&mut support, Path::new(""), 0, &mut files);
    files.sort();

    Ok((metadata, files, truncated))
}

fn collect(directory: &mut Dir, relative: &Path, depth: usize, files: &mut Vec<PathBuf>) -> bool {
    let mut entries = directory.iter().filter_map(Result::ok).collect::<Vec<_>>();
    entries.sort_by(|left, right| left.file_name().cmp(right.file_name()));

    for entry in entries {
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if name.starts_with('.') || (depth == 0 && name == "SKILL.md") {
            continue;
        }

        // Neither the metadata check nor the recursive open follows symlinks.
        let Ok(stat) = fstatat(&*directory, name, AtFlags::AT_SYMLINK_NOFOLLOW) else {
            continue;
        };
        let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
        if kind == SFlag::S_IFDIR && depth < MAX_LISTING_DEPTH {
            if let Ok(fd) = openat(&*directory, name, DIR_FLAGS, Mode::empty())
                && let Ok(mut child) = Dir::from_fd(fd)
                && collect(&mut child, &relative.join(name), depth + 1, files)
            {
                return true;
            }
        } else if kind == SFlag::S_IFREG {
            if files.len() == MAX_LISTING_ENTRIES {
                return true;
            }
            files.push(relative.join(name));
        }
    }

    false
}
