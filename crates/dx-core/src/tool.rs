use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::content::ImageInput;
use crate::ids::CallId;
use crate::policy::Mode;
use crate::provider::{ReasoningEffort, ReasoningProfile};
use crate::question::QuestionRouter;
use crate::readscope::ReadScope;
use crate::sandbox::Sandbox;
use crate::subagent::AgentId;

/// Model-visible description of a tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema object describing accepted arguments.
    pub parameters: serde_json::Value,
}

/// What a tool can do to the world, used by the central policy gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolEffect {
    ReadOnly,
    Mutating,
    Process,
    /// A control tool that returns information to the user without touching the
    /// workspace (questions, plan presentation).
    Control,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: CallId,
    pub name: String,
    pub arguments: serde_json::Value,
}

impl ToolCall {
    pub fn new(
        id: impl Into<CallId>,
        name: impl Into<String>,
        arguments: serde_json::Value,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Ok,
    Error,
    Denied,
    /// The call may or may not have run; it must never be replayed automatically.
    Indeterminate,
    /// The call was not started because the turn ended first.
    NotExecuted,
    /// The call needs an interactive answer that was unavailable.
    InputRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: CallId,
    pub name: String,
    pub status: ToolStatus,
    pub content: String,
    pub truncated: bool,
    /// Images this result carries, stored in session-owned attachment storage.
    ///
    /// The bytes never travel inside `content`: a chat-completions `tool`
    /// message is text, so the transport hoists these into a user message as
    /// `image_url` parts. `serde(default)` keeps journals written before this
    /// field existed loading unchanged.
    #[serde(default)]
    pub images: Vec<ImageInput>,
    /// Display-only file facts (paths, line ranges, counts) for the
    /// transcript. They never enter model-facing text or provider bodies.
    /// Older journals omit the field and decode it as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facts: Option<ToolDisplayFacts>,
}

/// Inclusive one-based line range of lines a read actually returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineRange {
    pub first_line: u32,
    pub last_line: u32,
}

/// Display-only facts about one file a tool call touched.
///
/// `path` is safe to journal and display: relative to the executing agent's
/// working directory when inside it, `~/...` when under the user's home, and an
/// absolute path only for an external file. `identity` is the normalized key
/// used to count files: equal spellings in one working tree share it, while
/// different working trees stay distinct.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFacts {
    pub path: String,
    pub identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_range: Option<LineRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_lines: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<u32>,
}

/// Display-only outcome of one shell command.
///
/// The transcript chooses success or failure from these typed fields instead
/// of parsing the model-facing status line out of output text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellFacts {
    /// Exit code when the command terminated normally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Terminating signal when the command was killed by one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// The command overran its deadline and was terminated.
    #[serde(default, skip_serializing_if = "is_false")]
    pub timed_out: bool,
    /// The caller stopped waiting and the command was cancelled.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cancelled: bool,
}

impl ShellFacts {
    /// Whether the command finished without a failure outcome.
    pub fn succeeded(&self) -> bool {
        !self.timed_out
            && !self.cancelled
            && self.signal.is_none()
            && self.exit_code.is_none_or(|code| code == 0)
    }

    /// Whether the command outcome represents a failure.
    pub fn failed(&self) -> bool {
        !self.succeeded()
    }
}

/// Optional display-only facts attached to one tool result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDisplayFacts {
    /// Safe token identifying the executing view's working directory. It is a
    /// digest, never an absolute private root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileFacts>,
    /// Agents a `spawn_agents` call attempted to launch, when known.
    ///
    /// Kept on the facts rather than inferred from rendered output so a failed
    /// or denied count-expanded batch still reports its attempted size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<u32>,
    /// Names of the agents a `spawn_agents` batch started, in launch order.
    ///
    /// Used for clickable `@name` targets without reading the report text.
    #[serde(default, skip_serializing_if = "slice_is_empty")]
    pub agent_names: Box<[String]>,
    /// Outcome of a shell command, when the tool ran one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<Box<ShellFacts>>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn slice_is_empty<T>(values: &[T]) -> bool {
    values.is_empty()
}

