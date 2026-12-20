//! Git worktree creation for isolated child agents.
//!
//! Every operation shells out to `git` rather than reimplementing the index, so
//! the result is exactly what a person running `git worktree add` would get. The
//! parent's working tree is never touched: no stash, no reset, no commit.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use dx_core::subagent::{AgentId, Worktree};
use dx_core::worktree::{LandError, Landing, NoWorktrees, WorktreeError, Worktrees};

/// Paths in the parent tree that a worktree from `HEAD` would not contain.
#[derive(Debug, Default, PartialEq, Eq)]
struct TreeStatus {
    /// Staged, unstaged, or untracked changes: these block the spawn.
    blocked: Vec<String>,
    /// Ignored files: reported, but never a reason to refuse.
    ignored: Vec<String>,
}

/// Split `git status --porcelain --ignored` output into its two kinds.
fn parse_status(listed: &str) -> TreeStatus {
    let mut status = TreeStatus::default();

    for line in listed.lines().filter(|line| !line.trim().is_empty()) {
        let path = line.chars().skip(3).collect::<String>();

        if path.trim().is_empty() {
            continue;
        }

        if line.starts_with("!!") {
            status.ignored.push(path);
        } else {
            status.blocked.push(path);
        }
    }

    status
}

fn summarize(paths: &[String]) -> String {
    let shown = paths
        .iter()
        .take(10)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let more = paths.len().saturating_sub(10);

    match more {
        0 => shown,
        extra => format!("{shown} and {extra} more"),
    }
}

/// The refusal a dirty tree produces, naming what a worktree would miss.
fn dirty_error(status: &TreeStatus) -> WorktreeError {
    let ignored = match status.ignored.is_empty() {
        true => String::new(),
        false => format!(
            "; ignored paths are not copied either: {}",
            summarize(&status.ignored)
        ),
    };

    WorktreeError::Dirty {
        paths: format!("{}{ignored}", summarize(&status.blocked)),
    }
}

/// True for a name reserved for a swarm's integration worktree.
///
/// Integration worktrees share the session root and the branch prefix with
/// child worktrees, but they are not children: reporting one as an id would
/// make the allocator skip an id no child holds.
fn is_integration_name(name: &str) -> bool {
    name.starts_with("swarm-")
}

/// Creates worktrees under a state directory.
#[derive(Debug, Clone)]
pub struct GitWorktrees {
    /// Repository the parent works in, resolved once at startup.
    repo: PathBuf,
    /// Directory the per-session worktree roots live under.
    state_root: PathBuf,
    /// Session id, used in branch names and in the worktree root so two
    /// sessions never collide.
    session: String,
}

impl GitWorktrees {
    /// Resolve the repository containing `project` and prepare the session root.
    ///
    /// Fails with `NotUsable` when `project` is not in a repository, so an
    /// isolated spawn refuses instead of silently sharing the tree.
    pub fn discover(
        project: &Path,
        state_root: &Path,
        session: &str,
    ) -> Result<Self, WorktreeError> {
        let repo = git_output(project, &["rev-parse", "--show-toplevel"])
            .map(PathBuf::from)
            .map_err(|error| {
                WorktreeError::NotUsable(format!(
                    "{} is not inside a Git repository ({error}); an isolated agent needs one, or \
                     run it with isolation \"shared\"",
                    project.display()
                ))
            })?;

        // `HEAD` must resolve to a commit. An unborn branch has no commit to
        // base a worktree on, and inventing one would change the repository.
        git_output(&repo, &["rev-parse", "--verify", "HEAD"]).map_err(|error| {
            WorktreeError::NotUsable(format!(
                "{} has no commit to start a worktree from ({error}); make an initial commit, or \
                 run this agent with isolation \"shared\"",
                repo.display()
            ))
        })?;

        Ok(Self {
            repo,
            state_root: state_root.to_path_buf(),
            session: session.to_owned(),
        })
    }

    /// Rebind these names to `session`.
    ///
    /// The repository does not change: a session switch only moves the branch
    /// prefix and the worktree root, which are the names a new child is given
    /// and the ones its id is allocated above.
    fn rebind(&mut self, session: &str) {
        self.session = session.to_owned();
    }

    /// Directory this session's worktrees live under.
    fn root(&self) -> PathBuf {
        dx_core::worktree::session_root(&self.state_root, &self.session)
    }

    /// The repository the parent works in.
    #[cfg(test)]
    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// What the parent's working tree holds relative to `HEAD`.
    ///
    /// A worktree starts from `HEAD`, so a blocked change would leave the
    /// parent's work behind. Any ignored change is missing from the worktree
    /// too, but a stale build directory is the ordinary state of a checkout, so
    /// it is reported instead of refusing every spawn.
    async fn tree_status(&self) -> Result<TreeStatus, WorktreeError> {
        let output = tokio::process::Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args([
                "status",
                "--porcelain",
                "--ignored",
                "--untracked-files=normal",
            ])
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|error| WorktreeError::Failed(format!("cannot run git status: {error}")))?;

        if !output.status.success() {
            return Err(WorktreeError::Failed(format!(
                "git status failed: {}",
                git_error(&output.stderr)
            )));
        }

        Ok(parse_status(&String::from_utf8_lossy(&output.stdout)))
    }

    /// The branch name for one child.
    fn branch_for(&self, agent: &AgentId) -> String {
        format!("dx/{}/{}", self.session, agent.as_str())
    }

    /// Child ids with a branch under this session's prefix.
    ///
    /// A user may remove a preserved worktree's directory and keep its branch,
    /// so the directory listing alone would miss it.
    async fn branch_agents(&self) -> Result<Vec<AgentId>, String> {
        let prefix = format!("refs/heads/dx/{}/", self.session);
        let output = tokio::process::Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(["for-each-ref", "--format=%(refname)"])
            .arg(&prefix)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|error| format!("cannot run git for-each-ref: {error}"))?;

        if !output.status.success() {
            return Err(format!(
                "git for-each-ref failed: {}",
                git_error(&output.stderr)
            ));
        }

        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().strip_prefix(&prefix))
            .filter(|name| !is_integration_name(name))
            .map(AgentId::new)
            .collect())
    }

    /// Child ids with a directory under this session's worktree root.
    fn directory_agents(&self) -> Result<Vec<AgentId>, String> {
        let root = self.root();
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("cannot list {}: {error}", root.display())),
        };

        Ok(entries
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
            .filter(|name| !is_integration_name(name))
            .map(AgentId::new)
            .collect())
    }

    /// Add a worktree for `branch` at `path`, based on `base_commit`.
    ///
    /// A path a previous run left behind is refused rather than reused: its
    /// branch may hold someone else's work.
    async fn add_worktree(
        &self,
        branch: &str,
        path: &Path,
        base_commit: &str,
        ignored_paths: Vec<String>,
    ) -> Result<Worktree, WorktreeError> {
        let started = std::time::Instant::now();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                WorktreeError::Failed(format!(
                    "cannot create the worktree directory {}: {error}",
                    parent.display()
                ))
            })?;
        }

        if path.exists() {
            return Err(WorktreeError::Failed(format!(
                "{} already exists; a previous worktree was left there. Inspect it with \
                 `git -C {} status` and remove it with `git worktree remove {}` before retrying",
                path.display(),
                path.display(),
                path.display()
            )));
        }

        let output = tokio::process::Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(["worktree", "add", "-b"])
            .arg(branch)
            .arg(path)
            .arg(base_commit)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|error| {
                WorktreeError::Failed(format!("cannot run git worktree add: {error}"))
            })?;

        tracing::debug!(
            success = output.status.success(),
            elapsed_ms = started.elapsed().as_millis(),
            "git worktree add finished"
        );
        if !output.status.success() {
            return Err(WorktreeError::Failed(format!(
                "git worktree add failed: {}",
                git_error(&output.stderr)
            )));
        }

        Ok(Worktree {
            path: path.to_path_buf(),
            branch: Some(branch.to_owned()),
            base_commit: Some(base_commit.to_owned()),
            ignored_paths,
        })
    }
}

