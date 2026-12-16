//! Prompt rendering and request-composition benchmarks.
//!
//! A deterministic size table is printed before the timings: rendered bytes
//! and dx's four-byte token estimate for the default prompts, optional
//! sections, and per-request composition. The timings then measure rendering
//! and composition cost.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use divan::{Bencher, black_box};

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

fn main() {
    print_size_table();
    divan::main();
}

const ROOT: &str = "/work/project";
const LAUNCH: &str = "/work/project/sub";
const PROJECT_INSTRUCTIONS_PATH: &str = "/work/project/AGENTS.md";
const USER_INSTRUCTIONS_PATH: &str = "/home/user/.config/dx/AGENTS.md";
const SUMMARY: &str = "earlier work summary: inspected files, ran tests, and updated the parser";

const STATIC_TOOLS: [&str; 11] = [
    "read_file",
    "write_file",
    "edit_file",
    "apply_patch",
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
        let description = format!(
            "Echo message number {index} back to the caller.\nMore detail on a second line."
        );

        registry.register(StubTool::new(name, &description, Availability::Always));
    }

    registry
}

fn plain_inputs() -> Inputs {
    Inputs {
        extra: String::new(),
        user: None,
        project: None,
        skills: Vec::new(),
    }
}

struct Inputs {
    extra: String,
    user: Option<(PathBuf, String, bool)>,
    project: Option<(PathBuf, String, bool)>,
    skills: Vec<(String, String)>,
}

