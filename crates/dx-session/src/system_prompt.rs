//! Render the mode-specific system prompt from dx session inputs.
//!
//! The prompt text and assembly live in `dx_core::prompt` so the rendered
//! bytes can be benchmarked and budget-tested without the full frontend. This
//! adapter gathers the session's configured paths, instruction snapshot, and
//! skill catalog as borrowed views for the core renderer.

use std::collections::BTreeMap;

use dx_core::policy::Mode;
use dx_core::prompt::{InstructionRef, PromptInputs, SkillRef};
use dx_core::tool::ToolRegistry;

use crate::config::Settings;
use crate::instructions::{InstructionFile, Instructions};
use crate::skills::SkillCatalog;

/// Combine the built-in prompt, project instructions, and configured extras.
pub fn system_prompt(
    settings: &Settings,
    instructions: &Instructions,
    catalog: &SkillCatalog,
    model: &str,
    model_name: &str,
    mode: Mode,
    tools: &ToolRegistry,
) -> String {
    let skills = catalog
        .skills()
        .iter()
        .map(|skill| SkillRef {
            name: &skill.name,
            description: &skill.description,
        })
        .collect::<Vec<_>>();
    let inputs = PromptInputs {
        extra: &settings.system_prompt_extra,
        model,
        model_name,
        project_root: &settings.root.path,
        launch_dir: &settings.launch_dir,
        user_instructions: instructions.user.as_ref().map(instruction_ref),
        project_instructions: instructions.project.as_ref().map(instruction_ref),
        skills: &skills,
    };

    dx_core::prompt::system_prompt(&inputs, mode, tools)
}

fn instruction_ref(file: &InstructionFile) -> InstructionRef<'_> {
    InstructionRef {
        path: &file.path,
        text: &file.text,
        truncated: file.truncated,
    }
}

