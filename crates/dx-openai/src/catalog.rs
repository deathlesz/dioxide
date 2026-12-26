//! The `{"data": [...]}` catalogue body OpenAI-compatible routes return.
//!
//! The entries stay the route's own type: each adapter maps them onto
//! [`dx_core::provider::ModelInfo`] itself, because every route reports
//! context limits, modalities, reasoning efforts, and prices under its own keys.
//! Only the envelope and its bound are shared.

use std::fmt;
use std::marker::PhantomData;

use serde::Deserialize;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};

/// Most models accepted from one catalogue response.
///
/// The limit is enforced inside the sequence visitor so a dense body cannot
/// allocate an unbounded `Vec` before a post-parse check runs.
pub const MAX_MODEL_ENTRIES: usize = 10_000;

/// The bounded `data` array of a catalogue body, with every other key ignored.
#[derive(Debug)]
pub struct CatalogEntries<T>(Vec<T>);

impl<T> CatalogEntries<T> {
    pub fn into_entries(self) -> Vec<T> {
        self.0
    }
}

impl<'de, T> Deserialize<'de> for CatalogEntries<T>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(EntriesVisitor(PhantomData))
    }
}

/// A `Vec<T>` that refuses the entry after [`MAX_MODEL_ENTRIES`].
struct BoundedEntries<T>(Vec<T>);

impl<'de, T> Deserialize<'de> for BoundedEntries<T>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_seq(SequenceVisitor(PhantomData))
    }
}

/// Reads the catalogue object: `data` is the bounded array, and every other key
/// is skipped, so a route that also lists `object` or `total` still parses.
struct EntriesVisitor<T>(PhantomData<T>);

impl<'de, T> Visitor<'de> for EntriesVisitor<T>
where
    T: Deserialize<'de>,
{
    type Value = CatalogEntries<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an object with a bounded `data` model array")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut data = None;

        while let Some(key) = map.next_key::<String>()? {
            if key == "data" {
                data = Some(map.next_value::<BoundedEntries<T>>()?);
            } else {
                let _: de::IgnoredAny = map.next_value()?;
            }
        }

        let data = data.ok_or_else(|| de::Error::missing_field("data"))?;

        Ok(CatalogEntries(data.0))
    }
}

/// Reads the entry array and refuses the entry past the limit.
struct SequenceVisitor<T>(PhantomData<T>);

impl<'de, T> Visitor<'de> for SequenceVisitor<T>
where
    T: Deserialize<'de>,
{
    type Value = BoundedEntries<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "at most {MAX_MODEL_ENTRIES} model catalogue entries"
        )
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut data = Vec::with_capacity(sequence.size_hint().unwrap_or(0).min(MAX_MODEL_ENTRIES));

        while let Some(entry) = sequence.next_element::<T>()? {
            if data.len() >= MAX_MODEL_ENTRIES {
                return Err(de::Error::custom(format!(
                    "model catalogue exceeds {MAX_MODEL_ENTRIES} entries"
                )));
            }

            data.push(entry);
        }

        Ok(BoundedEntries(data))
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::{CatalogEntries, MAX_MODEL_ENTRIES};

    #[derive(Debug, Deserialize)]
    struct Entry {
        #[serde(default)]
        id: String,
    }

    fn catalogue(entries: usize) -> String {
        let mut body = String::from("{\"data\":[");

        for index in 0..entries {
            if index > 0 {
                body.push(',');
            }

            body.push_str("{\"id\":\"m\"}");
        }

        body.push_str("]}");
        body
    }

    #[test]
    fn the_entry_limit_is_enforced_while_deserializing() {
        let allowed: CatalogEntries<Entry> =
            serde_json::from_str(&catalogue(MAX_MODEL_ENTRIES)).expect("catalogue at the limit");
        let allowed = allowed.into_entries();

        assert_eq!(allowed.len(), MAX_MODEL_ENTRIES);
        assert_eq!(allowed[0].id, "m");

        let error =
            serde_json::from_str::<CatalogEntries<Entry>>(&catalogue(MAX_MODEL_ENTRIES + 1))
                .expect_err("catalogue over the limit");

        assert!(error.to_string().contains("exceeds"), "{error}");
    }

    #[test]
    fn catalog_requires_data_but_allows_empty_arrays_and_other_keys() {
        let entries: CatalogEntries<Entry> =
            serde_json::from_str(r#"{"object":"list","data":[{"id":"one"}]}"#).expect("catalogue");
        let entries = entries.into_entries();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "one");

        let empty: CatalogEntries<Entry> =
            serde_json::from_str(r#"{"data":[]}"#).expect("empty catalogue");

        assert!(empty.into_entries().is_empty());
        for body in ["{}", r#"{"error":"unavailable"}"#] {
            assert!(serde_json::from_str::<CatalogEntries<Entry>>(body).is_err());
        }
    }
}
