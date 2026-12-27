//! Deterministic prompt size and ordering contracts.
//!
//! The byte and token budgets pin the default coding and plan prompts after
//! minimization: coding was 3421 bytes / 856 estimated tokens and plan was
//! 4209 bytes / 1053 tokens before the static prompt was trimmed. The ordering
//! checks keep the volatile mode sections at the tail so a mode switch only
//! invalidates the cacheable prefix.

use std::path::{Path, PathBuf};

use async_trait::async_trait;

use dx_core::context::estimate_tokens;
use dx_core::policy::Mode;
use dx_core::prompt::{
    InstructionRef, PromptInputs, SkillRef, compose_system, conditional_guidance,
    conditional_tools_section, system_prompt,
};
use dx_core::subagent::AgentId;
use dx_core::tool::{
    Availability, Tool, ToolCall, ToolContext, ToolError, ToolOutput, ToolRegistry, ToolSpec,
};

const ROOT: &str = "/work/project";
const LAUNCH: &str = "/work/project/sub";
const PROJECT_INSTRUCTIONS_PATH: &str = "/work/project/AGENTS.md";
const USER_INSTRUCTIONS_PATH: &str = "/home/user/.config/dx/AGENTS.md";

const BASELINE_CODING_BYTES: usize = 3421;
const BASELINE_PLAN_BYTES: usize = 4209;
const CODING_BYTES_BUDGET: usize = 2430;
const CODING_TOKENS_BUDGET: u64 = 608;
const PLAN_BYTES_BUDGET: usize = 3030;
const PLAN_TOKENS_BUDGET: u64 = 758;

const STATIC_TOOLS: [&str; 10] = [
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
];

const CONDITIONAL_TOOLS: [&str; 13] = [
    "codemode",
    "process_output",
    "process_wait",
    "process_stop",
    "tool_search",
    "agent_steer",
    "agent_remove",
    "agent_update",
    "agent_wait",
    "agent_status",
    "board_post",
    "board_read",
    "swarm_land",
];

struct StubTool {
    spec: ToolSpec,
    availability: Availability,
}

impl StubTool {
    fn new(name: impl Into<String>, description: &str, availability: Availability) -> Self {
        Self {
            spec: ToolSpec {
                name: name.into(),
                description: description.to_owned(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
            },
            availability,
        }
    }
}

#[async_trait]
impl Tool for StubTool {
    fn metadata(&self) -> Option<&'static dx_core::tool::ToolMetadata> {
        dx_session::config::builtin_metadata(&self.spec.name)
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn availability(&self, _caller: &AgentId) -> Availability {
        self.availability.clone()
    }

    async fn execute(
        &self,
        _call: &ToolCall,
        _context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text(""))
    }
}

fn registry(lazy_mcp: bool, mcp_tools: usize) -> ToolRegistry {
    let mut registry = ToolRegistry::new().with_lazy_mcp(lazy_mcp);

    for name in STATIC_TOOLS {
        registry.register(StubTool::new(
            name,
            "Static tool description.",
            Availability::Always,
        ));
    }

    for name in CONDITIONAL_TOOLS {
        registry.register(StubTool::new(
            name,
            "Conditional tool description.",
            Availability::Offered,
        ));
    }

    for index in 0..mcp_tools {
        let name = format!("mcp__server__tool_{index:02}");
        let description = format!("Echo message number {index} back to the caller.");

        registry.register(StubTool::new(name, &description, Availability::Always));
    }

    registry
}

struct Inputs {
    extra: String,
    user: Option<(PathBuf, String, bool)>,
    project: Option<(PathBuf, String, bool)>,
    skills: Vec<(String, String)>,
}

impl Inputs {
    fn plain() -> Self {
        Self {
            extra: String::new(),
            user: None,
            project: None,
            skills: Vec::new(),
        }
    }

