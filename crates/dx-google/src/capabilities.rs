//! Provisional, exact-ID capability rows.
//!
//! Every row is a *local* finding, not an official statement about model
//! currency, retirement, or account access. The evidence is the vendored
//! OpenCode Gemini protocol (`opencode/packages/ai/src/protocols/gemini.ts` and
//! its recordings/tests, commit `3281a5db…`) plus the installed Pi runtime
//! (`@earendil-works/pi-ai` 1.6.0: `dist/providers/data/google.json`,
//! `dist/api/google-shared.js`, `dist/api/google-generative-ai.js`).
//!
//! Lookups are by exact ID only. Nothing here infers a capability from an ID's
//! family at request time: an ID with no row falls back to
//! [`Capabilities::UNKNOWN`], which advertises nothing it cannot prove.

use dx_core::provider::{ReasoningEffort, ReasoningProfile};

/// How one model controls thinking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Thinking {
    /// No locally evidenced control: `thinkingConfig` is omitted entirely.
    None,
    /// Discrete levels, spelled the way the wire accepts them.
    Levels(&'static [&'static str]),
    /// Token budgets, plus whether `off` (`thinkingBudget: 0`) is evidenced.
    Budgets {
        off: bool,
        budgets: &'static [(ReasoningEffort, u32)],
    },
}

/// Everything the adapter needs to know about one model, from local evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Capabilities {
    /// `Some(true)` only where a local artifact shows or states image input.
    pub images: Option<bool>,
    pub thinking: Thinking,
    /// Whether function calls and responses carry explicit `id` fields.
    pub wire_call_ids: bool,
    /// Whether tool-result media may nest inside `functionResponse.parts`.
    pub nested_tool_media: bool,
    /// Whether a function call without a native signature is replayed behind
    /// Google's `skip_thought_signature_validator` marker.
    pub replay_marker: bool,
}

impl Capabilities {
    /// What an ID with no local evidence advertises.
    pub(crate) const UNKNOWN: Self = Self {
        images: None,
        thinking: Thinking::None,
        wire_call_ids: false,
        nested_tool_media: false,
        replay_marker: false,
    };

    /// A catalogued ID whose thinking control is not locally established.
    const fn default_only() -> Self {
        Self {
            images: Some(true),
            thinking: Thinking::None,
            wire_call_ids: false,
            nested_tool_media: false,
            replay_marker: false,
        }
    }

    /// A Gemini 3/4 row: level control, explicit call ids, nested tool media,
    /// and signature replay.
    const fn level(levels: &'static [&'static str]) -> Self {
        Self {
            images: Some(true),
            thinking: Thinking::Levels(levels),
            wire_call_ids: true,
            nested_tool_media: true,
            replay_marker: true,
        }
    }

    /// A hosted Gemma 4 row: level control only.
    const fn gemma(levels: &'static [&'static str]) -> Self {
        Self {
            images: Some(true),
            thinking: Thinking::Levels(levels),
            wire_call_ids: false,
            nested_tool_media: false,
            replay_marker: false,
        }
    }

    /// A Gemini 2.5 row: budget control with `off`, no call ids.
    const fn budgets(budgets: &'static [(ReasoningEffort, u32)]) -> Self {
        Self {
            images: Some(true),
            thinking: Thinking::Budgets { off: true, budgets },
            wire_call_ids: false,
            nested_tool_media: false,
            replay_marker: false,
        }
    }

    pub(crate) fn lookup(model: &str) -> Self {
        Self::known(model).unwrap_or(Self::UNKNOWN)
    }

    /// The row for this exact ID, when local evidence has one.
    pub(crate) fn known(model: &str) -> Option<Self> {
        ROWS.iter()
            .find(|(id, _)| *id == model)
            .map(|(_, capabilities)| *capabilities)
    }

    /// The reasoning levels this row offers, in dx's vocabulary.
    pub(crate) fn profile(self) -> ReasoningProfile {
        let efforts = match self.thinking {
            Thinking::None => Vec::new(),
            Thinking::Levels(levels) => levels.iter().map(|level| (*level).to_owned()).collect(),
            Thinking::Budgets { off: true, budgets } => std::iter::once("off".to_owned())
                .chain(budgets.iter().map(|(effort, _)| effort.label().to_owned()))
                .collect(),
            Thinking::Budgets {
                off: false,
                budgets,
            } => budgets
                .iter()
                .map(|(effort, _)| effort.label().to_owned())
                .collect(),
        };

        ReasoningProfile::from_efforts(&efforts, false)
    }
}