/// Stable, non-reversible identity for a working directory used in display
/// facts. Equal normalized paths share a token without revealing the path.
pub fn workdir_identity(path: &Path) -> String {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }

    let mut hash = 0xcbf2_9ce4_8422_2325_u64;

    for byte in normalized.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }

    format!("wd-{hash:016x}")
}

impl ToolResult {
    pub fn new(
        call: &ToolCall,
        status: ToolStatus,
        content: impl Into<String>,
        truncated: bool,
    ) -> Self {
        Self {
            call_id: call.id.clone(),
            name: call.name.clone(),
            status,
            content: content.into(),
            truncated,
            images: Vec::new(),
            facts: None,
        }
    }

    /// Attach images the result carries for the model to see.
    pub fn with_images(mut self, images: Vec<ImageInput>) -> Self {
        self.images = images;
        self
    }

    /// Attach display-only facts for the transcript.
    pub fn with_facts(mut self, facts: Option<ToolDisplayFacts>) -> Self {
        self.facts = facts;
        self
    }

    pub fn denied(call: &ToolCall, reason: impl Into<String>) -> Self {
        Self::new(call, ToolStatus::Denied, reason, false)
    }

    pub fn not_executed(call: &ToolCall, reason: impl Into<String>) -> Self {
        Self::new(call, ToolStatus::NotExecuted, reason, false)
    }
}

/// Streaming output callback handed to a running tool.
///
/// Progress is display-only: the tool's returned output stays authoritative, and
/// a reporter that has reached its byte budget simply drops later chunks. The
/// returned future is awaited, so a bounded consumer can apply backpressure.
type ProgressCallback = dyn Fn(Vec<u8>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync;

#[derive(Clone)]
pub struct ProgressReporter {
    callback: Arc<ProgressCallback>,
}

impl ProgressReporter {
    pub fn new<F, Fut>(callback: F) -> Self
    where
        F: Fn(Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        Self {
            callback: Arc::new(
                move |bytes: Vec<u8>| -> Pin<Box<dyn Future<Output = ()> + Send>> {
                    Box::pin(callback(bytes))
                },
            ),
        }
    }

    pub async fn report(&self, bytes: &[u8]) {
        (self.callback)(bytes.to_vec()).await;
    }
}

impl fmt::Debug for ProgressReporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProgressReporter")
            .field("has_progress", &true)
            .finish()
    }
}

/// Incremental UTF-8 decoder for streamed tool output.
///
/// Reads hand over arbitrary byte chunks, and stdout and stderr can split a
/// multibyte character across two reads. The decoder holds an incomplete tail
/// until the next chunk instead of replacing it with U+FFFD; genuinely invalid
/// bytes still become the replacement character.
#[derive(Debug, Default)]
pub struct Utf8Stream {
    pending: Vec<u8>,
}

impl Utf8Stream {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decode as much as possible and keep an incomplete trailing sequence.
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);

        let mut output = String::new();
        let mut offset = 0;

        while offset < self.pending.len() {
            match std::str::from_utf8(&self.pending[offset..]) {
                Ok(text) => {
                    output.push_str(text);
                    offset = self.pending.len();

                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();

                    if valid > 0 {
                        output.push_str(
                            std::str::from_utf8(&self.pending[offset..offset + valid])
                                .expect("the decoder reported this prefix as valid"),
                        );
                    }

                    offset += valid;

                    match error.error_len() {
                        Some(invalid) => {
                            output.push('\u{FFFD}');
                            offset += invalid;
                        }
                        None => {
                            // An incomplete sequence at the end: keep it for the
                            // next chunk rather than emitting a broken character.
                            break;
                        }
                    }
                }
            }
        }

        if offset > 0 {
            self.pending.drain(..offset);
        }

        output
    }

    /// Flush whatever is buffered, replacing a still-incomplete tail.
    pub fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }

        let tail = String::from_utf8_lossy(&self.pending).into_owned();

        self.pending.clear();

        tail
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
}

/// A [`ProgressReporter`] wrapper with its own incremental decoder.
///
/// Each output stream gets one of these, so stdout holding a split character
/// until its next read never absorbs bytes from stderr.
pub struct Utf8Progress {
    reporter: ProgressReporter,
    stream: Utf8Stream,
}

impl Utf8Progress {
    pub fn new(reporter: ProgressReporter) -> Self {
        Self {
            reporter,
            stream: Utf8Stream::new(),
        }
    }

