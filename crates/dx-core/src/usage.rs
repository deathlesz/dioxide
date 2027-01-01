//! Provider-reported usage, exact money, and running totals that stay honest.

use serde::{Deserialize, Serialize};

use crate::ids::GenerationId;
use crate::metrics::ChargeSource;

/// Provider-reported usage for one generation.
///
/// Every field is optional on purpose: a missing value stays `None` and is
/// reported as unknown, never as zero.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,

    /// Prompt tokens served from a provider cache, when reported separately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,

    /// Prompt tokens written to a provider cache, when reported separately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,

    /// Reasoning tokens the provider counted. A subset of the output count, so
    /// it is displayed but never added to [`Usage::context_tokens`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,

    /// Decimal string so no currency precision is lost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<String>,

    /// Where the reported cost came from. Records written before provenance
    /// existed deserialize to `None` and are read as legacy/unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_source: Option<ChargeSource>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<GenerationId>,
}

/// Input shown in usage summaries. Subtract per request, before summing, so
/// inconsistent cache counters cannot erase another request's input.
pub fn uncached_input_tokens(
    input: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
) -> Option<u64> {
    Some(
        input?
            .saturating_sub(cache_read.unwrap_or_default())
            .saturating_sub(cache_write.unwrap_or_default()),
    )
}

impl Usage {
    pub fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cache_read_tokens.is_none()
            && self.cache_write_tokens.is_none()
            && self.reasoning_tokens.is_none()
            && self.cost_usd.is_none()
            && self.charge_source.is_none()
            && self.generation_id.is_none()
    }

    pub fn total_tokens(&self) -> Option<u64> {
        match (self.input_tokens, self.output_tokens) {
            (None, None) => None,
            (input, output) => Some(input.unwrap_or(0).saturating_add(output.unwrap_or(0))),
        }
    }

    /// Tokens the provider counted for the request that produced this usage.
    ///
    /// This is the baseline for context compaction. The input count is the
    /// provider's prompt token count, and the cache counts are subsets of it, so
    /// the prompt is counted once and only the output is added: adding the cache
    /// fields would inflate the baseline of every cached prompt. A usage record
    /// without an input count is not a usable baseline.
    pub fn context_tokens(&self) -> Option<u64> {
        let input = self.input_tokens?;

        Some(input.saturating_add(self.output_tokens.unwrap_or(0)))
    }

    /// Parse the exact decimal charge when the provider reported one.
    pub fn charge(&self) -> Option<Decimal> {
        self.cost_usd.as_deref().and_then(Decimal::parse)
    }

    /// The effective provenance of this record's charge.
    ///
    /// A cost without provenance, or carrying a contradictory `Unavailable`
    /// source, is a legacy record and is never treated as a reported cash
    /// charge. A record with no cost at all is unavailable (for example
    /// ChatGPT, which has no API cost).
    pub fn effective_charge_source(&self) -> ChargeSource {
        crate::metrics::effective_charge_source(self.cost_usd.as_deref(), self.charge_source)
    }

    /// Fill in fields this record does not know, keeping known values intact.
    pub fn fill_from(&mut self, other: &Self) {
        if self.input_tokens.is_none() {
            self.input_tokens = other.input_tokens;
        }

        if self.output_tokens.is_none() {
            self.output_tokens = other.output_tokens;
        }

        if self.cache_read_tokens.is_none() {
            self.cache_read_tokens = other.cache_read_tokens;
        }

        if self.cache_write_tokens.is_none() {
            self.cache_write_tokens = other.cache_write_tokens;
        }

        if self.reasoning_tokens.is_none() {
            self.reasoning_tokens = other.reasoning_tokens;
        }

        if self.cost_usd.is_none() {
            self.cost_usd.clone_from(&other.cost_usd);
        }

        if self.charge_source.is_none() {
            self.charge_source = other.charge_source;
        }

        if self.generation_id.is_none() {
            self.generation_id.clone_from(&other.generation_id);
        }
    }
}

/// One unit of [`Decimal`] is `10^-18`; the scale is the number of units in a
/// whole unit.
const SCALE: i128 = 1_000_000_000_000_000_000;

