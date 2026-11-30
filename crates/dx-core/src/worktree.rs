//! Git worktree creation for isolated child agents.
//!
//! Core defines the interface only. The real implementation lives in the
//! composition root (`dx`) because it shells out to Git, and core deliberately
//! spawns no processes.

use std::path::PathBuf;

use async_trait::async_trait;

use crate::subagent::{AgentId, Worktree};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorktreeError {
    /// The project is not inside a Git repository with a usable `HEAD`.
    #[error("{0}")]
    NotUsable(String),

    /// The parent tree has local changes, so a worktree from `HEAD` would not
    /// contain them.
    ///
    /// This is an error rather than a question: coding mode is autonomous and
    /// has no approval surface to ask through.
    #[error(
        "the working tree has local changes that a worktree started from HEAD would not contain: \
         {paths}. Commit, stash, or discard them first, or run this agent with isolation \"shared\""
    )]
    Dirty { paths: String },

    #[error("cannot create a worktree: {0}")]
    Failed(String),
}

/// What one landing added to a swarm's integration branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landing {
    /// Commit the integration branch points at after the landing.
    pub commit: String,
    pub files_changed: usize,
    pub insertions: usize,
    pub deletions: usize,
    /// `git diff --stat` text for the landed range, bounded in size.
    pub stat: String,
}

/// Why a member's work could not be landed on the integration branch.
///
/// Every variant except [`LandError::Failed`] leaves both branches exactly as
/// they were, so the member can retry without losing a commit.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LandError {
    #[error("nothing to land: the member branch has no changes beyond the integration branch")]
    Nothing,

    #[error("the integration worktree has uncommitted changes; land refused: {paths}")]
    IntegrationDirty { paths: String },

    #[error(
        "rebase onto the integration branch conflicted in: {files}. The rebase was aborted; your \
         branch is unchanged. Resolve by editing these files to fit the integration branch, then \
         land again"
    )]
    Conflict { files: String },

    #[error("cannot land: {0}")]
    Failed(String),
}

/// Creates and removes the Git worktrees isolated children run in.
#[async_trait]
pub trait Worktrees: Send + Sync {
    /// Create one worktree for `agent`, based on the repository's `HEAD`.
    async fn create(&self, agent: &AgentId) -> Result<Worktree, WorktreeError>;

    /// Create, or return, the swarm's integration worktree.
    ///
    /// `<state>/worktrees/<session>/swarm-<name>` on branch
    /// `dx/<session>/swarm-<name>`, based on the repository's `HEAD`. The
    /// clean-tree rule applies the first time; afterwards the existing worktree
    /// is returned untouched, so a later member can join an integration branch
    /// that already holds work.
    async fn integration(&self, _swarm: &str) -> Result<Worktree, WorktreeError> {
        Err(WorktreeError::NotUsable(
            "swarm integration worktrees are unavailable in this session; run the swarm with \
             isolation \"shared\" or start dx from a Git repository"
                .to_owned(),
        ))
    }

    /// Create a member worktree branched from `base`'s tip instead of `HEAD`.
    ///
    /// The base is a committed branch, so the parent's uncommitted work is
    /// irrelevant here and no clean-tree check runs; a path left by a previous
    /// run is still refused.
    async fn create_from(
        &self,
        _agent: &AgentId,
        _base: &Worktree,
    ) -> Result<Worktree, WorktreeError> {
        Err(WorktreeError::NotUsable(
            "swarm member worktrees are unavailable in this session; run the swarm with isolation \
             \"shared\" or start dx from a Git repository"
                .to_owned(),
        ))
    }

    /// Land a member's work on the integration branch.
    ///
    /// Commits what the member's worktree holds, rebases it onto the integration
    /// tip, and fast-forwards the integration branch to it. The user's checkout
    /// is never touched.
    async fn land(
        &self,
        _member: &Worktree,
        _integration: &Worktree,
        _message: &str,
    ) -> Result<Landing, LandError> {
        Err(LandError::Failed(
            "swarm landings are unavailable in this session; run the swarm with isolation \"shared\" \
             or start dx from a Git repository"
                .to_owned(),
        ))
    }

