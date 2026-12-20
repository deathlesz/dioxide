//! The instruction snapshot shared by both startup paths.

use std::fs::{File, symlink_metadata};
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};

use nix::errno::Errno;
use nix::fcntl::open;
use nix::sys::stat::Mode;

use crate::config::{ConfigError, EnvSource};

use crate::project_fs::{FILE_FLAGS, open_beneath, pin};

const MAX_INSTRUCTION_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Instructions {
    pub project: Option<InstructionFile>,
    pub user: Option<InstructionFile>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionFile {
    pub path: PathBuf,
    pub text: String,
    pub truncated: bool,
}

pub fn load(root: &Path, launch: &Path, env: &EnvSource) -> Result<Instructions, ConfigError> {
    let candidate = launch.join("AGENTS.md");
    let launch = launch
        .canonicalize()
        .map_err(|source| read_error(&candidate, source))?;
    // Root discovery gives us a canonical path. Pin it before validating and
    // opening any relative target so a later root replacement isn't followed.
    let pinned = pin(root).map_err(|source| read_error(&candidate, source.into()))?;
    let mut snapshot = Instructions::default();

    'project: for directory in launch.ancestors().take_while(|dir| dir.starts_with(root)) {
        for name in ["AGENTS.md", "CLAUDE.md"] {
            let path = directory.join(name);
            let file = load_candidate(&path, Some((root, &pinned)), &mut snapshot.warnings)?;

            if file.is_some() {
                snapshot.project = file;
                break 'project;
            }
        }
    }

    if let Some(base) = env.xdg_home("XDG_CONFIG_HOME", ".config") {
        snapshot.user = load_candidate(&base.join("dx/AGENTS.md"), None, &mut snapshot.warnings)?;
    }

    Ok(snapshot)
}

fn load_candidate(
    path: &Path,
    project: Option<(&Path, &std::os::fd::OwnedFd)>,
    warnings: &mut Vec<String>,
) -> Result<Option<InstructionFile>, ConfigError> {
    let ignored = |warnings: &mut Vec<String>, reason: &str| {
        warnings.push(format!(
            "ignoring instructions {}: {reason}",
            path.display()
        ));
        Ok(None)
    };
    let metadata = match symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(read_error(path, error)),
    };

    if !(metadata.is_file() || metadata.is_symlink()) {
        return ignored(warnings, "not a regular file");
    }

    let target = match path.canonicalize() {
        Ok(target) => target,
        Err(error)
            if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                && metadata.is_symlink() =>
        {
            return ignored(warnings, "dangling symlink");
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(Errno::ELOOP as i32) => {
            return ignored(warnings, "looping symlink");
        }
        Err(error) => return Err(read_error(path, error)),
    };
    let relative = match project {
        Some((root, _)) => match target.strip_prefix(root) {
            Ok(relative) => Some(relative),
            Err(_) => return ignored(warnings, "its symlink target is outside the project root"),
        },
        None => None,
    };

    match symlink_metadata(&target) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return ignored(warnings, "its target is not a regular file"),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return ignored(warnings, "target disappeared");
        }
        Err(error) => return Err(read_error(path, error)),
    }

    let fd = match (project, relative) {
        (Some((_, pinned)), Some(relative)) => open_beneath(pinned, relative, FILE_FLAGS),
        _ => open(&target, FILE_FLAGS, Mode::empty()),
    };
    let file = match fd {
        Ok(fd) => File::from(fd),
        Err(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP) => {
            return ignored(warnings, "target changed before it could be opened");
        }
        Err(error) => return Err(read_error(path, error.into())),
    };

    if !file
        .metadata()
        .map_err(|source| read_error(path, source))?
        .is_file()
    {
        return ignored(warnings, "its opened target is not a regular file");
    }

    let mut bytes = Vec::new();
    file.take((MAX_INSTRUCTION_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|source| read_error(path, source))?;
    let mut truncated = bytes.len() > MAX_INSTRUCTION_BYTES;

    if truncated {
        // If the cutoff lands inside a UTF-8 scalar, remove the partial
        // scalar. Invalid bytes elsewhere still receive the usual lossy decode.
        let mut end = MAX_INSTRUCTION_BYTES;
        while end > MAX_INSTRUCTION_BYTES - 3 && bytes[end] & 0b1100_0000 == 0b1000_0000 {
            end -= 1;
        }
        bytes.truncate(end);
    }

    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if text.len() > MAX_INSTRUCTION_BYTES {
        let mut end = MAX_INSTRUCTION_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        truncated = true;
    }

    if truncated {
        warnings.push(format!(
            "instructions {} were truncated to {MAX_INSTRUCTION_BYTES} bytes",
            path.display()
        ));
    }

    Ok(Some(InstructionFile {
        path: path.to_owned(),
        text,
        truncated,
    }))
}

