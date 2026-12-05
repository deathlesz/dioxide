//! Operation mode and the central dispatch gate.
//!
//! Coding mode is fully autonomous: every tool call is allowed. Plan mode
//! denies file mutation and any call a tool refuses for its own arguments, but
//! direct reads are not restricted; shell commands run in a sandbox whose mounts
//! enforce the plan boundary.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::subagent::AgentId;
use crate::tool::{Availability, Tool, ToolCall, ToolEffect};

/// Operation mode. Only explicit user input can change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Coding,
    Plan,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Coding => "coding",
            Self::Plan => "plan",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "coding" => Some(Self::Coding),
            "plan" => Some(Self::Plan),
            _ => None,
        }
    }

    /// The stricter of two modes: plan is a ceiling, never a grant.
    ///
    /// Resume uses this to restore a journaled mode without letting it widen a
    /// plan mode configured for the current invocation.
    pub fn most_restrictive(self, other: Self) -> Self {
        if self == Self::Plan || other == Self::Plan {
            Self::Plan
        } else {
            Self::Coding
        }
    }
}

/// The `<mode_change>` section for the first request after a real switch.
///
/// It names the transition and what it means for the turn ahead, so the model
/// never has to infer the live mode from an older environment block. Startup
/// and resume have no earlier mode in the conversation and never call this.
pub fn mode_change_section(previous: Mode, mode: Mode) -> Option<String> {
    let consequence = match (previous, mode) {
        (Mode::Coding, Mode::Plan) => {
            "Plan-mode restrictions apply from this request onward: do not modify project files \
now, even if you were editing them before the user switched."
        }
        (Mode::Plan, Mode::Coding) => {
            "Plan-mode restrictions no longer apply, so writing is allowed again. Any plan \
presented earlier is a proposal; the user's message is the instruction."
        }
        _ => return None,
    };

    Some(format!(
        "<mode_change>\nThe user switched this session from {} mode to {} mode.\n\
{consequence}\n</mode_change>",
        previous.label(),
        mode.label(),
    ))
}

/// Outcome of the central policy gate for one tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny { reason: String },
}

/// Scratch locations that never belong to the project.
///
/// Plan mode gives each sandboxed command a private writable tmpfs here rather
/// than mounting the host directory.
pub fn scratch_paths() -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp")];
    let temp = std::env::temp_dir();

    if !paths.contains(&temp) {
        paths.push(temp);
    }

    paths
}

/// Well-known package and tool caches under a home directory.
pub fn package_cache_paths_under(home: &std::path::Path) -> Vec<PathBuf> {
    const RELATIVE: &[&str] = &[
        ".cargo/registry",
        ".cargo/git",
        ".rustup",
        ".npm",
        ".cache/pip",
        ".cache/uv",
        ".cache/go-build",
        "go/pkg/mod",
        ".gradle",
        ".m2",
        ".pub-cache",
        ".cache/zig",
        ".local/share/uv",
        ".local/state",
    ];
    let mut paths = vec![PathBuf::from("/nix/store")];

    paths.extend(RELATIVE.iter().map(|relative| home.join(relative)));
    paths
}

/// Package and tool caches that plan mode mounts read-only.
pub fn package_cache_paths() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return vec![PathBuf::from("/nix/store")];
    };

    package_cache_paths_under(&home)
}

/// The denial plan mode gives a mutating tool that does not explain itself.
const GENERIC_MUTATION_DENIAL: &str = "plan mode does not allow file modification; present a plan \
                                      and leave plan mode before changing files";

/// Central dispatch gate. Every dispatch path, including subagents and MCP
/// tools, must go through [`Policy::evaluate`].
///
/// Availability is checked first, in every mode: a tool live state does not
/// offer right now is refused with the reason the tool gives, so a model that
/// calls a tool from an older turn is told why instead of running it. Coding
/// mode has no other guardrails: writes outside the project and dangerous shell
/// commands run, and no argument is second-guessed. Plan mode denies the
/// mutating tool effect, then asks the tool whether these particular arguments
/// are refused too (a background shell, a worktree child). The shell boundary
/// itself is enforced by the sandbox mounts rather than this gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    mode: Mode,
}

