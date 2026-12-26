//! The LiteLLM model-group catalogue, OpenAI model-list fallback, and key info.
//!
//! LiteLLM's `/model_group/info` returns one row per configured model group
//! (either as a top-level array or under a `data` key), with the group name in
//! `model_group` and gateway metadata in flat fields. The OpenAI-style
//! `/v1/models` fallback carries ids only, and `/key/info` reports the key's
//! spend, budget, and reset instant.

use std::fmt;
use std::marker::PhantomData;

use dx_core::error::ProviderError;
use dx_core::provider::{ModelInfo, ReasoningProfile};
use dx_openai::catalog::{CatalogEntries, MAX_MODEL_ENTRIES};
use serde::Deserialize;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};

/// The key budget reported by LiteLLM's `/key/info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInfo {
    /// Amount spent on this key so far, as the exact decimal text LiteLLM sent.
    pub spend: Option<String>,
    /// The key's spending cap, when one is configured.
    pub max_budget: Option<String>,
    /// When the budget resets, in Unix seconds, when LiteLLM reported one.
    pub budget_reset_at: Option<u64>,
}

/// Parse a `/model_group/info` response into catalogue rows.
///
/// The envelope itself is bounded and must be JSON, but each row is decoded on
/// its own from the raw value: one row with a field a newer LiteLLM serializes
/// differently is dropped rather than failing the whole catalog.
pub(crate) fn parse_model_groups(body: &[u8]) -> Result<Vec<ModelInfo>, ProviderError> {
    let entries: EntryList<serde_json::Value> = serde_json::from_slice(body).map_err(|error| {
        ProviderError::MalformedStream(format!(
            "invalid LiteLLM model catalog at line {} column {}",
            error.line(),
            error.column()
        ))
    })?;

    Ok(entries
        .0
        .into_iter()
        .filter_map(|value| serde_json::from_value::<ModelGroupEntry>(value).ok())
        .filter_map(ModelGroupEntry::into_info)
        .collect())
}

/// Parse a `/v1/models` response into bare ids.
pub(crate) fn parse_fallback_models(body: &[u8]) -> Result<Vec<ModelInfo>, ProviderError> {
    let entries: CatalogEntries<FallbackEntry> = serde_json::from_slice(body).map_err(|error| {
        ProviderError::MalformedStream(format!(
            "invalid LiteLLM model list at line {} column {}",
            error.line(),
            error.column()
        ))
    })?;

    Ok(entries
        .into_entries()
        .into_iter()
        .filter_map(FallbackEntry::into_info)
        .collect())
}

/// Parse a `/key/info` response.
pub(crate) fn parse_key_info(body: &[u8]) -> Result<KeyInfo, ProviderError> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| malformed_key_info())?;
    let info = value
        .get("info")
        .filter(|info| info.is_object())
        .ok_or_else(malformed_key_info)?;
    let info: KeyInfoPayload =
        serde_json::from_value(info.clone()).map_err(|_| malformed_key_info())?;

    Ok(KeyInfo {
        spend: info.spend.map(PriceValue::into_string),
        max_budget: info.max_budget.map(PriceValue::into_string),
        budget_reset_at: info.budget_reset_at.and_then(ResetValue::into_seconds),
    })
}

fn malformed_key_info() -> ProviderError {
    ProviderError::MalformedStream("invalid LiteLLM key info response".to_owned())
}

/// A LiteLLM list that may be a top-level array or `{"data": [...]}`.
///
/// Both forms are bounded while deserializing, so a dense response cannot
/// allocate an unbounded list before a post-parse check runs.
#[derive(Debug)]
struct EntryList<T>(Vec<T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for EntryList<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(EntryListVisitor(PhantomData))
    }
}

