use crate::bridge::ModelRowExt;
use std::collections::HashSet;

use crate::bridge::{CatalogSnapshot, ContextSnapshot, ModelRow, Versioned};
use crate::edit::Editor;
use crate::fuzzy;

use super::{AppState, catalog_warning_entry};

/// The merged provider catalog and the picker that selects a row from it.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    /// The merged catalog, one row per (id, provider) pair.
    pub models: Vec<ModelRow>,
    /// Index of the highlighted row in [`AppState::picker_rows`].
    pub picker: Option<usize>,
    /// Fuzzy filter typed into the model picker.
    pub(crate) filter: Editor,
    /// The driver is still loading the catalog.
    pub(crate) pending: bool,
    /// The catalog fetch failed and has not been retried since.
    pub(crate) failed: bool,
    pub(crate) warning: Option<String>,
    /// Context window of the selected model, published by the driver.
    pub context_limit: Option<u64>,
    pub model_route: Option<&'static str>,
}

impl AppState {
    pub fn catalog_pending(&self) -> bool {
        self.catalog.pending
    }

    /// Apply the selected model's context window from the driver.
    pub fn apply_context(&mut self, snapshot: Versioned<ContextSnapshot>) {
        if let Some(snapshot) = self.session_gates.context.offer(snapshot) {
            self.set_context(snapshot);
        }
    }

    pub(super) fn set_context(&mut self, snapshot: ContextSnapshot) {
        self.catalog.context_limit = snapshot.limit;
        self.catalog.model_route = snapshot.route;
    }

    /// Apply TUI-only catalog state published by the driver.
    pub fn apply_catalog(&mut self, snapshot: CatalogSnapshot) {
        match snapshot {
            CatalogSnapshot::Pending => {
                self.set_models(Vec::new());
                self.catalog.pending = true;
                self.catalog.failed = false;
                self.catalog.warning = None;
                self.set_discovery_status();
            }
            CatalogSnapshot::Loaded { models } => {
                self.catalog.pending = false;
                self.catalog.failed = false;
                self.catalog.warning = None;
                self.set_models(models);
                self.set_discovery_status();
            }
            CatalogSnapshot::Failed { message } => {
                self.set_models(Vec::new());
                self.catalog.pending = false;
                self.catalog.failed = true;
                self.catalog.warning = Some(message.clone());
                self.transcript
                    .entries
                    .push(catalog_warning_entry(&message));
                self.set_discovery_status();
            }
        }

        // `/model ` completion rows follow the catalog without waiting for a
        // keystroke, but a dismissed popup must not reopen on its own.
        if !self.completions.dismissed {
            self.refresh_completions_after_catalog();
        }
        self.sync_onboarding_models();
    }

    /// Replace the model list used by the picker, preserving the selection.
    ///
    /// Keep only genuine catalog rows, deduplicated by exact (ID, provider).
    pub fn set_models(&mut self, mut models: Vec<ModelRow>) {
        let selected = self.selected_model();
        let mut seen = HashSet::new();
        models.retain(|model| seen.insert((model.id.clone(), model.provider.clone())));
        self.catalog.models = models;

        if self.catalog.picker.is_some() {
            // The filter is re-applied to the new catalog; keep the highlighted
            // row when it survived, otherwise start again at the top row.
            let rows = self.picker_rows();
            let preserved = selected.and_then(|row| {
                rows.iter()
                    .position(|&index| self.catalog.models[index] == row)
            });

            self.catalog.picker = Some(preserved.unwrap_or(0));
        }
    }

    /// The catalog row for `id`, preferring the active route when the same id
    /// is offered by more than one provider.
    pub fn model_row(&self, id: &str) -> Option<&ModelRow> {
        self.catalog
            .models
            .iter()
            .find(|model| {
                model.id == id
                    && self
                        .catalog
                        .model_route
                        .is_some_and(|route| model.provider.as_deref() == Some(route))
            })
            .or_else(|| self.catalog.models.iter().find(|model| model.id == id))
    }

    /// Friendly model label for display; unknown ids fall back to the slug.
    pub fn model_display_name(&self, id: &str) -> String {
        self.model_row(id)
            .map(|model| model.display_name().to_owned())
            .unwrap_or_else(|| id.to_owned())
    }

    /// Model rows matching the typed filter, best match first.
    ///
    /// The filter matches the friendly model name, the id, and the provider's
    /// id and label, so `/model opencode` narrows to the Go catalog. The sort is stable and empty filters score
    /// every model equally, so the catalog order survives until the user types.
    pub fn picker_rows(&self) -> Vec<usize> {
        let mut rows = self
            .catalog
            .models
            .iter()
            .enumerate()
            .filter_map(|(index, model)| {
                Some((
                    fuzzy::score(self.catalog.filter.as_str(), &model.filter_text())?,
                    index,
                ))
            })
            .collect::<Vec<_>>();

        rows.sort_by(|(left, _), (right, _)| right.cmp(left));
        rows.into_iter().map(|(_, index)| index).collect()
    }

    /// Text shown on the model picker's filter line.
    pub fn picker_filter(&self) -> &str {
        self.catalog.filter.as_str()
    }

    /// Edit the model filter. Any edit restarts the selection at the top row.
    pub fn picker_push_char(&mut self, character: char) {
        self.catalog.filter.insert(character);
        self.catalog.picker = Some(0);
    }

    pub fn selected_model(&self) -> Option<ModelRow> {
        let rows = self.picker_rows();
        let index = *rows.get(self.catalog.picker?)?;

        self.catalog.models.get(index).cloned()
    }

    /// Close the model picker and forget its filter.
    pub fn close_picker(&mut self) {
        self.catalog.picker = None;
        self.catalog.filter.clear();
    }
}
