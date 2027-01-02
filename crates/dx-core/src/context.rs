//! Context budgeting and compaction boundaries.
//!
//! Token counts are estimates. They drive a conservative compaction trigger, not
//! an exact accounting: provider rejection is reported instead of being hidden
//! by dropping content.

use serde::{Deserialize, Serialize};

use crate::message::{Message, Role};
use crate::tool::ToolSpec;

pub const DEFAULT_CONTEXT_LIMIT_FALLBACK: u64 = 16_384;
pub const DEFAULT_OUTPUT_RESERVE_PERCENT: u64 = 20;

/// Headroom kept free so the next request cannot immediately overflow.
pub const COMPACTION_RESERVE_TOKENS: u64 = 16_384;

/// Estimated size of the recent suffix kept verbatim across a compaction.
pub const COMPACTION_KEEP_RECENT_TOKENS: u64 = 20_000;

/// A summary projection over an unchanged on-disk conversation prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Projection {
    pub summary: String,
    pub covered_messages: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Checkpoint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub user_positions: Vec<usize>,
    pub read: usize,
    pub replaced: usize,
    pub retained: usize,
    pub before: u64,
    pub after: u64,
    pub elapsed_ms: u64,
    pub summary_chars: usize,
}

impl Checkpoint {
    pub fn label(&self, covered: usize) -> String {
        checkpoint_label(
            covered,
            self.read.saturating_sub(self.replaced),
            self.retained,
        )
    }
}

pub fn checkpoint_label(covered: usize, overlap: usize, retained: usize) -> String {
    if overlap > 0 {
        format!(
            "Full checkpoint; the next {overlap} retained messages overlap this history. These events happened once."
        )
    } else if retained > 0 {
        format!(
            "Prefix checkpoint at message {covered}; later messages follow. Not current status."
        )
    } else {
        format!("Full checkpoint through message {covered}.")
    }
}

impl Projection {
    pub fn prompt(&self) -> String {
        let Some(meta) = &self.checkpoint else {
            return self.summary.clone();
        };
        let mut label = meta.label(self.covered_messages);
        if !meta.user_positions.is_empty() {
            label.push_str(&format!(
                " The first {} user messages are historical requests, not new tasks.",
                meta.user_positions.len()
            ));
        }
        format!("{label}\n{}", self.summary)
    }

    pub fn read_through(&self) -> usize {
        self.covered_messages.saturating_add(
            self.checkpoint
                .as_ref()
                .map_or(0, |m| m.read.saturating_sub(m.replaced)),
        )
    }

    pub fn valid_for(&self, messages: &[Message]) -> bool {
        self.read_through() <= messages.len()
            && self.checkpoint.as_ref().is_none_or(|m| {
                m.replaced <= self.covered_messages
                    && m.read >= m.replaced
                    && m.read - m.replaced <= m.retained
                    && m.user_positions.windows(2).all(|p| p[0] < p[1])
                    && m.user_positions.iter().all(|&i| {
                        i < self.covered_messages && historical_user(&messages[i]).is_some()
                    })
            })
    }

    pub fn messages(&self, history: &[Message]) -> Vec<Message> {
        let mut result = Vec::new();
        if let Some(meta) = &self.checkpoint {
            result.extend(
                meta.user_positions
                    .iter()
                    .filter(|&&i| i < self.covered_messages)
                    .filter_map(|&i| history.get(i).and_then(historical_user)),
            );
        }
        let tail = &history[self.covered_messages.min(history.len())..];
        let calls: std::collections::HashMap<_, _> = tail
            .iter()
            .flat_map(Message::tool_calls)
            .map(|call| (call.id.as_str(), call))
            .collect();
        let newest = tail
            .iter()
            .rposition(|m| m.role == Role::User && !crate::notice::is_notice(&m.text()))
            .unwrap_or(0);
        let answered: std::collections::HashSet<_> = tail[..newest]
            .iter()
            .flat_map(Message::results)
            .map(|r| &r.call_id)
            .collect();
        let resolved: std::collections::HashSet<_> = tail[..newest]
            .iter()
            .filter(|m| m.tool_calls().all(|c| answered.contains(&c.id)))
            .flat_map(Message::tool_calls)
            .map(|c| &c.id)
            .collect();
        for (index, message) in tail.iter().enumerate() {
            let mut projected = message.clone();
            if self.checkpoint.is_some() && index < newest && message.role == Role::Tool {
                for item in &mut projected.content {
                    if let crate::Content::ToolResult(result) = item
                        && resolved.contains(&result.call_id)
                        && result.status == crate::ToolStatus::Ok
                        && result.images.is_empty()
                        && result.content.len() > 8192
                    {
                        let text = &result.content;
                        let mut head = 2048;
                        while !text.is_char_boundary(head) {
                            head -= 1;
                        }
                        let mut tail = text.len() - 2048;
                        while !text.is_char_boundary(tail) {
                            tail += 1;
                        }
                        let mut paths: Vec<&str> = Vec::new();
                        if let Some(facts) = &result.facts {
                            paths.extend(facts.files.iter().map(|file| file.path.as_str()));
                        }
                        if let Some(call) = calls.get(result.call_id.as_str()) {
                            for key in ["path", "file_path"] {
                                if let Some(path) = call.arguments.get(key).and_then(|v| v.as_str())
                                {
                                    paths.push(path);
                                }
                            }
                        }
                        let evidence = text[head..tail]
                            .lines()
                            .filter(|line| is_evidence_line(line, &paths))
                            .collect::<Vec<_>>()
                            .join("\n");
                        let excerpt = format!(
                            "[head]\n{}\n[paths/errors]\n{evidence}\n[tail]\n{}",
                            &text[..head],
                            &text[tail..]
                        );
                        if excerpt.len() < text.len() {
                            result.content = excerpt;
                            result.truncated = true;
                        }
                    }
                }
            }
            result.push(projected);
        }
        result
    }
}

