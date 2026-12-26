use std::collections::HashMap;

use crate::bridge::{McpServerRow, McpSnapshot, ProjectFilesSnapshot, SkillView, SkillsSnapshot};
use crate::edit::Editor;
use crate::state::ViewKey;
use dx_session::runtime::SkillDelivery;

use super::AppState;

/// The skill catalog last published for one target.
#[derive(Debug, Clone, Default)]
pub(crate) struct TargetSkills {
    pub(crate) skills: Vec<SkillView>,
    pub(crate) loaded: bool,
    pub(crate) generation: u64,
}

/// A `/skill:<name>` command typed before the driver published its target's
/// catalog, bound to the view and target that submitted it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeferredSkillCommand {
    pub(crate) text: String,
    pub(crate) delivery: SkillDelivery,
    pub(crate) target: Option<String>,
    pub(crate) epoch: u64,
    pub(crate) view: ViewKey,
    pub(crate) generation: u64,
    /// The composer draft displaced by this deferred command, restored when the
    /// replay is rejected while the same view and epoch remain current.
    pub(crate) draft: Editor,
}

/// What startup discovery published: skills, project files, and MCP servers.
#[derive(Debug, Clone, Default)]
pub(crate) struct Discovery {
    /// Skills discovered by the driver for the current target below.
    pub(crate) skills: Vec<SkillView>,
    pub(crate) skills_loaded: bool,
    /// The agent id the current catalog belongs to; `None` is the root session.
    pub(crate) skill_target: Option<String>,
    /// Newest catalog generation applied for the current target.
    pub(crate) skill_generation: u64,
    /// Session epoch the cached catalogs belong to.
    epoch: u64,
    /// Catalogs kept per target so switching views never reinterprets a stale
    /// snapshot as another member's skills.
    catalogs: HashMap<Option<String>, TargetSkills>,
    /// A target-bound `/skill:<name>` command waiting for its catalog.
    pub(crate) skill_command_pending: Option<DeferredSkillCommand>,
    /// Project files and directories offered after `@` in the composer.
    pub(crate) files: Vec<String>,
    pub(crate) files_loaded: bool,
    /// One row per configured MCP server, for `/mcp`; empty until startup
    /// settles.
    pub(crate) mcp: Vec<McpServerRow>,
    pub(crate) mcp_pending: bool,
}

impl AppState {
    fn sync_skill_epoch(&mut self) {
        let epoch = self.session_epoch;
        if self.discovery.epoch == epoch {
            return;
        }
        self.discovery.epoch = epoch;
        self.discovery.catalogs.clear();
        self.discovery.skill_command_pending = None;
        let target = self.view_key().agent;
        self.discovery.skill_target = target;
        self.discovery.skills.clear();
        self.discovery.skills_loaded = false;
        self.discovery.skill_generation = 0;
    }

    /// Keep the palette selection on the same logical row across a catalog
    /// change, or clear it when that row disappeared.
    fn preserve_palette_selection(&mut self, previous: Option<crate::commands::PaletteRowId>) {
        if !self.help {
            return;
        }
        if let Some(previous) = previous {
            let rows = crate::commands::palette_row_ids(self, self.palette_filter.as_str());
            if let Some(position) = rows.iter().position(|row| row.matches_selection(&previous)) {
                self.palette_index = position;
                self.palette_selection_missing = false;
            } else {
                self.palette_index = 0;
                self.palette_selection_missing = true;
            }
        } else if !self.palette_selection_missing {
            self.palette_index = 0;
        }
        self.invalidate_palette();
    }

    /// Switch the visible skill catalog to the target of the current view,
    /// restoring its cached catalog until a fresh snapshot arrives.
    pub(crate) fn sync_skill_target(&mut self, target: Option<String>) {
        let previous_palette = self
            .help
            .then(|| crate::commands::palette_selected_row(self))
            .flatten();
        self.sync_skill_epoch();
        let target = target.filter(|target| !target.is_empty());
        let cached = self
            .discovery
            .catalogs
            .get(&target)
            .cloned()
            .unwrap_or_default();
        let changed = self.discovery.skill_target != target
            || self.discovery.skills_loaded != cached.loaded
            || self.discovery.skills != cached.skills
            || self.discovery.skill_generation != cached.generation;
        self.discovery.skill_target = target;
        self.discovery.skills = cached.skills;
        self.discovery.skills_loaded = cached.loaded;
        self.discovery.skill_generation = cached.generation;

        if changed {
            if self.help {
                self.preserve_palette_selection(previous_palette);
            }
            if self.discovery.skills_loaded && !self.completions.dismissed {
                self.refresh_completions_after_catalog();
            }
        }
    }

