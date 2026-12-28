//! Protocol-neutral session configuration options and their schema mappings.

use agent_client_protocol::v1::schema as v1;
use agent_client_protocol::v2::schema as v2;
use dx_core::policy::Mode;
use dx_core::provider::ReasoningEffort;
use dx_session::providers::Route;
use dx_session::runtime::requests::CatalogModel;

use crate::protocol::Version;

pub(crate) const MODE_OPTION_ID: &str = "mode";
pub(crate) const MODEL_OPTION_ID: &str = "model";
pub(crate) const REASONING_OPTION_ID: &str = "reasoning_effort";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigChoice {
    pub value: String,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigCategory {
    Mode,
    Model,
    ThoughtLevel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigOption {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub category: ConfigCategory,
    pub current: String,
    pub choices: Vec<ConfigChoice>,
}

/// The session values that determine the available configuration options.
#[derive(Debug, Clone, Default)]
pub(crate) struct ConfigView {
    pub mode: Mode,
    pub model: String,
    pub route: Option<String>,
    pub reasoning_effort: ReasoningEffort,
    pub catalog: Vec<CatalogModel>,
    pub reasoning_levels: Option<Vec<ReasoningEffort>>,
}

impl ConfigView {
    pub(crate) fn current_pin(&self) -> Option<String> {
        let route = self.route.as_deref()?.trim();
        let model = self.model.trim();

        if route.is_empty() || model.is_empty() {
            return None;
        }

        Some(format!("{route}:{model}"))
    }
}

pub(crate) fn build_config_options(version: Version, view: &ConfigView) -> Vec<ConfigOption> {
    let mut options = Vec::new();

    if version == Version::V2 {
        options.push(mode_option(view.mode));
    }

    if let Some(option) = model_option(view) {
        options.push(option);
    }

    if let Some(option) = reasoning_option(view) {
        options.push(option);
    }

    options
}

fn mode_option(mode: Mode) -> ConfigOption {
    ConfigOption {
        id: MODE_OPTION_ID.to_owned(),
        name: "Mode".to_owned(),
        description: Some("Session operating mode".to_owned()),
        category: ConfigCategory::Mode,
        current: mode.label().to_owned(),
        choices: vec![
            ConfigChoice {
                value: "coding".to_owned(),
                name: "Coding".to_owned(),
                description: Some(
                    "Run tools autonomously without approval prompts; commands can write \
                     outside the project."
                        .to_owned(),
                ),
            },
            ConfigChoice {
                value: "plan".to_owned(),
                name: "Plan".to_owned(),
                description: Some(
                    "Plan without mutating the project; mutations are denied and shell \
                     commands run sandboxed."
                        .to_owned(),
                ),
            },
        ],
    }
}

fn model_option(view: &ConfigView) -> Option<ConfigOption> {
    let current = view.current_pin()?;
    let mut choices = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    for model in &view.catalog {
        let Some(provider) = model
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|provider| !provider.is_empty())
        else {
            continue;
        };
        if model.id.trim().is_empty() {
            continue;
        }

        let pin = format!("{provider}:{}", model.id);

        if !seen.insert(pin.clone()) {
            continue;
        }

        let description = Route::from_id(provider)
            .map(|route| route.label().to_owned())
            .unwrap_or_else(|| provider.to_owned());

        choices.push(ConfigChoice {
            value: pin,
            name: model.display_name().to_owned(),
            description: Some(description),
        });
    }

    if seen.insert(current.clone()) {
        let model = view.model.trim();
        let provider_label = view
            .route
            .as_deref()
            .and_then(Route::from_id)
            .map(|route| route.label().to_owned())
            .unwrap_or_else(|| view.route.clone().unwrap_or_else(|| "provider".to_owned()));
        choices.push(ConfigChoice {
            value: current.clone(),
            name: model.to_owned(),
            description: Some(provider_label),
        });
    }

    Some(ConfigOption {
        id: MODEL_OPTION_ID.to_owned(),
        name: "Model".to_owned(),
        description: Some("Model and provider used for this session".to_owned()),
        category: ConfigCategory::Model,
        current,
        choices,
    })
}

fn reasoning_option(view: &ConfigView) -> Option<ConfigOption> {
    let levels = view.reasoning_levels.as_ref()?;
    if levels.is_empty() {
        return None;
    }

    let mut choices = levels
        .iter()
        .map(|effort| ConfigChoice {
            value: effort.label().to_owned(),
            name: effort.label().to_owned(),
            description: None,
        })
        .collect::<Vec<_>>();
    let current = view.reasoning_effort.label().to_owned();

    if !choices.iter().any(|choice| choice.value == current) {
        choices.push(ConfigChoice {
            value: current.clone(),
            name: current.clone(),
            description: None,
        });
    }

    Some(ConfigOption {
        id: REASONING_OPTION_ID.to_owned(),
        name: "Reasoning effort".to_owned(),
        description: Some("Reasoning effort for the selected model".to_owned()),
        category: ConfigCategory::ThoughtLevel,
        current,
        choices,
    })
}

pub(crate) fn to_v1_options(options: &[ConfigOption]) -> Vec<v1::SessionConfigOption> {
    options
        .iter()
        .map(|option| {
            let choices = option
                .choices
                .iter()
                .map(|choice| {
                    let mut result = v1::SessionConfigSelectOption::new(
                        choice.value.clone(),
                        choice.name.clone(),
                    );
                    if let Some(description) = &choice.description {
                        result = result.description(description.clone());
                    }
                    result
                })
                .collect::<Vec<_>>();
            let mut result = v1::SessionConfigOption::select(
                option.id.clone(),
                option.name.clone(),
                option.current.clone(),
                choices,
            )
            .category(Some(v1_category(option.category)));
            if let Some(description) = &option.description {
                result = result.description(description.clone());
            }
            result
        })
        .collect()
}

pub(crate) fn to_v2_options(options: &[ConfigOption]) -> Vec<v2::SessionConfigOption> {
    options
        .iter()
        .map(|option| {
            let choices = option
                .choices
                .iter()
                .map(|choice| {
                    let mut result = v2::SessionConfigSelectOption::new(
                        choice.value.clone(),
                        choice.name.clone(),
                    );
                    if let Some(description) = &choice.description {
                        result = result.description(description.clone());
                    }
                    result
                })
                .collect::<Vec<_>>();
            let mut result = v2::SessionConfigOption::select(
                option.id.clone(),
                option.name.clone(),
                option.current.clone(),
                choices,
            )
            .category(Some(v2_category(option.category)));
            if let Some(description) = &option.description {
                result = result.description(description.clone());
            }
            result
        })
        .collect()
}

fn v1_category(category: ConfigCategory) -> v1::SessionConfigOptionCategory {
    match category {
        ConfigCategory::Mode => v1::SessionConfigOptionCategory::Mode,
        ConfigCategory::Model => v1::SessionConfigOptionCategory::Model,
        ConfigCategory::ThoughtLevel => v1::SessionConfigOptionCategory::ThoughtLevel,
    }
}

fn v2_category(category: ConfigCategory) -> v2::SessionConfigOptionCategory {
    match category {
        ConfigCategory::Mode => v2::SessionConfigOptionCategory::Mode,
        ConfigCategory::Model => v2::SessionConfigOptionCategory::Model,
        ConfigCategory::ThoughtLevel => v2::SessionConfigOptionCategory::ThoughtLevel,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Vec<CatalogModel> {
        vec![
            CatalogModel::new("alpha", Some("litellm".to_owned())).with_name(Some("Alpha".into())),
            CatalogModel::new("beta", Some("openrouter".to_owned())),
        ]
    }

    #[test]
    fn v2_includes_mode_and_v1_keeps_modes_separate() {
        let view = ConfigView {
            mode: Mode::Plan,
            ..ConfigView::default()
        };

        let v2 = build_config_options(Version::V2, &view);
        assert_eq!(v2.len(), 1);
        assert_eq!(v2[0].id, MODE_OPTION_ID);
        assert_eq!(v2[0].current, "plan");
        assert_eq!(v2[0].category, ConfigCategory::Mode);

        let v1 = build_config_options(Version::V1, &view);
        assert!(v1.is_empty());
    }

    #[test]
    fn model_option_is_omitted_without_a_selected_model() {
        let view = ConfigView {
            catalog: catalog(),
            ..ConfigView::default()
        };

        assert!(
            !build_config_options(Version::V1, &view)
                .iter()
                .any(|option| option.id == MODEL_OPTION_ID)
        );
        assert!(
            !build_config_options(Version::V2, &view)
                .iter()
                .any(|option| option.id == MODEL_OPTION_ID)
        );
    }

    #[test]
    fn model_options_use_canonical_pins_and_include_the_selected_model() {
        let view = ConfigView {
            model: "alpha".to_owned(),
            route: Some("litellm".to_owned()),
            catalog: catalog(),
            ..ConfigView::default()
        };
        let options = build_config_options(Version::V1, &view);
        let model = options
            .iter()
            .find(|option| option.id == MODEL_OPTION_ID)
            .expect("model option");

        assert_eq!(model.current, "litellm:alpha");
        assert_eq!(model.choices.len(), 2);
        assert_eq!(model.choices[0].name, "Alpha");
        assert_eq!(model.choices[0].value, "litellm:alpha");
        assert_eq!(model.choices[1].value, "openrouter:beta");
        assert_eq!(model.choices[1].name, "beta");
        assert_eq!(model.choices[1].description.as_deref(), Some("OpenRouter"));
    }

    #[test]
    fn current_model_pin_is_included_even_when_catalog_omits_it() {
        let view = ConfigView {
            model: "custom-model".to_owned(),
            route: Some("openrouter".to_owned()),
            catalog: catalog(),
            ..ConfigView::default()
        };
        let options = build_config_options(Version::V1, &view);
        let model = options
            .iter()
            .find(|option| option.id == MODEL_OPTION_ID)
            .expect("model option");

        assert_eq!(model.current, "openrouter:custom-model");
        assert!(
            model
                .choices
                .iter()
                .any(|choice| choice.value == "openrouter:custom-model")
        );
    }

    #[test]
    fn reasoning_option_appears_only_when_levels_are_known() {
        let pending = ConfigView {
            reasoning_effort: ReasoningEffort::High,
            ..ConfigView::default()
        };
        assert!(
            !build_config_options(Version::V1, &pending)
                .iter()
                .any(|option| option.id == REASONING_OPTION_ID)
        );

        let loaded = ConfigView {
            reasoning_effort: ReasoningEffort::High,
            reasoning_levels: Some(vec![ReasoningEffort::Default, ReasoningEffort::High]),
            ..ConfigView::default()
        };
        let options = build_config_options(Version::V2, &loaded);
        let reasoning = options
            .iter()
            .find(|option| option.id == REASONING_OPTION_ID)
            .expect("reasoning option");
        assert_eq!(reasoning.current, "high");
        assert_eq!(reasoning.choices.len(), 2);
        assert_eq!(reasoning.category, ConfigCategory::ThoughtLevel);
    }

    #[test]
    fn schema_conversion_preserves_ids_and_current_values() {
        let view = ConfigView {
            mode: Mode::Coding,
            model: "alpha".to_owned(),
            route: Some("litellm".to_owned()),
            reasoning_effort: ReasoningEffort::Low,
            catalog: catalog(),
            reasoning_levels: Some(vec![ReasoningEffort::Low]),
        };
        let neutral = build_config_options(Version::V2, &view);
        let v2 = to_v2_options(&neutral);
        assert_eq!(v2.len(), 3);
        assert_eq!(v2[0].config_id.to_string(), "mode");
        assert_eq!(v2[1].config_id.to_string(), "model");
        assert_eq!(v2[2].config_id.to_string(), "reasoning_effort");

        let neutral = build_config_options(Version::V1, &view);
        let v1 = to_v1_options(&neutral);
        assert_eq!(v1.len(), 2);
        assert_eq!(v1[0].id.to_string(), "model");
        assert_eq!(v1[1].id.to_string(), "reasoning_effort");
    }
}