    pub async fn report(&mut self, bytes: &[u8]) {
        let text = self.stream.push(bytes);

        if !text.is_empty() {
            self.reporter.report(text.as_bytes()).await;
        }
    }

    /// Flush an incomplete tail when the stream ends.
    pub async fn finish(&mut self) {
        let tail = self.stream.finish();

        if !tail.is_empty() {
            self.reporter.report(tail.as_bytes()).await;
        }
    }
}

/// The dispatching agent's live model settings, for tools that start child agents.
///
/// The dispatching agent fills the live values into every copy it hands to a
/// tool, so a child starts with what the parent has now rather than what it had
/// at construction: a child agent must not inherit the model the parent has
/// since switched away from.
#[derive(Debug, Clone)]
pub struct SpawnContext {
    pub model: String,
    pub context_limit: Option<u64>,
    /// The output budget that goes with the window above, so a child is not
    /// handed a live window with the budget of the model the parent left.
    pub max_output_tokens: Option<u32>,
    pub reasoning_effort: ReasoningEffort,
    pub supports_images: Option<bool>,
    pub supports_reasoning: Option<bool>,
    pub supports_parallel_tool_calls: Option<bool>,
    /// The levels the parent's model offers, so a child that inherits the model
    /// also inherits exactly the reasoning levels that come with it.
    pub reasoning_profile: ReasoningProfile,
}

impl Default for SpawnContext {
    /// A parent state a tool may fall back to before its agent filled one in.
    ///
    /// The reasoning profile has to be the unknown-model one: the derived
    /// default of [`ReasoningProfile`] offers no level at all, which would
    /// refuse every child a tool tried to start.
    fn default() -> Self {
        Self {
            model: String::new(),
            context_limit: None,
            max_output_tokens: None,
            reasoning_effort: ReasoningEffort::default(),
            supports_images: None,
            supports_reasoning: None,
            supports_parallel_tool_calls: None,
            reasoning_profile: ReasoningProfile::unknown(),
        }
    }
}

/// Execution environment shared by every tool in a run.
#[derive(Clone)]
pub struct ToolContext {
    pub project_root: PathBuf,
    pub launch_dir: PathBuf,
    pub default_timeout: Duration,
    pub max_output_bytes: usize,
    pub deny_env: Vec<String>,
    /// Variables the caller wants set for every shell command in this context.
    ///
    /// Used by isolated children to inherit a shared build cache; never derived
    /// from model input. Extras are withheld when `deny_env` denies the name,
    /// so an extra can add a variable but never reintroduce a denied one.
    pub extra_env: Vec<(String, String)>,
    /// The agent's mode at dispatch time.
    ///
    /// The dispatching agent fills the live values into every copy it hands to a
    /// tool, so a tool that starts work on the agent's behalf reads the mode
    /// that applies now rather than the one this context was constructed with.
    pub mode: Mode,
    /// Filled by the dispatching agent at every dispatch; only `spawn_agents`
    /// reads it.
    pub spawn: SpawnContext,
    /// The agent making the call: [`AgentId::root`] for the root, the member's
    /// id for a child.
    ///
    /// Filled by the dispatching agent at every dispatch, so a tool shared by a
    /// parent and its children knows who is speaking.
    pub agent: AgentId,
    pub sandbox: Option<Arc<dyn Sandbox>>,
    /// Read-only mount roots used by plan-mode shell execution.
    pub read_scope: Option<ReadScope>,
    pub questions: Option<Arc<dyn QuestionRouter>>,
    pub max_image_encoded_bytes: usize,
    /// Set by the agent loop so long-running tools can stream display-only
    /// output while they work.
    pub progress: Option<ProgressReporter>,
    /// A caller-scoped catalog provided only to the built-in `tool_search`.
    pub search_scope: Option<crate::tool_search::SearchScope>,
    /// Safe identity of the working directory relative paths resolve against.
    /// The session sets it per execution view (root, shared member, isolated
    /// worktree) so display facts never need the absolute private root.
    pub workdir: String,
    /// Home directory used to derive `~/` display paths; never journaled.
    pub home_dir: Option<PathBuf>,
}