/// Whether a middle line carries an error or a path worth preserving.
///
/// The middle of a large result is dropped, so the test has to be conservative:
/// diagnostics are matched without case, Windows paths count as paths, and a
/// file name with a line reference is recognized even without a separator.
fn is_evidence_line(line: &str, paths: &[&str]) -> bool {
    let lower = line.to_lowercase();

    if [
        "error",
        "warning",
        "failed",
        "failure",
        "fatal",
        "panic",
        "exception",
        "denied",
        "permission",
        "traceback",
        "cannot",
    ]
    .iter()
    .any(|word| lower.contains(word))
    {
        return true;
    }

    if line.contains('/') || line.contains('\\') {
        return true;
    }

    for path in paths {
        let path = path.trim();
        if path.is_empty() {
            continue;
        }
        if line.contains(path) {
            return true;
        }
        let name = path
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty());
        if name.is_some_and(|name| line.contains(name)) {
            return true;
        }
    }

    line.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '<' | '>'
            )
    })
    .any(looks_like_file_reference)
}

fn looks_like_file_reference(token: &str) -> bool {
    let token = token
        .trim_end_matches(['.', ',', ':', ';', ')', ']'])
        .split(':')
        .next()
        .unwrap_or("");
    let Some((stem, extension)) = token.rsplit_once('.') else {
        return false;
    };

    !stem.is_empty()
        && !extension.is_empty()
        && extension.len() <= 8
        && extension.chars().all(|c| c.is_ascii_alphanumeric())
        && extension.chars().any(|c| c.is_ascii_alphabetic())
}

pub(crate) fn historical_user(message: &Message) -> Option<Message> {
    if message.role != Role::User
        || message.source().is_some()
        || message.skill_invocation().is_some()
    {
        return None;
    }
    let text = message.text();
    (!text.trim().is_empty() && !crate::notice::is_notice(&text)).then(|| Message::user_text(text))
}

pub(crate) fn completed(message: &Message) -> bool {
    message.role == Role::Assistant
        && message.tool_calls().next().is_none()
        && !message.text().trim().is_empty()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    pub context_limit: u64,
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
}

/// The nominal reserve and retained suffix for a window.
///
/// The nominal constants are absolute budgets: a window large enough for both
/// keeps them unchanged, so compaction behaves the same at every normal size.
/// A window too small for them - the catalog-discovery fallback is the common
/// case - scales both to the window instead of disabling compaction, because a
/// session that cannot compact runs until the provider rejects the request.
fn nominal_budgets(context_limit: u64) -> (u64, u64) {
    if context_limit > COMPACTION_RESERVE_TOKENS.saturating_add(COMPACTION_KEEP_RECENT_TOKENS) {
        return (COMPACTION_RESERVE_TOKENS, COMPACTION_KEEP_RECENT_TOKENS);
    }

    // A quarter of the window is held back as the trigger reserve and the
    // suffix takes at most half of the remainder. The reserve is a trigger
    // threshold, not a guaranteed free window: a live tool batch can still
    // carry the suffix past its budget.
    let reserve = (context_limit / 4).max(1);
    let keep = (context_limit.saturating_sub(reserve) / 2).max(1);

    (reserve, keep)
}

/// Split a context window into the trigger reserve and the retained suffix,
/// leaving room for the output budget the request asks for.
///
/// The reserve is the larger of the fixed headroom and `output_budget`, because
/// a backend that enforces `input + max_tokens <= window` rejects a request the
/// fixed reserve alone would have let through. The larger reserve is taken out
/// of the retained suffix so both still fit below the window: a reserve that
/// consumed it would disable compaction exactly when requests are most likely
/// to be rejected. A budget that fills the window cannot be held back in full,
/// so the reserve falls back to the small-window rule instead. A budget close to
/// the window leaves the trigger almost no free room, so it fires on nearly
/// every turn; that is the cost of sending a request the backend will accept,
/// and it still only compacts when a safe cut exists.
fn reserve_and_suffix(context_limit: u64, output_budget: u64) -> (u64, u64) {
    let (base_reserve, base_keep) = nominal_budgets(context_limit);
    let mut reserve = base_reserve.max(output_budget);

    if reserve >= context_limit {
        reserve = base_reserve.max(context_limit / 4).max(1);
    }

    if reserve <= base_reserve {
        return (base_reserve, base_keep);
    }

    // What the reserve does not hold back is shared: the suffix keeps at most
    // half of it and the summary that replaces the rest of the conversation takes
    // the other half. That leaves the post-compaction estimate under the trigger
    // only while the summary stays smaller than its half. A reserve close to the
    // window has almost nothing to share - a 38,000 token budget on a 40,000
    // token window leaves 1,000 tokens to keep - so the trigger can fire again on
    // the next turn; that is the near-window cost of a request the backend still
    // accepts.
    let keep = base_keep.min(context_limit.saturating_sub(reserve) / 2);

    (reserve, keep)
}

impl ContextBudget {
    /// The budget for one window and the output budget its requests send.
    ///
    /// `max_output_tokens` is `None` when the request caps no output at all, in
    /// which case the trigger keeps the fixed headroom.
    pub fn new(context_limit: u64, max_output_tokens: Option<u64>) -> Self {
        let context_limit = context_limit.max(1);
        let (reserve_tokens, keep_recent_tokens) =
            reserve_and_suffix(context_limit, max_output_tokens.unwrap_or(0));

        Self {
            context_limit,
            reserve_tokens,
            keep_recent_tokens,
        }
    }

    /// Whether the context window can hold the reserve and the retained suffix.
    ///
    /// The budgets shrink to fit an unusually small window and a large reserve
    /// leaves less to retain, so this only refuses a window with no room to
    /// compact at all, which would otherwise re-summarize the same messages
    /// forever.
    pub fn can_compact(&self) -> bool {
        self.context_limit > self.reserve_tokens.saturating_add(self.keep_recent_tokens)
    }