    fn render(&self, mode: Mode, tools: &ToolRegistry) -> String {
        let skills = self
            .skills
            .iter()
            .map(|(name, description)| SkillRef { name, description })
            .collect::<Vec<_>>();
        let user = self
            .user
            .as_ref()
            .map(|(path, text, truncated)| InstructionRef {
                path: path.as_path(),
                text,
                truncated: *truncated,
            });
        let project = self
            .project
            .as_ref()
            .map(|(path, text, truncated)| InstructionRef {
                path: path.as_path(),
                text,
                truncated: *truncated,
            });
        let inputs = PromptInputs {
            extra: &self.extra,
            project_root: Path::new(ROOT),
            launch_dir: Path::new(LAUNCH),
            user_instructions: user,
            project_instructions: project,
            skills: &skills,
        };

        system_prompt(&inputs, mode, tools)
    }
}

fn conditional_for(tools: &ToolRegistry, names: &[&str]) -> String {
    let guidance = conditional_guidance(tools);
    let mut lines = String::new();

    for name in names {
        if let Some(summary) = guidance.get(*name) {
            lines.push_str("\n- `");
            lines.push_str(name);
            lines.push_str("`: ");
            lines.push_str(summary);
        }
    }

    conditional_tools_section(&lines)
}

fn position(prompt: &str, needle: &str) -> usize {
    prompt
        .find(needle)
        .unwrap_or_else(|| panic!("missing {needle:?} in prompt: {prompt}"))
}

#[test]
fn default_prompts_stay_within_size_budgets() {
    let tools = registry(true, 0);
    let inputs = Inputs::plain();
    let coding = inputs.render(Mode::Coding, &tools);
    let plan = inputs.render(Mode::Plan, &tools);

    assert!(
        coding.len() <= CODING_BYTES_BUDGET,
        "coding prompt is {} bytes, budget is {CODING_BYTES_BUDGET}: {coding}",
        coding.len()
    );
    assert!(
        estimate_tokens(&coding) <= CODING_TOKENS_BUDGET,
        "coding prompt estimates {} tokens, budget is {CODING_TOKENS_BUDGET}",
        estimate_tokens(&coding)
    );
    assert!(
        BASELINE_CODING_BYTES - coding.len() >= 1000,
        "coding prompt saved only {} bytes from the {BASELINE_CODING_BYTES}-byte baseline",
        BASELINE_CODING_BYTES - coding.len()
    );

    assert!(
        plan.len() <= PLAN_BYTES_BUDGET,
        "plan prompt is {} bytes, budget is {PLAN_BYTES_BUDGET}: {plan}",
        plan.len()
    );
    assert!(
        estimate_tokens(&plan) <= PLAN_TOKENS_BUDGET,
        "plan prompt estimates {} tokens, budget is {PLAN_TOKENS_BUDGET}",
        estimate_tokens(&plan)
    );
    assert!(
        BASELINE_PLAN_BYTES - plan.len() >= 1000,
        "plan prompt saved only {} bytes from the {BASELINE_PLAN_BYTES}-byte baseline",
        BASELINE_PLAN_BYTES - plan.len()
    );
    assert!(
        plan.len() > coding.len(),
        "plan mode must still add its own contract"
    );
}

