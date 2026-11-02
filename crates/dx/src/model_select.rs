//! The single authority for typed model and provider selection.
//!
//! Two kinds of name arrive here from outside the app: the model pin a session
//! stores and records (`route:model-id`), and the provider name a user types at
//! `/login` or `/logout`. They are accepted differently on purpose. A pin is
//! persisted in the session settings and replayed on resume, so it accepts only
//! canonical route ids. A typed provider name is trimmed, matched
//! case-insensitively, and accepts the aliases in [`dx_core::route`], which
//! the terminal frontend also resolves through, so the table has one owner.

use std::collections::BTreeMap;

use dx_core::ModelInfo;
use dx_core::context::resolve_output_budget;
use dx_core::provider::{ReasoningEffort, ReasoningProfile};

use crate::config::{ModelReasoningSection, Settings, ThinkingLevelMapping};
use crate::providers::Route;

/// The billing route a user-named provider resolves to, or `None` for a name
/// this build does not know.
pub fn route(provider: &str) -> Option<Route> {
    dx_core::route::resolve(provider).and_then(Route::from_id)
}

/// The route a stored API key belongs to, or `None` for an unknown name and for
/// a subscription route, which signs in instead of holding a key.
pub fn credential_route(provider: &str) -> Option<Route> {
    route(provider).filter(|route| route.stores_api_key())
}

/// The limits every model profile in a session is resolved against.
#[derive(Debug, Clone, Copy)]
pub struct ModelLimits<'a> {
    /// `agent.context_limit`, when a window is pinned.
    pub context_limit_override: Option<u64>,
    /// The window used when neither an override nor the catalog supplies one.
    pub context_limit_fallback: u64,
    /// `agent.max_output_tokens`, when a budget is pinned.
    pub max_output_tokens: Option<u32>,
    /// Configured per-model reasoning overrides.
    pub reasoning_models: &'a BTreeMap<String, ModelReasoningSection>,
}

impl<'a> ModelLimits<'a> {
    pub fn of(settings: &'a Settings) -> Self {
        Self {
            context_limit_override: settings.context_limit,
            context_limit_fallback: settings.context_limit_fallback,
            max_output_tokens: settings.max_output_tokens,
            reasoning_models: &settings.reasoning_models,
        }
    }
}

/// What one pin actually runs with on its own route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    pub route: Route,
    pub model: String,
    pub context_limit: u64,
    pub max_output_tokens: u32,
    pub supports_images: Option<bool>,
    pub supports_reasoning: Option<bool>,
    pub reasoning_profile: ReasoningProfile,
}

/// One exact model id and the billing route that serves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPin {
    pub route: Route,
    pub model: String,
}

impl ModelPin {
    /// Parse a `route:model-id` pin.
    ///
    /// Only canonical route ids are accepted. Unlike a typed provider name, a
    /// pin is written to the session settings and the journal, so an alias must
    /// never reach storage.
    pub fn parse(pin: &str) -> Result<Self, String> {
        let (provider, model) = pin
            .split_once(':')
            .ok_or("expected a model pin in route:model-id form")?;
        Self::from_pair(provider, model)
    }

    pub fn from_pair(provider: &str, model: &str) -> Result<Self, String> {
        let route = Route::from_id(provider).ok_or_else(|| {
            format!(
                "unsupported billing route `{provider}`; use openrouter, opencode-go, chatgpt, or \
                 google in route:model-id form"
            )
        })?;
        if model.trim().is_empty() {
            return Err("the model id must not be empty; use route:model-id".into());
        }

        Ok(Self {
            route,
            // A model-authored pin can carry padding; the catalog compares ids
            // exactly, so normalize here instead of silently missing the row.
            model: model.trim().to_owned(),
        })
    }

    /// The pin a saved session restores: a stored provider wins, and a session
    /// without one falls back to the pin its model string carries.
    pub fn saved(provider: Option<&str>, model: Option<&str>) -> Result<Self, String> {
        let model = model.ok_or("the session has no saved model pin")?;
        match provider {
            Some(provider) => Self::from_pair(provider, model),
            None => Self::parse(model),
        }
    }

    /// The catalog row for exactly this pin, or `None` when the catalog lists no
    /// such model on that route.
    pub fn catalog_row<'a>(&self, models: &'a [ModelInfo]) -> Option<&'a ModelInfo> {
        models
            .iter()
            .find(|row| row.provider.as_deref() == Some(self.route.id()) && row.id == self.model)
    }

    /// Resolve what this pin runs with on the route it names.
    ///
    /// Only the exact `(route, model)` row supplies the window, the budget, and
    /// the capabilities: a pin the catalog does not list keeps the fallback
    /// window and an unknown profile rather than borrowing another route's row.
    /// The levels follow the same precedence the picker uses: the row's profile,
    /// then the default derived from `supports_reasoning`, then any configured
    /// per-model map.
    pub fn resolve(
        &self,
        catalog: &[ModelInfo],
        limits: ModelLimits<'_>,
    ) -> Result<ResolvedModel, String> {
        let row = self.catalog_row(catalog);
        let catalog_limit = row
            .and_then(|row| row.context_length)
            .filter(|limit| *limit > 0);
        let context_limit = match (limits.context_limit_override, catalog_limit) {
            (Some(explicit), Some(catalog)) => {
                if explicit != catalog {
                    tracing::warn!(
                        target: "dx::compose",
                        "agent.context_limit = {explicit} overrides the catalog context length \
                         {catalog} for {}",
                        self.model
                    );
                }

                explicit
            }
            (Some(explicit), None) => explicit,
            (None, Some(catalog)) => catalog,
            (None, None) => limits.context_limit_fallback.max(1),
        };
        let max_output_tokens = resolve_output_budget(
            limits.max_output_tokens,
            context_limit,
            row.and_then(|row| row.max_output_tokens),
        )?;

        Ok(ResolvedModel {
            route: self.route,
            model: self.model.clone(),
            context_limit,
            max_output_tokens,
            supports_images: row.and_then(|row| row.supports_images),
            supports_reasoning: row.and_then(|row| row.supports_reasoning),
            reasoning_profile: reasoning_profile(
                row.map(std::slice::from_ref).unwrap_or_default(),
                limits.reasoning_models,
                &self.model,
            ),
        })
    }
}

