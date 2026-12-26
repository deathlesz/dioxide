//! The OpenRouter catalogue rows.
//!
//! OpenRouter reports the OpenAI list shape with its own pricing, modality,
//! supported-parameter, and reasoning blocks, so the entries stay local and only
//! the bounded `data` envelope is shared.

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
    context_length: Option<u64>,
    #[serde(default)]
    pricing: Option<Pricing>,
    #[serde(default)]
    top_provider: Option<TopProvider>,
    #[serde(default)]
    architecture: Option<Architecture>,
    #[serde(default)]
    supported_parameters: Option<Vec<String>>,
    #[serde(default)]
    reasoning: Option<Reasoning>,
}

/// Per-model reasoning capabilities, as the OpenRouter catalog reports them.
#[derive(Debug, Deserialize)]
struct Reasoning {
    #[serde(default)]
    mandatory: bool,
    /// The efforts this model accepts, in the provider's own vocabulary.
    #[serde(default)]
    supported_efforts: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct TopProvider {
    #[serde(default)]
    context_length: Option<u64>,
    #[serde(default)]
    max_completion_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct Architecture {
    #[serde(default)]
    input_modalities: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct Pricing {
    #[serde(default)]
    prompt: Option<PriceValue>,
    #[serde(default)]
    completion: Option<PriceValue>,
}

/// Prices arrive as strings or numbers depending on the endpoint version.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PriceValue {
    Text(String),
    Number(serde_json::Number),
}

impl PriceValue {
    fn into_string(self) -> String {
        match self {
            Self::Text(text) => text,
            Self::Number(number) => number.to_string(),
        }
    }
}

impl ModelEntry {
    fn into_info(self) -> ModelInfo {
        let context_length = self.context_length.or_else(|| {
            self.top_provider
                .as_ref()
                .and_then(|provider| provider.context_length)
        });
        let max_output_tokens = self
            .top_provider
            .as_ref()
            .and_then(|provider| provider.max_completion_tokens);
        let supports_images = self
            .architecture
            .as_ref()
            .and_then(|architecture| architecture.input_modalities.as_ref())
            .map(|modalities| modalities.iter().any(|modality| modality == "image"));
        let supports_reasoning = self.supported_parameters.as_ref().map(|parameters| {
            parameters
                .iter()
                .any(|parameter| parameter == "reasoning" || parameter == "reasoning_effort")
        });
        let supports_parallel_tool_calls = self.supported_parameters.as_ref().map(|parameters| {
            parameters
                .iter()
                .any(|parameter| parameter == "parallel_tool_calls")
        });
        let reasoning = self
            .reasoning
            .as_ref()
            .and_then(|reasoning| reasoning.supported_efforts.as_ref())
            .map(|efforts| {
                ReasoningProfile::from_efforts(
                    efforts,
                    self.reasoning
                        .as_ref()
                        .is_some_and(|reasoning| reasoning.mandatory),
                )
            });
        let prompt_price = self
            .pricing
            .as_ref()
            .and_then(|pricing| pricing.prompt.as_ref())
            .map(|price| match price {
                PriceValue::Text(text) => text.clone(),
                PriceValue::Number(number) => number.to_string(),
            });
        let completion_price = self
            .pricing
            .and_then(|pricing| pricing.completion.map(PriceValue::into_string));

        ModelInfo {
            id: self.id,
            provider: None,
            name: self.name,
            context_length,
            max_output_tokens,
            supports_images,
            supports_reasoning,
            supports_parallel_tool_calls,
            reasoning,
            prompt_price,
            completion_price,
        }
    }
}