impl ToolContext {
    pub fn new(project_root: PathBuf, launch_dir: PathBuf) -> Self {
        let workdir = workdir_identity(&launch_dir);
        Self {
            project_root,
            launch_dir,
            default_timeout: Duration::from_secs(120),
            max_output_bytes: 256 * 1024,
            deny_env: Vec::new(),
            extra_env: Vec::new(),
            mode: Mode::Coding,
            spawn: SpawnContext::default(),
            agent: AgentId::root(),
            sandbox: None,
            read_scope: None,
            questions: None,
            max_image_encoded_bytes: crate::DEFAULT_MAX_IMAGE_ENCODED_BYTES,
            progress: None,
            search_scope: None,
            workdir,
            home_dir: std::env::var_os("HOME").map(PathBuf::from),
        }
    }

    /// Point this execution view at another working tree, keeping its display
    /// identity in step with the new working directory.
    pub fn set_working_tree(&mut self, project_root: PathBuf, launch_dir: PathBuf) {
        self.workdir = workdir_identity(&launch_dir);
        self.project_root = project_root;
        self.launch_dir = launch_dir;
    }

    /// Report a display-only output chunk to the agent loop, if it asked.
    pub async fn report_progress(&self, bytes: &[u8]) {
        if let Some(progress) = &self.progress {
            progress.report(bytes).await;
        }
    }
}

impl fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolContext")
            .field("project_root", &self.project_root)
            .field("launch_dir", &self.launch_dir)
            .field("default_timeout", &self.default_timeout)
            .field("max_output_bytes", &self.max_output_bytes)
            .field("deny_env", &self.deny_env)
            .field("extra_env", &self.extra_env.len())
            .field("mode", &self.mode)
            .field("spawn", &self.spawn)
            .field("agent", &self.agent)
            .field(
                "sandbox",
                &self.sandbox.as_ref().map(|sandbox| sandbox.name()),
            )
            .field("read_scope", &self.read_scope)
            .field("has_questions", &self.questions.is_some())
            .field("max_image_encoded_bytes", &self.max_image_encoded_bytes)
            .field("has_progress", &self.progress.is_some())
            .field("workdir", &self.workdir)
            .field("has_home_dir", &self.home_dir.is_some())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub content: String,
    pub truncated: bool,
    pub metadata: Option<serde_json::Value>,
    /// Images the tool returned, already in session-owned storage.
    ///
    /// The agent copies them onto the `ToolResult`, which is what the transport
    /// reads when it builds the request.
    pub images: Vec<ImageInput>,
    /// Display-only facts (affected paths, line ranges, counts) for the
    /// transcript. Never sent to the model or provider.
    pub facts: Option<ToolDisplayFacts>,
}

impl ToolOutput {
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            truncated: false,
            metadata: None,
            images: Vec::new(),
            facts: None,
        }
    }

    pub fn with_truncation(mut self, truncated: bool) -> Self {
        self.truncated = truncated;
        self
    }

    pub fn with_images(mut self, images: Vec<ImageInput>) -> Self {
        self.images = images;
        self
    }

    pub fn with_facts(mut self, facts: Option<ToolDisplayFacts>) -> Self {
        self.facts = facts;
        self
    }
}

/// Fit `text` into `max_bytes`, trimming on a character boundary.
///
/// The caller's limit is never exceeded, even when the truncation note alone
/// would, and the flag reports the cut so a clipped answer is not mistaken for
/// a complete one.
pub fn truncate_output(mut text: String, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }

    const NOTE: &str = "\n(truncated to fit the output limit)";

    // A limit that cannot hold the note is spent entirely on content.
    let note = if max_bytes > NOTE.len() { NOTE } else { "" };
    let budget = max_bytes - note.len();
    let mut cut = budget;

    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }

    text.truncate(cut);
    text.push_str(note);

    (text, true)
}

