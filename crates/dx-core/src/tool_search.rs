//! Provider-neutral discovery of deferred schemas. Search sees metadata only;
//! registration and the dispatch gate remain the sources of tool authority.

use crate::tool::{BuiltinTool, ToolAction, ToolMetadata};
use std::collections::{BTreeSet, VecDeque};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tool::{
    Availability, Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput, ToolSpec,
};

pub const NAME: &str = "tool_search";
const GUIDANCE: &str = "Find and load MCP tool schemas for the next request. Search by keywords or exact qualified name.";
const SCHEMA_BYTES: usize = 32 * 1024;
const ACTIVE_NAMES: usize = 8;
const MAX_RESULTS: usize = 3;
pub(crate) const MAX_QUERY_BYTES: usize = 256;
const MAX_DESCRIPTION_BYTES: usize = 160;

#[derive(Clone)]
struct Schema {
    name: String,
    bytes: usize,
}

struct Candidate {
    schema: Schema,
    description: String,
}

/// The eligible metadata for a single call, not a handle to the registry.
#[derive(Clone)]
pub struct SearchScope(std::sync::Arc<[Candidate]>);

impl SearchScope {
    pub(crate) fn new(specs: impl Iterator<Item = ToolSpec>) -> Option<Self> {
        let candidates = specs
            .map(|spec| {
                let bytes = serde_json::to_vec(&spec).map_or(usize::MAX, |json| json.len());

                Candidate {
                    schema: Schema {
                        name: spec.name,
                        bytes,
                    },
                    description: spec.description,
                }
            })
            .collect::<Vec<_>>();

        (!candidates.is_empty()).then(|| Self(candidates.into()))
    }

    fn ranked(&self, query: &str) -> (bool, Vec<(usize, &Candidate)>) {
        let folded = query.to_lowercase();
        let exact = crate::mcp_name::split_model_name(&folded).is_some()
            && folded
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
        let terms = tokens(&folded).collect::<BTreeSet<_>>();
        let mut matches = self
            .0
            .iter()
            .filter_map(|candidate| {
                if exact {
                    return candidate
                        .schema
                        .name
                        .eq_ignore_ascii_case(query)
                        .then_some((usize::from(candidate.schema.name == query), candidate));
                }
                if terms.is_empty() {
                    return None;
                }

                let name = candidate.schema.name.to_lowercase();
                let description = candidate.description.to_lowercase();
                let mut in_name = 0;
                for term in &terms {
                    if tokens(&name).any(|token| token.starts_with(term)) {
                        in_name += 1;
                    } else if !tokens(&description).any(|token| token.starts_with(term)) {
                        return None;
                    }
                }

                Some((in_name, candidate))
            })
            .collect::<Vec<_>>();
        matches.sort_unstable_by(|(left_rank, left), (right_rank, right)| {
            right_rank
                .cmp(left_rank)
                .then_with(|| left.schema.name.cmp(&right.schema.name))
        });

        (exact, matches)
    }

    pub(crate) fn discover(&self, query: &str) -> Value {
        let (_, matches) = self.ranked(query);
        Value::Array(matches.into_iter().take(MAX_RESULTS).map(|(_, candidate)| {
            json!({"name": candidate.schema.name, "description": short_description(candidate)})
        }).collect())
    }

    fn find(&self, query: &str) -> ToolOutput {
        let (exact, matches) = self.ranked(query);
        let mut used = 0_usize;
        let mut oversized = false;
        let mut names = Vec::new();
        let mut lines = Vec::new();
        for (_, candidate) in matches {
            if !exact {
                if candidate.schema.bytes > SCHEMA_BYTES {
                    oversized = true;
                    continue;
                }
                if used + candidate.schema.bytes > SCHEMA_BYTES {
                    continue;
                }
                used += candidate.schema.bytes;
            }

            let name = &candidate.schema.name;
            names.push(name);
            lines.push(format!("{name}: {}", short_description(candidate)));
            if names.len() == MAX_RESULTS || exact {
                break;
            }
        }

        if names.is_empty() {
            lines.push(
                "No matching tools were loaded. Try a narrower keyword or an exact qualified name."
                    .to_owned(),
            );
        }
        if oversized {
            lines.push("Some schemas exceed the search budget; search by exact qualified name to load one alone.".to_owned());
        }

        let mut output = ToolOutput::text(lines.join("\n"));
        output.metadata = Some(json!({"selected": names}));

        output
    }

    /// Only resolve names returned by this search, against the same snapshot.
    pub(crate) fn apply(&self, activation: &mut Activation, metadata: &Value) {
        let Some(selected) = metadata.get("selected").and_then(Value::as_array) else {
            return;
        };
        let selected = selected.iter().take(MAX_RESULTS).filter_map(|name| {
            let name = name.as_str()?;
            self.0
                .iter()
                .find(|candidate| candidate.schema.name == name)
        });

        for candidate in selected.rev() {
            activation.activate(candidate.schema.clone());
        }
    }
}

fn short_description(candidate: &Candidate) -> &str {
    let description = candidate
        .description
        .lines()
        .next()
        .unwrap_or_default()
        .trim();
    let mut end = description.len().min(MAX_DESCRIPTION_BYTES);
    while !description.is_char_boundary(end) {
        end -= 1;
    }
    &description[..end]
}

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
}

/// Per-agent, transient least-to-most recently used schema order.
#[derive(Default)]
pub(crate) struct Activation(VecDeque<Schema>);

impl Activation {
    pub fn contains(&self, name: &str) -> bool {
        self.0.iter().any(|entry| entry.name == name)
    }

    fn activate(&mut self, schema: Schema) {
        self.0.retain(|entry| entry.name != schema.name);
        if schema.bytes > SCHEMA_BYTES {
            self.0.clear();
        }
        self.0.push_back(schema);

        while self.0.len() > ACTIVE_NAMES || (self.0.len() > 1 && self.bytes() > SCHEMA_BYTES) {
            self.0.pop_front();
        }
    }

    fn bytes(&self) -> usize {
        self.0
            .iter()
            .fold(0_usize, |total, entry| total.saturating_add(entry.bytes))
    }
}

pub struct ToolSearch;

#[derive(Deserialize)]
struct Arguments {
    query: String,
}

impl BuiltinTool for ToolSearch {
    const META: ToolMetadata = ToolMetadata {
        name: NAME,
        label: "Search tools",
        action: Some(&ToolAction::Search),
        guidance: Some((
            230,
            "Find MCP tools by keyword or exact name and load their schemas for the next request",
        )),
        log_name: true,
    };
}

#[async_trait]
impl Tool for ToolSearch {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: GUIDANCE.to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {"query": {"type": "string", "description": "Keywords or exact mcp__server__tool name (up to 256 UTF-8 bytes)"}},
                "required": ["query"],
                "additionalProperties": false,
            }),
        }
    }

    fn availability(&self, _caller: &crate::subagent::AgentId) -> Availability {
        // Conditionally offered by the agent, which owns the effective registry.
        Availability::Offered
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(
        &self,
        call: &ToolCall,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let Arguments { query } = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let query = query.trim();
        if query.is_empty() || query.len() > MAX_QUERY_BYTES {
            return Err(ToolError::InvalidArguments(format!(
                "query must contain 1–{MAX_QUERY_BYTES} UTF-8 bytes after trimming"
            )));
        }
        let scope = context
            .search_scope
            .as_ref()
            .ok_or_else(|| ToolError::Failed("no eligible deferred tools".to_owned()))?;

        Ok(scope.find(query))
    }
}