/// Levels both local adapters agree Gemini 3/4 accepts.
const LEVELS_ALL: &[&str] = &["minimal", "low", "medium", "high"];
/// Level rows whose local metadata leaves `minimal` unsupported.
const LEVELS_LOW_UP: &[&str] = &["low", "medium", "high"];
/// Gemma 4 lists only its two outer levels.
const LEVELS_GEMMA: &[&str] = &["minimal", "high"];

/// Desired budgets for `minimal`/`low`/`medium`/`high`, clamped per model below.
const PRO_BUDGETS: &[(ReasoningEffort, u32)] = &[
    (ReasoningEffort::Minimal, 128),
    (ReasoningEffort::Low, 1024),
    (ReasoningEffort::Medium, 8192),
    (ReasoningEffort::High, 24576),
];
const FLASH_BUDGETS: &[(ReasoningEffort, u32)] = PRO_BUDGETS;
/// Flash-Lite rejects a budget under 512, so only the smallest desired target is
/// raised to that floor; `low` is above it and keeps its value.
const LITE_BUDGETS: &[(ReasoningEffort, u32)] = &[
    (ReasoningEffort::Minimal, 512),
    (ReasoningEffort::Low, 1024),
    (ReasoningEffort::Medium, 8192),
    (ReasoningEffort::High, 24576),
];

const ROWS: &[(&str, Capabilities)] = &[
    // Phase-1 budget models: Pi's per-family tables
    // (`google-generative-ai.js:330-361`) with `off` as `thinkingBudget: 0`
    // (`google-shared.js:65-73`).
    ("gemini-2.5-pro", Capabilities::budgets(PRO_BUDGETS)),
    ("gemini-2.5-flash", Capabilities::budgets(FLASH_BUDGETS)),
    ("gemini-2.5-flash-lite", Capabilities::budgets(LITE_BUDGETS)),
    // Catalogued IDs whose thinking control is ambiguous: Pi's own family rule
    // misses these two (`gemini-pro-latest`, `gemini-robotics-er-2-preview`) and
    // no budget table covers the rest, so nothing is claimed.
    (
        "gemini-2.5-computer-use-preview-10-2025",
        Capabilities::default_only(),
    ),
    (
        "deep-research-preview-04-2026",
        Capabilities::default_only(),
    ),
    (
        "deep-research-max-preview-04-2026",
        Capabilities::default_only(),
    ),
    ("gemini-pro-latest", Capabilities::default_only()),
    ("gemini-robotics-er-2-preview", Capabilities::default_only()),
    // Level models. Recorded for `gemini-3.5-flash` (tool calls with ids, a
    // nested PDF in `functionResponse.parts`, signatures on the call and on a
    // trailing empty text part); the rest follow Pi's generated per-ID
    // `thinkingLevelMap`.
    ("gemini-3-flash-preview", Capabilities::level(LEVELS_ALL)),
    ("gemini-3.1-flash-lite", Capabilities::level(LEVELS_ALL)),
    (
        "gemini-3.1-flash-lite-preview",
        Capabilities::level(LEVELS_ALL),
    ),
    ("gemini-3.5-flash", Capabilities::level(LEVELS_ALL)),
    ("gemini-3.5-flash-lite", Capabilities::level(LEVELS_ALL)),
    ("gemini-3.6-flash", Capabilities::level(LEVELS_ALL)),
    ("gemini-flash-latest", Capabilities::level(LEVELS_ALL)),
    ("gemini-flash-lite-latest", Capabilities::level(LEVELS_ALL)),
    ("gemini-3.1-pro-preview", Capabilities::level(LEVELS_LOW_UP)),
    (
        "gemini-3.1-pro-preview-customtools",
        Capabilities::level(LEVELS_LOW_UP),
    ),
    ("gemini-3.7-flash", Capabilities::level(LEVELS_LOW_UP)),
    ("gemini-3.8-flash", Capabilities::level(LEVELS_LOW_UP)),
    ("gemini-4-argon", Capabilities::level(LEVELS_LOW_UP)),
    ("gemini-4-carbon", Capabilities::level(LEVELS_LOW_UP)),
    // `gemini-4-hydrogen`/`-neon` additionally list `xhigh`, which no local
    // artifact records on the wire, so the extended levels stay unoffered.
    ("gemini-4-hydrogen", Capabilities::level(LEVELS_LOW_UP)),
    ("gemini-4-neon", Capabilities::level(LEVELS_LOW_UP)),
    // Hosted Gemma 4: only the two outer levels are supported, and Pi's own
    // call-id rule gives non-Gemini IDs no explicit ids.
    ("gemma-4-26b-a4b-it", Capabilities::gemma(LEVELS_GEMMA)),
    ("gemma-4-31b-it", Capabilities::gemma(LEVELS_GEMMA)),
];
