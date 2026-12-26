//! The OpenCode Go model catalog.
//!
//! Go returns the OpenAI list shape plus a `canonical_id`, `limit` block,
//! `capabilities`, `modalities`, and `cost`. Ids are bare (`kimi-k3`), so the
//! catalog is kept verbatim and never rewritten into a vendor-prefixed form.

use dx_core::error::ProviderError;
use dx_core::provider::{ModelInfo, ReasoningProfile};
use dx_openai::catalog::CatalogEntries;
use serde::Deserialize;

/// Parse one catalogue body into the rows the model list shows.
pub(crate) fn parse(body: &[u8]) -> Result<Vec<ModelInfo>, ProviderError> {
    let entries: CatalogEntries<ModelEntry> = serde_json::from_slice(body).map_err(|error| {
        ProviderError::MalformedStream(format!(
            "invalid model list at line {} column {}",
            error.line(),
            error.column()
        ))
    })?;

    Ok(entries
        .into_entries()
        .into_iter()
        .map(ModelEntry::into_info)
        .collect())
}

#[derive(Debug, Deserialize)]
struct ModelEntry {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    canonical_id: Option<String>,
    #[serde(default)]
    limit: Option<Limits>,
    #[serde(default)]
    capabilities: Option<Capabilities>,
    #[serde(default)]
    modalities: Option<Modalities>,
    #[serde(default)]
    cost: Option<Cost>,
}

#[derive(Debug, Default, Deserialize)]
struct Limits {
    #[serde(default)]
    context: Option<u64>,
    #[serde(default)]
    output: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct Capabilities {
    #[serde(default)]
    reasoning: Option<Reasoning>,
}

#[derive(Debug, Default, Deserialize)]
struct Reasoning {
    /// The efforts this model accepts, in Go's own vocabulary.
    #[serde(default)]
    effort: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
struct Modalities {
    #[serde(default)]
    input: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
struct Cost {
    #[serde(default)]
    text: Option<TextCost>,
}

#[derive(Debug, Default, Deserialize)]
struct TextCost {
    #[serde(default)]
    input: Option<Price>,
    #[serde(default)]
    output: Option<Price>,
}

#[derive(Debug, Deserialize)]
struct Price {
    #[serde(default)]
    price: Option<PriceValue>,
}

/// Prices arrive as strings or numbers depending on the endpoint version.
///
/// A numeric price is rendered by `serde_json`, which keeps it a valid decimal
/// but may normalize it (`6e-7` for `0.0000006`). The value is display-only, so
/// the normalized spelling is what the model list shows.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PriceValue {
    Text(String),
    Number(serde_json::Number),
}

impl ModelEntry {
    fn into_info(self) -> ModelInfo {
        // `name` is the provider's friendly label. When it is absent,
        // `canonical_id` names the upstream model the Go id aliases; the Go id
        // is what requests must use, so it stays the identity either way.
        let name = self
            .name
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .or_else(|| self.canonical_id.filter(|name| !name.is_empty()));
        let context_length = self
            .limit
            .as_ref()
            .and_then(|limit| limit.context)
            .filter(|limit| *limit > 0);
        let max_output_tokens = self
            .limit
            .as_ref()
            .and_then(|limit| limit.output)
            .filter(|limit| *limit > 0);
        let supports_images = self
            .modalities
            .as_ref()
            .and_then(|modalities| modalities.input.as_ref())
            .map(|input| {
                input
                    .iter()
                    .any(|modality| modality.to_ascii_lowercase().starts_with("image/"))
            });
        let efforts = self
            .capabilities
            .as_ref()
            .and_then(|capabilities| capabilities.reasoning.as_ref())
            .and_then(|reasoning| reasoning.effort.clone());
        let supports_reasoning = efforts.as_ref().map(|efforts| !efforts.is_empty());
        let reasoning = efforts.as_ref().map(|efforts| {
            // Go never marks reasoning mandatory: an absent
            // `reasoning_effort` leaves the model's own default in place.
            ReasoningProfile::from_efforts(efforts, false)
        });
        let text_cost = self.cost.and_then(|cost| cost.text);
        let prompt_price = text_cost
            .as_ref()
            .and_then(|text| text.input.as_ref())
            .and_then(|price| price.price.as_ref())
            .map(price_to_string);
        let completion_price = text_cost
            .as_ref()
            .and_then(|text| text.output.as_ref())
            .and_then(|price| price.price.as_ref())
            .map(price_to_string);

        ModelInfo {
            id: self.id,
            provider: None,
            name,
            context_length,
            max_output_tokens,
            supports_images,
            supports_reasoning,
            supports_parallel_tool_calls: None,
            reasoning,
            prompt_price,
            completion_price,
        }
    }
}

fn price_to_string(price: &PriceValue) -> String {
    match price {
        PriceValue::Text(text) => text.clone(),
        PriceValue::Number(number) => number.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn the_go_catalog_shape_maps_onto_model_info() {
        let body = serde_json::json!({
            "data": [{
                "id": "kimi-k3",
                "name": "Kimi K3",
                "canonical_id": "moonshotai/kimi-k3",
                "limit": { "context": 262144, "output": 32768 },
                "capabilities": { "reasoning": { "effort": ["high", "medium", "low"] } },
                "modalities": { "input": ["text/plain", "image/png"] },
                "cost": {
                    "text": {
                        "input": { "price": 0.0000006 },
                        "output": { "price": "0.0000025" }
                    }
                }
            }]
        })
        .to_string();

        let models = parse(body.as_bytes()).expect("catalogue");

        assert_eq!(models.len(), 1);

        let model = &models[0];

        assert_eq!(model.id, "kimi-k3");
        assert_eq!(model.name.as_deref(), Some("Kimi K3"));
        assert_eq!(model.display_name(), "Kimi K3");
        assert_eq!(model.context_length, Some(262_144));
        assert_eq!(model.max_output_tokens, Some(32_768));
        assert_eq!(model.supports_images, Some(true));
        assert_eq!(model.supports_reasoning, Some(true));
        assert_eq!(model.supports_parallel_tool_calls, None);
        assert_eq!(model.prompt_price.as_deref(), Some("6e-7"));
        assert_eq!(model.completion_price.as_deref(), Some("0.0000025"));
        assert!(
            model
                .reasoning
                .as_ref()
                .is_some_and(|profile| profile.supports(dx_core::ReasoningEffort::High))
        );
    }

    #[test]
    fn a_missing_name_falls_back_to_the_canonical_id() {
        let models = parse(br#"{"data":[{"id":"kimi-k3","canonical_id":"moonshotai/kimi-k3"}]}"#)
            .expect("catalogue");

        assert_eq!(models[0].name.as_deref(), Some("moonshotai/kimi-k3"));
        assert_eq!(models[0].display_name(), "moonshotai/kimi-k3");
    }

    #[test]
    fn missing_go_metadata_stays_unknown() {
        let models = parse(br#"{"data":[{"id":"bare"}]}"#).expect("catalogue");

        let model = &models[0];

        assert_eq!(model.id, "bare");
        assert_eq!(model.name, None);
        assert_eq!(model.context_length, None);
        assert_eq!(model.supports_images, None);
        assert_eq!(model.supports_reasoning, None);
        assert_eq!(model.supports_parallel_tool_calls, None);
        assert_eq!(model.prompt_price, None);
        assert_eq!(model.provider, None);
    }
}