struct EntryListVisitor<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for EntryListVisitor<T> {
    type Value = EntryList<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "a LiteLLM model list: an array or an object with a bounded `data` array"
        )
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut entries =
            Vec::with_capacity(sequence.size_hint().unwrap_or(0).min(MAX_MODEL_ENTRIES));

        while let Some(entry) = sequence.next_element::<T>()? {
            if entries.len() >= MAX_MODEL_ENTRIES {
                return Err(de::Error::custom(format!(
                    "model catalog exceeds {MAX_MODEL_ENTRIES} entries"
                )));
            }

            entries.push(entry);
        }

        Ok(EntryList(entries))
    }

    fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let entries: CatalogEntries<T> =
            Deserialize::deserialize(de::value::MapAccessDeserializer::new(map))?;

        Ok(EntryList(entries.into_entries()))
    }
}

#[derive(Debug, Deserialize)]
struct ModelGroupEntry {
    #[serde(default, deserialize_with = "null_as_none")]
    model_group: Option<String>,
    #[serde(default, deserialize_with = "null_as_none")]
    mode: Option<String>,
    #[serde(default, deserialize_with = "null_as_none")]
    supports_vision: Option<LenientBool>,
    #[serde(default, deserialize_with = "null_as_none")]
    max_input_tokens: Option<Count>,
    #[serde(default, deserialize_with = "null_as_none")]
    max_output_tokens: Option<Count>,
    #[serde(default, deserialize_with = "null_as_none")]
    supported_reasoning_efforts: Option<Vec<LenientString>>,
    #[serde(default, deserialize_with = "null_as_none")]
    input_cost_per_token: Option<PriceValue>,
    #[serde(default, deserialize_with = "null_as_none")]
    output_cost_per_token: Option<PriceValue>,
    /// The endpoints this group serves. A group whose `mode` is not `chat`
    /// (for example `responses`) is still usable when it lists the
    /// chat-completions endpoint dx speaks.
    #[serde(default, deserialize_with = "null_as_none")]
    supported_endpoints: Option<Vec<LenientString>>,
}

impl ModelGroupEntry {
    /// Whether the group advertises the chat-completions endpoint dx speaks.
    ///
    /// LiteLLM tags an OpenAI-style `respond` model group with `mode:
    /// "responses"` even when it also serves `/v1/chat/completions`; such a
    /// group is still usable over the shared chat wire, so it stays in the
    /// catalog. A group with no endpoint list falls back to its `mode`.
    fn serves_chat_endpoint(&self) -> bool {
        self.supported_endpoints.as_ref().is_some_and(|endpoints| {
            endpoints.iter().any(|endpoint| {
                LenientString::as_str(endpoint).is_some_and(|endpoint| {
                    endpoint
                        .trim()
                        .trim_end_matches('/')
                        .eq_ignore_ascii_case("/v1/chat/completions")
                })
            })
        })
    }

    fn into_info(self) -> Option<ModelInfo> {
        let serves_chat = self.serves_chat_endpoint();
        let mode_is_chat = self
            .mode
            .as_deref()
            .map(str::trim)
            .filter(|mode| !mode.is_empty())
            .is_none_or(|mode| mode.eq_ignore_ascii_case("chat"));

        if !mode_is_chat && !serves_chat {
            return None;
        }

        let id = self.model_group?.trim().to_owned();

        if id.is_empty() {
            return None;
        }

        let efforts: Vec<String> = self
            .supported_reasoning_efforts
            .unwrap_or_default()
            .into_iter()
            .filter_map(LenientString::into_string)
            .collect();
        let has_efforts = !efforts.is_empty();
        let reasoning = has_efforts.then(|| ReasoningProfile::from_efforts(&efforts, false));

        Some(ModelInfo {
            id,
            provider: None,
            name: None,
            context_length: self
                .max_input_tokens
                .and_then(Count::into_u64)
                .filter(|value| *value > 0),
            max_output_tokens: self
                .max_output_tokens
                .and_then(Count::into_u64)
                .filter(|value| *value > 0),
            supports_images: self.supports_vision.and_then(LenientBool::into_bool),
            supports_reasoning: has_efforts.then_some(true),
            reasoning,
            prompt_price: self.input_cost_per_token.map(PriceValue::into_string),
            completion_price: self.output_cost_per_token.map(PriceValue::into_string),
        })
    }
}

