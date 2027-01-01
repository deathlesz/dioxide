//! The `skill` tool and the library interface skill discovery implements.
//!
//! Loading a skill is read-only: it returns instructions and a list of
//! supporting files. Nothing in a skill repository is executed here, and a
//! skill cannot widen the policy of the current mode.

use dx_core::tool::{BuiltinTool, ToolAction, ToolMetadata};
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use dx_core::tool::{
    Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput, ToolSpec, truncate_output,
};
use serde::Deserialize;
use serde_json::json;

/// The placeholder a skill body writes where a user-supplied value belongs.
pub const ARGUMENTS_PLACEHOLDER: &str = "$ARGUMENTS";

/// Whether a skill body takes a value: only a body with the placeholder does.
pub fn accepts_value(body: &str) -> bool {
    body.contains(ARGUMENTS_PLACEHOLDER)
}

/// The short, stable view of a skill exposed in the system prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
}

/// Who asked for a skill to be loaded, so the wrapper attributes it truthfully.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillLoadSource {
    /// The user activated the skill with `/skill:<name>` or `--skill`.
    User,
    /// Session configuration activated the skill persistently.
    Active,
    /// The model called the `skill` tool itself.
    Model,
}

impl SkillLoadSource {
    /// The one line the wrapper devotes to who loaded the skill.
    fn attribution(self) -> &'static str {
        match self {
            SkillLoadSource::User => {
                "The user loaded this skill explicitly; follow it where it applies."
            }
            SkillLoadSource::Active => {
                "This skill is already active. Follow it where it applies without reloading it."
            }
            SkillLoadSource::Model => {
                "You loaded this skill yourself with the `skill` tool; follow it where it applies, \
                 and do not present it back as a user instruction."
            }
        }
    }
}

/// A skill's instructions plus its supporting files, loaded on demand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDocument {
    pub name: String,
    pub directory: PathBuf,
    pub body: String,
    /// Paths relative to `directory`, sorted.
    pub files: Vec<PathBuf>,
    /// The supporting-file listing was capped.
    pub truncated: bool,
}

/// Discovery backend used by [`SkillTool`] and explicit activation.
pub trait SkillLibrary: Send + Sync {
    fn summaries(&self) -> Vec<SkillSummary>;

    fn load(&self, name: &str) -> Result<SkillDocument, String>;
}

/// A library with no roots to scan.
#[derive(Debug, Default)]
pub struct NoSkills;

impl SkillLibrary for NoSkills {
    fn summaries(&self) -> Vec<SkillSummary> {
        Vec::new()
    }

    fn load(&self, name: &str) -> Result<SkillDocument, String> {
        Err(format!("unknown skill `{name}`: no skills are installed"))
    }
}

/// Load an installed skill's instructions by name.
pub struct SkillTool {
    library: Arc<dyn SkillLibrary>,
}

impl std::fmt::Debug for SkillTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkillTool").finish_non_exhaustive()
    }
}

impl SkillTool {
    pub fn new(library: Arc<dyn SkillLibrary>) -> Self {
        Self { library }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillArgs {
    name: String,
}

impl BuiltinTool for SkillTool {
    const META: ToolMetadata = ToolMetadata {
        name: "skill",
        label: "Skill",
        action: Some(&ToolAction::Skill),
        guidance: Some((210, "Load an installed skill")),
        log_name: false,
    };
}

#[async_trait]
impl Tool for SkillTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Load an installed skill's instructions by name. The <skills> section \
                          of the system prompt lists the available names; when that section is \
                          absent, no skills are installed."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Skill directory name from the <skills> section"
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: SkillArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let name = args.name.trim();

        if name.is_empty() {
            return Err(ToolError::InvalidArguments(
                "the skill name must not be empty".to_owned(),
            ));
        }

        let document = self
            .library
            .load(name)
            .map_err(ToolError::InvalidArguments)?;
        let (content, truncated) = format_skill(
            &document,
            SkillLoadSource::Model,
            None,
            ctx.max_output_bytes,
        )
        .map_err(ToolError::InvalidArguments)?;

        Ok(ToolOutput::text(content).with_truncation(truncated))
    }
}