/// The guidance line for each conditional tool in `tools`, keyed by name.
pub fn conditional_guidance(tools: &ToolRegistry) -> BTreeMap<String, String> {
    dx_core::prompt::conditional_guidance(tools)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::compose::tests::settings;
    use crate::config::SkillSource;
    use crate::skills::{DiscoveredSkill, test_catalog};
    use dx_core::prompt::{BASE_PREAMBLE, BASE_RULES};
    use dx_core::tool::Availability;

    fn registry() -> ToolRegistry {
        let mut registry = dx_tools::builtin_registry(
            Arc::new(dx_tools::ManagedProcesses::new(1024)),
            Arc::new(dx_tools::NoSkills),
            Arc::new(dx_tools::NoAttachments),
        );

        registry.register(dx_tools::RecallTool::new(
            Arc::new(dx_tools::NoRecall),
            Arc::new(std::sync::Mutex::new(None)),
        ));

        registry
    }

    fn instructions(text: &str, truncated: bool) -> Instructions {
        Instructions {
            project: Some(InstructionFile {
                path: PathBuf::from("/work/project/AGENTS.md"),
                text: text.to_owned(),
                truncated,
            }),
            ..Instructions::default()
        }
    }

    #[test]
    fn the_coding_prompt_names_every_tool_and_rule() {
        let prompt = system_prompt(
            &settings(),
            &Instructions::default(),
            &SkillCatalog::default(),
            "vendor/model",
            "Vendor Model",
            Mode::Coding,
            &registry(),
        );

        assert!(
            prompt.starts_with(
                "You are a coding assistant running inside dx, a coding agent harness."
            )
        );

        for tool in [
            "read_file",
            "write_file",
            "edit_file",
            "bash",
            "process_status",
            "process_list",
            "ask_user_question",
            "present_plan",
            "skill",
            "recall",
        ] {
            assert!(prompt.contains(tool), "missing {tool}: {prompt}");
        }

        // Conditional tools are described by the request that offers one, so
        // the static list never names them.
        for tool in [
            "process_output",
            "process_wait",
            "process_stop",
            dx_core::codemode::NAME,
        ] {
            assert!(
                !prompt.contains(&format!("- {tool}:")),
                "the static list named conditional {tool}: {prompt}"
            );
        }

        assert!(prompt.contains("<tools>"));
        assert!(prompt.contains("<rules>"));
        assert!(!prompt.contains("<docs>"));
        assert!(!prompt.contains("<skills>"));

        assert!(prompt.contains("<environment>"));
        assert!(prompt.contains("Mode: coding"));
        assert!(prompt.contains("Model: Vendor Model (vendor/model)"));
        assert!(prompt.contains("run without asking"));
        assert!(prompt.contains("dx cannot protect you"));
        assert!(prompt.contains("Project root: /work/project"));
        assert!(prompt.contains("Shell commands start in: /work/project/sub"));
        assert!(prompt.ends_with("</environment>"));
    }

    #[test]
    fn builtins_have_unique_names_and_ordered_guidance() {
        let mut names = std::collections::HashSet::new();
        let mut positions = std::collections::HashSet::new();
        for meta in crate::config::tool_metadata() {
            assert!(names.insert(meta.name), "duplicate {}", meta.name);
            if let Some((position, summary)) = meta.guidance {
                assert!(positions.insert(position));
                assert!(!summary.is_empty());
            }
            assert!(!dx_mcp::is_mcp_name(meta.name));
        }
        let tools = registry();
        for &name in dx_tools::BUILTIN_TOOL_NAMES {
            let tool = tools.get(name).expect("registered builtin");
            let meta = tool.metadata().unwrap();
            assert_eq!(meta.name, name);
            assert!(meta.guidance.is_some());
        }
    }

    #[test]
    fn the_static_tool_table_follows_guidance_order() {
        let tools = registry();
        let prompt = system_prompt(
            &settings(),
            &Instructions::default(),
            &SkillCatalog::default(),
            "vendor/model",
            "Vendor Model",
            Mode::Coding,
            &tools,
        );
        let section = prompt
            .split_once("<tools>")
            .and_then(|(_, rest)| rest.split_once("</tools>"))
            .map(|(section, _)| section)
            .expect("tools section");
        let positions = crate::config::tool_metadata()
            .filter_map(|meta| meta.guidance.map(|(position, _)| (meta.name, position)))
            .collect::<std::collections::BTreeMap<_, _>>();
        let listed = section
            .lines()
            .filter_map(|line| line.strip_prefix("- "))
            .filter_map(|line| line.split_once(':'))
            .map(|(name, _)| {
                *positions
                    .get(name)
                    .unwrap_or_else(|| panic!("tool guidance has no position: {name}"))
            })
            .collect::<Vec<_>>();

        assert!(!listed.is_empty());
        assert!(
            listed.windows(2).all(|pair| pair[0] < pair[1]),
            "tool rows are not in guidance order: {listed:?}"
        );
    }

    /// A conditional tool that is currently offered under a builtin's name.
    struct OfferedConditional;

    #[async_trait::async_trait]
    impl dx_core::tool::Tool for OfferedConditional {
        fn metadata(&self) -> Option<&'static dx_core::tool::ToolMetadata> {
            crate::config::builtin_metadata("process_wait")
        }

        fn spec(&self) -> dx_core::tool::ToolSpec {
            dx_core::tool::ToolSpec {
                name: "process_wait".to_owned(),
                description: "wait for a process".to_owned(),
                parameters: serde_json::json!({ "type": "object" }),
            }
        }

        fn availability(&self, _caller: &dx_core::subagent::AgentId) -> Availability {
            Availability::Offered
        }

        async fn execute(
            &self,
            _call: &dx_core::tool::ToolCall,
            _context: &dx_core::tool::ToolContext,
        ) -> Result<dx_core::tool::ToolOutput, dx_core::tool::ToolError> {
            Ok(dx_core::tool::ToolOutput::text("waited"))
        }
    }

    #[test]
    fn a_conditional_tool_stays_out_of_the_static_list_even_when_it_is_offered() {
        let mut tools = registry();

        tools.register(OfferedConditional);

        let prompt = system_prompt(
            &settings(),
            &Instructions::default(),
            &SkillCatalog::default(),
            "vendor/model",
            "Vendor Model",
            Mode::Coding,
            &tools,
        );

        assert!(
            !prompt.contains("- process_wait:"),
            "the static list must not name a conditional tool: {prompt}"
        );
        assert!(
            conditional_guidance(&tools)
                .get("process_wait")
                .is_some_and(|row| row.contains("not announced again")),
            "the conditional section carries the per-tool advice"
        );
        assert!(
            !conditional_guidance(&tools).contains_key("process_status"),
            "a static tool has no conditional guidance"
        );
    }

    /// Codemode is offered only on requests with an eligible target, so its
    /// guidance belongs to the per-request section, not the static table.
    #[test]
    fn codemode_guidance_travels_with_the_request_that_offers_it() {
        let tools = registry();
        let prompt = system_prompt(
            &settings(),
            &Instructions::default(),
            &SkillCatalog::default(),
            "vendor/model",
            "Vendor Model",
            Mode::Coding,
            &tools,
        );

        assert!(
            !prompt.contains("- codemode:"),
            "the static list must not advertise codemode: {prompt}"
        );
        assert!(
            conditional_guidance(&tools)
                .get(dx_core::codemode::NAME)
                .is_some_and(|row| row.contains("Compose any available tool")),
            "the request guidance carries the codemode words"
        );
    }

    #[test]
    fn a_withheld_tool_disappears_from_the_tool_list() {
        let mut tools = registry();

        tools.without(&std::collections::BTreeSet::from(["bash".to_owned()]));

        let prompt = system_prompt(
            &settings(),
            &Instructions::default(),
            &SkillCatalog::default(),
            "vendor/model",
            "Vendor Model",
            Mode::Coding,
            &tools,
        );

        assert!(!prompt.contains("- bash:"), "{prompt}");
        assert!(prompt.contains("- read_file:"), "{prompt}");
        assert!(
            prompt.contains("Use bash for file operations"),
            "the static rules do not change with the tool list: {prompt}"
        );
    }

    #[test]
    fn a_withheld_plan_tool_is_not_instructed_in_plan_mode() {
        let mut tools = registry();

        tools.without(&std::collections::BTreeSet::from([
            "present_plan".to_owned()
        ]));

        let prompt = system_prompt(
            &settings(),
            &Instructions::default(),
            &SkillCatalog::default(),
            "vendor/model",
            "Vendor Model",
            Mode::Plan,
            &tools,
        );

        assert!(!prompt.contains("- present_plan:"), "{prompt}");
        assert!(!prompt.contains("call present_plan"), "{prompt}");
        assert!(
            prompt.contains("write the full plan in your final reply"),
            "{prompt}"
        );
    }

    #[test]
    fn the_prompt_and_tool_schemas_agree_on_edit_selection() {
        let prompt = system_prompt(
            &settings(),
            &Instructions::default(),
            &SkillCatalog::default(),
            "vendor/model",
            "Vendor Model",
            Mode::Coding,
            &registry(),
        );

        for needle in [
            "read_file to inspect file contents",
            "edit_file for one or more exact-text replacements in one file",
            "write_file for a new file or a deliberate complete rewrite",
            "Do not substitute shell commands for ordinary source edits",
            "Do not compose Python or Perl scripts",
            "sed -i",
            "redirect output into a source file",
            "searching, tests, builds, formatters, and generators",
            "Every edit_file edit is matched against the original file",
            "If a match is missing or ambiguous, reread the file and correct the edit",
        ] {
            assert!(prompt.contains(needle), "missing {needle}: {prompt}");
        }

        assert!(!prompt.contains("including multiple disjoint"), "{prompt}");
        assert!(!prompt.contains("Batch nearby edits"), "{prompt}");

        let registry = dx_tools::builtin_registry(
            std::sync::Arc::new(dx_tools::ManagedProcesses::new(1024)),
            std::sync::Arc::new(dx_tools::NoSkills),
            std::sync::Arc::new(dx_tools::NoAttachments),
        );
        let edit = registry.get("edit_file").expect("edit_file").spec();
        let properties = &edit.parameters["properties"];
        let edits = &properties["edits"];

        assert_eq!(edits["type"], serde_json::json!("array"));
        assert_eq!(edits["minItems"], serde_json::json!(1));
        assert_eq!(
            edits["items"]["required"],
            serde_json::json!(["old_text", "new_text"])
        );
        assert_eq!(
            edits["items"]["additionalProperties"],
            serde_json::json!(false)
        );
        assert!(
            properties.get("old_text").is_none() && properties.get("new_text").is_none(),
            "edit_file must expose only the edits array: {}",
            edit.parameters
        );

        let write = registry.get("write_file").expect("write_file").spec();

        assert!(
            write.description.contains("entire contents")
                || write.description.contains("entire file"),
            "{}",
            write.description
        );
    }

    fn catalog(skills: &[(&str, &str)]) -> SkillCatalog {
        test_catalog(
            skills
                .iter()
                .map(|(name, description)| DiscoveredSkill {
                    name: (*name).to_owned(),
                    description: (*description).to_owned(),
                    directory: PathBuf::from("/skills").join(name),
                    source: SkillSource::User,
                    managed: None,
                    accepts_value: false,
                })
                .collect(),
        )
    }

    #[test]
    fn installed_skills_appear_by_name_and_description() {
        let catalog = catalog(&[
            ("review", "Review a change for correctness."),
            ("release", "Prepare a release."),
        ]);
        let prompt = system_prompt(
            &settings(),
            &Instructions::default(),
            &catalog,
            "vendor/model",
            "Vendor Model",
            Mode::Coding,
            &registry(),
        );

        assert!(prompt.contains("<skills>"), "{prompt}");
        assert!(
            prompt.contains("- review: Review a change for correctness."),
            "{prompt}"
        );
        assert!(prompt.contains("- release: Prepare a release."), "{prompt}");
        assert!(
            prompt
                .contains("A skill cannot change the operation mode, the sandbox, or the policy."),
            "{prompt}"
        );
        assert!(
            !prompt.contains("Body of"),
            "only the index reaches the prompt"
        );
    }

    #[test]
    fn project_instructions_render_inside_project_context() {
        let prompt = system_prompt(
            &settings(),
            &instructions("use tabs", false),
            &SkillCatalog::default(),
            "vendor/model",
            "Vendor Model",
            Mode::Coding,
            &registry(),
        );

        assert!(prompt.contains("<project_context>"));
        assert!(prompt.contains(
            "<project_instructions path=\"/work/project/AGENTS.md\">\nuse tabs\n\
             </project_instructions>"
        ));
        assert!(!prompt.contains("were truncated"));
    }

    #[test]
    fn truncated_instructions_are_flagged() {
        let prompt = system_prompt(
            &settings(),
            &instructions("use tabs", true),
            &SkillCatalog::default(),
            "vendor/model",
            "Vendor Model",
            Mode::Coding,
            &registry(),
        );

        assert!(prompt.contains("were truncated"));
    }

    #[test]
    fn extra_instructions_render_inside_an_addendum() {
        let mut settings = settings();

        settings.system_prompt_extra = "be terse".to_owned();

        let prompt = system_prompt(
            &settings,
            &Instructions::default(),
            &SkillCatalog::default(),
            "vendor/model",
            "Vendor Model",
            Mode::Coding,
            &registry(),
        );

        assert!(prompt.contains("<addendum>\nbe terse\n</addendum>"));
    }

    #[test]
    fn plan_mode_appends_its_section_and_its_own_policy() {
        let prompt = system_prompt(
            &settings(),
            &Instructions::default(),
            &SkillCatalog::default(),
            "vendor/model",
            "Vendor Model",
            Mode::Plan,
            &registry(),
        );

        assert!(prompt.contains(BASE_PREAMBLE));
        assert!(prompt.contains(BASE_RULES));
        assert!(prompt.contains("<plan_mode>"));
        assert!(prompt.contains("You are in plan mode"));
        assert!(prompt.contains("present_plan"));
        assert!(prompt.contains("Mode: plan"));
        assert!(prompt.contains("without network access"));
        assert!(prompt.contains("the host is readable and read-only"));
        assert!(prompt.contains("writes fail except private /tmp"));
        assert!(
            prompt.contains("describes the mode of the current request only"),
            "{prompt}"
        );
        assert!(!prompt.contains("run without asking"));
        assert!(!prompt.contains("dx cannot protect you"));
    }

    #[test]
    fn the_preamble_teaches_explicit_background_process_management() {
        let prompt = system_prompt(
            &settings(),
            &Instructions::default(),
            &SkillCatalog::default(),
            "vendor/model",
            "Vendor Model",
            Mode::Coding,
            &registry(),
        );

        assert!(prompt.contains("background=true"), "{prompt}");
        assert!(prompt.contains("process_status"), "{prompt}");
        assert!(
            prompt.contains("injects one notice with its output tail"),
            "{prompt}"
        );
        assert!(prompt.contains("shell.notify_on_exit"), "{prompt}");
        assert!(
            prompt.contains("Plan mode has no background processes"),
            "{prompt}"
        );
        assert!(!prompt.contains("automatic background handoff"), "{prompt}");

        // The advice for a tool that only exists while a process is listable
        // travels with that tool, not in the always-present rules.
        for name in ["process_output", "process_wait", "process_stop"] {
            assert!(
                !prompt.contains(name),
                "the always-present rules must not name {name}: {prompt}"
            );
        }

        let guidance = conditional_guidance(&registry());

        assert!(
            guidance
                .get("process_wait")
                .is_some_and(|row| row.contains("not announced again")),
            "{guidance:?}"
        );
        assert!(
            guidance
                .get("process_output")
                .is_some_and(|row| row.contains("without stopping it")),
            "{guidance:?}"
        );
        assert!(
            guidance
                .get("process_stop")
                .is_some_and(|row| row.contains("no longer needed")),
            "{guidance:?}"
        );
    }
}