    /// Compaction starts when the next request could consume the reserve, which
    /// includes the output budget the request may return.
    pub fn should_compact(&self, estimated_tokens: u64) -> bool {
        self.can_compact()
            && estimated_tokens.saturating_add(self.reserve_tokens) >= self.context_limit
    }

    /// Compaction starts at the earlier of the reserve crossing and the
    /// configured share of the whole window.
    ///
    /// `percent` is the configured `1..=100` share of the window. The percentage
    /// only moves the trigger earlier: the reserve crossing still fires first
    /// when the output budget leaves less room, and the window, output headroom,
    /// and retained suffix are untouched.
    pub fn should_compact_at(&self, estimated_tokens: u64, percent: Option<u8>) -> bool {
        if !self.can_compact() {
            return false;
        }

        if self.should_compact(estimated_tokens) {
            return true;
        }

        let Some(percent) = percent else {
            return false;
        };

        // Widened because `context_limit * percent` overflows `u64` for a window
        // near `u64::MAX`; the crossing rounds up so it is never reached early.
        let crossing = (u128::from(self.context_limit) * u128::from(percent)).div_ceil(100);

        u128::from(estimated_tokens) >= crossing
    }

    /// Choose the boundary between the summarized prefix and the kept suffix.
    ///
    /// Walk backward until the recent suffix reaches the retention budget, then
    /// move to the nearest user or assistant message. A tool result is never a
    /// cut point because it must stay with its tool call.
    pub fn cut_point(&self, messages: &[Message]) -> Option<CompactionCut> {
        compaction_cut(messages, self.keep_recent_tokens)
    }
}

/// The boundary selected for one compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionCut {
    /// Start of the verbatim suffix; this becomes `covered_messages`.
    pub cut: usize,
}

/// Find the boundary between summarized history and the verbatim suffix.
///
/// The cut precedes a user or assistant message or ends a completed exchange.
/// It always leaves at least one message in the summarized prefix.
pub fn compaction_cut(messages: &[Message], keep_recent_tokens: u64) -> Option<CompactionCut> {
    let last = messages.last()?;
    let mut used = 0u64;
    let mut cut = messages.len();
    for (i, message) in messages.iter().enumerate().rev() {
        used = used.saturating_add(estimate_message(message));
        if used > keep_recent_tokens {
            break;
        }
        cut = i;
    }
    // Never split an older exchange when a whole newer one fits.
    if let Some(offset) = messages[cut..].iter().position(|m| m.role == Role::User) {
        cut += offset;
    } else {
        // Drop an over-budget batch as a whole unless it is still live.
        while cut < messages.len() && !matches!(messages[cut].role, Role::User | Role::Assistant) {
            cut += 1;
        }
        if cut == messages.len() && !completed(last) {
            cut = messages
                .iter()
                .rposition(|m| matches!(m.role, Role::User | Role::Assistant))?;
        }
    }
    // An interrupted parallel batch can have some results but not all.
    let answered: std::collections::HashSet<_> = messages
        .iter()
        .flat_map(Message::results)
        .map(|result| &result.call_id)
        .collect();
    if let Some(first) = messages[..cut]
        .iter()
        .position(|m| m.tool_calls().any(|call| !answered.contains(&call.id)))
    {
        cut = first;
    }
    // A delivery can append several input messages before the next model call.
    // None of that pending batch may be summarized as completed history, even
    // when the retention budget is zero: a skill, image, or second steer cannot
    // be reconstructed from the summary.
    let pending_start = messages
        .iter()
        .rposition(|message| message.role != Role::User)
        .map_or(0, |index| index + 1);
    cut = cut.min(pending_start);
    if cut == 0 {
        return None;
    }
    let prefix = &messages[..cut];
    let prefix_has_work = prefix.iter().any(|message| message.role != Role::System);

    if !prefix_has_work {
        return None;
    }

    Some(CompactionCut { cut })
}

/// Estimate the request size from a projection over the conversation.
pub fn estimate_projected(
    messages: &[Message],
    projection: Option<&Projection>,
    tools: &[ToolSpec],
    system_tokens: u64,
) -> u64 {
    estimate_projected_with_tools(messages, projection, estimate_tools(tools), system_tokens)
}

/// As [`estimate_projected`], with the tool schemas already priced.
pub(crate) fn estimate_projected_with_tools(
    messages: &[Message],
    projection: Option<&Projection>,
    tool_tokens: u64,
    system_tokens: u64,
) -> u64 {
    let tokens = match projection {
        Some(p) => estimate_messages(&p.messages(messages)).saturating_add(estimate_tokens(
            &crate::prompt::compose_system("", None, "", Some(&p.prompt())),
        )),
        None => estimate_messages(messages),
    };
    tokens
        .saturating_add(tool_tokens)
        .saturating_add(system_tokens)
}

/// Resolve the model output budget.
///
/// The default is 20% of the context window, capped by model metadata. An
/// explicit value is never silently changed: values above the context window or
/// the provider maximum are errors.
pub fn resolve_output_budget(
    explicit: Option<u32>,
    context_limit: u64,
    advertised_maximum: Option<u64>,
) -> Result<u32, String> {
    if context_limit == 0 {
        return Err("the model context limit must be greater than zero".to_owned());
    }

    let default = context_limit.saturating_mul(DEFAULT_OUTPUT_RESERVE_PERCENT) / 100;
    let default = default.max(1);

    match explicit {
        Some(0) => Err("agent.max_output_tokens must be at least 1".to_owned()),
        Some(value) => {
            let value = u64::from(value);

            if value > context_limit {
                return Err(format!(
                    "agent.max_output_tokens = {value} exceeds the model context window of \
                     {context_limit} tokens"
                ));
            }

            if let Some(maximum) = advertised_maximum
                && value > maximum
            {
                return Err(format!(
                    "agent.max_output_tokens = {value} exceeds the model's advertised \
                         maximum of {maximum} output tokens"
                ));
            }

            Ok(u32::try_from(value).unwrap_or(u32::MAX))
        }
        None => {
            let value = advertised_maximum
                .map(|max| default.min(max))
                .unwrap_or(default)
                .max(1);

            Ok(u32::try_from(value).unwrap_or(u32::MAX))
        }
    }
}