/// Decode arbitrary bytes as UTF-8 with replacement characters, bounded to
/// `max_bytes` and never splitting a character.
///
/// `String::from_utf8_lossy` can triple the size of binary output because each
/// invalid byte becomes a three-byte replacement character. Capturing process
/// output through this function keeps invalid bytes from growing a result past
/// the configured output budget.
pub fn lossy_text(bytes: &[u8], max_bytes: usize) -> String {
    let mut output = String::new();
    let mut rest = bytes;

    while !rest.is_empty() && output.len() < max_bytes {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                push_bounded(&mut output, text, max_bytes);

                break;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                let error_len = error.error_len();

                if valid > 0 {
                    let text = std::str::from_utf8(&rest[..valid])
                        .expect("the decoder reported this prefix as valid");

                    push_bounded(&mut output, text, max_bytes);
                    rest = &rest[valid..];

                    if output.len() >= max_bytes {
                        break;
                    }
                }

                match error_len {
                    Some(invalid) => {
                        if max_bytes.saturating_sub(output.len()) < '\u{FFFD}'.len_utf8() {
                            break;
                        }

                        output.push('\u{FFFD}');
                        rest = &rest[invalid..];
                    }
                    None => {
                        if max_bytes.saturating_sub(output.len()) >= '\u{FFFD}'.len_utf8() {
                            output.push('\u{FFFD}');
                        }

                        break;
                    }
                }
            }
        }
    }

    output
}

/// Append as much of `text` as fits, on a character boundary.
fn push_bounded(output: &mut String, text: &str, max_bytes: usize) {
    let room = max_bytes.saturating_sub(output.len());

    if room == 0 {
        return;
    }

    if text.len() <= room {
        output.push_str(text);

        return;
    }

    let mut end = room;

    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }

    output.push_str(&text[..end]);
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("invalid arguments for tool: {0}")]
    InvalidArguments(String),

    #[error("{0}")]
    Failed(String),

    #[error("tool cancelled")]
    Cancelled,

    /// The tool needs a user answer, but no interactive channel is available.
    #[error("{0}")]
    InputRequired(String),
}

/// How a tool's availability is decided.
///
/// `Always` tools are static: listed in the base system prompt when it has a
/// static guidance row, and offered on every request. Conditional tools return
/// `Offered` or `Unavailable(reason)` from live state; the answer must not
/// depend on `caller` for the Always-versus-conditional classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    Always,
    Offered,
    Unavailable(String),
}

/// What one call did, as the group summary describes it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ToolAction {
    Command,
    Search,
    Read,
    Edit,
    Write,
    Script,
    Mcp,
    Spawn,
    TaskCreate,
    TaskUpdate,
    TaskList,
    BoardRead,
    Skill,
    ProcessOutput,
    ProcessStatus,
    ProcessList,
    ProcessWait,
    ProcessStop,
    AgentWait,
    AgentStatus,
    AgentUpdate,
    AgentRemove,
    Unknown(String),
}

/// Static presentation data. Authorization and availability stay on the tool.
#[derive(Debug)]
pub struct ToolMetadata {
    pub name: &'static str,
    pub label: &'static str,
    pub action: Option<&'static ToolAction>,
    /// Stable prompt position and compact summary, if advertised.
    pub guidance: Option<(u16, &'static str)>,
    pub log_name: bool,
}

pub trait BuiltinTool: Tool {
    const META: ToolMetadata;
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        None
    }

    fn spec(&self) -> ToolSpec;

    fn effect(&self) -> ToolEffect {
        ToolEffect::Mutating
    }

    /// Whether codemode may overlap this call with other read-only calls.
    /// This does not grant authorization or affect plan-mode eligibility.
    fn codemode_can_overlap(&self) -> bool {
        self.effect() == ToolEffect::ReadOnly
    }

    /// Whether live state offers this tool to `caller` right now.
    ///
    /// `caller` is the id of the agent making the request
    /// ([`AgentId::root`] for the root), so a tool shared by a parent and its
    /// children can answer per agent. The default is static availability: such a
    /// tool is offered on every request, and listed in the base system prompt
    /// only when it has a static guidance row there.
    fn availability(&self, _caller: &AgentId) -> Availability {
        Availability::Always
    }

    /// A tool-specific explanation for the policy gate's denial.
    ///
    /// Used when the generic plan-mode message would be misleading, so the
    /// model and the transcript see why this particular call was refused.
    fn denial_reason(&self) -> Option<String> {
        None
    }

    /// Additional tool-level plan-mode denial, independent of call arguments.
    fn plan_tool_denial(&self) -> Option<String> {
        None
    }