    /// Agent ids this source already holds a worktree or branch for.
    ///
    /// Preserved worktrees outlive the registry that allocated their ids, so a
    /// new child must be given an id none of them uses. A source with no durable
    /// state has none. A swarm's integration worktree shares this layout but is
    /// not a child, so it is never reported here.
    async fn existing(&self) -> Vec<AgentId> {
        Vec::new()
    }

    /// Remove a worktree dx created.
    ///
    /// Only called when the user discards work, which dx never does on its
    /// own; it exists so a future command can, not because the agent loop needs
    /// it.
    async fn remove(&self, worktree: &Worktree) -> Result<(), WorktreeError>;
}

/// Worktree source used when isolation is disabled or unavailable.
///
/// Every request fails with an actionable error rather than silently falling
/// back to a shared tree: an isolated child that quietly ran in the parent's
/// working directory would be the exact corruption isolation exists to prevent.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoWorktrees;

#[async_trait]
impl Worktrees for NoWorktrees {
    async fn create(&self, _agent: &AgentId) -> Result<Worktree, WorktreeError> {
        Err(WorktreeError::NotUsable(
            "worktrees are unavailable in this session; run the agent with isolation \
             \"shared\" or start dx from a Git repository"
                .to_owned(),
        ))
    }

    async fn remove(&self, _worktree: &Worktree) -> Result<(), WorktreeError> {
        Ok(())
    }
}

/// Where a session keeps the worktrees it created.
///
/// Deliberately under the state directory, not the project: a worktree inside the
/// project would be visible to its own build and to a project-wide walk.
pub fn session_root(state_root: &std::path::Path, session: &str) -> PathBuf {
    state_root.join("worktrees").join(session)
}

#[cfg(test)]
mod tests {
    use super::{LandError, NoWorktrees, WorktreeError, Worktrees, session_root};
    use crate::subagent::{AgentId, Worktree};

    #[tokio::test]
    async fn a_missing_worktree_source_fails_instead_of_sharing_the_tree() {
        let error = NoWorktrees
            .create(&AgentId::new("a1"))
            .await
            .expect_err("refused");

        match error {
            WorktreeError::NotUsable(message) => {
                assert!(message.contains("isolation \"shared\""), "{message}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_missing_worktree_source_removes_nothing_and_succeeds() {
        let directory = tempfile::tempdir().expect("temp dir");
        let worktree = Worktree {
            path: directory.path().to_path_buf(),
            branch: Some("dx/agent-a1".to_owned()),
            base_commit: Some("0f1e2d3".to_owned()),
            ignored_paths: Vec::new(),
        };

        NoWorktrees
            .remove(&worktree)
            .await
            .expect("no worktree to remove");

        assert!(
            directory.path().exists(),
            "a source holding no worktrees deletes nothing"
        );
    }

    #[tokio::test]
    async fn a_source_without_git_refuses_integration_work_and_landing() {
        let directory = tempfile::tempdir().expect("temp dir");
        let worktree = Worktree {
            path: directory.path().to_path_buf(),
            branch: None,
            base_commit: None,
            ignored_paths: Vec::new(),
        };

        let integration = NoWorktrees.integration("alpha").await.expect_err("refused");
        assert!(
            matches!(integration, WorktreeError::NotUsable(_)),
            "an unavailable source cannot host a swarm: {integration:?}"
        );

        let member = NoWorktrees
            .create_from(&AgentId::new("a1"), &worktree)
            .await
            .expect_err("refused");
        assert!(matches!(member, WorktreeError::NotUsable(_)), "{member:?}");

        let landed = NoWorktrees
            .land(&worktree, &worktree, "@a1: work")
            .await
            .expect_err("refused");
        assert!(
            matches!(landed, LandError::Failed(ref message) if message.contains("unavailable")),
            "{landed:?}"
        );
    }

    #[test]
    fn a_dirty_tree_error_names_the_paths_and_the_escape_hatch() {
        let error = WorktreeError::Dirty {
            paths: "crates/dx/src/agent.rs".to_owned(),
        };

        let text = error.to_string();

        assert!(text.contains("crates/dx/src/agent.rs"));
        assert!(text.contains("isolation \"shared\""));
        assert!(text.contains("Commit, stash, or discard"));
    }

    #[test]
    fn worktrees_live_under_the_state_directory_not_the_project() {
        let root = session_root(std::path::Path::new("/state/dx"), "s1");

        assert_eq!(root, std::path::Path::new("/state/dx/worktrees/s1"));
    }
}
