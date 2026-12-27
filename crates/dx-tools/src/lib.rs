//! Built-in tool registry.
//!
//! Tools only implement behavior; plan-mode denials are decided centrally in
//! `dx-core` before a tool is dispatched.

pub mod agent_tools;
pub mod attachments;
pub mod board_tools;
pub mod edit;
pub mod env;
pub mod paths;
pub mod plan;
pub mod process;
pub mod process_tools;
pub mod question;
pub mod read;
pub mod recall;
pub mod shell;
pub mod skill;
pub mod swarm_land;
pub mod task_tools;
pub mod write;

mod fsutil;

use std::sync::Arc;

use dx_core::tool::ToolRegistry;

use crate::process::ProcessManager;

pub use attachments::{
    AttachmentStore, ImageContainer, NoAttachments, Sniff, SniffedImage, caption,
    check_raw_size_fits, encoded_limit_message, encoded_size, image_magic, sniff, sniff_image,
};
pub use board_tools::{BoardPostTool, BoardReadTool, BoardReads, Posted, SwarmBoard};
pub use edit::EditFileTool;
pub use plan::PresentPlanTool;
pub use process::{
    ForegroundOutcome, OutputBuffer, ProcessExit, ProcessManager as ManagedProcesses,
    ProcessSnapshot, ProcessState,
};
pub use process_tools::{
    ProcessListTool, ProcessOutputTool, ProcessStatusTool, ProcessStopTool, ProcessWaitTool,
};
pub use question::AskUserQuestionTool;
pub use read::ReadFileTool;
pub use recall::{NoRecall, RecallTool};
pub use shell::BashTool;
pub use skill::{NoSkills, SkillDocument, SkillLibrary, SkillLoadSource, SkillSummary, SkillTool};
pub use swarm_land::{SwarmLandTool, SwarmLanding};
pub use write::WriteFileTool;

use dx_core::{
    codemode::Codemode,
    tool::{BuiltinTool, ToolMetadata},
    tool_search::ToolSearch,
};

macro_rules! builtins {
    (($processes:ident, $skills:ident, $attachments:ident) => [$($tool:ident $(($arg:expr))?),+ $(,)?]) => {
        pub const BUILTIN_TOOL_NAMES: &[&str] = &[$($tool::META.name),+];
        pub const BUILTIN_METADATA: &[ToolMetadata] = &[$($tool::META),+];

        /// Create the built-in tool set backed by the session's resources.
        pub fn builtin_registry(
            $processes: Arc<ProcessManager>,
            $skills: Arc<dyn SkillLibrary>,
            $attachments: Arc<dyn AttachmentStore>,
        ) -> ToolRegistry {
            let mut registry = ToolRegistry::new();
            $(registry.register($tool $(::new($arg))?);)+
            registry
        }
    };
}

builtins!((processes, skills, attachments) => [
    ReadFileTool(attachments),
    WriteFileTool,
    EditFileTool,
    AskUserQuestionTool,
    PresentPlanTool,
    SkillTool(skills),
    ToolSearch,
    Codemode,
    BashTool(Arc::clone(&processes)),
    ProcessOutputTool(Arc::clone(&processes)),
    ProcessStatusTool(Arc::clone(&processes)),
    ProcessListTool(Arc::clone(&processes)),
    ProcessWaitTool(Arc::clone(&processes)),
    ProcessStopTool(processes),
]);

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dx_core::tool::{ToolContext, ToolEffect};

    use super::{BUILTIN_TOOL_NAMES, builtin_registry};

    #[test]
    fn registry_exposes_every_builtin_tool_once() {
        let processes = std::sync::Arc::new(super::ProcessManager::new(1024));
        let registry = builtin_registry(
            processes,
            std::sync::Arc::new(super::NoSkills),
            std::sync::Arc::new(super::NoAttachments),
        );

        assert_eq!(registry.len(), BUILTIN_TOOL_NAMES.len());

        for name in BUILTIN_TOOL_NAMES {
            assert!(registry.get(name).is_some(), "missing tool {name}");
        }
    }

    #[test]
    fn read_side_tools_are_read_only() {
        let processes = std::sync::Arc::new(super::ProcessManager::new(1024));
        let registry = builtin_registry(
            processes,
            std::sync::Arc::new(super::NoSkills),
            std::sync::Arc::new(super::NoAttachments),
        );
        let context = ToolContext::new(PathBuf::from("/tmp"), PathBuf::from("/tmp"));

        let _ = context;

        for name in [
            "read_file",
            "skill",
            "process_output",
            "process_status",
            "process_list",
            "process_wait",
        ] {
            let tool = registry.get(name).expect("tool registered");

            assert_eq!(tool.effect(), ToolEffect::ReadOnly, "{name}");
        }

        for name in ["write_file", "edit_file"] {
            let tool = registry.get(name).expect("tool registered");

            assert_eq!(tool.effect(), ToolEffect::Mutating, "{name}");
        }

        for name in ["ask_user_question", "present_plan", "process_stop"] {
            let tool = registry.get(name).expect("tool registered");

            assert_eq!(tool.effect(), ToolEffect::Control, "{name}");
        }

        let bash = registry.get("bash").expect("tool registered");

        assert_eq!(bash.effect(), ToolEffect::Process);
    }
}