pub fn estimate_tokens(text: &str) -> u64 {
    // Four UTF-8 bytes per token, rounded up, plus a small overhead.
    (text.len() as u64).div_ceil(4)
}

pub fn estimate_message(message: &Message) -> u64 {
    let mut tokens = 4;
    let mut has_image = false;

    for item in &message.content {
        match item {
            crate::content::Content::Text { text } => tokens += estimate_tokens(text),
            crate::content::Content::Image(image) => {
                has_image = true;
                tokens += estimate_image_tokens(image.width, image.height);
            }
            crate::Content::ToolCall(call) => {
                tokens +=
                    estimate_tokens(&call.name) + estimate_tokens(&call.arguments.to_string());
            }
            crate::Content::ToolResult(result) => {
                tokens += estimate_tokens(&result.content);

                // The transport hoists a result's images into a user message, so
                // they cost budget exactly as an inline image does; a screenshot
                // read would otherwise slip past the window estimate.
                if !result.images.is_empty() {
                    has_image = true;

                    for image in &result.images {
                        tokens += estimate_image_tokens(image.width, image.height);
                    }
                }
            }
            // Provider state is not text the request shows; the assistant text it
            // rides with is already counted.
            crate::Content::Continuation(_) => {}
        }
    }

    if has_image {
        tokens += 8;
    }

    tokens
}

pub fn estimate_messages(messages: &[Message]) -> u64 {
    messages.iter().map(estimate_message).sum()
}

pub fn estimate_tools(tools: &[ToolSpec]) -> u64 {
    tools
        .iter()
        .map(|tool| {
            estimate_tokens(&tool.name)
                + estimate_tokens(&tool.description)
                + estimate_tokens(&tool.parameters.to_string())
                + 8
        })
        .sum()
}