    /// Clear every cached skill catalog and pending deferred command for one
    /// session epoch. Called immediately when the session epoch advances so a
    /// late watch update can never be applied to the new session.
    pub(crate) fn reset_skill_catalogs(&mut self, epoch: u64) {
        let previous_palette = self
            .help
            .then(|| crate::commands::palette_selected_row(self))
            .flatten();
        self.discovery.epoch = epoch;
        self.discovery.catalogs.clear();
        self.discovery.skill_command_pending = None;
        self.discovery.skill_target = self.view_key().agent;
        self.discovery.skills.clear();
        self.discovery.skills_loaded = false;
        self.discovery.skill_generation = 0;

        if self.help {
            self.preserve_palette_selection(previous_palette);
        }
        if !self.completions.dismissed {
            self.refresh_completions();
        }
    }

    /// Apply TUI-only skill state published by the driver.
    ///
    /// Snapshots carry the session epoch and are stored per target and ordered
    /// by their request generation. A stale epoch or generation is rejected; a
    /// snapshot for another target only updates its cache.
    pub fn apply_skills(&mut self, snapshot: SkillsSnapshot) {
        if snapshot.epoch != self.session_epoch {
            return;
        }
        self.sync_skill_epoch();
        let entry = self
            .discovery
            .catalogs
            .entry(snapshot.target.clone())
            .or_default();
        if snapshot.generation < entry.generation {
            return;
        }

        entry.generation = entry.generation.max(snapshot.generation);
        entry.loaded = snapshot.loaded;
        entry.skills = snapshot.skills;
        let cached = entry.clone();

        if snapshot.target != self.discovery.skill_target {
            return;
        }

        let changed =
            self.discovery.skills_loaded != cached.loaded || self.discovery.skills != cached.skills;
        let previous_palette = if changed && self.help {
            crate::commands::palette_selected_row(self)
        } else {
            None
        };
        self.discovery.skills = cached.skills;
        self.discovery.skills_loaded = cached.loaded;
        self.discovery.skill_generation = cached.generation;

        if changed {
            if self.help {
                self.preserve_palette_selection(previous_palette);
            }
            if self.discovery.skills_loaded && !self.completions.dismissed {
                self.refresh_completions_after_catalog();
            }
        }
    }

    pub fn skills_loaded(&self) -> bool {
        self.discovery.skills_loaded
    }

    /// The catalog last published for one target.
    pub(crate) fn skills_for_target(&self, target: Option<&str>) -> &[SkillView] {
        if target == self.discovery.skill_target.as_deref() {
            return &self.discovery.skills;
        }

        self.discovery
            .catalogs
            .get(&target.map(str::to_owned))
            .map_or(&[], |catalog| catalog.skills.as_slice())
    }

    /// Hold a `/skill:<name>` command until the driver publishes the catalog
    /// for the target view captured now.
    pub fn defer_skill_command(&mut self, text: &str, delivery: SkillDelivery) {
        self.sync_skill_epoch();
        let view = self.view_key();
        let target = view.agent.clone();
        let name = target
            .as_ref()
            .and_then(|id| {
                self.agents
                    .views
                    .iter()
                    .find(|agent| agent.id == *id)
                    .and_then(|agent| agent.name.clone())
            })
            .unwrap_or_else(|| target.clone().unwrap_or_default());
        let status = match target {
            Some(ref _target) if !name.is_empty() => format!("loading skills for @{name}…"),
            _ => "loading skills…".to_owned(),
        };
        self.discovery.skill_command_pending = Some(DeferredSkillCommand {
            text: text.to_owned(),
            delivery,
            target,
            epoch: view.epoch,
            view,
            generation: self.discovery.skill_generation,
            draft: self.input_editor().clone(),
        });
        self.set_status(status);
    }

    /// The target-bound `/skill:<name>` command that waited for its catalog,
    /// once that target's catalog arrived in the current session.
    pub(crate) fn take_deferred_skill_command(&mut self) -> Option<DeferredSkillCommand> {
        let pending = self.discovery.skill_command_pending.as_ref()?;
        if pending.epoch != self.session_epoch {
            self.discovery.skill_command_pending = None;

            return None;
        }
        let loaded = self
            .discovery
            .catalogs
            .get(&pending.target)
            .is_some_and(|catalog| catalog.loaded && catalog.generation >= pending.generation);
        if !loaded {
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
}