#[async_trait]
impl Worktrees for GitWorktrees {
    async fn existing(&self) -> Vec<AgentId> {
        let mut agents = Vec::new();

        // Both listings are best effort: `create` still refuses an existing
        // path or branch, so a listing that fails cannot clobber anything.
        match self.directory_agents() {
            Ok(found) => agents.extend(found),
            Err(_error) => tracing::debug!(target: "dx::agents", "worktree directory scan failed"),
        }

        match self.branch_agents().await {
            Ok(found) => agents.extend(found),
            Err(_error) => tracing::debug!(target: "dx::agents", "worktree branch scan failed"),
        }

        agents
    }

    async fn create(&self, agent: &AgentId) -> Result<Worktree, WorktreeError> {
        let status = self.tree_status().await?;

        if !status.blocked.is_empty() {
            return Err(dirty_error(&status));
        }

        let base_commit = git_output(&self.repo, &["rev-parse", "HEAD"])
            .map_err(|error| WorktreeError::Failed(format!("cannot resolve HEAD: {error}")))?;
        let branch = self.branch_for(agent);
        let path = self.root().join(agent.as_str());

        self.add_worktree(&branch, &path, &base_commit, status.ignored)
            .await
    }

    async fn integration(&self, swarm: &str) -> Result<Worktree, WorktreeError> {
        let branch = format!("dx/{}/swarm-{swarm}", self.session);
        let path = self.root().join(format!("swarm-{swarm}"));

        // Checked before the clean-tree rule: a later member joins an
        // integration branch that already holds work, and the root it joins from
        // is not necessarily clean by then.
        if path.exists() {
            let tip = git_query(&self.repo, &["rev-parse", &branch])
                .await
                .map_err(|error| {
                    WorktreeError::Failed(format!(
                        "{} exists without branch {branch} ({error}); inspect it with \
                         `git -C {} status`",
                        path.display(),
                        path.display()
                    ))
                })?;

            // The same report whether this call created the worktree or joined
            // it, so two members of one swarm are told the same thing. Reading
            // it is best effort: a status that fails must not refuse the join.
            let ignored_paths = match self.tree_status().await {
                Ok(status) => status.ignored,
                Err(_error) => {
                    tracing::debug!(target: "dx::agents", "worktree status unavailable");

                    Vec::new()
                }
            };

            return Ok(Worktree {
                path,
                branch: Some(branch),
                base_commit: Some(tip),
                ignored_paths,
            });
        }

        let status = self.tree_status().await?;

        if !status.blocked.is_empty() {
            return Err(dirty_error(&status));
        }

        let base_commit = git_query(&self.repo, &["rev-parse", "HEAD"])
            .await
            .map_err(|error| WorktreeError::Failed(format!("cannot resolve HEAD: {error}")))?;

        self.add_worktree(&branch, &path, &base_commit, status.ignored)
            .await
    }

    async fn create_from(
        &self,
        agent: &AgentId,
        base: &Worktree,
    ) -> Result<Worktree, WorktreeError> {
        // The base is a committed branch, so the parent's uncommitted work is
        // irrelevant here and no clean-tree check runs.
        let base_commit = git_query(&base.path, &["rev-parse", "HEAD"])
            .await
            .map_err(|error| {
                WorktreeError::Failed(format!(
                    "cannot resolve the tip of the integration worktree {}: {error}",
                    base.path.display()
                ))
            })?;
        let branch = self.branch_for(agent);
        let path = self.root().join(agent.as_str());

        self.add_worktree(&branch, &path, &base_commit, Vec::new())
            .await
    }

    async fn land(
        &self,
        member: &Worktree,
        integration: &Worktree,
        message: &str,
    ) -> Result<Landing, LandError> {
        integration_is_clean(integration).await?;

        // Both branches are checked before anything moves: a worktree that was
        // switched to another branch is not the one this landing is for, and
        // committing or fast-forwarding the wrong branch would be silent damage.
        expect_branch(member, "the member worktree").await?;
        expect_branch(integration, "the integration worktree").await?;

        commit_member(member, message).await?;

        let tip = git_query(&integration.path, &["rev-parse", "HEAD"])
            .await
            .map_err(|error| {
                LandError::Failed(format!("cannot resolve the integration tip: {error}"))
            })?;

        if commits_beyond(member, &tip).await? == 0 {
            return Err(LandError::Nothing);
        }

        let member_head = git_query(&member.path, &["rev-parse", "HEAD"])
            .await
            .map_err(|error| {
                LandError::Failed(format!("cannot resolve the member HEAD: {error}"))
            })?;

        rebase_onto(member, &tip).await?;

        // A fast-forward moves the integration branch and nothing else, so a
        // refusal leaves it exactly where it was.
        let reference = member.branch.as_deref().unwrap_or(&member_head);
        let merged = git_call(&integration.path, &[], &["merge", "--ff-only", reference])
            .await
            .map_err(LandError::Failed)?;

        if !merged.passed() {
            return Err(LandError::Failed(
                merged.refused("git merge --ff-only failed in the integration worktree"),
            ));
        }

        let landed = git_query(&integration.path, &["rev-parse", "HEAD"])
            .await
            .map_err(|error| {
                LandError::Failed(format!("cannot resolve the landed commit: {error}"))
            })?;

        Ok(describe_landing(&integration.path, &tip, &landed).await)
    }

    async fn remove(&self, worktree: &Worktree) -> Result<(), WorktreeError> {
        let output = tokio::process::Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(["worktree", "remove", "--force"])
            .arg(&worktree.path)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|error| {
                WorktreeError::Failed(format!("cannot run git worktree remove: {error}"))
            })?;

        if !output.status.success() {
            return Err(WorktreeError::Failed(format!(
                "git worktree remove failed: {}",
                git_error(&output.stderr)
            )));
        }

        Ok(())
    }
}

/// The worktree source the spawn path and the spawn tools share.
///
/// One instance lives for the whole process, so a `/resume` or `/new` switch
/// rebinds it to the session that is current instead of replacing it. The branch
/// prefix, the worktree root, and the prefix a new child id is allocated above
/// all name the session, so they move together; a stale prefix would name new
/// children after a session that is gone and hide the current session's
/// branches from allocation.
///
/// The inputs discovery needs are kept even while no repository is usable: the
/// project can become a repository after the session starts, and an isolated
/// spawn then probes again before it allocates an id.
pub struct SessionWorktrees {
    source: std::sync::RwLock<WorktreeSource>,
    /// Test-only: pauses a probe so a test can rebind while it runs.
    #[cfg(test)]
    probe_hook: Option<ProbeHook>,
}

/// Where an unusable source looks again, and the names its result takes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Discovery {
    project: PathBuf,
    state_root: PathBuf,
    session: String,
}

/// The usable source and the inputs that can replace it.
#[derive(Debug)]
struct WorktreeSource {
    /// `None` on a handle that never discovers another source.
    discovery: Option<Discovery>,
    /// `None` when the project has no usable repository, so every isolated
    /// spawn is refused.
    source: Option<GitWorktrees>,
}

#[cfg(test)]
type ProbeHook = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

impl std::fmt::Debug for SessionWorktrees {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let source = self
            .source
            .read()
            .unwrap_or_else(|poison| poison.into_inner());

        f.debug_struct("SessionWorktrees")
            .field("usable", &source.source.is_some())
            .field("discovering", &source.discovery.is_some())
            .finish()
    }
}

impl SessionWorktrees {
    /// A Git-backed source whose names already belong to one session.
    #[cfg(test)]
    pub fn discovered(trees: GitWorktrees) -> Self {
        Self {
            source: std::sync::RwLock::new(WorktreeSource {
                discovery: None,
                source: Some(trees),
            }),
            #[cfg(test)]
            probe_hook: None,
        }
    }