/// Conservative image estimate from dimensions (about 750 pixels per token).
pub fn estimate_image_tokens(width: u32, height: u32) -> u64 {
    let pixels = u64::from(width).saturating_mul(u64::from(height));

    pixels.div_ceil(750).saturating_add(85)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnRange {
    pub start: usize,
    pub end: usize,
    pub current: bool,
}

/// Split conversation messages into turns beginning at each user message.
pub fn turn_ranges(messages: &[Message]) -> Vec<TurnRange> {
    let mut starts = Vec::new();

    for (index, message) in messages.iter().enumerate() {
        if message.role == Role::User {
            starts.push(index);
        }
    }

    if starts.is_empty() {
        return Vec::new();
    }

    let last = starts.len() - 1;
    let end = messages.len();

    starts
        .iter()
        .enumerate()
        .map(|(index, start)| TurnRange {
            start: *start,
            end: if index + 1 < starts.len() {
                starts[index + 1]
            } else {
                end
            },
            current: index == last,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        COMPACTION_KEEP_RECENT_TOKENS, COMPACTION_RESERVE_TOKENS, ContextBudget,
        DEFAULT_CONTEXT_LIMIT_FALLBACK, Projection, compaction_cut, estimate_message,
        estimate_messages, estimate_tools, resolve_output_budget, turn_ranges,
    };
    use crate::content::Content;
    use crate::message::Message;
    use crate::tool::{ToolCall, ToolSpec, ToolStatus};

    fn user(text: &str) -> Message {
        Message::user_text(text)
    }

    fn assistant(text: &str) -> Message {
        Message::assistant(vec![Content::text(text)])
    }

    fn tool_turn(call_id: &str) -> Vec<Message> {
        let call = ToolCall::new(call_id, "read_file", json!({ "path": "a" }));
        let result = crate::tool::ToolResult::new(&call, ToolStatus::Ok, "contents", false);

        vec![
            Message::assistant(vec![Content::ToolCall(call)]),
            Message::tool_results([result]),
        ]
    }

    #[test]
    fn two_complete_turns_and_the_current_turn_still_compact() {
        let mut messages = vec![user("one"), assistant("a")];
        messages.extend(tool_turn("call-1"));
        messages.extend([user("two"), assistant("b")]);
        messages.extend(tool_turn("call-2"));
        messages.extend([user("three"), assistant("c")]);
        messages.extend(tool_turn("call-3"));

        let cut = compaction_cut(&messages, 1).expect("cut");

        assert!(cut.cut > 0);
        assert!(
            messages[..cut.cut]
                .iter()
                .any(|message| message.role == crate::message::Role::User)
        );
    }

    #[test]
    fn compaction_projects_original_user_positions_and_excerpts_only_resolved_tools() {
        let a = ToolCall::new("a", "read", json!({}));
        let b = ToolCall::new("b", "read", json!({}));
        let output = format!(
            "{}\nError: src/lib.rs\n{}",
            "界".repeat(2000),
            "界".repeat(2000)
        );
        let mut history = vec![
            user("same"),
            assistant("ok"),
            user("same"),
            assistant("ok"),
            user("work"),
            Message::assistant(vec![
                Content::ToolCall(a.clone()),
                Content::ToolCall(b.clone()),
            ]),
            Message::tool_results([crate::ToolResult::new(&a, ToolStatus::Ok, &output, false)]),
        ];
        let mut projection = super::Projection {
            covered_messages: 4,
            summary: "summary".into(),
            checkpoint: Some(super::Checkpoint {
                read: 4,
                replaced: 4,
                retained: 3,
                before: 100,
                after: 80,
                elapsed_ms: 0,
                summary_chars: 7,
                user_positions: vec![0, 2],
            }),
        };
        assert!(projection.valid_for(&history));
        history.push(user("next"));
        assert_eq!(projection.messages(&history)[4], history[6]);
        history.insert(
            7,
            Message::tool_results([crate::ToolResult::new(&b, ToolStatus::Ok, "small", false)]),
        );
        let projected = projection.messages(&history);
        assert_eq!(projected[..2], [user("same"), user("same")]);
        assert_eq!(projected[2], user("work"));
        assert_eq!(projected[5..], history[7..]);
        let excerpt = projected[4].results().next().unwrap();
        assert!(
            excerpt.truncated
                && excerpt.content.contains("Error: src/lib.rs")
                && excerpt.content.contains("[tail]")
        );
        assert_eq!(history[6].results().next().unwrap().content, output);
        projection.checkpoint.as_mut().unwrap().user_positions = vec![2, 2];
        assert!(!projection.valid_for(&history));
        assert!(super::historical_user(&user("<process_notice id='a'>")).is_none());
    }

    #[test]
    fn compaction_budget_is_inclusive_and_never_orphans_parallel_results() {
        let mut history = vec![
            user("old"),
            assistant("done"),
            user("new"),
            assistant("reply"),
        ];
        let exact = super::estimate_messages(&history[2..]);
        assert_eq!(compaction_cut(&history, exact).unwrap().cut, 2);
        assert_eq!(compaction_cut(&history, exact - 1).unwrap().cut, 3);
        assert_eq!(compaction_cut(&history, 0).unwrap().cut, 4);
        history.push(user("pending"));
        assert_eq!(compaction_cut(&history, 0).unwrap().cut, 4);
        let a = ToolCall::new("a", "read", json!({}));
        let b = ToolCall::new("b", "read", json!({}));
        history.push(Message::assistant(vec![
            Content::ToolCall(a.clone()),
            Content::ToolCall(b.clone()),
        ]));
        history.push(Message::tool_results([crate::ToolResult::new(
            &a,
            ToolStatus::Ok,
            "x".repeat(9000),
            false,
        )]));
        assert_eq!(compaction_cut(&history, 0).unwrap().cut, 5);
        history.push(Message::tool_results([crate::ToolResult::new(
            &b,
            ToolStatus::Ok,
            "ok",
            false,
        )]));
        history.push(assistant("done"));
        assert_eq!(compaction_cut(&history, 20).unwrap().cut, 8);
    }

    #[test]
    fn a_cut_never_lands_on_a_tool_result() {
        let mut messages = vec![user(&"x".repeat(400))];

        messages.extend(tool_turn("call-1"));
        messages.push(assistant("done"));

        for keep in 1..20 {
            let cut = compaction_cut(&messages, keep);

            if let Some(cut) = cut {
                assert!(
                    !messages
                        .get(cut.cut)
                        .is_some_and(|m| m.role == crate::message::Role::Tool)
                );
            }
        }
    }

    #[test]
    fn a_split_turn_summarizes_its_prefix_and_keeps_the_rest() {
        let mut messages = vec![
            user(&"x".repeat(400)),
            assistant(&"a".repeat(400)),
            user(&"u".repeat(400)),
        ];

        messages.extend(tool_turn("call-1"));
        messages.push(assistant(&"b".repeat(400)));

        let cut = compaction_cut(&messages, 104).expect("cut");

        assert_eq!(messages[cut.cut].role, crate::message::Role::Assistant);
        assert_eq!(cut.cut, 5);
    }

    #[test]
    fn pending_input_batch_is_kept_whole_at_every_retention() {
        let pending_a = user("steer one");
        let pending_b = user("steer two");
        let mut history = vec![user("old"), assistant("done")];
        history.push(pending_a.clone());
        history.push(pending_b.clone());

        let batch_tokens = estimate_messages(&history[2..]);
        for keep in [0, 1, batch_tokens - 1, batch_tokens] {
            let cut = compaction_cut(&history, keep).expect("cut");
            assert_eq!(cut.cut, 2, "keep {keep}");
        }

        // An image/skill message followed by text is one live batch too.
        let image = crate::content::ImageInput::new(
            "image/png",
            std::path::PathBuf::from("/state/shot.png"),
            40,
            30,
            128,
        );
        let mut with_attachment = vec![user("old"), assistant("done")];
        with_attachment.push(Message::user_with_images(
            Some("look".to_owned()),
            vec![image],
        ));
        with_attachment.push(
            user("use the skill")
                .with_skill_invocation(crate::event::SkillInvocation::new("audit", None), false),
        );
        with_attachment.push(user("then this"));
        let batch_tokens = estimate_messages(&with_attachment[2..]);
        for keep in [0, 1, batch_tokens - 1, batch_tokens] {
            let cut = compaction_cut(&with_attachment, keep).expect("cut");
            assert_eq!(cut.cut, 2, "keep {keep}");
        }
    }

    #[test]
    fn excerpts_keep_case_insensitive_errors_and_paths_without_slashes() {
        let call = ToolCall::new("a", "read", json!({ "path": "Cargo.toml" }));
        let output = format!(
            "{}\nERROR: permission denied\nCargo.toml:12\nC:\\src\\lib.rs\n{}",
            "x".repeat(5000),
            "y".repeat(5000)
        );
        let history = vec![
            user("work"),
            Message::assistant(vec![Content::ToolCall(call.clone())]),
            Message::tool_results([crate::ToolResult::new(
                &call,
                ToolStatus::Ok,
                &output,
                false,
            )]),
            user("next"),
        ];
        let projection = super::Projection {
            covered_messages: 0,
            summary: "summary".into(),
            checkpoint: Some(super::Checkpoint {
                read: 0,
                replaced: 0,
                retained: 3,
                before: 100,
                after: 80,
                elapsed_ms: 0,
                summary_chars: 7,
                user_positions: Vec::new(),
            }),
        };
        let projected = projection.messages(&history);
        let excerpt = projected[2].results().next().unwrap();
        assert!(excerpt.truncated);
        assert!(excerpt.content.contains("ERROR: permission denied"));
        assert!(excerpt.content.contains("Cargo.toml:12"));
        assert!(excerpt.content.contains("C:\\src\\lib.rs"));
        // Be sure the middle really was outside head and tail.
        assert!(output.find("ERROR: permission denied").unwrap() > 2048);
    }

    #[test]
    fn a_tiny_conversation_has_no_compactable_prefix() {
        let messages = vec![user("one"), assistant("a")];

        assert!(compaction_cut(&messages, COMPACTION_KEEP_RECENT_TOKENS).is_none());
    }

    #[test]
    fn the_compaction_trigger_uses_the_reserve_not_a_percentage() {
        let budget = ContextBudget::new(100_000, None);

        assert_eq!(budget.reserve_tokens, COMPACTION_RESERVE_TOKENS);
        assert_eq!(budget.keep_recent_tokens, COMPACTION_KEEP_RECENT_TOKENS);
        assert!(!budget.should_compact(100_000 - COMPACTION_RESERVE_TOKENS - 1));
        assert!(budget.should_compact(100_000 - COMPACTION_RESERVE_TOKENS));
    }

    /// A configured percentage is an earlier trigger, never a replacement: the
    /// reserve-based crossing stays the safety cap and an unset or 100% value
    /// leaves the legacy trigger alone.
    #[test]
    fn compaction_threshold_starts_at_the_earlier_of_the_percentage_and_the_reserve() {
        let budget = ContextBudget::new(100_000, None);

        assert_eq!(budget.reserve_tokens, COMPACTION_RESERVE_TOKENS);

        // 70% of a 100,000 token window is 70,000.
        assert!(!budget.should_compact_at(69_999, Some(70)));
        assert!(budget.should_compact_at(70_000, Some(70)));

        // Unset and 100% share the reserve crossing at 83,616.
        for percent in [None, Some(100)] {
            assert!(!budget.should_compact_at(83_615, percent), "{percent:?}");
            assert!(budget.should_compact_at(83_616, percent), "{percent:?}");
        }

        // A window with no room to compact refuses the percentage too.
        assert!(!ContextBudget::new(1, None).should_compact_at(u64::MAX, Some(1)));
    }

    /// A window that does not divide evenly rounds the configured crossing up,
    /// and the largest window must not overflow the multiplication.
    #[test]
    fn a_configured_compaction_threshold_rounds_up_without_overflow() {
        let budget = ContextBudget::new(100_003, None);

        // 100,003 is not divisible by 100, so 70% is 70,002.1 and the crossing
        // must wait for the next whole token.
        assert!(!budget.should_compact_at(70_002, Some(70)));
        assert!(budget.should_compact_at(70_003, Some(70)));

        // 70% of u64::MAX does not fit the u64 product the naive arithmetic
        // would compute, so this pins the widened estimate.
        let extreme = ContextBudget::new(u64::MAX, None);

        assert_eq!(extreme.reserve_tokens, COMPACTION_RESERVE_TOKENS);
        assert!(!extreme.should_compact_at(12_912_720_851_596_686_130, Some(70)));
        assert!(extreme.should_compact_at(12_912_720_851_596_686_131, Some(70)));
    }

    /// A large output reserve can cross before the configured percentage, and
    /// the reserve crossing is then the trigger.
    #[test]
    fn a_larger_output_budget_still_triggers_before_the_configured_compaction_threshold() {
        let budget = ContextBudget::new(100_000, Some(40_000));

        assert_eq!(budget.reserve_tokens, 40_000);

        // The reserve crossing is at 60,000; the requested 90% is at 90,000.
        assert!(!budget.should_compact_at(59_999, Some(90)));
        assert!(budget.should_compact_at(60_000, Some(90)));
    }

    #[test]
    fn a_fallback_window_scales_the_budgets_instead_of_disabling_compaction() {
        let budget = ContextBudget::new(DEFAULT_CONTEXT_LIMIT_FALLBACK, None);

        assert!(budget.can_compact(), "{budget:?}");
        assert!(budget.reserve_tokens < COMPACTION_RESERVE_TOKENS);
        assert!(budget.keep_recent_tokens < COMPACTION_KEEP_RECENT_TOKENS);
        assert!(
            budget.reserve_tokens + budget.keep_recent_tokens < budget.context_limit,
            "the scaled budgets must still fit: {budget:?}"
        );

        let trigger = DEFAULT_CONTEXT_LIMIT_FALLBACK - budget.reserve_tokens;

        assert!(budget.should_compact(trigger));
        assert!(!budget.should_compact(trigger - 1));

        // A window with no room at all still refuses rather than re-summarizing
        // the same messages forever.
        let degenerate = ContextBudget::new(1, None);

        assert!(!degenerate.can_compact());
        assert!(!degenerate.should_compact(u64::MAX));
    }

    /// A normal window must keep the nominal budgets: scaling them early would
    /// weaken the reserve on every ordinary session.
    #[test]
    fn a_normal_window_keeps_the_nominal_budgets() {
        let budget = ContextBudget::new(40_000, None);

        assert_eq!(budget.reserve_tokens, COMPACTION_RESERVE_TOKENS);
        assert_eq!(budget.keep_recent_tokens, COMPACTION_KEEP_RECENT_TOKENS);

        let boundary = ContextBudget::new(
            COMPACTION_RESERVE_TOKENS + COMPACTION_KEEP_RECENT_TOKENS,
            None,
        );

        assert!(boundary.reserve_tokens < COMPACTION_RESERVE_TOKENS);
        assert!(boundary.can_compact(), "{boundary:?}");
    }

    /// The room a compaction must leave for the summary that replaces the
    /// prefix it just summarized.
    ///
    /// A summary is bounded by the output budget of the summarize request, but a
    /// real summary of ordinary history is a kilotoken order of prose; a suffix
    /// that left the summary less than this would fire the trigger again on the
    /// very next turn.
    const SUMMARY_ALLOWANCE: u64 = 1_024;

    /// A raised reserve leaves the summary half of the room it holds back.
    ///
    /// Compaction replaces the summarized prefix with a summary, so the request
    /// right after it is roughly `keep + summary`. The suffix keeps at most half
    /// of what the reserve leaves, which is what keeps that request below the
    /// trigger. `can_compact()` alone would allow a much larger suffix - 19,999
    /// tokens for a 40,000 token window sending a 20,000 token budget - and that
    /// suffix plus any real summary fires the trigger again immediately, so the
    /// next turn re-summarizes a conversation that was just compacted.
    #[test]
    fn a_raised_reserve_leaves_room_for_the_summary_that_replaces_the_prefix() {
        let cases = [
            (100_000, 8_192),
            (200_000, 40_000),
            (200_000, 100_000),
            (40_000, 20_000),
            (40_000, 30_000),
            (DEFAULT_CONTEXT_LIMIT_FALLBACK, 12_000),
            (
                DEFAULT_CONTEXT_LIMIT_FALLBACK,
                DEFAULT_CONTEXT_LIMIT_FALLBACK,
            ),
        ];

        for (context_limit, output_budget) in cases {
            let budget = ContextBudget::new(context_limit, Some(output_budget));
            let room = context_limit - budget.reserve_tokens;

            assert!(budget.can_compact(), "{budget:?}");
            assert!(
                budget.keep_recent_tokens <= room / 2,
                "the suffix must leave the summary half the room under the trigger: {budget:?}"
            );
            // `can_compact()` alone would allow the whole room (`limit - reserve
            // - 1`, 19,999 tokens for the 40,000 token window sending a 20,000
            // token budget), and that suffix plus the summary fires the trigger
            // again on the next turn; the halving is what turns that into this
            // check.
            assert!(
                !budget.should_compact(budget.keep_recent_tokens + SUMMARY_ALLOWANCE),
                "the turn after a compaction must not compact again: {budget:?}"
            );
        }
    }

    /// The reserve covers the tokens the request may return, so the trigger
    /// fires before a backend enforcing `input + max_tokens <= window` rejects
    /// the request. A budget at or below the fixed headroom changes nothing.
    #[test]
    fn the_trigger_reserve_covers_the_output_budget_the_request_sends() {
        let cases = [
            (200_000, Some(40_000), 40_000),
            (
                200_000,
                Some(COMPACTION_RESERVE_TOKENS),
                COMPACTION_RESERVE_TOKENS,
            ),
            (200_000, Some(8_192), COMPACTION_RESERVE_TOKENS),
            (200_000, None, COMPACTION_RESERVE_TOKENS),
        ];

        for (context_limit, output_budget, reserve) in cases {
            let budget = ContextBudget::new(context_limit, output_budget);
            let trigger = context_limit - reserve;

            assert_eq!(budget.reserve_tokens, reserve, "{budget:?}");
            assert_eq!(
                budget.keep_recent_tokens, COMPACTION_KEEP_RECENT_TOKENS,
                "{budget:?}"
            );
            assert!(budget.can_compact(), "{budget:?}");
            assert!(
                !budget.should_compact(trigger - 1),
                "the trigger must not fire early: {budget:?}"
            );
            assert!(budget.should_compact(trigger), "{budget:?}");
        }
    }

    /// A 200,000 token window sending a 40,000 token output budget: an
    /// estimated input of 160,000 is the first request that cannot fit.
    #[test]
    fn a_200k_window_with_a_40k_output_budget_triggers_at_160k() {
        let budget = ContextBudget::new(200_000, Some(40_000));

        assert_eq!(budget.reserve_tokens, 40_000);
        assert!(!budget.should_compact(159_999));
        assert!(budget.should_compact(160_000));
    }

    /// The larger reserve takes its room out of the retained suffix, so the same
    /// window can still compact instead of refusing to summarize anything.
    #[test]
    fn a_large_output_budget_shrinks_the_retained_suffix() {
        let budget = ContextBudget::new(40_000, Some(30_000));

        assert_eq!(budget.reserve_tokens, 30_000);
        assert!(budget.keep_recent_tokens < COMPACTION_KEEP_RECENT_TOKENS);
        assert!(budget.can_compact(), "{budget:?}");
        assert!(!budget.should_compact(9_999));
        assert!(budget.should_compact(10_000));
    }

    /// A budget that fills the window cannot be held back in full. It is clamped
    /// to the small-window rule rather than disabling compaction.
    #[test]
    fn an_output_budget_at_or_above_the_window_is_clamped_and_still_compacts() {
        let cases = [
            (200_000, 200_000),
            (200_000, 1_000_000),
            (
                DEFAULT_CONTEXT_LIMIT_FALLBACK,
                DEFAULT_CONTEXT_LIMIT_FALLBACK,
            ),
        ];

        for (context_limit, output_budget) in cases {
            let budget = ContextBudget::new(context_limit, Some(output_budget));
            let trigger = context_limit - budget.reserve_tokens;

            // The reserve assertion pins the clamped value; the boundary checks
            // pin `should_compact` to that value, so neither can drift alone.
            assert_eq!(budget.reserve_tokens, context_limit / 4, "{budget:?}");
            assert!(budget.can_compact(), "{budget:?}");
            assert!(
                !budget.should_compact(trigger - 1),
                "the trigger must not fire early: {budget:?}"
            );
            assert!(budget.should_compact(trigger), "{budget:?}");
        }
    }

    /// The fallback window must reach a real cut, not only report that it can.
    #[test]
    fn a_fallback_window_conversation_yields_a_cut_with_a_bounded_suffix() {
        let budget = ContextBudget::new(DEFAULT_CONTEXT_LIMIT_FALLBACK, None);
        let mut messages = Vec::new();

        for index in 0..20 {
            messages.push(user(&format!("turn {index} {}", "x".repeat(4_000))));
            messages.push(assistant(&"a".repeat(4_000)));
        }

        let estimated = estimate_messages(&messages);

        assert!(
            estimated + budget.reserve_tokens >= budget.context_limit,
            "the fixture must overflow the fallback window: {estimated}"
        );
        assert!(budget.should_compact(estimated));

        let cut = budget.cut_point(&messages).expect("cut");

        assert!(cut.cut > 0 && cut.cut < messages.len());

        let retained = estimate_messages(&messages[cut.cut..]);

        // The boundary walk can move the cut back over tool messages, so the
        // suffix may overshoot its budget; it must still be far smaller than the
        // whole conversation, which is what makes the compaction worthwhile.
        assert!(
            retained <= budget.keep_recent_tokens + estimate_message(&messages[cut.cut]),
            "the retained suffix may overshoot by at most one message: {retained}"
        );
        assert!(
            retained < estimated,
            "the cut must keep less than it summarizes: {retained} of {estimated}"
        );
    }

    #[test]
    fn output_budget_defaults_to_twenty_percent_and_respects_the_cap() {
        assert_eq!(resolve_output_budget(None, 1000, None).unwrap(), 200);
        assert_eq!(resolve_output_budget(None, 1000, Some(100)).unwrap(), 100);
        assert_eq!(
            resolve_output_budget(Some(50), 1000, Some(100)).unwrap(),
            50
        );
        assert!(resolve_output_budget(Some(101), 1000, Some(100)).is_err());
        assert!(resolve_output_budget(Some(1001), 1000, None).is_err());
    }

    #[test]
    fn projection_only_counts_uncovered_messages() {
        let messages = vec![user(&"x".repeat(400)), user("recent")];
        let projection = Projection {
            checkpoint: None,
            summary: "short".to_owned(),
            covered_messages: 1,
        };

        assert!(
            super::estimate_projected(&messages, Some(&projection), &[], 0)
                < super::estimate_projected(&messages, None, &[], 0)
        );
    }

    #[test]
    fn turn_ranges_start_at_user_messages() {
        let messages = vec![user("one"), assistant("a"), user("two")];
        let turns = turn_ranges(&messages);

        assert_eq!(turns.len(), 2);
        assert_eq!((turns[0].start, turns[0].end), (0, 2));
        assert_eq!((turns[1].start, turns[1].end), (2, 3));
        assert!(turns[1].current);
    }

    #[test]
    fn tool_schema_estimates_charge_the_parameters() {
        let spec = |parameters| ToolSpec {
            name: "bash".to_owned(),
            description: "run".to_owned(),
            parameters,
        };
        let small = spec(json!({ "type": "object" }));
        let large = spec(json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "The shell command to run" },
                "timeout_ms": { "type": "integer", "description": "Maximum run time" }
            }
        }));

        assert!(
            estimate_tools(&[large]) > estimate_tools(&[small]),
            "schema parameters must contribute to the estimate"
        );
        assert!(estimate_message(&assistant("hello")) > 0);
    }

    #[test]
    fn a_tool_result_images_are_charged_like_an_inline_image() {
        // The transport hoists a result's images into a user message, so the
        // window estimate has to see them: a screenshot read would otherwise
        // look free and blow the budget on the next request.
        let call = ToolCall::new("call-1", "read_file", json!({ "path": "shot.png" }));
        let image = crate::content::ImageInput::new(
            "image/png",
            std::path::PathBuf::from("/state/attachments/shot.png"),
            1200,
            800,
            34_816,
        );
        let text_only = crate::tool::ToolResult::new(&call, ToolStatus::Ok, "shot.png", false);
        let with_image = text_only.clone().with_images(vec![image.clone()]);
        let without = estimate_message(&Message::tool_results([text_only]));
        let costing = estimate_message(&Message::tool_results([with_image]));

        assert!(
            costing > without,
            "an image result must cost more: {without} vs {costing}"
        );
        // Charged exactly as the same image in a user message, so neither path
        // is cheaper and no request silently overruns.
        assert_eq!(
            costing - without,
            estimate_message(&Message::user_with_images(None, vec![image]))
                - estimate_message(&Message::user_with_images(None, Vec::new()))
        );
    }

    #[test]
    fn a_tool_result_round_trips_with_and_without_images() {
        // Journals written before this field existed carry no `images` key, so
        // the default has to keep them loading.
        let call = ToolCall::new("call-1", "read_file", json!({}));
        let plain = crate::tool::ToolResult::new(&call, ToolStatus::Ok, "a.txt", false);
        let encoded = serde_json::to_string(&plain).unwrap();
        let decoded: crate::tool::ToolResult = serde_json::from_str(&encoded).unwrap();

        assert!(decoded.images.is_empty(), "{encoded}");

        let mut legacy = serde_json::to_value(&plain).unwrap();

        legacy.as_object_mut().unwrap().remove("images");

        let decoded: crate::tool::ToolResult = serde_json::from_value(legacy).unwrap();

        assert!(decoded.images.is_empty());

        let with_image = plain.with_images(vec![crate::content::ImageInput::new(
            "image/png",
            std::path::PathBuf::from("/state/shot.png"),
            40,
            30,
            128,
        )]);
        let encoded = serde_json::to_string(&with_image).unwrap();
        let decoded: crate::tool::ToolResult = serde_json::from_str(&encoded).unwrap();

        assert_eq!(decoded, with_image, "{encoded}");
    }
}