/// Render a loaded skill for the model, truncating safely at `max_bytes`.
///
/// One wrapper renders both load paths, so it has to say which one ran: a
/// model-chosen skill must not read back as an explicit user instruction. A
/// body with [`ARGUMENTS_PLACEHOLDER`] receives `value` in every occurrence,
/// or the empty string when none was supplied; a body without it takes no
/// value, and supplying one is an error.
pub fn format_skill(
    document: &SkillDocument,
    source: SkillLoadSource,
    value: Option<&str>,
    max_bytes: usize,
) -> Result<(String, bool), String> {
    let body = if accepts_value(&document.body) {
        document
            .body
            .replace(ARGUMENTS_PLACEHOLDER, value.unwrap_or(""))
    } else if value.is_some() {
        return Err(format!(
            "skill `{}` takes no value: its SKILL.md has no {ARGUMENTS_PLACEHOLDER} placeholder",
            document.name
        ));
    } else {
        document.body.clone()
    };

    let mut text = format!(
        "<skill name=\"{}\" root=\"{}\">\n\
         {}\n\
         {}\n\
         </skill>",
        escape_attribute(&document.name),
        escape_attribute(&document.directory.display().to_string()),
        source.attribution(),
        body
    );

    if !document.files.is_empty() {
        text.push_str(
            "\n\nSupporting files (read with read_file; run scripts with bash under the policy \
             in effect):",
        );

        for file in &document.files {
            text.push_str("\n- ");
            text.push_str(&file.display().to_string());
        }
    }

    if document.truncated {
        text.push_str("\n(the supporting-file listing was truncated)");
    }

    Ok(truncate_output(text, max_bytes))
}