/// A token count as LiteLLM serializes it: an integer, a float such as
/// `1000000.0`, or a numeric string. The catalog is display-only metadata, so a
/// value that is not a whole non-negative number is treated as absent rather
/// than failing the whole catalog parse.
#[derive(Debug)]
enum Count {
    Whole(u64),
    Other,
}

impl Count {
    fn into_u64(self) -> Option<u64> {
        match self {
            Self::Whole(value) => Some(value),
            Self::Other => None,
        }
    }
}

impl<'de> Deserialize<'de> for Count {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct CountVisitor;

        impl Visitor<'_> for CountVisitor {
            type Value = Count;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a token count")
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(Count::Whole(value))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(u64::try_from(value).map_or(Count::Other, Count::Whole))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                // `1000000.0` is what LiteLLM sends for many token limits; a
                // whole non-negative float becomes that integer, anything else
                // is unknown.
                if value.is_finite() && value >= 0.0 && value.fract() == 0.0 {
                    Ok(u64::try_from(value as u128).map_or(Count::Other, Count::Whole))
                } else {
                    Ok(Count::Other)
                }
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(value
                    .trim()
                    .parse::<u64>()
                    .map_or(Count::Other, Count::Whole))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Count::Other)
            }
        }

        deserializer.deserialize_any(CountVisitor)
    }
}

/// A boolean as LiteLLM may serialize it: a JSON bool or the strings `"true"`
/// and `"false"`. Anything else is unknown rather than a parse failure.
#[derive(Debug)]
struct LenientBool(bool);

impl LenientBool {
    fn into_bool(self) -> Option<bool> {
        Some(self.0)
    }
}

impl<'de> Deserialize<'de> for LenientBool {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct BoolVisitor;

        impl Visitor<'_> for BoolVisitor {
            type Value = LenientBool;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a boolean or a boolean string")
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(LenientBool(value))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" => Ok(LenientBool(true)),
                    _ => Ok(LenientBool(false)),
                }
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(LenientBool(value != 0))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(LenientBool(value != 0))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientBool(false))
            }
        }

        deserializer.deserialize_any(BoolVisitor)
    }
}

/// A string as LiteLLM may serialize it: a JSON string or a number. Anything
/// else is unknown rather than a parse failure.
#[derive(Debug)]
struct LenientString(String);

impl LenientString {
    fn as_str(&self) -> Option<&str> {
        let value = self.0.trim();

        (!value.is_empty()).then_some(value)
    }

    fn into_string(self) -> Option<String> {
        let value = self.0.trim().to_owned();

        (!value.is_empty()).then_some(value)
    }
}

impl<'de> Deserialize<'de> for LenientString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StringVisitor;

        impl Visitor<'_> for StringVisitor {
            type Value = LenientString;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string or a number")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(LenientString(value.to_owned()))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(LenientString(value.to_string()))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(LenientString(value.to_string()))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                Ok(LenientString(value.to_string()))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientString(String::new()))
            }
        }

        deserializer.deserialize_any(StringVisitor)
    }
}

/// Read a JSON `null` as an absent value, which `#[serde(default)]` alone does
/// not cover.
fn null_as_none<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

#[derive(Debug, Deserialize)]
struct FallbackEntry {
    #[serde(default)]
    id: String,
}

impl FallbackEntry {
    fn into_info(self) -> Option<ModelInfo> {
        let id = self.id.trim().to_owned();

        if id.is_empty() {
            return None;
        }

        Some(ModelInfo {
            id,
            provider: None,
            name: None,
            context_length: None,
            max_output_tokens: None,
            supports_images: None,
            supports_reasoning: None,
            reasoning: None,
            prompt_price: None,
            completion_price: None,
        })
    }
}