fn read_error(path: &Path, source: io::Error) -> ConfigError {
    ConfigError::Instructions {
        path: path.to_owned(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn first_valid_file_wins_inside_the_project_boundary() {
        for (candidates, expected, warning_count) in [
            (
                [Some("nearest"), Some("same dir fallback"), Some("root")],
                Some("nearest"),
                0,
            ),
            (
                [None, Some("near claude"), Some("root")],
                Some("near claude"),
                0,
            ),
            (
                [Some(""), Some("same dir fallback"), Some("root")],
                Some(""),
                0,
            ),
            (
                [Some("directory"), Some("valid"), Some("root")],
                Some("valid"),
                1,
            ),
            ([None, None, Some("root")], Some("root"), 0),
            ([None, None, None], None, 0),
        ] {
            let temp = TempDir::new().unwrap();
            let root = temp.path().join("project");
            let launch = root.join("near/deep");
            fs::create_dir_all(&launch).unwrap();
            fs::write(temp.path().join("AGENTS.md"), "not in project").unwrap();
            for (relative, text) in ["near/AGENTS.md", "near/CLAUDE.md", "AGENTS.md"]
                .into_iter()
                .zip(candidates)
            {
                match text {
                    Some("directory") => fs::create_dir(root.join(relative)).unwrap(),
                    Some(text) => fs::write(root.join(relative), text).unwrap(),
                    None => {}
                }
            }

            let loaded = load(&root, &launch, &EnvSource::Map(Default::default())).unwrap();
            assert_eq!(
                loaded.project.as_ref().map(|file| file.text.as_str()),
                expected
            );
            assert_eq!(loaded.warnings.len(), warning_count);
            assert!(loaded.user.is_none());

            let non_git = load(&launch, &launch, &EnvSource::Map(Default::default())).unwrap();
            assert!(non_git.project.is_none());
        }
    }

    #[test]
    fn project_symlinks_are_contained_and_bad_links_fall_through() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("project");
        fs::create_dir(&root).unwrap();
        fs::write(temp.path().join("outside.md"), "secret").unwrap();
        fs::write(root.join("internal.md"), "inside").unwrap();
        fs::write(root.join("CLAUDE.md"), "fallback").unwrap();
        nix::unistd::mkfifo(&root.join("fifo"), Mode::S_IRWXU).unwrap();

        for (target, expected, warning) in [
            ("internal.md", "inside", None),
            (
                "../outside.md",
                "fallback",
                Some("outside the project root"),
            ),
            ("missing", "fallback", Some("dangling")),
            ("AGENTS.md", "fallback", Some("looping")),
            (".", "fallback", Some("not a regular file")),
            ("fifo", "fallback", Some("not a regular file")),
        ] {
            let link = root.join("AGENTS.md");
            symlink(target, &link).unwrap();
            let loaded = load(&root, &root, &EnvSource::Map(Default::default())).unwrap();
            assert_eq!(loaded.project.unwrap().text, expected);
            assert_eq!(loaded.warnings.len(), usize::from(warning.is_some()));
            if let Some(reason) = warning {
                assert!(loaded.warnings[0].contains(reason), "{:?}", loaded.warnings);
            }
            fs::remove_file(link).unwrap();
        }
    }

    #[test]
    fn truncated_user_link_preserves_utf8_and_reports_provenance() {
        let project = TempDir::new().unwrap();
        let xdg = TempDir::new().unwrap();
        let config = xdg.path().join("dx");
        fs::create_dir(&config).unwrap();
        let path = config.join("AGENTS.md");
        let target = xdg.path().join("managed-file");
        let prefix = "a".repeat(MAX_INSTRUCTION_BYTES - 1);
        fs::write(&target, format!("{prefix}é onward")).unwrap();
        symlink(target, &path).unwrap();
        let env = EnvSource::Map(
            [(
                "XDG_CONFIG_HOME".to_owned(),
                xdg.path().display().to_string(),
            )]
            .into(),
        );

        let loaded = load(project.path(), project.path(), &env).unwrap();
        let user = loaded.user.unwrap();
        assert_eq!(user.text, prefix);
        assert!(user.truncated);
        assert_eq!(user.path, path);
        assert!(loaded.warnings[0].contains("truncated"));
        assert!(loaded.project.is_none());
    }

    #[test]
    fn unreadable_instructions_report_the_candidate() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("AGENTS.md");
        fs::write(&path, "secret rules").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

        if fs::read(&path).is_err() {
            let error =
                load(dir.path(), dir.path(), &EnvSource::Map(Default::default())).unwrap_err();
            assert!(
                error.to_string().contains(&path.display().to_string()),
                "{error}"
            );
        }
    }
}