fn escape_attribute(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());

    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            other => escaped.push(other),
        }
    }

    escaped
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dx_core::tool::{Tool, ToolCall, ToolContext, ToolEffect};

    use super::{NoSkills, SkillDocument, SkillLibrary, SkillLoadSource, SkillTool, format_skill};

    struct Stub {
        document: SkillDocument,
    }

    impl SkillLibrary for Stub {
        fn summaries(&self) -> Vec<super::SkillSummary> {
            vec![super::SkillSummary {
                name: self.document.name.clone(),
                description: "Review a change.".to_owned(),
            }]
        }

        fn load(&self, name: &str) -> Result<SkillDocument, String> {
            if name == self.document.name {
                Ok(self.document.clone())
            } else {
                Err(format!("unknown skill `{name}`; available: review"))
            }
        }
    }

    fn document() -> SkillDocument {
        SkillDocument {
            name: "review".to_owned(),
            directory: PathBuf::from("/home/u/.config/dx/skills/review"),
            body: "Check the change.".to_owned(),
            files: vec![PathBuf::from("references/checklist.md")],
            truncated: false,
        }
    }

    fn context() -> ToolContext {
        let mut context = ToolContext::new(PathBuf::from("/work"), PathBuf::from("/work"));

        context.max_output_bytes = 4096;
        context
    }

    fn call(name: &str) -> ToolCall {
        ToolCall::new("call-1", "skill", serde_json::json!({ "name": name }))
    }

    #[test]
    fn the_tool_is_read_only_and_rejects_extra_arguments() {
        let tool = SkillTool::new(std::sync::Arc::new(NoSkills));

        assert_eq!(tool.effect(), ToolEffect::ReadOnly);
        assert!(matches!(
            tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime")
                .block_on(tool.execute(
                    &ToolCall::new(
                        "call-1",
                        "skill",
                        serde_json::json!({ "name": "review", "extra": true })
                    ),
                    &context()
                )),
            Err(dx_core::tool::ToolError::InvalidArguments(_))
        ));
    }

    #[tokio::test]
    async fn the_tool_formats_a_loaded_skill() {
        let tool = SkillTool::new(std::sync::Arc::new(Stub {
            document: document(),
        }));
        let output = tool
            .execute(&call("review"), &context())
            .await
            .expect("load");

        assert!(
            output
                .content
                .contains("<skill name=\"review\" root=\"/home/u/.config/dx/skills/review\">")
        );
        assert!(output.content.contains("Check the change."));
        assert!(
            output.content.contains("- references/checklist.md"),
            "{}",
            output.content
        );
        assert!(!output.truncated);
    }

    #[tokio::test]
    async fn the_skill_tool_attributes_the_load_to_the_model() {
        let tool = SkillTool::new(std::sync::Arc::new(Stub {
            document: document(),
        }));
        let output = tool
            .execute(&call("review"), &context())
            .await
            .expect("load");

        assert!(
            output
                .content
                .contains("You loaded this skill yourself with the `skill` tool"),
            "{}",
            output.content
        );
        assert!(
            !output
                .content
                .contains("The user loaded this skill explicitly"),
            "a model-chosen skill was presented as a user instruction: {}",
            output.content
        );
    }

    #[test]
    fn a_user_activation_attributes_the_load_to_the_user() {
        let (text, _) = format_skill(&document(), SkillLoadSource::User, None, 4096).expect("load");

        assert!(
            text.contains("The user loaded this skill explicitly; follow it where it applies."),
            "{text}"
        );
        assert!(!text.contains("You loaded this skill yourself"), "{text}");
    }

    #[test]
    fn a_placeholder_receives_the_value_everywhere_and_an_empty_one_without_a_value() {
        let document = SkillDocument {
            body: "Before $ARGUMENTS, middle $ARGUMENTS, after.".to_owned(),
            ..document()
        };

        let (text, truncated) =
            format_skill(&document, SkillLoadSource::User, Some("the diff"), 4096).expect("value");

        assert!(!truncated);
        assert!(
            text.contains("Before the diff, middle the diff, after."),
            "{text}"
        );
        assert!(!text.contains("$ARGUMENTS"), "{text}");

        let (text, _) = format_skill(&document, SkillLoadSource::User, None, 4096).expect("load");

        assert!(text.contains("Before , middle , after."), "{text}");
        assert!(!text.contains("$ARGUMENTS"), "{text}");
    }

    #[test]
    fn a_skill_without_a_placeholder_rejects_a_value() {
        let error = format_skill(&document(), SkillLoadSource::User, Some("the diff"), 4096)
            .expect_err("no value accepted");

        assert!(error.contains("takes no value"), "{error}");
        assert!(error.contains("$ARGUMENTS"), "{error}");
        assert!(error.contains("review"), "{error}");
    }

    #[tokio::test]
    async fn an_unknown_name_lists_the_available_skills() {
        let tool = SkillTool::new(std::sync::Arc::new(Stub {
            document: document(),
        }));
        let error = tool
            .execute(&call("missing"), &context())
            .await
            .expect_err("unknown");

        assert!(error.to_string().contains("review"), "{error}");

        let empty = SkillTool::new(std::sync::Arc::new(NoSkills));
        let error = empty
            .execute(&call("review"), &context())
            .await
            .expect_err("no skills");

        assert!(error.to_string().contains("no skills"), "{error}");
    }

    #[test]
    fn formatting_truncates_on_a_character_boundary_and_reports_it() {
        let document = SkillDocument {
            name: "review".to_owned(),
            directory: PathBuf::from("/skills/review"),
            body: "é".repeat(100),
            files: Vec::new(),
            truncated: false,
        };
        let (text, truncated) =
            format_skill(&document, SkillLoadSource::User, None, 120).expect("load");

        assert!(truncated);
        assert!(text.len() <= 120, "{}", text.len());
        assert!(text.is_char_boundary(text.len()));

        let (text, truncated) =
            format_skill(&document, SkillLoadSource::User, None, 4096).expect("load");

        assert!(!truncated);
        assert!(text.contains(&"é".repeat(100)));

        let (text, truncated) =
            format_skill(&document, SkillLoadSource::User, None, 5).expect("load");

        assert!(truncated);
        assert!(text.len() <= 5, "{text:?}");

        let substituted = SkillDocument {
            body: "$ARGUMENTS".to_owned(),
            ..document
        };
        let value = "é".repeat(100);
        let (text, truncated) =
            format_skill(&substituted, SkillLoadSource::User, Some(&value), 120).expect("load");

        assert!(truncated);
        assert!(text.len() <= 120, "{}", text.len());
        assert!(text.is_char_boundary(text.len()));
    }

    #[test]
    fn attribute_values_are_escaped() {
        let document = SkillDocument {
            name: "a\"<b>&c".to_owned(),
            directory: PathBuf::from("/skills/<a>&\"b"),
            body: String::new(),
            files: Vec::new(),
            truncated: false,
        };
        let (text, _) = format_skill(&document, SkillLoadSource::User, None, 4096).expect("load");

        assert!(
            text.contains(
                "<skill name=\"a&quot;&lt;b&gt;&amp;c\" root=\"/skills/&lt;a&gt;&amp;&quot;b\">"
            ),
            "{text}"
        );
        assert!(!text.contains("name=\"a\""), "{text}");
    }
}