impl Policy {
    pub fn new(mode: Mode) -> Self {
        Self { mode }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    pub fn evaluate(&self, tool: &dyn Tool, call: &ToolCall, caller: &AgentId) -> Decision {
        if let Availability::Unavailable(reason) = tool.availability(caller) {
            return Decision::Deny {
                reason: format!("`{}` is not available now ({reason})", call.name),
            };
        }

        if let Some(reason) = self.mode_denial(tool).or_else(|| {
            if self.mode == Mode::Plan {
                tool.plan_mode_denial(call)
            } else {
                None
            }
        }) {
            return Decision::Deny { reason };
        }

        Decision::Allow
    }

    /// The part of the mode gate that can be used without call arguments.
    pub fn mode_denial(&self, tool: &dyn Tool) -> Option<String> {
        if self.mode != Mode::Plan {
            return None;
        }

        if tool.effect() == ToolEffect::Mutating {
            return Some(
                tool.denial_reason()
                    .unwrap_or_else(|| GENERIC_MUTATION_DENIAL.to_owned()),
            );
        }

        tool.plan_tool_denial()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use async_trait::async_trait;
    use serde_json::json;

    use super::{Decision, Mode, Policy};
    use crate::subagent::AgentId;
    use crate::tool::{Availability, Tool, ToolCall, ToolEffect, ToolError, ToolOutput, ToolSpec};

    /// One tool shape the gate has to judge.
    struct FakeTool {
        name: &'static str,
        effect: ToolEffect,
        /// The static explanation for denying the whole tool.
        denial: Option<&'static str>,
        /// The argument-level plan rule, given the call's `background` flag.
        refuses_background: bool,
        /// What live state says about the tool being offered at all.
        availability: Availability,
    }

    #[async_trait]
    impl Tool for FakeTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.to_owned(),
                description: String::new(),
                parameters: json!({ "type": "object" }),
            }
        }

        fn effect(&self) -> ToolEffect {
            self.effect
        }

        fn denial_reason(&self) -> Option<String> {
            self.denial.map(str::to_owned)
        }

        fn plan_mode_denial(&self, call: &ToolCall) -> Option<String> {
            let background = call.arguments["background"].as_bool().unwrap_or(false);

            (self.refuses_background && background)
                .then(|| "background managed processes are not available in plan mode".to_owned())
        }

        fn availability(&self, _caller: &AgentId) -> Availability {
            self.availability.clone()
        }

