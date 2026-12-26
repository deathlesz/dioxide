//! Path resolution for tool arguments.
//!
//! Coding mode runs with the user's normal privileges, so these helpers only make
//! paths predictable (relative paths resolve against the launch directory, `..`
//! is collapsed lexically); they are not a confinement boundary.

use std::path::{Component, Path, PathBuf};

use dx_core::tool::{FileFacts, ToolContext, ToolDisplayFacts};

/// Resolve a user-supplied path against `base`.
pub fn resolve(base: &Path, requested: &str) -> PathBuf {
    let requested = requested.trim();

    if requested.is_empty() {
        return normalize(base);
    }

    let path = Path::new(requested);

    if path.is_absolute() {
        normalize(path)
    } else {
        normalize(&base.join(path))
    }
}

/// Collapse `.` and `..` components without touching the filesystem.
pub fn normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component);
                }
            }
            other => normalized.push(other),
        }
    }

    if normalized.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normalized
    }
}

/// Render a path relative to the project root for user-facing messages.
pub fn display(path: &Path, project_root: &Path) -> String {
    path.strip_prefix(project_root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// Safe display path and file identity for one execution view.
///
/// Paths are shown relative to the executing agent's working directory when
/// inside it, `~/...` when under the user's home, and absolute only for an
/// external file. The identity combines the working directory token with the
/// normalized relative path, so equal spellings agree and different member
/// worktrees never collide; no private absolute root enters the facts.
#[derive(Debug, Clone)]
pub struct PathScope {
    launch_dir: PathBuf,
    project_root: PathBuf,
    workdir: String,
    home: Option<PathBuf>,
}

impl PathScope {
    pub fn from_context(ctx: &ToolContext) -> Self {
        let launch_dir = normalize(&ctx.launch_dir);
        // The session sets a view's safe working-directory identity alongside
        // its launch directory; fall back to the launch directory digest when
        // a context was built without one.
        let workdir = if ctx.workdir.is_empty() {
            dx_core::tool::workdir_identity(&launch_dir)
        } else {
            ctx.workdir.clone()
        };

        Self {
            launch_dir,
            project_root: normalize(&ctx.project_root),
            workdir,
            home: ctx.home_dir.as_deref().map(normalize),
        }
    }

    /// Display-only facts for one file, with no line or count facts yet.
    pub fn file(&self, path: &Path) -> FileFacts {
        let path = normalize(path);
        let (display, identity) = if let Ok(relative) = path.strip_prefix(&self.launch_dir) {
            let relative = path_text(relative);
            (relative.clone(), format!("{}:{relative}", self.workdir))
        } else if let Some(home) = &self.home
            && let Ok(relative) = path.strip_prefix(home)
        {
            let relative = path_text(relative);
            let display = if relative == "." {
                "~".to_owned()
            } else {
                format!("~/{relative}")
            };
            (display, format!("home:{relative}"))
        } else if path.starts_with(&self.project_root) {
            let relative = relative_from(&self.launch_dir, &path)
                .map(|relative| path_text(&relative))
                .unwrap_or_else(|| path.display().to_string());
            (relative.clone(), format!("{}:{relative}", self.workdir))
        } else {
            let display = path.display().to_string();
            let identity = format!("abs:{display}");
            (display, identity)
        };

        FileFacts {
            path: display,
            identity,
            read_range: None,
            written_lines: None,
            additions: None,
            deletions: None,
        }
    }

    /// Wrap file facts with the view's safe working-directory token.
    pub fn facts(&self, files: Vec<FileFacts>) -> ToolDisplayFacts {
        ToolDisplayFacts {
            workdir: Some(self.workdir.clone()),
            files,
            ..ToolDisplayFacts::default()
        }
    }
}

fn path_text(path: &Path) -> String {
    let text = path.display().to_string();

    if text.is_empty() {
        ".".to_owned()
    } else {
        text
    }
}

/// Lexical relative path from `base` to `path`; `None` when roots differ.
fn relative_from(base: &Path, path: &Path) -> Option<PathBuf> {
    let base_components = base.components().collect::<Vec<_>>();
    let path_components = path.components().collect::<Vec<_>>();
    let mut common = 0;

    while common < base_components.len()
        && common < path_components.len()
        && base_components[common] == path_components[common]
    {
        common += 1;
    }

    let mut relative = PathBuf::new();

    for component in &base_components[common..] {
        match component {
            Component::Normal(_) | Component::ParentDir => relative.push(".."),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    for component in &path_components[common..] {
        relative.push(component.as_os_str());
    }

    Some(relative)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{display, normalize, resolve};

    #[test]
    fn relative_paths_resolve_against_the_base() {
        let resolved = resolve(Path::new("/work/project"), "src/main.rs");

        assert_eq!(resolved, PathBuf::from("/work/project/src/main.rs"));
    }

    #[test]
    fn absolute_paths_are_kept() {
        let resolved = resolve(Path::new("/work/project"), "/tmp/other.txt");

        assert_eq!(resolved, PathBuf::from("/tmp/other.txt"));
    }

    #[test]
    fn parent_components_are_collapsed() {
        assert_eq!(
            normalize(Path::new("/work/project/../other/./file.txt")),
            PathBuf::from("/work/other/file.txt")
        );
    }

    #[test]
    fn blank_paths_resolve_to_the_base() {
        assert_eq!(
            resolve(Path::new("/work/project"), "  "),
            PathBuf::from("/work/project")
        );
    }

    #[test]
    fn display_strips_the_project_root() {
        assert_eq!(
            display(
                Path::new("/work/project/src/main.rs"),
                Path::new("/work/project")
            ),
            "src/main.rs"
        );
        assert_eq!(
            display(Path::new("/other/main.rs"), Path::new("/work/project")),
            "/other/main.rs"
        );
    }
}