#[test]
fn sections_stay_ordered_and_keep_a_stable_prefix() {
    let tools = registry(true, 0);
    let mut inputs = Inputs::plain();
    inputs.extra = "Prefer small focused modules.".to_owned();
    inputs.skills = vec![("review".to_owned(), "Review a change.".to_owned())];
    inputs.user = Some((
        PathBuf::from(USER_INSTRUCTIONS_PATH),
        "user instructions sentinel".to_owned(),
        false,
    ));
    inputs.project = Some((
        PathBuf::from(PROJECT_INSTRUCTIONS_PATH),
        "project instructions sentinel".to_owned(),
        true,
    ));

    let coding = inputs.render(Mode::Coding, &tools);
    let plan = inputs.render(Mode::Plan, &tools);

    let order = [
        "<tools>",
        "<rules>",
        "<addendum>",
        "<skills>",
        "<user_instructions ",
        "<project_context>",
        "<environment>",
    ];

    for pair in order.windows(2) {
        assert!(
            position(&coding, pair[0]) < position(&coding, pair[1]),
            "{} must come before {}: {coding}",
            pair[0],
            pair[1]
        );
    }

    assert!(!coding.contains("<cwd>"), "{coding}");
    assert!(coding.contains("Project root: /work/project"), "{coding}");
    assert!(
        coding.contains("Shell commands start in: /work/project/sub"),
        "{coding}"
    );
    assert!(coding.ends_with("</environment>"), "{coding}");
    assert!(plan.contains("<plan_mode>"), "{plan}");
    assert!(
        position(&plan, "<environment>") < position(&plan, "<plan_mode>"),
        "{plan}"
    );
    assert!(plan.ends_with("</plan_mode>"), "{plan}");

    // Everything before the mode-specific environment is identical, so a mode
    // switch only invalidates the tail of the prompt prefix.
    let coding_prefix = &coding[..position(&coding, "<environment>")];
    let plan_prefix = &plan[..position(&plan, "<environment>")];
    assert_eq!(coding_prefix, plan_prefix);
}

#[test]
fn conditional_tools_compose_between_mode_change_and_summary() {
    let tools = registry(true, 0);
    let base = Inputs::plain().render(Mode::Coding, &tools);
    let conditional = conditional_for(&tools, &["codemode"]);
    let mode_change = dx_core::policy::mode_change_section(Mode::Coding, Mode::Plan).unwrap();
    let summary = "earlier work summary";

    assert!(conditional.starts_with(
        "\n\n<conditional_tools>\nThese tools are available right now:\n- `codemode`: "
    ));
    assert!(conditional.ends_with("\n</conditional_tools>"));
    assert!(
        conditional.contains("Compose any available tool"),
        "{conditional}"
    );

    let composed = compose_system(&base, Some(&mode_change), &conditional, Some(summary));

    assert_eq!(
        composed,
        format!(
            "{base}\n\n{mode_change}{conditional}\n\n[earlier conversation summary]\n{summary}"
        )
    );
    let order = [
        "</rules>",
        "<mode_change>",
        "<conditional_tools>",
        "[earlier conversation summary]",
    ];

    for pair in order.windows(2) {
        assert!(
            position(&composed, pair[0]) < position(&composed, pair[1]),
            "{} must come before {}: {composed}",
            pair[0],
            pair[1]
        );
    }

    // No pending switch or summary: the composed request starts with the base
    // prompt byte-for-byte, which is the prefix warming must preserve.
    let request = compose_system(&base, None, &conditional, None);
    assert!(request.starts_with(&base));
    assert_eq!(compose_system(&base, None, "", None), base);
    assert_eq!(
        compose_system(&base, None, "", Some(summary)),
        format!("{base}\n\n[earlier conversation summary]\n{summary}")
    );
}

#[test]
fn conditional_and_plan_prompts_stay_bounded() {
    let tools = registry(true, 0);
    let inputs = Inputs::plain();
    let coding = inputs.render(Mode::Coding, &tools);
    let plan = inputs.render(Mode::Plan, &tools);
    let guidance = conditional_guidance(&tools);

    for name in CONDITIONAL_TOOLS {
        assert!(guidance.contains_key(name), "missing guidance for {name}");
    }

    for name in STATIC_TOOLS {
        assert!(
            !guidance.contains_key(name),
            "static tool {name} must not carry conditional guidance"
        );
    }

    let codemode = conditional_for(&tools, &["codemode"]);
    let all_conditional = conditional_for(&tools, &CONDITIONAL_TOOLS);
    let coding_codemode = compose_system(&coding, None, &codemode, None);
    let coding_all = compose_system(&coding, None, &all_conditional, None);
    let plan_codemode = compose_system(&plan, None, &codemode, None);

    assert!(
        coding_codemode.len() <= 2620,
        "coding + codemode is {} bytes",
        coding_codemode.len()
    );
    assert!(
        coding_all.len() <= 3800,
        "coding + every conditional tool is {} bytes",
        coding_all.len()
    );
    assert!(
        plan_codemode.len() <= 3200,
        "plan + codemode is {} bytes",
        plan_codemode.len()
    );

    for name in CONDITIONAL_TOOLS {
        assert!(
            all_conditional.contains(&format!("- `{name}`: ")),
            "missing {name}: {all_conditional}"
        );
    }
}