    /// Whether this schema is initially hidden when lazy discovery is enabled.
    fn schema_deferred(&self) -> bool {
        false
    }

    /// Why plan mode refuses this particular call, judged from its arguments.
    ///
    /// The policy gate asks this only in plan mode and only for calls whose
    /// static effect it would otherwise allow. Return `None` for arguments the
    /// tool cannot parse; `execute` reports those as invalid.
    fn plan_mode_denial(&self, _call: &ToolCall) -> Option<String> {
        None
    }

    async fn execute(
        &self,
        call: &ToolCall,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError>;
}

/// Name-keyed collection of available tools.
#[derive(Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
    lazy_mcp: bool,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self {
            tools: BTreeMap::new(),
            lazy_mcp: true,
        }
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<T: Tool + 'static>(&mut self, tool: T) {
        self.tools.insert(tool.spec().name, Arc::new(tool));
    }

    pub fn register_arc(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.spec().name, tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|tool| tool.spec()).collect()
    }

    pub fn with_lazy_mcp(mut self, lazy: bool) -> Self {
        self.lazy_mcp = lazy;
        self
    }

    pub fn lazy_mcp(&self) -> bool {
        self.lazy_mcp
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &dyn Tool)> {
        self.tools
            .iter()
            .map(|(name, tool)| (name.as_str(), tool.as_ref()))
    }

    pub fn names(&self) -> Vec<&str> {
        self.tools.keys().map(String::as_str).collect()
    }

    /// Remove the named tools and report how many were present.
    ///
    /// Withholding happens at registration rather than at dispatch: the model
    /// receives specs from this registry, so a disabled tool is never offered and no
    /// call can arrive for it.
    pub fn without(&mut self, disabled: &BTreeSet<String>) -> usize {
        let mut removed = 0;

        for name in disabled {
            if self.tools.remove(name).is_some() {
                removed += 1;
            }
        }

        removed
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }
}