    /// A source that refuses every isolated spawn.
    #[cfg(test)]
    pub fn unavailable() -> Self {
        Self {
            source: std::sync::RwLock::new(WorktreeSource {
                discovery: None,
                source: None,
            }),
            #[cfg(test)]
            probe_hook: None,
        }
    }

    /// A source that keeps where to look when a probe finds no repository yet.
    pub(crate) fn discovering(project: &Path, state_root: &Path, session: &str) -> Self {
        Self {
            source: std::sync::RwLock::new(WorktreeSource {
                discovery: Some(Discovery {
                    project: project.to_path_buf(),
                    state_root: state_root.to_path_buf(),
                    session: session.to_owned(),
                }),
                source: None,
            }),
            #[cfg(test)]
            probe_hook: None,
        }
    }

    /// Rebind these names to `session`.
    ///
    /// A source that was never usable stays unusable: rebinding changes names,
    /// not whether there is a repository to create a worktree in. A discovery
    /// that has not run yet moves with the session too, so its result can never
    /// be installed under the prefix it probed with.
    pub fn rebind(&self, session: &str) {
        let mut source = self
            .source
            .write()
            .unwrap_or_else(|poison| poison.into_inner());

        if let Some(discovery) = source.discovery.as_mut() {
            discovery.session = session.to_owned();
        }

        if let Some(trees) = source.source.as_mut() {
            trees.rebind(session);
        }
    }

    /// Probe again when no repository was found at startup.
    ///
    /// A session may initialize a repository after it starts. The probe runs on
    /// the blocking pool because discovery executes `git`, and the inputs are
    /// read under one lock so a `/resume` or `/new` cannot split the names that
    /// are probed from the ones the result is installed with. A probe overtaken
    /// by a switch is discarded and retried before the caller scans branches.
    pub async fn refresh_if_unavailable(&self) {
        loop {
            let discovery = {
                let source = self
                    .source
                    .read()
                    .unwrap_or_else(|poison| poison.into_inner());

                if source.source.is_some() {
                    return;
                }

                match source.discovery.clone() {
                    Some(discovery) => discovery,
                    None => return,
                }
            };

            let project = discovery.project.clone();
            let state_root = discovery.state_root.clone();
            let session = discovery.session.clone();

            #[cfg(test)]
            let probe_hook = self.probe_hook.clone();

            let probed = tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                if let Some(probe_hook) = probe_hook {
                    probe_hook(&session);
                }

                GitWorktrees::discover(&project, &state_root, &session)
            })
            .await;

            let probed = match probed {
                Ok(Ok(trees)) => trees,
                Ok(Err(_)) => {
                    tracing::debug!(
                        target: "dx::agents",
                        "worktree isolation is unavailable"
                    );

                    return;
                }
                Err(_error) => {
                    tracing::debug!(
                        target: "dx::agents",
                        "worktree discovery task failed"
                    );

                    return;
                }
            };

            let mut source = self
                .source
                .write()
                .unwrap_or_else(|poison| poison.into_inner());

            // Another probe may have installed its source while this one ran.
            if source.source.is_some() {
                return;
            }

            match source.discovery.as_ref() {
                Some(current)
                    if current.session == discovery.session
                        && current.project == discovery.project
                        && current.state_root == discovery.state_root => {}
                Some(_) => {
                    // A switch during the probe makes its names stale: discard
                    // it and look again with the session that is current now.
                    drop(source);

                    continue;
                }
                None => return,
            }

            source.source = Some(probed);

            return;
        }
    }

    /// A copy of the source, so no lock is held across a `git` call.
    fn source(&self) -> Option<GitWorktrees> {
        self.source
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .source
            .clone()
    }
}

#[async_trait]
impl Worktrees for SessionWorktrees {
    async fn existing(&self) -> Vec<AgentId> {
        match self.source() {
            Some(trees) => trees.existing().await,
            None => NoWorktrees.existing().await,
        }
    }

    async fn create(&self, agent: &AgentId) -> Result<Worktree, WorktreeError> {
        match self.source() {
            Some(trees) => trees.create(agent).await,
            None => NoWorktrees.create(agent).await,
        }
    }

    async fn integration(&self, swarm: &str) -> Result<Worktree, WorktreeError> {
        match self.source() {
            Some(trees) => trees.integration(swarm).await,
            None => NoWorktrees.integration(swarm).await,
        }
    }

    async fn create_from(
        &self,
        agent: &AgentId,
        base: &Worktree,
    ) -> Result<Worktree, WorktreeError> {
        match self.source() {
            Some(trees) => trees.create_from(agent, base).await,
            None => NoWorktrees.create_from(agent, base).await,
        }
    }

    async fn land(
        &self,
        member: &Worktree,
        integration: &Worktree,
        message: &str,
    ) -> Result<Landing, LandError> {
        match self.source() {
            Some(trees) => trees.land(member, integration, message).await,
            None => NoWorktrees.land(member, integration, message).await,
        }
    }

    async fn remove(&self, worktree: &Worktree) -> Result<(), WorktreeError> {
        match self.source() {
            Some(trees) => trees.remove(worktree).await,
            None => NoWorktrees.remove(worktree).await,
        }
    }
}

/// Run one git command and return its trimmed stdout.
///
/// Blocking on purpose: this is used only during setup, and `discover` runs
/// before the executor takes over.
fn git_output(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("cannot run git: {error}"))?;

    if !output.status.success() {
        return Err(git_error(&output.stderr));
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Longest git stderr kept in one error message.
const GIT_ERROR_LIMIT: usize = 1_500;

/// The bounded stderr text of a failed git command.
fn git_error(stderr: &[u8]) -> String {
    bounded(String::from_utf8_lossy(stderr).trim(), GIT_ERROR_LIMIT)
}

/// How much of `git diff --stat` text a [`Landing`] carries.
const LANDING_STAT_LIMIT: usize = 4_000;

/// One finished git command.
struct GitCall {
    /// Exit code, `None` when a signal ended the command.
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl GitCall {
    /// Whether the command succeeded.
    fn passed(&self) -> bool {
        self.code == Some(0)
    }

    /// The message a failed command produces, with its stderr when any.
    fn refused(&self, what: &str) -> String {
        let stderr = self.stderr.trim();

        if !stderr.is_empty() {
            return format!("{what}: {stderr}");
        }

        match self.code {
            Some(code) => format!("{what} (exit {code})"),
            None => format!("{what} (terminated by signal)"),
        }
    }
}

/// Run one git command in `dir`, with `-c key=value` settings when they are
/// needed.
///
/// Settings go through `-c` rather than a configuration file: a landing fills in
/// a missing commit identity without ever writing to the user's Git config.
async fn git_call(dir: &Path, settings: &[&str], args: &[&str]) -> Result<GitCall, String> {
    let mut command = tokio::process::Command::new("git");

    command.arg("-C").arg(dir);

    for setting in settings {
        command.arg("-c").arg(setting);
    }

    let output = command
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| {
            format!(
                "cannot run `git {}` in {}: {error}",
                args.join(" "),
                dir.display()
            )
        })?;

    let stderr = String::from_utf8_lossy(&output.stderr);

    Ok(GitCall {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        stderr: bounded(stderr.trim(), GIT_ERROR_LIMIT),
    })
}

/// Run one git query in `dir` and return its trimmed stdout.
async fn git_query(dir: &Path, args: &[&str]) -> Result<String, String> {
    let call = git_call(dir, &[], args).await?;

    match call.passed() {
        true => Ok(call.stdout),
        false => Err(call.refused(&format!("`git {}` failed", args.join(" ")))),
    }
}

/// Refuse a landing when the integration worktree holds uncommitted work.
async fn integration_is_clean(integration: &Worktree) -> Result<(), LandError> {
    let status = git_call(
        &integration.path,
        &[],
        &["status", "--porcelain", "--untracked-files=normal"],
    )
    .await
    .map_err(LandError::Failed)?;

    if !status.passed() {
        return Err(LandError::Failed(
            status.refused("git status failed in the integration worktree"),
        ));
    }

    let blocked = parse_status(&status.stdout).blocked;

    match blocked.is_empty() {
        true => Ok(()),
        false => Err(LandError::IntegrationDirty {
            paths: summarize(&blocked),
        }),
    }
}

/// Commit everything the member's worktree holds, under `message`.
async fn commit_member(member: &Worktree, message: &str) -> Result<(), LandError> {
    let added = git_call(&member.path, &[], &["add", "-A"])
        .await
        .map_err(LandError::Failed)?;

    if !added.passed() {
        return Err(LandError::Failed(
            added.refused("git add failed in the member worktree"),
        ));
    }

    let staged = git_call(&member.path, &[], &["diff", "--cached", "--quiet"])
        .await
        .map_err(LandError::Failed)?;

    match staged.code {
        // Exit 0 means the index already matches HEAD: nothing to commit.
        Some(0) => return Ok(()),
        // Exit 1 is how `--quiet` reports a difference.
        Some(1) => {}
        other => {
            return Err(LandError::Failed(format!(
                "git diff --cached --quiet ended with {other:?}"
            )));
        }
    }

    let email = identity_settings(&member.path).await?;

    // Hooks run on purpose: this commit is the user's, in the user's repository.
    let committed = git_call(&member.path, email, &["commit", "-m", message])
        .await
        .map_err(LandError::Failed)?;

    match committed.passed() {
        true => Ok(()),
        false => Err(LandError::Failed(
            committed.refused("git commit failed in the member worktree"),
        )),
    }
}

/// The `-c` settings a commit or a rebase needs when the worktree has no
/// identity.
///
/// A rebase rewrites commits, so it needs the same identity a commit does. Both
/// get it through `-c`, so no Git configuration file is ever written.
async fn identity_settings(dir: &Path) -> Result<&'static [&'static str], LandError> {
    let email = git_call(dir, &[], &["config", "user.email"])
        .await
        .map_err(LandError::Failed)?;

    Ok(match email.stdout.is_empty() {
        true => &["user.name=dx", "user.email=dx@localhost"],
        false => &[],
    })
}