/// The levels one model offers.
///
/// Precedence: the model's catalog profile, then the default derived from
/// `supports_reasoning`, finally narrowed or extended by the configured
/// per-model map. `catalog` holds only the rows of the model's own route, so a
/// duplicated id on another route cannot supply levels here.
pub fn reasoning_profile(
    catalog: &[ModelInfo],
    configured: &BTreeMap<String, ModelReasoningSection>,
    model: &str,
) -> ReasoningProfile {
    let info = catalog.iter().find(|row| row.id == model).cloned();
    let profile = match info.as_ref().and_then(|info| info.reasoning.clone()) {
        Some(profile) => profile,
        None => {
            ReasoningProfile::from_support(info.as_ref().and_then(|info| info.supports_reasoning))
        }
    };

    let Some(section) = configured_section(configured, model) else {
        return profile;
    };

    let mut profile = profile;

    for (level, mapping) in &section.thinking_level_map {
        let Some(effort) = ReasoningEffort::parse(level) else {
            continue;
        };

        profile = match mapping {
            ThinkingLevelMapping::Value(value) => profile.with_mapped(effort, Some(value.clone())),
            ThinkingLevelMapping::Unsupported(_) => profile.with_mapped(effort, None),
        };
    }

    profile
}

/// Look up a configured section by exact id or bare model name.
fn configured_section(
    configured: &BTreeMap<String, ModelReasoningSection>,
    model: &str,
) -> Option<ModelReasoningSection> {
    if let Some(section) = configured.get(model) {
        return Some(section.clone());
    }

    let tail = model.rsplit('/').next().unwrap_or(model);

    configured
        .iter()
        .find(|(id, _)| id.rsplit('/').next() == Some(tail))
        .map(|(_, section)| section.clone())
}

impl std::fmt::Display for ModelPin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.route.id(), self.model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_provider_names_resolve_through_the_alias_table() {
        for (typed, expected) in [
            ("openrouter", Some(Route::OpenRouter)),
            ("  OpenRouter  ", Some(Route::OpenRouter)),
            ("opencode-go", Some(Route::OpencodeGo)),
            ("OPENCODE-GO", Some(Route::OpencodeGo)),
            ("opencode", Some(Route::OpencodeGo)),
            ("opencode_go", Some(Route::OpencodeGo)),
            ("OpenCode_Go", Some(Route::OpencodeGo)),
            ("google", Some(Route::Google)),
            ("Google ", Some(Route::Google)),
            ("chatgpt", Some(Route::ChatGpt)),
            ("ChatGPT", Some(Route::ChatGpt)),
            ("gemini", None),
            ("openai", None),
            ("opencode go", None),
            ("", None),
            ("   ", None),
        ] {
            assert_eq!(route(typed), expected, "{typed:?}");
        }
    }

    #[test]
    fn only_key_routes_accept_a_stored_credential() {
        for (typed, expected) in [
            ("openrouter", Some(Route::OpenRouter)),
            ("opencode", Some(Route::OpencodeGo)),
            (" google ", Some(Route::Google)),
            ("chatgpt", None),
            ("ChatGPT", None),
            ("gemini", None),
        ] {
            assert_eq!(credential_route(typed), expected, "{typed:?}");
        }
    }

    #[test]
    fn selections_require_canonical_routes_and_keep_raw_ids() {
        for invalid in [
            "bare",
            "",
            "openrouter: ",
            "openai:model",
            "other:model",
            "opencode:model",
            "opencode_go:model",
            "gemini:model",
            " openrouter:model",
        ] {
            assert!(ModelPin::parse(invalid).is_err(), "{invalid}");
        }

        let error = ModelPin::parse("gemini:model").expect_err("unknown route");

        assert!(error.contains("google"), "{error}");

        let pin = ModelPin::parse("google:gemini-3-flash").expect("google pin");
        assert_eq!(pin.route, Route::Google);
        assert_eq!(pin.model, "gemini-3-flash");
        assert_eq!(pin.to_string(), "google:gemini-3-flash");

        let pin = ModelPin::parse("openrouter:vendor/model:free").unwrap();
        assert_eq!(pin.model, "vendor/model:free");
        assert_eq!(pin.route, Route::OpenRouter);
        let pin = ModelPin::saved(Some("opencode-go"), Some("chatgpt:model")).unwrap();
        assert_eq!(pin.model, "chatgpt:model");
        assert_eq!(pin.route, Route::OpencodeGo);
        assert!(ModelPin::saved(None, None).is_err());
        assert!(ModelPin::saved(None, Some("bare")).is_err());
    }
}