/// Prices and budget amounts arrive as strings or JSON numbers depending on the
/// endpoint and LiteLLM version.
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

#[derive(Debug, Deserialize)]
struct KeyInfoPayload {
    #[serde(default)]
    spend: Option<PriceValue>,
    #[serde(default)]
    max_budget: Option<PriceValue>,
    #[serde(default)]
    budget_reset_at: Option<ResetValue>,
}

/// `budget_reset_at` is an RFC3339 timestamp in LiteLLM's schema; a numeric
/// Unix-seconds value is tolerated as well.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ResetValue {
    Text(String),
    Number(serde_json::Number),
}

impl ResetValue {
    fn into_seconds(self) -> Option<u64> {
        match self {
            Self::Text(text) => parse_utc_instant(&text),
            Self::Number(number) => number.as_u64(),
        }
    }
}

/// Parse an RFC3339 instant to Unix seconds in UTC.
///
/// Both a `Z` suffix and an explicit numeric offset (`+HH:MM` / `-HH:MM`) are
/// accepted; the offset is applied so the result is always UTC. An absent or
/// unparseable instant stays `None`: a missing reset is not the Unix epoch.
fn parse_utc_instant(value: &str) -> Option<u64> {
    let value = value.trim();
    let (body, offset_seconds) = parse_instant_offset(value)?;
    let (date, time) = body.split_once('T')?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;

    if date_parts.next().is_some()
        || !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
    {
        return None;
    }

    let (clock, fraction) = match time.split_once('.') {
        Some((clock, fraction)) => (clock, Some(fraction)),
        None => (time, None),
    };
    if let Some(fraction) = fraction
        && (fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }

    let mut time_parts = clock.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next()?.parse().ok()?;

    if time_parts.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=59).contains(&second)
    {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    let utc = seconds.checked_sub(offset_seconds)?;

    u64::try_from(utc).ok()
}