/// Exact money, scaled to 18 fractional digits.
///
/// Floating point cannot hold the per-request costs providers report (an
/// OpenRouter charge can be `0.0000004`), and reformatting a running `f64`
/// total rounds small charges away on every event. Every operation here stays
/// in scaled integers, so a total is exact however small its parts are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Decimal {
    units: i128,
}

impl Decimal {
    /// One cent: the threshold below which a positive cost is shown as `<$0.01`.
    pub const CENT: Self = Self { units: SCALE / 100 };

    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        let (negative, value) = match value.strip_prefix('-') {
            Some(value) => (true, value),
            None => (false, value),
        };
        let (value, exponent) = match value.find(['e', 'E']) {
            Some(position) => {
                let (value, exponent) = value.split_at(position);
                (value, exponent[1..].parse::<i32>().ok()?)
            }
            None => (value, 0),
        };
        let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
        let whole = whole.trim();
        let fraction = fraction.trim();

        if whole.is_empty() && fraction.is_empty() {
            return None;
        }

        let mut digits = String::with_capacity(whole.len() + fraction.len());

        digits.push_str(whole);
        digits.push_str(fraction);

        if digits.is_empty() || !digits.chars().all(|character| character.is_ascii_digit()) {
            return None;
        }

        let mut units = digits.parse::<i128>().ok()?;
        let fraction_len = i32::try_from(fraction.len()).ok()?;
        let shift = 18_i32.checked_add(exponent)?.checked_sub(fraction_len)?;

        if shift > 0 {
            units = units.checked_mul(10_i128.checked_pow(shift as u32)?)?;
        } else if shift < 0 {
            let divisor = 10_i128.checked_pow(shift.unsigned_abs())?;

            if units % divisor != 0 {
                return None;
            }

            units /= divisor;
        }

        Some(Self {
            units: if negative { -units } else { units },
        })
    }

    pub fn plus(self, other: Self) -> Self {
        Self {
            units: self.units.saturating_add(other.units),
        }
    }

    pub fn zero() -> Self {
        Self { units: 0 }
    }

    pub fn is_zero(self) -> bool {
        self.units == 0
    }

    pub fn render(self) -> String {
        let negative = self.units < 0;
        let units = self.units.unsigned_abs();
        let whole = units / SCALE as u128;
        let fraction = units % SCALE as u128;
        let mut rendered = format!("{whole}.{fraction:018}");
        let trimmed = rendered.trim_end_matches('0').to_owned();

        rendered = if trimmed.ends_with('.') {
            trimmed.trim_end_matches('.').to_owned()
        } else {
            trimmed
        };

        if negative {
            rendered.insert(0, '-');
        }

        rendered
    }

    /// Render with exactly `decimals` fractional digits, rounding half up.
    ///
    /// A display rounds; the total it comes from stays exact. At most 18
    /// fractional digits are representable, so a larger request is clamped.
    pub fn render_fixed(self, decimals: usize) -> String {
        let negative = self.units < 0;
        let units = self.units.unsigned_abs();
        let scale = SCALE as u128;
        let decimals = decimals.min(18);
        let factor = 10_u128.pow(decimals as u32);
        let whole = units / scale;
        let fraction = units % scale;
        let rounded = (fraction * factor + scale / 2) / scale;
        let (whole, rounded) = if rounded >= factor {
            (whole + 1, 0)
        } else {
            (whole, rounded)
        };
        let mut rendered = if decimals == 0 {
            whole.to_string()
        } else {
            format!("{whole}.{rounded:0width$}", width = decimals)
        };

        if negative && (whole != 0 || rounded != 0) {
            rendered.insert(0, '-');
        }

        rendered
    }
}

/// Compact a usage count to one decimal place with a K, M or B suffix.
pub fn compact_amount(value: u128) -> String {
    for (base, suffix) in [(1_000_000_000, "B"), (1_000_000, "M"), (1_000, "K")] {
        // Promote 999.95K to 1M rather than displaying 1000K (likewise for M).
        if value >= base - base / 20_000 {
            let rounded = value / base * 10 + (value % base * 10 + base / 2) / base;
            return if rounded.is_multiple_of(10) {
                format!("{}{suffix}", rounded / 10)
            } else {
                format!("{}.{}{suffix}", rounded / 10, rounded % 10)
            };
        }
    }
    value.to_string()
}

