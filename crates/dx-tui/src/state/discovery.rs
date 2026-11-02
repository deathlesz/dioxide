use crate::bridge::{McpServerRow, McpSnapshot, ProjectFilesSnapshot, SkillView, SkillsSnapshot};

use super::{AppState, short_commit};

/// What startup discovery published: skills, project files, and MCP servers.
#[derive(Debug, Clone, Default)]
pub(crate) struct Discovery {
    /// Skills discovered by the driver when the session started.
    pub(crate) skills: Vec<SkillView>,
    pub(crate) skills_loaded: bool,
    /// A `/skill` argument typed before the driver published the catalog; the
    /// empty string is the bare listing. Replayed once the catalog arrives.
    pub(crate) skill_command_pending: Option<String>,
    /// Project files and directories offered after `@` in the composer.
    pub(crate) files: Vec<String>,
    pub(crate) files_loaded: bool,
    /// One row per configured MCP server, for `/mcp`; empty until startup
    /// settles.
    pub(crate) mcp: Vec<McpServerRow>,
    pub(crate) mcp_pending: bool,
}

impl AppState {
    /// Apply TUI-only skill state published by the driver.
    pub fn apply_skills(&mut self, snapshot: SkillsSnapshot) {
        self.discovery.skills = snapshot.skills;
        self.discovery.skills_loaded = snapshot.loaded;
    }

    pub fn skills_loaded(&self) -> bool {
        self.discovery.skills_loaded
    }

    /// Hold a `/skill` command until the driver publishes the skill catalog.
    ///
    /// The snapshot arrives after the first frame, so a command typed in
    /// between would otherwise report an empty catalog or an unknown name.
    pub fn defer_skill_command(&mut self, argument: &str) {
        self.discovery.skill_command_pending = Some(argument.to_owned());
        self.set_status("loading skills…".to_owned());
    }

    /// The `/skill` argument that waited for the catalog, once it has arrived.
    pub fn take_deferred_skill_command(&mut self) -> Option<String> {
        if !self.discovery.skills_loaded {
            return None;
        }

        self.discovery.skill_command_pending.take()
    }

    /// Apply the TUI-only project file index published by the driver.
    pub fn apply_files(&mut self, snapshot: ProjectFilesSnapshot) {
        self.discovery.files = snapshot.files;
        self.discovery.files_loaded = snapshot.loaded;

        // A late index must not reopen a popup the user dismissed; the next
        // edit will refresh it again.
        if !self.completions.dismissed {
            self.refresh_completions();
        }
    }

    pub fn files_loaded(&self) -> bool {
        self.discovery.files_loaded
    }

    /// The multi-line `/skill` report: name, description, source, and the
    /// short commit for skills dx installed.
    pub fn skill_report(&self) -> String {
        if self.discovery.skills.is_empty() {
            return "no skills installed".to_owned();
        }

        self.discovery
            .skills
            .iter()
            .map(|skill| match &skill.commit {
                Some(commit) => format!(
                    "{} — {} — {} — {}",
                    skill.name,
                    skill.description,
                    skill.source,
                    short_commit(commit)
                ),
                None => format!("{} — {} — {}", skill.name, skill.description, skill.source),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Apply the MCP startup state.
    ///
    /// The status line reports whichever discovery step is still pending, so a
    /// prompt is never queued behind a line that says "ready".
    pub fn apply_mcp(&mut self, snapshot: McpSnapshot) {
        match snapshot {
            McpSnapshot::Pending => {
                self.discovery.mcp_pending = true;
                self.discovery.mcp.clear();
                self.set_discovery_status();
            }
            McpSnapshot::Ready { servers } => {
                self.discovery.mcp_pending = false;
                self.discovery.mcp = servers;
                self.set_discovery_status();
            }
        }
    }

    /// Whether MCP startup has not settled yet.
    pub fn mcp_pending(&self) -> bool {
        self.discovery.mcp_pending
    }

    /// The `/mcp` report: server count, then one line per server.
    pub fn mcp_report(&self) -> String {
        if self.discovery.mcp.is_empty() {
            return "no MCP servers are configured".to_owned();
        }

        let tools = self
            .discovery
            .mcp
            .iter()
            .map(|server| server.tools.len())
            .sum::<usize>();

        let mut report = format!("{} server(s), {tools} tool(s)", self.discovery.mcp.len());

        // One aligned column keeps a long server name from pushing its state
        // out of line with the rest of the list.
        let width = self
            .discovery
            .mcp
            .iter()
            .map(|server| server.name.chars().count())
            .max()
            .unwrap_or_default();

        for server in &self.discovery.mcp {
            report.push_str(&format!("\n  {:<width$}  {}", server.name, server.state));

            if !server.tools.is_empty() {
                let shown = server.tools.iter().take(8).collect::<Vec<_>>();
                let mut tools = shown
                    .iter()
                    .map(|tool| tool.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");

                if server.tools.len() > shown.len() {
                    tools.push_str(&format!(
                        ", … and {} more",
                        server.tools.len() - shown.len()
                    ));
                }

                report.push_str(&format!("\n    {tools}"));
            }

            if !server.detail.is_empty() {
                report.push_str(&format!("\n    {}", server.detail));
            }
        }

        report
    }
}