        async fn execute(
            &self,
            _call: &ToolCall,
            _context: &crate::tool::ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text("ran"))
        }
    }

    fn tool(name: &'static str, effect: ToolEffect) -> FakeTool {
        FakeTool {
            name,
            effect,
            denial: None,
            refuses_background: false,
            availability: Availability::Always,
        }
    }

    /// A mutating tool that is refused for plan mode for its own reason.
    fn untrusted_mcp() -> FakeTool {
        FakeTool {
            denial: Some("server `github` is not trusted for plan mode"),
            ..tool("mcp", ToolEffect::Mutating)
        }
    }

    /// A non-mutating tool that refuses one kind of argument in plan mode.
    fn background_shell() -> FakeTool {
        FakeTool {
            refuses_background: true,
            ..tool("background-shell", ToolEffect::Process)
        }
    }

    fn decide(policy: &Policy, tool: &FakeTool, background: bool) -> Decision {
        let arguments = if background {
            json!({ "background": true })
        } else {
            json!({})
        };

        policy.evaluate(
            tool,
            &ToolCall::new("call-1", tool.name, arguments),
            &AgentId::root(),
        )
    }

    /// Pins the outcome a table row expects: an allow row needs `Allow`, a deny
    /// row needs a `Deny`, so a new `Decision` variant cannot pass a deny row by
    /// being "not allow". The denial reasons have their own test.
    fn assert_gate(policy: &Policy, tool: &FakeTool, background: bool, allowed: bool) {
        let decision = decide(policy, tool, background);
        let matched = if allowed {
            matches!(decision, Decision::Allow)
        } else {
            matches!(decision, Decision::Deny { .. })
        };

        assert!(
            matched,
            "{:?} {} with background={background}: expected {}, got {decision:?}",
            policy.mode(),
            tool.name,
            if allowed { "allow" } else { "deny" }
        );
    }

    /// The whole gate in one table: coding mode allows every tool and argument,
    /// plan mode denies mutation, and plan mode applies the called tool's own
    /// argument-level rule. Every combination is stated exactly once.
    #[test]
    fn the_gate_table_covers_every_mode_tool_and_arguments() {
        // (mode, tool, plain arguments allowed, `background: true` allowed)
        let cases = [
            (Mode::Coding, tool("read", ToolEffect::ReadOnly), true, true),
            (
                Mode::Coding,
                tool("write", ToolEffect::Mutating),
                true,
                true,
            ),
            (Mode::Coding, tool("shell", ToolEffect::Process), true, true),
            (
                Mode::Coding,
                tool("present", ToolEffect::Control),
                true,
                true,
            ),
            (Mode::Coding, untrusted_mcp(), true, true),
            (Mode::Coding, background_shell(), true, true),
            (Mode::Plan, tool("read", ToolEffect::ReadOnly), true, true),
            (
                Mode::Plan,
                tool("write", ToolEffect::Mutating),
                false,
                false,
            ),
            (Mode::Plan, tool("shell", ToolEffect::Process), true, true),
            (Mode::Plan, tool("present", ToolEffect::Control), true, true),
            (Mode::Plan, untrusted_mcp(), false, false),
            (Mode::Plan, background_shell(), true, false),
        ];

        for (mode, tool, plain, background) in cases {
            let policy = Policy::new(mode);

            assert_gate(&policy, &tool, false, plain);
            assert_gate(&policy, &tool, true, background);
        }
    }

    /// The denial text names the reason: the generic mutation fallback, a tool's
    /// own static reason, and a per-argument reason from a non-mutating tool.
    #[test]
    fn the_denial_text_names_the_reason() {
        let policy = Policy::new(Mode::Plan);

        let Decision::Deny { reason } =
            decide(&policy, &tool("write", ToolEffect::Mutating), false)
        else {
            panic!("write must be denied");
        };

        // The fallback is a long sentence, so only its point is asserted.
        assert!(
            reason.contains("present a plan and leave plan mode"),
            "{reason}"
        );

        assert_eq!(
            decide(&policy, &untrusted_mcp(), false),
            Decision::Deny {
                reason: "server `github` is not trusted for plan mode".to_owned(),
            }
        );
        assert_eq!(
            decide(&policy, &background_shell(), true),
            Decision::Deny {
                reason: "background managed processes are not available in plan mode".to_owned(),
            }
        );
    }

    #[test]
    fn availability_is_checked_before_the_mode_rules() {
        // A tool no live state offers is denied for the same reason in both
        // modes, and in plan mode the availability answer wins over the
        // mutation denial its effect would otherwise produce.
        let unavailable = FakeTool {
            availability: Availability::Unavailable(
                "no managed processes in this session".to_owned(),
            ),
            ..tool("wait", ToolEffect::Mutating)
        };

        for mode in [Mode::Coding, Mode::Plan] {
            let policy = Policy::new(mode);

            assert_eq!(
                decide(&policy, &unavailable, false),
                Decision::Deny {
                    reason: "`wait` is not available now (no managed processes in this session)"
                        .to_owned(),
                },
                "{mode:?}"
            );
        }
    }

    #[test]
    fn changing_mode_changes_the_gate() {
        let mut policy = Policy::new(Mode::Coding);
        let write = tool("write", ToolEffect::Mutating);

        assert_eq!(decide(&policy, &write, false), Decision::Allow);

        policy.set_mode(Mode::Plan);

        assert!(matches!(
            decide(&policy, &write, false),
            Decision::Deny { .. }
        ));

        policy.set_mode(Mode::Coding);

        assert_eq!(decide(&policy, &write, false), Decision::Allow);
    }

    #[test]
    fn a_mode_change_section_names_both_modes_and_the_consequence() {
        let plan = super::mode_change_section(Mode::Coding, Mode::Plan).expect("coding to plan");

        assert!(plan.starts_with("<mode_change>\n"), "{plan}");
        assert!(plan.contains("from coding mode to plan mode"), "{plan}");
        assert!(plan.contains("do not modify project files now"), "{plan}");
        assert!(plan.ends_with("</mode_change>"), "{plan}");

        let coding = super::mode_change_section(Mode::Plan, Mode::Coding).expect("plan to coding");

        assert!(coding.contains("from plan mode to coding mode"), "{coding}");
        assert!(coding.contains("restrictions no longer apply"), "{coding}");
        assert!(coding.contains("proposal"), "{coding}");
    }

    #[test]
    fn the_same_mode_produces_no_section() {
        assert!(super::mode_change_section(Mode::Plan, Mode::Plan).is_none());
        assert!(super::mode_change_section(Mode::Coding, Mode::Coding).is_none());
    }

    #[test]
    fn the_most_restrictive_mode_is_plan_whenever_either_side_is_plan() {
        for (left, right, expected) in [
            (Mode::Coding, Mode::Coding, Mode::Coding),
            (Mode::Coding, Mode::Plan, Mode::Plan),
            (Mode::Plan, Mode::Coding, Mode::Plan),
            (Mode::Plan, Mode::Plan, Mode::Plan),
        ] {
            assert_eq!(left.most_restrictive(right), expected, "{left:?}+{right:?}");
        }
    }

    #[test]
    fn parsing_a_mode_accepts_the_configured_spellings_and_nothing_else() {
        for (text, expected) in [
            ("coding", Some(Mode::Coding)),
            ("plan", Some(Mode::Plan)),
            (" Plan ", Some(Mode::Plan)),
            ("Coding", Some(Mode::Coding)),
            ("PLAN", Some(Mode::Plan)),
            ("", None),
            ("   ", None),
            ("planning", None),
            ("plan mode", None),
            ("plan,coding", None),
        ] {
            assert_eq!(Mode::parse(text), expected, "{text:?}");
        }
    }

    #[test]
    fn the_label_each_mode_shows_parses_back_to_that_mode() {
        for mode in [Mode::Coding, Mode::Plan] {
            assert_eq!(Mode::parse(mode.label()), Some(mode), "{mode:?}");
        }
    }

    #[test]
    fn scratch_and_cache_paths_are_known() {
        let scratch = super::scratch_paths();

        assert!(scratch.contains(&PathBuf::from("/tmp")));
        assert!(scratch.contains(&PathBuf::from("/var/tmp")));

        let dir = tempfile::tempdir().expect("temp home");
        let roots = super::package_cache_paths_under(dir.path());

        assert!(roots.contains(&PathBuf::from("/nix/store")));
        assert!(roots.contains(&dir.path().join(".cargo/registry")));
    }
}