/// Split an RFC3339 instant into its local date-time body and the offset in
/// seconds east of UTC.
fn parse_instant_offset(value: &str) -> Option<(&str, i64)> {
    if let Some(body) = value.strip_suffix('Z').or_else(|| value.strip_suffix('z')) {
        return Some((body, 0));
    }

    if value.len() < 6 || !value.is_char_boundary(value.len() - 6) {
        return None;
    }

    let (body, offset) = value.split_at(value.len() - 6);
    let sign = match offset.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (hours, minutes) = offset[1..].split_once(':')?;

    if hours.len() != 2
        || minutes.len() != 2
        || !hours.bytes().all(|byte| byte.is_ascii_digit())
        || !minutes.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }

    let hours: i64 = hours.parse().ok()?;
    let minutes: i64 = minutes.parse().ok()?;

    if !(0..=23).contains(&hours) || !(0..=59).contains(&minutes) {
        return None;
    }

    Some((body, sign * (hours * 3_600 + minutes * 60)))
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;

    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use dx_core::provider::ReasoningEffort;

    use super::{
        KeyInfo, parse_fallback_models, parse_key_info, parse_model_groups, parse_utc_instant,
    };

    #[test]
    fn a_non_chat_group_that_serves_chat_completions_stays_in_the_catalog() {
        // LiteLLM tags an OpenAI `responses` model group with mode
        // "responses" even when it also serves `/v1/chat/completions`; such a
        // group is still usable over dx's chat wire and must not be dropped.
        let body = serde_json::json!({
            "data": [
                {
                    "model_group": "chatgpt/gpt-6.3-astra",
                    "mode": "responses",
                    "supported_endpoints": ["/v1/chat/completions", "/v1/responses"],
                    "max_input_tokens": 922000.0
                },
                {
                    "model_group": "responses-only",
                    "mode": "responses",
                    "supported_endpoints": ["/v1/responses"]
                },
                {
                    "model_group": "text-embedding-3",
                    "mode": "embedding",
                    "supported_endpoints": ["/v1/embeddings"]
                },
                {
                    "model_group": "plain-chat",
                    "mode": "chat"
                }
            ]
        })
        .to_string();

        let models = parse_model_groups(body.as_bytes()).expect("catalogue");

        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["chatgpt/gpt-6.3-astra", "plain-chat"]
        );
        assert_eq!(models[0].context_length, Some(922_000));
    }

    #[test]
    fn float_and_string_token_limits_never_fail_the_catalog_parse() {
        // LiteLLM serializes many token limits as JSON floats (`1000000.0`) or
        // numeric strings, and a limit that is null or unparseable is absent,
        // not a reason to drop the whole catalog.
        let body = serde_json::json!({
            "data": [
                {
                    "model_group": "float-limits",
                    "max_input_tokens": 1000000.0,
                    "max_output_tokens": 65536.0
                },
                {
                    "model_group": "string-limits",
                    "max_input_tokens": "200000",
                    "max_output_tokens": "8192"
                },
                {
                    "model_group": "odd-limits",
                    "max_input_tokens": 12.5,
                    "max_output_tokens": null
                },
                {
                    "model_group": "negative-limit",
                    "max_input_tokens": -1,
                    "max_output_tokens": "not a number"
                }
            ]
        })
        .to_string();

        let models = parse_model_groups(body.as_bytes()).expect("catalogue");
        let by_id = |id: &str| models.iter().find(|model| model.id == id).expect(id);

        assert_eq!(models.len(), 4);
        assert_eq!(by_id("float-limits").context_length, Some(1_000_000));
        assert_eq!(by_id("float-limits").max_output_tokens, Some(65_536));
        assert_eq!(by_id("string-limits").context_length, Some(200_000));
        assert_eq!(by_id("string-limits").max_output_tokens, Some(8_192));
        assert_eq!(by_id("odd-limits").context_length, None);
        assert_eq!(by_id("odd-limits").max_output_tokens, None);
        assert_eq!(by_id("negative-limit").context_length, None);
        assert_eq!(by_id("negative-limit").max_output_tokens, None);
    }

    #[test]
    fn model_group_rows_map_the_gateway_metadata() {
        let body = serde_json::json!({
            "data": [
                {
                    "model_group": "gpt-4o",
                    "mode": "chat",
                    "supports_vision": true,
                    "max_input_tokens": 128000,
                    "max_output_tokens": 16384,
                    "supported_reasoning_efforts": ["low", "high", "none"],
                    "input_cost_per_token": 0.0000025,
                    "output_cost_per_token": "0.00001"
                },
                {
                    "model_group": "text-embedding-3-small",
                    "mode": "embedding"
                },
                {
                    "model_group": "claude-sonnet",
                    "max_input_tokens": 0,
                    "max_output_tokens": 0
                }
            ]
        })
        .to_string();

        let models = parse_model_groups(body.as_bytes()).expect("catalogue");

        assert_eq!(models.len(), 2);
        let gpt = &models[0];

        assert_eq!(gpt.id, "gpt-4o");
        assert_eq!(gpt.provider, None);
        assert_eq!(gpt.name, None);
        assert_eq!(gpt.context_length, Some(128_000));
        assert_eq!(gpt.max_output_tokens, Some(16_384));
        assert_eq!(gpt.supports_images, Some(true));
        assert_eq!(gpt.supports_reasoning, Some(true));
        assert_eq!(gpt.prompt_price.as_deref(), Some("2.5e-6"));
        assert_eq!(gpt.completion_price.as_deref(), Some("0.00001"));

        let profile = gpt.reasoning.as_ref().expect("reasoning profile");

        assert!(profile.supports(ReasoningEffort::Low));
        assert!(profile.supports(ReasoningEffort::High));
        assert!(!profile.supports(ReasoningEffort::Medium));

        let claude = &models[1];

        assert_eq!(claude.id, "claude-sonnet");
        assert_eq!(claude.context_length, None);
        assert_eq!(claude.max_output_tokens, None);
        assert_eq!(claude.supports_images, None);
        assert_eq!(claude.supports_reasoning, None);
        assert_eq!(claude.reasoning, None);
        assert_eq!(claude.prompt_price, None);
        assert_eq!(claude.completion_price, None);
    }

    #[test]
    fn a_plain_array_and_trimmed_group_names_are_accepted() {
        let body = r#"[
            {"model_group": "  chat-model  ", "mode": " CHAT ", "supports_vision": false},
            {"model_group": "   "},
            {"mode": "chat"},
            {"model_group": "missing-mode"}
        ]"#;

        let models = parse_model_groups(body.as_bytes()).expect("catalogue");

        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["chat-model", "missing-mode"]
        );
        assert_eq!(models[0].supports_images, Some(false));
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let body = br#"{"data":[{"model_group":"m","mode":"chat","litellm_model_name":"x","model_info":{"id":"y"}}],"total":1}"#;

        let models = parse_model_groups(body).expect("catalogue");

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "m");
    }

    #[test]
    fn a_malformed_or_non_list_body_is_rejected() {
        for body in [&b"not json"[..], b"\"text\"", b"null", b"{\"data\": 4}"] {
            let error = parse_model_groups(body).expect_err("malformed catalogue");

            assert!(
                error.to_string().contains("invalid LiteLLM model catalog"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_row_with_an_unusable_shape_is_dropped_rather_than_failing_the_catalog() {
        let body = serde_json::json!({
            "data": [
                { "model_group": 4 },
                "not an object",
                { "model_group": "gpt-4o", "mode": "chat" }
            ]
        })
        .to_string();

        let models = parse_model_groups(body.as_bytes()).expect("catalogue");

        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["gpt-4o"]
        );
    }

    #[test]
    fn lenient_metadata_fields_tolerate_other_json_spellings() {
        let body = serde_json::json!({
            "data": [
                {
                    "model_group": "gpt-4o",
                    "supports_vision": "true",
                    "supported_reasoning_efforts": ["low", 3, "", null]
                },
                {
                    "model_group": "no-vision",
                    "supports_vision": "false"
                }
            ]
        })
        .to_string();

        let models = parse_model_groups(body.as_bytes()).expect("catalogue");

        assert_eq!(models.len(), 2);
        assert_eq!(models[0].supports_images, Some(true));
        assert_eq!(models[1].supports_images, Some(false));
        let profile = models[0].reasoning.as_ref().expect("reasoning profile");
        assert!(profile.supports(ReasoningEffort::Low));
    }

    #[test]
    fn fallback_models_keep_only_non_blank_ids() {
        let body = br#"{"object":"list","data":[{"id":"gpt-4o"},{"id":"  "},{"id":" claude "}]}"#;

        let models = parse_fallback_models(body).expect("fallback");

        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["gpt-4o", "claude"]
        );
        assert!(models.iter().all(|model| model.provider.is_none()
            && model.name.is_none()
            && model.context_length.is_none()
            && model.supports_images.is_none()
            && model.reasoning.is_none()
            && model.prompt_price.is_none()));
    }

    #[test]
    fn key_info_reads_spend_budget_and_reset() {
        let body = br#"{"info":{"spend":1.25,"max_budget":"10.0","budget_reset_at":"2026-11-21T15:00:00.000Z"}}"#;

        let info = parse_key_info(body).expect("key info");

        assert_eq!(
            info,
            KeyInfo {
                spend: Some("1.25".to_owned()),
                max_budget: Some("10.0".to_owned()),
                budget_reset_at: Some(1_795_273_200),
            }
        );
    }

    #[test]
    fn key_info_tolerates_nulls_and_unix_reset_seconds() {
        let body = br#"{"info":{"spend":"0","max_budget":null,"budget_reset_at":1795273200}}"#;

        assert_eq!(
            parse_key_info(body).expect("key info"),
            KeyInfo {
                spend: Some("0".to_owned()),
                max_budget: None,
                budget_reset_at: Some(1_795_273_200),
            }
        );

        let absent = parse_key_info(br#"{"info":{}}"#).expect("empty info");

        assert_eq!(
            absent,
            KeyInfo {
                spend: None,
                max_budget: None,
                budget_reset_at: None,
            }
        );

        let bad_instant = parse_key_info(br#"{"info":{"budget_reset_at":"not-a-date"}}"#)
            .expect("bad instant stays unknown");

        assert_eq!(bad_instant.budget_reset_at, None);
    }

    #[test]
    fn malformed_key_info_is_rejected() {
        for body in [
            &b"not json"[..],
            b"{}",
            b"{\"info\":null}",
            b"{\"info\":[]}",
            b"{\"info\":{\"spend\":true}}",
            b"{\"info\":{\"max_budget\":{\"usd\":1}}}",
        ] {
            let error = parse_key_info(body).expect_err("malformed key info");

            assert_eq!(
                error.to_string(),
                "malformed provider stream: invalid LiteLLM key info response",
                "{body:?}"
            );
        }
    }

    #[test]
    fn reset_instant_parsing_validates_the_calendar_and_offsets() {
        for (value, expected) in [
            ("2026-11-21T15:00:00.000Z", Some(1_795_273_200)),
            ("2026-11-21T15:00:00Z", Some(1_795_273_200)),
            ("2026-11-21T15:00:00z", Some(1_795_273_200)),
            ("2026-11-21T15:00:00+00:00", Some(1_795_273_200)),
            ("2026-11-21T15:00:00-00:00", Some(1_795_273_200)),
            ("2026-11-21T15:00:00+02:00", Some(1_795_266_000)),
            ("2026-11-21T15:00:00-05:00", Some(1_795_291_200)),
            ("2027-01-01T00:30:00+02:00", Some(1_798_756_200)),
            ("2028-02-29T00:00:00Z", Some(1_835_395_200)),
            ("2028-02-29T12:00:00+00:00", Some(1_835_438_400)),
            ("2028-02-29T12:00:00-05:00", Some(1_835_456_400)),
            ("1970-01-01T00:00:00Z", Some(0)),
            ("1970-01-01T00:00:00+00:00", Some(0)),
            ("1970-01-01T00:00:00+01:00", None),
            ("1970-01-01T00:00:00-01:00", Some(3_600)),
            ("2026-02-29T00:00:00Z", None),
            ("2026-02-30T00:00:00Z", None),
            ("2026-04-31T00:00:00Z", None),
            ("2026-13-01T00:00:00Z", None),
            ("2026-00-10T00:00:00Z", None),
            ("2026-01-00T00:00:00Z", None),
            ("2026-01-01T-1:00:00Z", None),
            ("2026-01-01T00:-1:00Z", None),
            ("2026-01-01T00:00:-1Z", None),
            ("2026-01-01T00:60:00Z", None),
            ("2026-01-01T24:00:00Z", None),
            ("2026-01-01 00:00:00Z", None),
            ("2026-01-01T00:00:00", None),
            ("2026-01-01T00:00:00.Z", None),
            ("2026-11-21T15:00:00+24:00", None),
            ("2026-11-21T15:00:00+02:60", None),
            ("2026-11-21T15:00:00+2:00", None),
            ("2026-11-21T15:00:00+0200", None),
            ("2026-11-21T15:00:00+02", None),
            ("2026-11-21T15:00:00+ab:cd", None),
            ("2026-11-21T15:00:00+-2:00", None),
            ("2026-11-21T15:00:00 +02:00", None),
            ("2026-11-21T15:00:00+02:00Z", None),
            ("2026-11-21T15:00:00+02:00extra", None),
        ] {
            assert_eq!(parse_utc_instant(value), expected, "{value}");
        }
    }
}