/// How many commits the member holds that `tip` does not.
async fn commits_beyond(member: &Worktree, tip: &str) -> Result<usize, LandError> {
    let range = format!("{tip}..HEAD");
    let listed = git_query(&member.path, &["rev-list", "--count", &range])
        .await
        .map_err(|error| {
            LandError::Failed(format!("cannot count the member's commits: {error}"))
        })?;

    listed.parse::<usize>().map_err(|error| {
        LandError::Failed(format!("git rev-list --count printed {listed:?}: {error}"))
    })
}

/// Replay the member's commits on top of `tip`.
///
/// A conflict is undone: the rebase is aborted and the member's branch is
/// checked to be back where it started, so a refused landing never costs the
/// member its commit.
async fn rebase_onto(member: &Worktree, tip: &str) -> Result<(), LandError> {
    let head = git_query(&member.path, &["rev-parse", "HEAD"])
        .await
        .map_err(|error| LandError::Failed(format!("cannot resolve the member HEAD: {error}")))?;

    let identity = identity_settings(&member.path).await?;
    let rebase = git_call(&member.path, identity, &["rebase", tip])
        .await
        .map_err(LandError::Failed)?;

    if rebase.passed() {
        return Ok(());
    }

    // A rebase that refused to start (a pre-rebase hook, a missing identity)
    // leaves nothing to abort, and `git rebase --abort` would then fail for its
    // own reason and hide the real one.
    if !rebase_in_progress(&member.path).await {
        return Err(LandError::Failed(format!(
            "cannot rebase {} onto {tip}: {}. No rebase was left in progress; the branch was not \
             rewritten",
            member.branch.as_deref().unwrap_or("the member worktree"),
            rebase.stderr.trim()
        )));
    }

    let conflicts = git_query(&member.path, &["diff", "--name-only", "--diff-filter=U"])
        .await
        .unwrap_or_default();

    let aborted = git_call(&member.path, &[], &["rebase", "--abort"])
        .await
        .map_err(LandError::Failed)?;

    if !aborted.passed() {
        return Err(LandError::Failed(format!(
            "cannot abort the conflicted rebase ({}); a rebase may remain in progress at {}. Run \
             `git -C {} rebase --abort` before the next landing",
            aborted.stderr.trim(),
            member.path.display(),
            member.path.display()
        )));
    }

    let restored = git_query(&member.path, &["rev-parse", "HEAD"])
        .await
        .map_err(|error| LandError::Failed(format!("cannot resolve the member HEAD: {error}")))?;

    if restored != head {
        return Err(LandError::Failed(format!(
            "the rebase was aborted but {} is at {restored}, not {head}",
            member.branch.as_deref().unwrap_or("the member worktree")
        )));
    }

    let files = conflicts
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();

    Err(LandError::Conflict {
        files: match files.is_empty() {
            true => {
                "the rebase stopped without naming a file; see `git status` in the member worktree"
                    .to_owned()
            }
            false => summarize(&files),
        },
    })
}

/// Whether a rebase is under way in `dir`.
///
/// Git records an interrupted rebase in one of two directories; when neither
/// exists there is nothing to abort. A query that fails is treated as a rebase
/// in progress, so a conflict is never hidden behind a failed probe.
async fn rebase_in_progress(dir: &Path) -> bool {
    for name in ["rebase-merge", "rebase-apply"] {
        let listed = match git_query(dir, &["rev-parse", "--git-path", name]).await {
            Ok(listed) => listed,
            Err(_) => return true,
        };
        let path = Path::new(&listed);
        let path = match path.is_absolute() {
            true => path.to_path_buf(),
            false => dir.join(path),
        };

        if path.exists() {
            return true;
        }
    }

    false
}