/// Mark incomplete usage totals with `+` and missing readings with a dash.
pub fn total_count(total: &Total<u64>) -> String {
    match total.value() {
        Some(value) => format!(
            "{}{}",
            compact_amount(value.into()),
            if total.is_partial() { "+" } else { "" }
        ),
        None => "—".to_owned(),
    }
}

/// Format an exact money amount for human-facing USD display.
///
/// A known zero reads `$0.00`, a positive amount below one cent reads `<$0.01`,
/// and every other amount is rounded half up to two decimals with a leading
/// `$`. Callers keep partial markers outside this string and never feed the
/// rounded display value back into accounting.
pub fn format_usd(amount: Decimal) -> String {
    if amount.is_zero() {
        "$0.00".to_owned()
    } else if amount > Decimal::zero() && amount < Decimal::CENT {
        "<$0.01".to_owned()
    } else {
        format!("${}", amount.render_fixed(2))
    }
}

/// Format a USD value carried as text, such as a journaled or event field.
///
/// Exact decimal text uses [`format_usd`]. Malformed text keeps its content
/// with a leading `$`, without doubling one already present, so legacy or
/// corrupt non-decimal values render as `$n/a` instead of losing the currency
/// unit.
pub fn format_usd_str(value: &str) -> String {
    if let Some(amount) = Decimal::parse(value) {
        format_usd(amount)
    } else if value.starts_with('$') {
        value.to_owned()
    } else {
        format!("${value}")
    }
}

impl std::fmt::Display for Decimal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.render())
    }
}

impl Serialize for Decimal {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.render())
    }
}

impl<'de> Deserialize<'de> for Decimal {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;

        Decimal::parse(&text).ok_or_else(|| serde::de::Error::custom("invalid exact decimal"))
    }
}

/// A value a [`Total`] can accumulate.
///
/// Addition saturates: an overflowed total must not read as a small one.
pub trait Countable: Copy {
    fn plus(self, other: Self) -> Self;
}

impl Countable for u64 {
    fn plus(self, other: Self) -> Self {
        self.saturating_add(other)
    }
}

impl Countable for Decimal {
    fn plus(self, other: Self) -> Self {
        Decimal::plus(self, other)
    }
}

/// An exact running total that remembers what it could not count.
///
/// A known reading is added exactly. An unknown reading makes the total
/// [`Total::is_partial`] instead of adding zero, and a total that has only ever
/// seen unknown readings stays unknown: [`Total::value`] is `None`, so a
/// consumer reports it as unknown rather than inventing a zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Total<T> {
    value: Option<T>,
    known: u64,
    eligible: u64,
}

impl<T> Default for Total<T> {
    fn default() -> Self {
        Self {
            value: None,
            known: 0,
            eligible: 0,
        }
    }
}

impl<T> Total<T> {
    /// Whether a reading this total should have counted was unknown.
    pub fn is_partial(&self) -> bool {
        self.known < self.eligible
    }

    /// How many readings contributed a known value.
    pub fn known(&self) -> u64 {
        self.known
    }

    /// How many readings were offered, including unknown ones.
    pub fn eligible(&self) -> u64 {
        self.eligible
    }
}

impl<T: Copy> Total<T> {
    /// The known part of the total, or `None` when no reading was known.
    pub fn value(&self) -> Option<T> {
        self.value
    }
}

impl<T: Countable> Total<T> {
    /// Record one reading; `None` marks the total partial instead of adding
    /// zero.
    pub fn record(&mut self, value: Option<T>) {
        self.eligible = self.eligible.saturating_add(1);

        if let Some(value) = value {
            self.known = self.known.saturating_add(1);
            self.value = Some(match self.value {
                Some(total) => total.plus(value),
                None => value,
            });
        }
    }

    /// Add another total's known subtotal and coverage counts.
    pub fn merge(&mut self, other: &Self) {
        self.value = match (self.value, other.value) {
            (None, None) => None,
            (Some(left), None) | (None, Some(left)) => Some(left),
            (Some(left), Some(right)) => Some(left.plus(right)),
        };
        self.known = self.known.saturating_add(other.known);
        self.eligible = self.eligible.saturating_add(other.eligible);
    }
}