impl Inputs {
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

fn print_row(case: &str, prompt: &str) {
    println!(
        "prompt-size {case:<28} bytes={:<7} est_tokens={}",
        prompt.len(),
        estimate_tokens(prompt)
    );
}

fn print_size_table() {
    println!("prompt-size table");

    let default_tools = registry(true, 0);
    let plain = plain_inputs();
    let coding = plain.render(Mode::Coding, &default_tools);
    let plan = plain.render(Mode::Plan, &default_tools);
    print_row("coding_default", &coding);
    print_row("plan_default", &plan);

    let codemode = conditional_for(&default_tools, &["codemode"]);
    let process = conditional_for(
        &default_tools,
        &["process_output", "process_wait", "process_stop"],
    );
    let members = conditional_for(
        &default_tools,
        &[
            "agent_steer",
            "agent_remove",
            "agent_update",
            "agent_wait",
            "agent_status",
        ],
    );
    let swarm = conditional_for(
        &default_tools,
        &[
            "agent_steer",
            "agent_remove",
            "agent_update",
            "agent_wait",
            "agent_status",
            "board_post",
            "board_read",
            "swarm_land",
        ],
    );
    let all_conditional = conditional_for(&default_tools, &CONDITIONAL_TOOLS);

    for (name, conditional) in [
        ("coding_codemode", &codemode),
        ("coding_process_tools", &process),
        ("coding_member_tools", &members),
        ("coding_swarm_tools", &swarm),
        ("coding_all_conditional", &all_conditional),
    ] {
        let prompt = compose_system(&coding, None, conditional, None);
        print_row(name, &prompt);
    }

    let plan_codemode = compose_system(&plan, None, &codemode, None);
    print_row("plan_codemode", &plan_codemode);

    let mut extra = plain_inputs();
    extra.extra = "Prefer small focused modules.".to_owned();
    print_row(
        "coding_addendum",
        &extra.render(Mode::Coding, &default_tools),
    );

    let mut skills = plain_inputs();
    skills.skills = (0..20)
        .map(|index| {
            (
                format!("skill-{index:02}"),
                format!("Description for installed skill number {index:02}."),
            )
        })
        .collect();
    print_row(
        "coding_skills_20",
        &skills.render(Mode::Coding, &default_tools),
    );

    let mut project_8kb = plain_inputs();
    project_8kb.project = Some((
        PathBuf::from(PROJECT_INSTRUCTIONS_PATH),
        "x".repeat(8 * 1024),
        false,
    ));
    print_row(
        "coding_project_8kb",
        &project_8kb.render(Mode::Coding, &default_tools),
    );

    let mut project_128kb = plain_inputs();
    project_128kb.project = Some((
        PathBuf::from(PROJECT_INSTRUCTIONS_PATH),
        "x".repeat(128 * 1024),
        false,
    ));
    print_row(
        "coding_project_128kb",
        &project_128kb.render(Mode::Coding, &default_tools),
    );

    let mut both_instructions = plain_inputs();
    both_instructions.user = Some((
        PathBuf::from(USER_INSTRUCTIONS_PATH),
        "u".repeat(128 * 1024),
        true,
    ));
    both_instructions.project = Some((
        PathBuf::from(PROJECT_INSTRUCTIONS_PATH),
        "p".repeat(128 * 1024),
        false,
    ));
    print_row(
        "coding_user_project_128kb",
        &both_instructions.render(Mode::Coding, &default_tools),
    );

    let mcp_nonlazy = registry(false, 50);
    let mcp_lazy = registry(true, 50);
    print_row(
        "coding_mcp_50_nonlazy",
        &plain.render(Mode::Coding, &mcp_nonlazy),
    );
    print_row("coding_mcp_50_lazy", &plain.render(Mode::Coding, &mcp_lazy));

    let request = compose_system(&coding, None, &codemode, None);
    print_row("request_codemode", &request);
    let request_summary = compose_system(&coding, None, &codemode, Some(SUMMARY));
    print_row("request_codemode_summary", &request_summary);
}

#[divan::bench]
fn render_coding_default(bencher: Bencher) {
    let tools = registry(true, 0);
    let inputs = plain_inputs();

    bencher.bench_local(|| black_box(inputs.render(Mode::Coding, &tools)));
}

#[divan::bench]
fn render_plan_default(bencher: Bencher) {
    let tools = registry(true, 0);
    let inputs = plain_inputs();

    bencher.bench_local(|| black_box(inputs.render(Mode::Plan, &tools)));
}

#[divan::bench]
fn render_both_modes(bencher: Bencher) {
    let tools = registry(true, 0);
    let inputs = plain_inputs();

    bencher.bench_local(|| {
        black_box((
            inputs.render(Mode::Coding, &tools),
            inputs.render(Mode::Plan, &tools),
        ))
    });
}

#[divan::bench]
fn render_coding_project_8kb(bencher: Bencher) {
    let tools = registry(true, 0);
    let mut inputs = plain_inputs();
    inputs.project = Some((
        PathBuf::from(PROJECT_INSTRUCTIONS_PATH),
        "x".repeat(8 * 1024),
        false,
    ));

    bencher.bench_local(|| black_box(inputs.render(Mode::Coding, &tools)));
}

#[divan::bench]
fn render_coding_project_128kb(bencher: Bencher) {
    let tools = registry(true, 0);
    let mut inputs = plain_inputs();
    inputs.project = Some((
        PathBuf::from(PROJECT_INSTRUCTIONS_PATH),
        "x".repeat(128 * 1024),
        false,
    ));

    bencher.bench_local(|| black_box(inputs.render(Mode::Coding, &tools)));
}

#[divan::bench]
fn render_coding_skills_50(bencher: Bencher) {
    let tools = registry(true, 0);
    let mut inputs = plain_inputs();
    inputs.skills = (0..50)
        .map(|index| {
            (
                format!("skill-{index:02}"),
                format!("Description for installed skill number {index:02}."),
            )
        })
        .collect();

    bencher.bench_local(|| black_box(inputs.render(Mode::Coding, &tools)));
}

#[divan::bench]
fn render_mcp_50_nonlazy(bencher: Bencher) {
    let tools = registry(false, 50);
    let inputs = plain_inputs();

    bencher.bench_local(|| black_box(inputs.render(Mode::Coding, &tools)));
}

#[divan::bench]
fn render_mcp_50_lazy(bencher: Bencher) {
    let tools = registry(true, 50);
    let inputs = plain_inputs();

    bencher.bench_local(|| black_box(inputs.render(Mode::Coding, &tools)));
}

#[divan::bench]
fn compose_request_coding_codemode(bencher: Bencher) {
    let tools = registry(true, 0);
    let base = plain_inputs().render(Mode::Coding, &tools);
    let conditional = conditional_for(&tools, &["codemode"]);

    bencher.bench_local(|| black_box(compose_system(&base, None, &conditional, None)));
}

#[divan::bench]
fn compose_request_coding_summary(bencher: Bencher) {
    let tools = registry(true, 0);
    let base = plain_inputs().render(Mode::Coding, &tools);
    let conditional = conditional_for(&tools, &["codemode"]);

    bencher.bench_local(|| black_box(compose_system(&base, None, &conditional, Some(SUMMARY))));
}
