//! Catalog parsing for `GET /models`.
//!
//! The listing is the only source of a model's name and token limits; the
//! capability row of the same exact ID adds what local evidence establishes
//! about images and thinking. Nothing here is inferred from an ID's shape.

use dx_core::provider::ModelInfo;
use serde::Deserialize;

use crate::capabilities::{Capabilities, Thinking};

/// One page of the model listing.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct ModelPage {
    pub(crate) models: Vec<Model>,
    /// The token of the next page, absent on the last one.
    pub(crate) next_page_token: Option<String>,
}

/// One catalogued model, as the listing and the single-model read report it.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Model {
    name: String,
    display_name: Option<String>,
    input_token_limit: Option<u64>,
    output_token_limit: Option<u64>,
    supported_generation_methods: Option<Vec<String>>,
}

impl Model {
    /// The bare catalog ID, which is what a pin stores and what the API omits.
    pub(crate) fn id(&self) -> Option<&str> {
        let id = self.name.strip_prefix("models/").unwrap_or(&self.name);

        (!id.trim().is_empty()).then_some(id)
    }

    /// Whether the listing advertises `generateContent` for this model.
    ///
    /// The listing is what may add a catalog row, so only an advertised method
    /// qualifies: a row whose method list is absent advertises nothing and is
    /// not passed on. An ID that does advertise it keeps whatever capabilities
    /// local evidence has for it, unknown ones for an unlisted ID.
    pub(crate) fn advertises_generate_content(&self) -> bool {
        self.supported_generation_methods
            .as_ref()
            .is_some_and(|methods| methods.iter().any(|method| method == "generateContent"))
    }

    /// Whether the metadata positively says this model cannot serve a chat turn.
    ///
    /// A pin names one model explicitly, so only an explicit non-support rejects
    /// it: metadata that omits the method list is unknown, and nothing is
    /// substituted for the pinned route or model.
    pub(crate) fn rejects_generate_content(&self) -> bool {
        self.supported_generation_methods
            .as_ref()
            .is_some_and(|methods| !methods.iter().any(|method| method == "generateContent"))
    }

    pub(crate) fn into_info(self) -> Option<ModelInfo> {
        let id = self.id()?.to_owned();
        let capabilities = Capabilities::known(&id);
        let supports_images = capabilities.and_then(|capabilities| capabilities.images);
        let supports_reasoning =
            capabilities.map(|capabilities| !matches!(capabilities.thinking, Thinking::None));
        let reasoning = capabilities.unwrap_or(Capabilities::UNKNOWN).profile();

        Some(ModelInfo {
            id,
            provider: Some(crate::PROVIDER_ID.to_owned()),
            name: self.display_name,
            context_length: self.input_token_limit.filter(|limit| *limit > 0),
            max_output_tokens: self.output_token_limit.filter(|limit| *limit > 0),
            supports_images,
            supports_reasoning,
            reasoning: Some(reasoning),
            // Gemini publishes no per-token price on this endpoint.
            prompt_price: None,
            completion_price: None,
        })
    }
}