/// Refuse a worktree that is checked out on a branch other than the one the
/// landing names.
///
async fn expect_branch(worktree: &Worktree, what: &str) -> Result<(), LandError> {
    let Some(expected) = worktree.branch.as_deref() else {
        return Ok(());
    };

    let current = git_query(&worktree.path, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await
        .map_err(|error| {
            LandError::Failed(format!(
                "cannot read the branch of {what} {}: {error}",
                worktree.path.display()
            ))
        })?;

    match current == expected {
        true => Ok(()),
        false => Err(LandError::Failed(format!(
            "{what} {} is on `{current}`, not `{expected}`; a landing only moves the branch it was \
             started for, so check it out again before landing",
            worktree.path.display()
        ))),
    }
}

/// Summarize what `from..to` added to the integration worktree.
///
/// The summary is cosmetic: the branch already moved, so a diff that cannot be
/// read is reported as an empty summary rather than as a failed landing.
async fn describe_landing(dir: &Path, from: &str, to: &str) -> Landing {
    let range = format!("{from}..{to}");
    let shortstat = git_query(dir, &["diff", "--shortstat", &range])
        .await
        .unwrap_or_default();
    let (files_changed, insertions, deletions) = parse_shortstat(&shortstat);
    let stat = git_query(dir, &["diff", "--stat", &range])
        .await
        .unwrap_or_default();

    Landing {
        commit: to.to_owned(),
        files_changed,
        insertions,
        deletions,
        stat: bounded(&stat, LANDING_STAT_LIMIT),
    }
}

/// Read `<n> files changed, <n> insertions(+), <n> deletions(-)`.
fn parse_shortstat(text: &str) -> (usize, usize, usize) {
    let mut files_changed = 0;
    let mut insertions = 0;
    let mut deletions = 0;

    for part in text.split(',') {
        let count = part
            .split_whitespace()
            .next()
            .and_then(|word| word.parse::<usize>().ok())
            .unwrap_or(0);

        if part.contains("file") {
            files_changed = count;
        } else if part.contains("insertion") {
            insertions = count;
        } else if part.contains("deletion") {
            deletions = count;
        }
    }

    (files_changed, insertions, deletions)
}

/// Cut `text` to at most `limit` bytes, on a character boundary.
fn bounded(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }

    let mut end = limit;

    while !text.is_char_boundary(end) {
        end -= 1;
    }

    format!("{}\n…", &text[..end])
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;
    use std::process::Command;

    use dx_core::subagent::{AgentId, Worktree};
    use dx_core::worktree::{LandError, WorktreeError, Worktrees};

    use super::{GitCall, GitWorktrees, SessionWorktrees, bounded, git_error};

    /// Run one git command with the developer's global configuration ignored.
    ///
    /// A signed-commit policy, a commit template, or a hooks path in the real
    /// `~/.gitconfig` would otherwise decide whether these tests pass.
    pub(crate) fn git(dir: &Path, args: &[&str]) {
        let status = git_command(dir).args(args).status().expect("git runs");

        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    }

    /// A git command with the developer's global configuration ignored.
    ///
    /// Kept in one place so every read and every write in these tests sees the
    /// same Git environment.
    fn git_command(dir: &Path) -> Command {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid");

        command
    }

    /// The trimmed stdout of one git query.
    fn git_stdout(dir: &Path, args: &[&str]) -> String {
        let output = git_command(dir).args(args).output().expect("git runs");

        assert!(
            output.status.success(),
            "git {args:?} failed in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        );

        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// Everything a landing must leave alone in the user's checkout.
    fn checkout_snapshot(repo: &Path) -> String {
        [
            "rev-parse HEAD",
            "rev-parse --abbrev-ref HEAD",
            "status --porcelain",
            "stash list",
            "diff --cached",
        ]
        .map(|query| {
            let args = query.split(' ').collect::<Vec<_>>();

            format!("{query}: {}", git_stdout(repo, &args))
        })
        .join("\n")
    }

    /// Whether a rebase is under way in `dir`.
    fn rebase_in_progress(dir: &Path) -> bool {
        ["rebase-merge", "rebase-apply"].into_iter().any(|name| {
            let listed = git_stdout(dir, &["rev-parse", "--git-path", name]);
            let path = Path::new(&listed);

            match path.is_absolute() {
                true => path.to_path_buf(),
                false => dir.join(path),
            }
            .exists()
        })
    }

    /// A swarm integration worktree and its first member, branched from its tip.
    pub(crate) async fn swarm(repo: &Path, state: &Path) -> (GitWorktrees, Worktree, Worktree) {
        let trees = GitWorktrees::discover(repo, state, "s1").expect("discovered");
        let integration = trees.integration("alpha").await.expect("integration");
        let member = trees
            .create_from(&AgentId::new("a1"), &integration)
            .await
            .expect("member");

        (trees, integration, member)
    }

    /// A repository with one commit, so `HEAD` resolves.
    ///
    /// `target/` is ignored from the first commit, so a test can put build
    /// output in the parent without turning the tree dirty.
    fn repository() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp dir");

        commit_project(dir.path());

        dir
    }

    /// Turn an existing directory into a repository with one commit.
    ///
    /// `target/` is ignored from the first commit, so a test can put build
    /// output in the parent without turning the tree dirty.
    pub(crate) fn commit_project(dir: &Path) {
        git(dir, &["init", "--initial-branch=main"]);
        git(dir, &["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.join("README.md"), "hello\n").expect("write");
        std::fs::write(dir.join(".gitignore"), "target/\n").expect("write");
        git(dir, &["add", "."]);
        git(dir, &["commit", "-m", "initial"]);
    }

    fn build_output(repo: &Path) {
        std::fs::create_dir_all(repo.join("target/debug")).expect("create target");
        std::fs::write(repo.join("target/debug/artifact"), "build\n").expect("write");
    }

    #[tokio::test]
    async fn an_unavailable_source_stays_unavailable_after_a_rebind() {
        let trees = SessionWorktrees::unavailable();

        trees.rebind("s2");

        let error = trees
            .create(&AgentId::new("a1"))
            .await
            .expect_err("refused");

        assert!(
            matches!(error, WorktreeError::NotUsable(_)),
            "a switch cannot give a session without a repository a worktree: {error:?}"
        );
        assert!(trees.existing().await.is_empty());
    }

    /// A probe that starts before a `/resume` finishes afterwards: its source
    /// names the session it probed with, so it must be discarded and retried.
    #[tokio::test]
    async fn a_rebind_during_discovery_never_installs_the_stale_session_prefix() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let probed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let handle = tokio::runtime::Handle::current();
        let probe_started = std::sync::Arc::clone(&started);
        let probe_release = std::sync::Arc::clone(&release);
        let probed_sessions = std::sync::Arc::clone(&probed);
        let mut trees = SessionWorktrees::discovering(repo.path(), state.path(), "s1");

        trees.probe_hook = Some(std::sync::Arc::new(move |session: &str| {
            probed_sessions
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(session.to_owned());

            // Hold the first probe until the test has switched sessions.
            if session == "s1" {
                probe_started.notify_one();
                handle.block_on(probe_release.notified());
            }
        }));

        let trees = std::sync::Arc::new(trees);
        let refreshing = {
            let trees = std::sync::Arc::clone(&trees);

            tokio::spawn(async move { trees.refresh_if_unavailable().await })
        };

        started.notified().await;
        trees.rebind("s2");
        release.notify_one();

        tokio::time::timeout(std::time::Duration::from_secs(10), refreshing)
            .await
            .expect("the probe finishes")
            .expect("the probe task succeeds");

        let worktree = trees.create(&AgentId::new("a1")).await.expect("created");

        assert_eq!(
            worktree.branch.as_deref(),
            Some("dx/s2/a1"),
            "the installed source names the session current when it is used: {worktree:?}"
        );
        assert_eq!(
            *probed.lock().unwrap_or_else(|poison| poison.into_inner()),
            vec!["s1".to_owned(), "s2".to_owned()],
            "the stale probe is discarded and the current session is probed"
        );
        assert!(
            super::git_output(repo.path(), &["branch", "--list", "dx/s1/a1"])
                .expect("branches")
                .is_empty(),
            "no branch is created under the session the probe started with"
        );
        assert!(
            super::git_output(repo.path(), &["branch", "--list", "dx/s2/a1"])
                .expect("branches")
                .contains("dx/s2/a1")
        );
    }

    #[tokio::test]
    async fn a_clean_repository_produces_a_worktree_on_its_own_branch() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let trees = GitWorktrees::discover(repo.path(), state.path(), "s1").expect("discovered");

        let worktree = trees.create(&AgentId::new("a1")).await.expect("created");

        assert!(worktree.path.exists());
        assert_eq!(worktree.branch.as_deref(), Some("dx/s1/a1"));
        assert!(worktree.base_commit.is_some());
        assert!(worktree.path.join("README.md").exists());
        assert!(worktree.inspect_command().starts_with("git -C "));

        // The branch really exists in the parent repository.
        let branches = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["branch", "--list", "dx/s1/a1"])
            .output()
            .expect("branches");

        assert!(String::from_utf8_lossy(&branches.stdout).contains("dx/s1/a1"));
    }

    #[tokio::test]
    async fn a_dirty_tree_refuses_and_names_the_paths() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");

        std::fs::write(repo.path().join("README.md"), "changed\n").expect("modify");
        std::fs::write(repo.path().join("new.txt"), "untracked\n").expect("write");
        build_output(repo.path());

        let trees = GitWorktrees::discover(repo.path(), state.path(), "s1").expect("discovered");
        let error = trees
            .create(&AgentId::new("a1"))
            .await
            .expect_err("refused");

        match error {
            WorktreeError::Dirty { paths } => {
                assert!(paths.contains("README.md"), "{paths}");
                assert!(paths.contains("new.txt"), "{paths}");
                assert!(
                    paths.contains("ignored paths are not copied either")
                        && paths.contains("target"),
                    "the refusal must report the ignored paths too: {paths}"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }

        // Nothing was stashed or committed on the parent's behalf.
        let status = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["status", "--porcelain"])
            .output()
            .expect("status");

        assert!(String::from_utf8_lossy(&status.stdout).contains("README.md"));
    }

    #[tokio::test]
    async fn git_defaults_cannot_hide_untracked_worktree_inputs() {
        let repo = repository();
        let state = tempfile::tempdir().unwrap();
        git(repo.path(), &["config", "status.showUntrackedFiles", "no"]);
        let untracked = repo.path().join("untracked.txt");
        std::fs::write(&untracked, "not included at HEAD").unwrap();
        build_output(repo.path());
        let trees = GitWorktrees::discover(repo.path(), state.path(), "s1").unwrap();
        let agent = AgentId::new("a1");

        assert!(matches!(trees.create(&agent).await,
        Err(WorktreeError::Dirty { paths }) if paths.contains("untracked.txt")));
        assert_eq!(std::fs::read_dir(state.path()).unwrap().count(), 0);
        assert!(
            super::git_output(repo.path(), &["branch", "--list", "dx/s1/a1"])
                .unwrap()
                .is_empty()
        );

        std::fs::remove_file(untracked).unwrap();
        let worktree = trees.create(&agent).await.unwrap();
        assert!(
            worktree
                .ignored_paths
                .iter()
                .any(|path| path.contains("target"))
        );
        assert!(!worktree.path.join("target").exists());
    }

    #[tokio::test]
    async fn ignored_paths_are_reported_without_blocking_the_spawn() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");

        build_output(repo.path());

        let trees = GitWorktrees::discover(repo.path(), state.path(), "s1").expect("discovered");
        let worktree = trees
            .create(&AgentId::new("a1"))
            .await
            .expect("ignored build output must not refuse an isolated spawn");

        assert!(
            worktree
                .ignored_paths
                .iter()
                .any(|path| path.contains("target")),
            "the parent's ignored paths have to be reported: {:?}",
            worktree.ignored_paths
        );
        assert!(worktree.path.exists());
        assert!(
            !worktree.path.join("target").exists(),
            "a worktree starts from HEAD and does not copy ignored files"
        );
    }

    #[tokio::test]
    async fn a_repository_without_a_commit_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");

        git(dir.path(), &["init", "--initial-branch=main"]);

        let state = tempfile::tempdir().expect("state");

        match GitWorktrees::discover(dir.path(), state.path(), "s1") {
            Err(WorktreeError::NotUsable(message)) => {
                assert!(message.contains("no commit"), "{message}");
                assert!(message.contains("isolation \"shared\""), "{message}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_plain_directory_is_refused_with_the_escape_hatch() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = tempfile::tempdir().expect("state");

        match GitWorktrees::discover(dir.path(), state.path(), "s1") {
            Err(WorktreeError::NotUsable(message)) => {
                assert!(message.contains("not inside a Git repository"), "{message}");
                assert!(message.contains("isolation \"shared\""), "{message}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_existing_worktree_path_is_not_reused() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let trees = GitWorktrees::discover(repo.path(), state.path(), "s1").expect("discovered");

        trees.create(&AgentId::new("a1")).await.expect("created");

        let error = trees
            .create(&AgentId::new("a1"))
            .await
            .expect_err("refused");

        assert!(error.to_string().contains("already exists"), "{error}");
        assert!(error.to_string().contains("git worktree remove"), "{error}");
    }

    #[tokio::test]
    async fn removing_a_worktree_leaves_the_parent_alone() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let trees = GitWorktrees::discover(repo.path(), state.path(), "s1").expect("discovered");

        let worktree = trees.create(&AgentId::new("a1")).await.expect("created");

        trees.remove(&worktree).await.expect("removed");

        assert!(!worktree.path.exists());
        assert!(repo.path().join("README.md").exists());
    }

    #[tokio::test]
    async fn a_worktree_child_can_write_without_touching_the_parent() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let trees = GitWorktrees::discover(repo.path(), state.path(), "s1").expect("discovered");
        let worktree = trees.create(&AgentId::new("a1")).await.expect("created");

        std::fs::write(worktree.path.join("new.txt"), "child work\n").expect("write");

        assert!(worktree.path.join("new.txt").exists());
        assert!(!repo.path().join("new.txt").exists(), "parent is untouched");
    }

    #[tokio::test]
    async fn each_child_gets_a_distinct_branch_and_path() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let trees = GitWorktrees::discover(repo.path(), state.path(), "s1").expect("discovered");

        let first = trees.create(&AgentId::new("a1")).await.expect("first");
        let second = trees.create(&AgentId::new("a2")).await.expect("second");

        assert_ne!(first.path, second.path);
        assert_ne!(first.branch, second.branch);
        assert_eq!(second.branch.as_deref(), Some("dx/s1/a2"));
    }

    #[tokio::test]
    async fn a_worktree_in_a_subdirectory_resolves_to_the_repository_root() {
        let repo = repository();
        let nested = repo.path().join("crates/deep");
        std::fs::create_dir_all(&nested).expect("nested");

        let state = tempfile::tempdir().expect("state");
        let trees = GitWorktrees::discover(&nested, state.path(), "s1").expect("discovered");

        assert_eq!(
            std::fs::canonicalize(trees.repo()).expect("canonical"),
            std::fs::canonicalize(repo.path()).expect("canonical")
        );
    }

    #[tokio::test]
    async fn a_new_id_avoids_preserved_worktrees_and_orphaned_branches() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let trees = GitWorktrees::discover(repo.path(), state.path(), "s1").expect("discovered");

        // An earlier run left a1's worktree, and a4's branch survived the user
        // removing its directory. Another session's branch is not this one's.
        trees.create(&AgentId::new("a1")).await.expect("a1");
        git(repo.path(), &["branch", "dx/s1/a4"]);
        git(repo.path(), &["branch", "dx/s2/a9"]);

        // A fresh process starts its registry at zero.
        let registry = dx_core::subagent::AgentRegistry::new(Default::default());
        let id = registry.allocate_after(&trees.existing().await);

        assert_eq!(id.as_str(), "a5");

        trees
            .create(&id)
            .await
            .expect("the new id has no worktree or branch yet");
    }

    // A swarm's integration worktree and landings. Every one of these tests
    // works on temp repositories: the user's checkout is observed, never
    // written.
    #[tokio::test]
    async fn an_integration_worktree_starts_from_head_on_its_own_branch() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let trees = GitWorktrees::discover(repo.path(), state.path(), "s1").expect("discovered");

        let integration = trees.integration("alpha").await.expect("created");

        assert_eq!(integration.branch.as_deref(), Some("dx/s1/swarm-alpha"));
        assert_eq!(
            integration.path,
            state.path().join("worktrees/s1/swarm-alpha")
        );
        assert_eq!(
            git_stdout(&integration.path, &["rev-parse", "HEAD"]),
            git_stdout(repo.path(), &["rev-parse", "HEAD"])
        );
        assert!(integration.path.join("README.md").exists());
        assert_eq!(
            git_stdout(repo.path(), &["log", "-1", "--format=%s"]),
            "initial"
        );
    }

    #[tokio::test]
    async fn a_dirty_root_refuses_integration_creation_and_a_created_one_is_returned_again() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let trees = GitWorktrees::discover(repo.path(), state.path(), "s1").expect("discovered");

        std::fs::write(repo.path().join("new.txt"), "untracked\n").expect("write");

        match trees.integration("alpha").await {
            Err(WorktreeError::Dirty { paths }) => assert!(paths.contains("new.txt"), "{paths}"),
            other => panic!("a dirty root must refuse the integration worktree: {other:?}"),
        }

        assert!(!state.path().join("worktrees/s1/swarm-alpha").exists());

        std::fs::remove_file(repo.path().join("new.txt")).expect("remove");

        let first = trees.integration("alpha").await.expect("created");

        std::fs::write(repo.path().join("README.md"), "dirty again\n").expect("write");

        let again = trees.integration("alpha").await.expect("idempotent");

        assert_eq!(
            again, first,
            "a second member joins the existing integration worktree without a clean root"
        );
    }

    #[tokio::test]
    async fn a_member_worktree_branches_from_the_integration_tip() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let trees = GitWorktrees::discover(repo.path(), state.path(), "s1").expect("discovered");
        let integration = trees.integration("alpha").await.expect("integration");

        // The repository moves on after the integration branch was cut. A member
        // still starts from the integration tip, not from the repository's HEAD.
        std::fs::write(repo.path().join("later.txt"), "later\n").expect("write");
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-m", "later"]);

        let member = trees
            .create_from(&AgentId::new("a1"), &integration)
            .await
            .expect("member");

        assert_eq!(
            git_stdout(&member.path, &["rev-parse", "HEAD"]),
            git_stdout(&integration.path, &["rev-parse", "HEAD"])
        );
        assert!(!member.path.join("later.txt").exists());
        assert_eq!(member.branch.as_deref(), Some("dx/s1/a1"));
        assert!(member.base_commit.is_some());
    }

    #[tokio::test]
    async fn a_successful_land_fast_forwards_the_integration_branch() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let (trees, integration, member) = swarm(repo.path(), state.path()).await;
        std::fs::write(member.path.join("member.txt"), "from w1\n").expect("write");
        std::fs::remove_file(member.path.join("README.md")).expect("remove");

        let landing = trees
            .land(&member, &integration, "@w1: add x")
            .await
            .expect("landed");

        let landed = git_stdout(&integration.path, &["rev-parse", "HEAD"]);

        assert_eq!(landed, git_stdout(&member.path, &["rev-parse", "HEAD"]));
        assert_eq!(landing.commit, landed);
        assert_eq!(
            git_stdout(&member.path, &["log", "-1", "--format=%s"]),
            "@w1: add x"
        );
        assert_eq!(landing.files_changed, 2);
        assert_eq!(landing.insertions, 1);
        assert_eq!(landing.deletions, 1);
        assert!(landing.stat.contains("member.txt"), "{}", landing.stat);
        assert!(integration.path.join("member.txt").exists());
        assert!(!integration.path.join("README.md").exists());
    }

    #[tokio::test]
    async fn a_successful_land_never_touches_the_user_checkout() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let (trees, integration, member) = swarm(repo.path(), state.path()).await;

        // User work of every kind: a stash entry, a staged change, and an
        // untracked file. None of it may move.
        std::fs::write(repo.path().join("README.md"), "user stash\n").expect("write");
        git(repo.path(), &["stash", "push", "-m", "user work"]);
        std::fs::write(repo.path().join("README.md"), "user staged\n").expect("write");
        git(repo.path(), &["add", "README.md"]);
        std::fs::write(repo.path().join("user.txt"), "untracked\n").expect("write");

        let before = checkout_snapshot(repo.path());

        assert!(
            before.contains("user work"),
            "the snapshot has to see the stash: {before}"
        );

        std::fs::write(member.path.join("member.txt"), "from w1\n").expect("write");

        trees
            .land(&member, &integration, "@w1: add x")
            .await
            .expect("landed");

        assert_eq!(checkout_snapshot(repo.path()), before);
    }

    #[tokio::test]
    async fn a_conflicting_land_aborts_the_rebase_and_leaves_both_branches_intact() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let (trees, integration, first) = swarm(repo.path(), state.path()).await;
        let second = trees
            .create_from(&AgentId::new("a2"), &integration)
            .await
            .expect("second member");

        std::fs::write(first.path.join("shared.txt"), "one\n").expect("write");
        trees
            .land(&first, &integration, "@w1: one")
            .await
            .expect("the first member lands");

        std::fs::write(second.path.join("shared.txt"), "two\n").expect("write");

        let member_head = git_stdout(&second.path, &["rev-parse", "HEAD"]);
        let integration_tip = git_stdout(&integration.path, &["rev-parse", "HEAD"]);
        let checkout = checkout_snapshot(repo.path());

        match trees.land(&second, &integration, "@w2: two").await {
            Err(LandError::Conflict { files }) => assert!(files.contains("shared.txt"), "{files}"),
            other => panic!("the clash has to be reported as a conflict: {other:?}"),
        }

        assert_eq!(
            git_stdout(&integration.path, &["rev-parse", "HEAD"]),
            integration_tip,
            "a conflicted landing leaves the integration branch where it was"
        );
        assert_eq!(
            git_stdout(&second.path, &["rev-parse", "HEAD~1"]),
            member_head,
            "the landing committed the member's work and the aborted rebase kept it there"
        );
        assert_eq!(
            git_stdout(&second.path, &["log", "-1", "--format=%s"]),
            "@w2: two"
        );
        assert_eq!(
            std::fs::read_to_string(second.path.join("shared.txt")).expect("read"),
            "two\n",
            "the member's own work is untouched"
        );
        assert!(!rebase_in_progress(&second.path), "the rebase was aborted");
        assert_eq!(git_stdout(&second.path, &["status", "--porcelain"]), "");
        assert_eq!(checkout_snapshot(repo.path()), checkout);
    }

    #[tokio::test]
    async fn a_dirty_integration_worktree_refuses_and_leaves_the_member_uncommitted() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let (trees, integration, member) = swarm(repo.path(), state.path()).await;
        std::fs::write(member.path.join("member.txt"), "from w1\n").expect("write");
        std::fs::write(integration.path.join("stray.txt"), "unlanded\n").expect("write");

        let member_head = git_stdout(&member.path, &["rev-parse", "HEAD"]);

        match trees.land(&member, &integration, "@w1: add x").await {
            Err(LandError::IntegrationDirty { paths }) => {
                assert!(paths.contains("stray.txt"), "{paths}");
            }
            other => panic!("a dirty integration worktree has to refuse: {other:?}"),
        }

        assert_eq!(
            git_stdout(&member.path, &["rev-parse", "HEAD"]),
            member_head,
            "the dirty check runs first, so nothing was committed"
        );
        assert!(
            git_stdout(&member.path, &["status", "--porcelain"]).contains("member.txt"),
            "the member's work is still there, uncommitted and unchanged"
        );
    }

    #[tokio::test]
    async fn a_member_branched_before_a_landing_rebases_onto_it_and_lands() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let (trees, integration, first) = swarm(repo.path(), state.path()).await;
        let second = trees
            .create_from(&AgentId::new("a2"), &integration)
            .await
            .expect("second member");

        std::fs::write(first.path.join("one.txt"), "one\n").expect("write");

        let landed = trees
            .land(&first, &integration, "@w1: one")
            .await
            .expect("the first member lands");

        std::fs::write(second.path.join("two.txt"), "two\n").expect("write");

        let landing = trees
            .land(&second, &integration, "@w2: two")
            .await
            .expect("the second member lands on top");

        assert_eq!(
            landing.commit,
            git_stdout(&second.path, &["rev-parse", "HEAD"])
        );
        assert_eq!(
            git_stdout(&integration.path, &["rev-parse", "HEAD"]),
            landing.commit
        );
        assert_eq!(
            git_stdout(&second.path, &["rev-parse", "HEAD~1"]),
            landed.commit,
            "the rebased member sits on top of the first landing"
        );
        assert!(integration.path.join("one.txt").exists());
        assert!(integration.path.join("two.txt").exists());
    }

    #[tokio::test]
    async fn landing_a_member_with_nothing_new_reports_nothing() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let (trees, integration, member) = swarm(repo.path(), state.path()).await;

        match trees.land(&member, &integration, "@w1: nothing").await {
            Err(LandError::Nothing) => {}
            other => panic!("an untouched member has nothing to land: {other:?}"),
        }

        std::fs::write(member.path.join("member.txt"), "from w1\n").expect("write");
        trees
            .land(&member, &integration, "@w1: add x")
            .await
            .expect("landed");

        match trees.land(&member, &integration, "@w1: add x").await {
            Err(LandError::Nothing) => {}
            other => panic!("a landed member has nothing left to land: {other:?}"),
        }
    }

    #[test]
    fn a_long_diff_stat_is_cut_on_a_character_boundary() {
        let short = "src/a.rs | 2 +\n";
        assert_eq!(bounded(short, 4_000), short);

        // Two lines of three-byte characters: a naive byte cut would split one.
        let long = "→→→\n".repeat(1_000);
        let cut = bounded(&long, 1_000);

        assert!(cut.len() <= 1_000 + 4, "{} bytes", cut.len());
        assert!(cut.ends_with('…'), "the cut is marked: {cut:?}");
        assert!(cut.starts_with("→→→\n"));
    }

    #[test]
    fn git_failures_keep_only_a_bounded_stderr_summary() {
        let stderr = format!("fatal: remote error: {}\n", "x".repeat(4_000));
        let trimmed = stderr.trim();
        let failure = GitCall {
            code: Some(128),
            stdout: String::new(),
            stderr: bounded(trimmed, super::GIT_ERROR_LIMIT),
        };

        let refused = failure.refused("git merge failed");

        assert!(
            refused.starts_with("git merge failed: fatal: remote error: "),
            "{refused}"
        );
        assert!(refused.len() <= "git merge failed: ".len() + 1_500 + "\n…".len());
        assert!(refused.ends_with('…'), "{refused}");
        assert!(git_error(stderr.as_bytes()).ends_with('…'));

        let silent = GitCall {
            code: Some(128),
            stdout: String::new(),
            stderr: String::new(),
        };
        assert_eq!(
            silent.refused("git merge failed"),
            "git merge failed (exit 128)"
        );

        let signalled = GitCall {
            code: None,
            stdout: String::new(),
            stderr: "  \n".to_owned(),
        };
        assert_eq!(
            signalled.refused("git merge failed"),
            "git merge failed (terminated by signal)"
        );
    }

    /// A landing only moves the branch it was started for. A worktree that was
    /// switched elsewhere is refused before anything is committed or merged.
    #[tokio::test]
    async fn a_landing_refuses_a_worktree_that_is_on_another_branch() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let (trees, integration, member) = swarm(repo.path(), state.path()).await;

        std::fs::write(member.path.join("member.txt"), "from w1\n").expect("write");
        git(&member.path, &["checkout", "--detach", "HEAD"]);

        let member_head = git_stdout(&member.path, &["rev-parse", "HEAD"]);

        match trees.land(&member, &integration, "@w1: add x").await {
            Err(LandError::Failed(message)) => {
                assert!(message.contains("dx/s1/a1"), "{message}");
                assert!(message.contains("HEAD"), "{message}");
            }
            other => panic!("a detached member worktree has to refuse: {other:?}"),
        }

        assert_eq!(
            git_stdout(&member.path, &["rev-parse", "HEAD"]),
            member_head,
            "nothing was committed on the wrong branch"
        );
        assert!(
            git_stdout(&member.path, &["status", "--porcelain"]).contains("member.txt"),
            "the refused landing did not commit the member's work either"
        );
        assert_eq!(
            git_stdout(&integration.path, &["log", "-1", "--format=%s"]),
            "initial",
            "the integration branch never moved"
        );
    }

    /// A rebase git refuses to start — a pre-rebase hook, a missing identity —
    /// leaves no state to abort, so the landing reports that instead of running a
    /// misleading abort.
    #[tokio::test]
    async fn a_rebase_that_refuses_to_start_reports_it_without_aborting() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let (trees, integration, member) = swarm(repo.path(), state.path()).await;

        std::fs::write(member.path.join("member.txt"), "from w1\n").expect("write");

        // The rebase has to have work to replay, or git reports the branch as up
        // to date and never starts it.
        std::fs::write(integration.path.join("integration.txt"), "landed\n").expect("write");
        git(&integration.path, &["add", "-A"]);
        git(&integration.path, &["commit", "-m", "integration work"]);

        // Worktrees share the repository's hooks, so the member's rebase runs
        // this one.
        let hooks = repo.path().join(".git/hooks");

        std::fs::create_dir_all(&hooks).expect("hooks dir");

        let hook = hooks.join("pre-rebase");

        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").expect("write hook");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
                .expect("chmod hook");
        }

        let before = git_stdout(&member.path, &["rev-parse", "HEAD"]);

        match trees.land(&member, &integration, "@w1: add x").await {
            Err(LandError::Failed(message)) => {
                assert!(message.contains("cannot rebase"), "{message}");
                assert!(
                    !message.contains("cannot abort"),
                    "nothing was in progress, so nothing was aborted: {message}"
                );
                assert!(
                    message.contains("not rewritten"),
                    "the member is told its branch is intact: {message}"
                );
            }
            other => panic!("a refused rebase has to be reported: {other:?}"),
        }

        assert_eq!(
            git_stdout(&member.path, &["rev-parse", "HEAD~1"]),
            before,
            "the landing's own commit is the only change to the member branch"
        );
        assert!(
            !rebase_in_progress(&member.path),
            "no rebase was left behind"
        );
        assert_eq!(
            git_stdout(&integration.path, &["log", "-1", "--format=%s"]),
            "integration work",
            "the integration branch did not move any further"
        );
    }

    /// The diff summary is cosmetic, so a landing that happened is reported even
    /// when the summary cannot be read.
    #[tokio::test]
    async fn a_landing_summary_that_cannot_be_read_keeps_the_commit() {
        let dir = tempfile::tempdir().expect("not a repository");
        let landing = super::describe_landing(dir.path(), "before", "0123456789abcdef").await;

        assert_eq!(landing.commit, "0123456789abcdef");
        assert_eq!(landing.files_changed, 0);
        assert_eq!(landing.insertions, 0);
        assert_eq!(landing.deletions, 0);
        assert!(landing.stat.is_empty(), "{:?}", landing.stat);
    }

    /// The integration worktree reports the parent's ignored paths whether this
    /// call created it or joined it, so two members of one swarm agree.
    #[tokio::test]
    async fn an_existing_integration_worktree_reports_the_parents_ignored_paths() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");

        build_output(repo.path());

        let trees = GitWorktrees::discover(repo.path(), state.path(), "s1").expect("discovered");
        let created = trees.integration("alpha").await.expect("created");
        let joined = trees.integration("alpha").await.expect("joined");

        assert!(
            created
                .ignored_paths
                .iter()
                .any(|path| path.contains("target")),
            "{:?}",
            created.ignored_paths
        );
        assert_eq!(joined, created, "joining reports the same worktree");
    }

    #[tokio::test]
    async fn existing_ignores_the_integration_worktree_and_branch() {
        let repo = repository();
        let state = tempfile::tempdir().expect("state");
        let (trees, integration, _member) = swarm(repo.path(), state.path()).await;

        let mut names = trees
            .existing()
            .await
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect::<Vec<_>>();

        names.sort();
        names.dedup();

        assert_eq!(
            names,
            ["a1"],
            "a swarm's {} is not a child id",
            integration.branch.as_deref().unwrap_or("branch")
        );
    }
}