impl fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolRegistry")
            .field("tools", &self.names())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use async_trait::async_trait;

    use super::{
        ProgressReporter, Tool, ToolCall, ToolContext, ToolError, ToolOutput, ToolRegistry,
        ToolSpec, Utf8Progress, Utf8Stream, truncate_output,
    };

    use crate::provider::ReasoningEffort;

    /// A defaulted context is the parent state a tool may fall back to, so it has
    /// to describe a selection some child can run, not one that offers no level.
    #[test]
    fn a_default_spawn_context_offers_the_common_reasoning_levels() {
        let context = super::SpawnContext::default();

        assert!(context.reasoning_profile.supports(ReasoningEffort::Default));
        assert!(context.reasoning_profile.supports(ReasoningEffort::High));
        assert!(!context.reasoning_profile.supports(ReasoningEffort::XHigh));
    }

    struct Named(&'static str);

    #[async_trait]
    impl Tool for Named {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.0.to_owned(),
                description: String::new(),
                parameters: serde_json::json!({ "type": "object" }),
            }
        }

        async fn execute(
            &self,
            _call: &ToolCall,
            _context: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text("ok"))
        }
    }

    #[test]
    fn withholding_removes_the_named_tools_and_counts_them() {
        let mut registry = ToolRegistry::new();

        registry.register(Named("keep"));
        registry.register(Named("drop"));
        registry.register(Named("other"));

        let removed = registry.without(&BTreeSet::from(["drop".to_owned(), "absent".to_owned()]));

        assert_eq!(removed, 1);
        assert_eq!(registry.names(), vec!["keep", "other"]);
        assert!(registry.get("keep").is_some());
        assert!(registry.get("drop").is_none());
        assert!(registry.specs().iter().all(|spec| spec.name != "drop"));
    }

    #[test]
    fn a_split_multibyte_character_is_decoded_once() {
        let mut stream = Utf8Stream::new();

        assert_eq!(stream.push(&[0xc3]), "");
        assert!(stream.has_pending());
        assert_eq!(stream.push(&[0xa9]), "é");
        assert!(!stream.has_pending());
        assert_eq!(stream.finish(), "");
    }

    #[tokio::test]
    async fn progress_waits_for_consumer() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
        let reporter = ProgressReporter::new(move |bytes: Vec<u8>| {
            let sender = sender.clone();

            async move {
                let _ = sender.send(bytes).await;
            }
        });

        reporter.report(b"first").await;

        let pending = reporter.report(b"second");
        tokio::pin!(pending);

        tokio::select! {
            biased;
            () = pending.as_mut() => {
                panic!("the second report completed while the channel was full")
            }
            () = std::future::ready(()) => {}
        }

        assert_eq!(
            receiver.recv().await.expect("first item"),
            b"first".to_vec()
        );

        tokio::select! {
            biased;
            () = pending.as_mut() => {}
            () = std::future::ready(()) => {
                panic!("the second report did not arrive after the drain")
            }
        }

        assert_eq!(
            receiver.recv().await.expect("second item"),
            b"second".to_vec()
        );

        let (sender, mut receiver) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
        let reporter = ProgressReporter::new(move |bytes: Vec<u8>| {
            let sender = sender.clone();

            async move {
                let _ = sender.send(bytes).await;
            }
        });
        let mut progress = Utf8Progress::new(reporter);

        progress.report(&[0xe2]).await;
        assert!(
            receiver.try_recv().is_err(),
            "a partial character emitted early"
        );
        progress.report(&[0x82]).await;
        assert!(
            receiver.try_recv().is_err(),
            "a partial character emitted early"
        );
        progress.report(&[0xac]).await;

        let chunk = receiver.recv().await.expect("one character");

        assert_eq!(String::from_utf8(chunk).expect("UTF-8"), "€");

        progress.finish().await;
        assert!(
            receiver.try_recv().is_err(),
            "no extra tail after the character"
        );
    }

    #[test]
    fn invalid_bytes_become_one_replacement_character() {
        let mut stream = Utf8Stream::new();

        assert_eq!(stream.push(b"a\xffb"), "a\u{FFFD}b");
        assert!(!stream.has_pending());
    }

    #[test]
    fn long_invalid_runs_decode_like_lossy_utf8_across_arbitrary_chunks() {
        let mut bytes = Vec::new();

        for index in 0..2048 {
            bytes.extend(std::iter::repeat_n(0xff, index % 17 + 1));
            bytes.extend_from_slice(format!("ok-{index}-\u{e9}-\u{20ac}-\u{1f600}").as_bytes());

            if index % 5 == 0 {
                bytes.extend_from_slice(&[0xe2, 0x82]);
            }
        }

        bytes.extend_from_slice(&[0xe2, 0x82]);

        let expected = String::from_utf8_lossy(&bytes).into_owned();

        for chunk_size in [1, 2, 3, 7, 64, 8192] {
            let mut stream = Utf8Stream::new();
            let mut decoded = String::new();

            for chunk in bytes.chunks(chunk_size) {
                decoded.push_str(&stream.push(chunk));
            }

            decoded.push_str(&stream.finish());

            assert_eq!(decoded, expected, "chunk size {chunk_size}");
        }
    }

    #[test]
    fn an_incomplete_tail_is_replaced_when_the_stream_ends() {
        let mut stream = Utf8Stream::new();

        assert_eq!(stream.push(b"ok\xe2\x82"), "ok");
        assert_eq!(stream.finish(), "\u{FFFD}");
        assert!(!stream.has_pending());
    }

    #[test]
    fn truncation_holds_the_limit_on_a_character_boundary_and_reports_itself() {
        // (text, max_bytes, truncated, the note fits inside the limit)
        let cases = [
            ("hello".to_owned(), 5, false, false),
            ("é".repeat(100), 120, true, true),
            ("abcdefghij".to_owned(), 5, true, false),
        ];

        for (text, max_bytes, truncated, notes) in cases {
            let (fitted, was_truncated) = truncate_output(text.clone(), max_bytes);

            assert_eq!(was_truncated, truncated, "{text:?} within {max_bytes}");
            assert!(fitted.len() <= max_bytes, "{fitted:?} exceeds {max_bytes}");
            assert!(fitted.is_char_boundary(fitted.len()), "{fitted:?}");

            if truncated {
                assert!(fitted.len() < text.len(), "{fitted:?}");
                assert_eq!(fitted.contains("truncated"), notes, "{fitted:?}");
            } else {
                assert_eq!(fitted, text);
            }
        }
    }
}