impl<T> From<T> for Total<T> {
    fn from(value: T) -> Self {
        Self {
            value: Some(value),
            known: 1,
            eligible: 1,
        }
    }
}

impl<T: Serialize> Serialize for Total<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct Wire<'a, T: Serialize> {
            value: Option<&'a T>,
            partial: bool,
            known: u64,
            eligible: u64,
        }

        Wire {
            value: self.value.as_ref(),
            partial: self.is_partial(),
            known: self.known,
            eligible: self.eligible,
        }
        .serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Total<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Wire<T> {
            value: Option<T>,
            partial: bool,
            known: u64,
            eligible: u64,
        }

        let wire = Wire::<T>::deserialize(deserializer)?;

        if wire.known > wire.eligible {
            return Err(serde::de::Error::custom(
                "total known count cannot exceed eligible count",
            ));
        }

        if wire.partial != (wire.known < wire.eligible) {
            return Err(serde::de::Error::custom(
                "total partial flag does not match known/eligible counts",
            ));
        }

        if wire.value.is_some() != (wire.known > 0) {
            return Err(serde::de::Error::custom(
                "total value presence does not match known count",
            ));
        }

        Ok(Self {
            value: wire.value,
            known: wire.known,
            eligible: wire.eligible,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Decimal, Total, Usage};
    use crate::ids::GenerationId;

    #[test]
    fn a_total_round_trips_and_rejects_inconsistent_counts() {
        let mut total = Total::default();

        total.record(Some(4_u64));
        total.record(None);

        let encoded = serde_json::to_value(total).expect("serialize total");

        assert_eq!(
            encoded,
            serde_json::json!({
                "value": 4,
                "partial": true,
                "known": 1,
                "eligible": 2
            })
        );

        let decoded: Total<u64> = serde_json::from_value(encoded).expect("decode total");

        assert_eq!(decoded, total);
        assert_eq!(decoded.known(), 1);
        assert_eq!(decoded.eligible(), 2);

        for invalid in [
            serde_json::json!({"value": 4, "partial": false}),
            serde_json::json!({"value": 4, "partial": false, "known": 1}),
            serde_json::json!({"value": 4, "partial": false, "eligible": 1}),
            serde_json::json!({"value": 4, "partial": false, "known": 1, "eligible": 2}),
            serde_json::json!({"value": 4, "partial": true, "known": 1, "eligible": 1}),
            serde_json::json!({"value": 4, "partial": false, "known": 2, "eligible": 1}),
            serde_json::json!({"value": null, "partial": false, "known": 1, "eligible": 1}),
            serde_json::json!({"value": 4, "partial": false, "known": 0, "eligible": 0}),
        ] {
            assert!(
                serde_json::from_value::<Total<u64>>(invalid.clone()).is_err(),
                "inconsistent total was accepted: {invalid}"
            );
        }
    }

    #[test]
    fn decimal_arithmetic_is_exact() {
        let one = Decimal::parse("0.000000000000000001").expect("one");
        let two = Decimal::parse("0.000000000000000002").expect("two");

        assert_eq!(one.plus(two).render(), "0.000000000000000003");
        assert_eq!(Decimal::parse("1.5").expect("1.5").render(), "1.5");
        assert_eq!(Decimal::parse("1e-3").expect("1e-3").render(), "0.001");
        assert!(Decimal::parse("not-money").is_none());
    }

    #[test]
    fn unrepresentable_charges_are_rejected() {
        for value in [
            "1e2147483647",
            "1e-2147483648",
            "1.000000000000000000e-2147483648",
            "1.0000000000000000001",
            "1e-19",
        ] {
            assert_eq!(Decimal::parse(value), None, "{value}");
        }
        assert_eq!(Decimal::parse("1.0000000000000000000"), Decimal::parse("1"));
    }

    #[test]
    fn usd_text_fallback_keeps_currency_prefix() {
        for (input, expected) in [
            ("2.17543351", "$2.18"),
            ("0", "$0.00"),
            ("n/a", "$n/a"),
            ("$n/a", "$n/a"),
            ("not-money", "$not-money"),
        ] {
            assert_eq!(super::format_usd_str(input), expected, "{input}");
        }
    }

    #[test]
    fn usd_formats_exact_amounts_once() {
        for (input, expected) in [
            ("0", "$0.00"),
            ("0.00001", "<$0.01"),
            ("0.0099", "<$0.01"),
            ("0.01", "$0.01"),
            ("2.17543351", "$2.18"),
            ("4.999", "$5.00"),
        ] {
            let amount = Decimal::parse(input).expect("decimal");

            assert_eq!(super::format_usd(amount), expected, "{input}");
        }

        // Two sub-cent charges sum before display, so they round once to one cent.
        let charge = Decimal::parse("0.006").expect("charge");
        let mut total = Total::default();

        total.record(Some(charge));
        total.record(Some(charge));

        assert_eq!(
            total.value().map(super::format_usd),
            Some("$0.01".to_owned())
        );
        assert_eq!(
            super::format_usd(Decimal::parse("0.51").expect("partial")),
            "$0.51"
        );
    }

    #[test]
    fn decimal_renders_a_fixed_number_of_digits() {
        for (input, decimals, expected) in [
            ("0.0031", 3, "0.003"),
            ("0.28", 2, "0.28"),
            ("0.5", 2, "0.50"),
            ("19.999", 2, "20.00"),
            ("0.0004", 3, "0.000"),
        ] {
            let value = Decimal::parse(input).expect("decimal");

            assert_eq!(value.render_fixed(decimals), expected, "{input}");
        }
    }

    #[test]
    fn a_total_stays_exact_and_complete_while_every_reading_is_known() {
        let mut total = Total::default();

        total.record(Some(10_u64));
        total.record(Some(5));

        assert_eq!(total.value(), Some(15));
        assert!(!total.is_partial());
    }

    #[test]
    fn compact_usage_preserves_partial_and_unknown_totals() {
        let mut total = Total::default();
        assert_eq!(super::total_count(&total), "—");

        total.record(Some(12_345));
        assert_eq!(super::total_count(&total), "12.3K");
        total.record(None);
        assert_eq!(super::total_count(&total), "12.3K+");
        assert_eq!(super::compact_amount(999_950), "1M");
    }

    #[test]
    fn an_unknown_reading_makes_a_total_partial_instead_of_adding_zero() {
        let cases: [(Vec<Option<u64>>, Option<u64>, bool); 7] = [
            (vec![], None, false),
            (vec![None], None, true),
            (vec![None, None], None, true),
            (vec![Some(4)], Some(4), false),
            (vec![None, Some(4)], Some(4), true),
            (vec![Some(4), None], Some(4), true),
            (vec![Some(4), Some(6), None], Some(10), true),
        ];

        for (readings, value, partial) in cases {
            let mut total = Total::default();

            for reading in &readings {
                total.record(*reading);
            }

            assert_eq!(total.value(), value, "{readings:?}");
            assert_eq!(total.is_partial(), partial, "{readings:?}");
            assert_eq!(
                total.known(),
                readings.iter().filter(|reading| reading.is_some()).count() as u64,
                "{readings:?}"
            );
            assert_eq!(total.eligible(), readings.len() as u64, "{readings:?}");
        }
    }

    #[test]
    fn an_unparseable_cost_is_unknown_rather_than_zero() {
        let mut total = Total::default();

        total.record(Decimal::parse("0.25"));
        total.record(Decimal::parse("not-money"));

        assert_eq!(total.value().map(Decimal::render), Some("0.25".to_owned()));
        assert!(total.is_partial());

        let mut unreadable = Total::default();

        unreadable.record(Decimal::parse("not-money"));

        assert_eq!(unreadable.value(), None);
        assert!(unreadable.is_partial());
    }

    #[test]
    fn sub_microdollar_costs_sum_exactly() {
        let per_request = Decimal::parse("0.0000004").expect("cost");
        let mut total = Total::default();

        for _ in 0..1_000 {
            total.record(Some(per_request));
        }

        assert_eq!(
            total.value().map(Decimal::render),
            Some("0.0004".to_owned())
        );
        assert!(!total.is_partial());
    }

    #[test]
    fn a_usage_is_empty_only_while_every_field_is_unknown() {
        assert!(Usage::default().is_empty());

        // A reported zero is knowledge, not a gap, so it ends the empty state.
        let reported = [
            (
                "input",
                Usage {
                    input_tokens: Some(0),
                    ..Usage::default()
                },
            ),
            (
                "output",
                Usage {
                    output_tokens: Some(0),
                    ..Usage::default()
                },
            ),
            (
                "cache read",
                Usage {
                    cache_read_tokens: Some(0),
                    ..Usage::default()
                },
            ),
            (
                "cache write",
                Usage {
                    cache_write_tokens: Some(0),
                    ..Usage::default()
                },
            ),
            (
                "reasoning",
                Usage {
                    reasoning_tokens: Some(0),
                    ..Usage::default()
                },
            ),
            (
                "cost",
                Usage {
                    cost_usd: Some("0".to_owned()),
                    ..Usage::default()
                },
            ),
            (
                "generation",
                Usage {
                    generation_id: Some(GenerationId::new("gen-1")),
                    ..Usage::default()
                },
            ),
        ];

        for (field, usage) in reported {
            assert!(!usage.is_empty(), "{field} was reported");
        }
    }

    #[test]
    fn the_token_total_sums_what_the_provider_reported_and_stays_unknown_otherwise() {
        for (input, output, expected) in [
            (None, None, None),
            (Some(10), None, Some(10)),
            (None, Some(5), Some(5)),
            (Some(10), Some(5), Some(15)),
            (Some(u64::MAX), Some(1), Some(u64::MAX)),
            (Some(0), Some(0), Some(0)),
        ] {
            let usage = Usage {
                input_tokens: input,
                output_tokens: output,
                ..Usage::default()
            };

            assert_eq!(usage.total_tokens(), expected, "{input:?}/{output:?}");
        }
    }

    #[test]
    fn the_context_baseline_needs_an_input_count_and_ignores_token_subsets() {
        // Without an input count there is no baseline, even when the output is known.
        assert_eq!(
            Usage {
                output_tokens: Some(10),
                ..Usage::default()
            }
            .context_tokens(),
            None
        );

        // Cache and reasoning counts are subsets of the counts already added, so
        // counting them again would inflate every cached prompt.
        let cached = Usage {
            input_tokens: Some(1_000),
            output_tokens: Some(50),
            cache_read_tokens: Some(900),
            cache_write_tokens: Some(100),
            reasoning_tokens: Some(20),
            ..Usage::default()
        };

        assert_eq!(cached.context_tokens(), Some(1_050));
        assert_eq!(
            Usage {
                input_tokens: Some(7),
                ..Usage::default()
            }
            .context_tokens(),
            Some(7)
        );
    }

    #[test]
    fn filling_from_another_record_keeps_known_values_and_completes_the_gaps() {
        let generation = GenerationId::new("gen-2");
        let mut known = Usage {
            // A reported zero is a known value and must survive the merge.
            input_tokens: Some(0),
            cost_usd: Some("1.5".to_owned()),
            ..Usage::default()
        };
        let other = Usage {
            input_tokens: Some(999),
            output_tokens: Some(12),
            cache_read_tokens: Some(3),
            cache_write_tokens: Some(4),
            reasoning_tokens: Some(5),
            cost_usd: Some("2.0".to_owned()),
            charge_source: None,
            generation_id: Some(generation.clone()),
        };

        known.fill_from(&other);

        assert_eq!(
            known,
            Usage {
                input_tokens: Some(0),
                output_tokens: Some(12),
                cache_read_tokens: Some(3),
                cache_write_tokens: Some(4),
                reasoning_tokens: Some(5),
                cost_usd: Some("1.5".to_owned()),
                charge_source: None,
                generation_id: Some(generation),
            }
        );
    }

    #[test]
    fn filling_from_an_empty_record_changes_nothing() {
        let mut usage = Usage {
            input_tokens: Some(4),
            ..Usage::default()
        };
        let unchanged = usage.clone();

        usage.fill_from(&Usage::default());

        assert_eq!(usage, unchanged);
    }
}