#[test]
fn instruction_and_skill_sections_scale_predictably() {
    let tools = registry(true, 0);
    let coding = Inputs::plain().render(Mode::Coding, &tools);

    let mut project_8kb = Inputs::plain();
    project_8kb.project = Some((
        PathBuf::from(PROJECT_INSTRUCTIONS_PATH),
        "x".repeat(8 * 1024),
        false,
    ));
    let mut project_128kb = Inputs::plain();
    project_128kb.project = Some((
        PathBuf::from(PROJECT_INSTRUCTIONS_PATH),
        "x".repeat(128 * 1024),
        false,
    ));

    let prompt_8kb = project_8kb.render(Mode::Coding, &tools);
    let prompt_128kb = project_128kb.render(Mode::Coding, &tools);

    assert_eq!(
        prompt_128kb.len() - prompt_8kb.len(),
        (128 - 8) * 1024,
        "instruction bodies must append without extra scaling"
    );
    assert!(
        prompt_128kb.len() <= coding.len() + 128 * 1024 + 256,
        "128 KiB project instructions add only their wrapper: {}",
        prompt_128kb.len()
    );
    assert!(prompt_128kb.contains("project_instructions path=\"/work/project/AGENTS.md\""));

    let mut skills = Inputs::plain();
    skills.skills = (0..50)
        .map(|index| {
            (
                format!("skill-{index:02}"),
                format!("Description for installed skill number {index:02}."),
            )
        })
        .collect();
    let prompt_skills = skills.render(Mode::Coding, &tools);

    assert!(prompt_skills.contains("<skills>"), "{prompt_skills}");
    assert!(
        prompt_skills.contains("- skill-49: Description for installed skill number 49."),
        "{prompt_skills}"
    );
    assert!(
        prompt_skills.len() <= coding.len() + 200 + 50 * 80,
        "skill index grew unexpectedly: {}",
        prompt_skills.len()
    );
}

#[test]
fn mcp_tools_are_listed_only_without_lazy_discovery() {
    let inputs = Inputs::plain();
    let lazy = registry(true, 50);
    let explicit = registry(false, 50);
    let lazy_prompt = inputs.render(Mode::Coding, &lazy);
    let explicit_prompt = inputs.render(Mode::Coding, &explicit);

    assert_eq!(
        lazy_prompt,
        Inputs::plain().render(Mode::Coding, &registry(true, 0)),
        "lazy MCP discovery must keep the static prompt unchanged"
    );
    assert!(!lazy_prompt.contains("<mcp>"), "{lazy_prompt}");

    assert!(
        explicit_prompt.contains("\n<mcp>\n- mcp__server__tool_00:"),
        "{explicit_prompt}"
    );
    assert!(
        explicit_prompt.contains(
            "\n- mcp__server__tool_49: Echo message number 49 back to the caller.\n</mcp>"
        ),
        "{explicit_prompt}"
    );
    assert!(
        explicit_prompt.len() > lazy_prompt.len(),
        "non-lazy MCP lists the server tools"
    );
    assert!(
        explicit_prompt.len() <= lazy_prompt.len() + 5 * 1024,
        "50 MCP lines stay bounded: {}",
        explicit_prompt.len()
    );
}
