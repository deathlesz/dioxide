use dx_core::tool::{BuiltinTool, ToolAction, ToolMetadata};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dx_core::policy::Mode;
use dx_core::sandbox::SandboxedCommand;
use dx_core::tool::{
    ProgressReporter, ShellFacts, Tool, ToolCall, ToolContext, ToolDisplayFacts, ToolEffect,
    ToolError, ToolOutput, ToolSpec, Utf8Progress,
};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

use crate::env::EnvFilter;
use crate::paths;
use crate::process::{
    GroupSignal, ProcessManager, REAP_TIMEOUT, ReaderTask, TERM_GRACE, drain_readers, kill_group,
};

#[derive(Debug, Deserialize)]
struct BashArgs {
    command: String,
    name: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    cwd: Option<String>,
}

/// Runs one fresh Bash process per call.
///
/// Nothing persists between calls: a `cd` or `export` inside the command affects
/// only that command, while the launch directory, `PATH`, and the Nix dev-shell
/// environment are inherited (minus denied credential variables).
#[derive(Debug)]
pub struct BashTool {
    processes: Arc<ProcessManager>,
}

impl BashTool {
    pub fn new(processes: Arc<ProcessManager>) -> Self {
        Self { processes }
    }
}

impl BuiltinTool for BashTool {
    const META: ToolMetadata = ToolMetadata {
        name: "bash",
        label: "Bash",
        action: Some(&ToolAction::Command),
        guidance: Some((50, "Run bash; give background=true jobs a name")),
        log_name: true,
    };
}

#[async_trait]
impl Tool for BashTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Run a Bash command in a fresh process. Output is bounded and \
                          truncation is reported. For a command that may run long, set \
                          background=true: dx manages it, this call returns a process id \
                          immediately, and process_status, process_output, and process_stop \
                          inspect or stop it later; a stop signals the process group, so a \
                          descendant that called setsid may survive. process_wait blocks until \
                          it exits or a timeout passes. In plan mode the \
                          command runs in the local sandbox instead: the host is readable and \
                          read-only, writes fail except private /tmp, which is discarded, and \
                          there is no network or background process."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Bash command line" },
                    "timeout_ms": { "type": "integer", "minimum": 1, "description": "Foreground timeout in milliseconds" },
                    "name": { "type": "string", "minLength": 1, "maxLength": 80, "description": "Short display name for a background job, e.g. integration tests" },
                    "background": { "type": "boolean", "description": "Start the command in the background (default false)" },
                    "cwd": { "type": "string", "description": "Working directory; defaults to the launch directory" }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Process
    }

    fn plan_mode_denial(&self, call: &ToolCall) -> Option<String> {
        let args: BashArgs = serde_json::from_value(call.arguments.clone()).ok()?;

        args.background.then(|| {
            "background managed processes are not available in plan mode; run a bounded \
             foreground command instead"
                .to_owned()
        })
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: BashArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;

        if ctx.mode == Mode::Plan {
            return run_plan(call, ctx, &args).await;
        }

        let command = build(ctx, &args.command, args.cwd.as_deref())?;

        if args.background {
            if args.name.as_deref().is_some_and(|name| {
                name.trim().is_empty()
                    || name.chars().count() > 80
                    || name.chars().any(char::is_control)
            }) {
                return Err(ToolError::InvalidArguments(
                    "name must be 1–80 printable characters".into(),
                ));
            }

            let id = self
                .processes
                .spawn_named_background(command, args.command, args.name.clone())
                .await?;
            let display = args
                .name
                .as_ref()
                .map_or_else(|| id.clone(), |name| format!("{name} ({id})"));

            return Ok(ToolOutput {
                content: format!(
                    "started {display} in the background; use process_status, process_output, and \
                     process_stop with this id"
                ),
                truncated: false,
                metadata: Some(json!({ "process_id": id, "background": true, "name": args.name })),
                images: Vec::new(),
                facts: None,
            });
        }

        let timeout = args
            .timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(ctx.default_timeout);
        let outcome = self
            .processes
            .run_foreground_with_progress(command, timeout, ctx.progress.clone())
            .await?;
        let status = output_status(
            outcome.timed_out,
            outcome.cancelled,
            outcome.exit_code,
            outcome.signal,
        );
        let line = status_line(&status, outcome.elapsed);
        let head = format!("{line}\n");
        let mut extra = String::new();

        if outcome.output_incomplete {
            extra
                .push_str("\n[output may be incomplete: a descendant kept the output pipe open]\n");
        }

        if let Some(error) = &outcome.cleanup_error {
            extra.push_str(&format!(
                "\n[cleanup error: {error}; the process outcome is indeterminate]\n"
            ));
        }

        let (content, truncated) = fit_shell_output(
            ctx.max_output_bytes,
            &head,
            &outcome.output,
            outcome.total_bytes,
            &extra,
            outcome.truncated,
        );

        Ok(ToolOutput {
            content,
            truncated,
            metadata: Some(json!({
                "exit_code": outcome.exit_code,
                "signal": outcome.signal,
                "timed_out": outcome.timed_out,
                "cancelled": outcome.cancelled,
                "total_bytes": outcome.total_bytes,
                "elapsed_ms": outcome.elapsed.as_millis(),
                "output_incomplete": outcome.output_incomplete,
                "cleanup_error": outcome.cleanup_error,
                "sandboxed": false,
            })),
            images: Vec::new(),
            facts: Some(shell_facts(
                outcome.timed_out,
                outcome.cancelled,
                outcome.exit_code,
                outcome.signal,
            )),
        })
    }
}

async fn run_plan(
    _call: &ToolCall,
    ctx: &ToolContext,
    args: &BashArgs,
) -> Result<ToolOutput, ToolError> {
    let sandbox = ctx.sandbox.as_ref().ok_or_else(|| {
        ToolError::Failed(
            "plan-mode shell execution is unavailable because the local sandbox is not \
             configured; refusing to run the command on the host"
                .to_owned(),
        )
    })?;

    let directory = plan_cwd(ctx, args.cwd.as_deref())?;
    let mounts = plan_mounts(ctx)?;
    let env = plan_env_for(ctx);
    let program = find_program("bash").ok_or_else(|| {
        ToolError::Failed(
            "bash is not available in the planning environment; install it as a runtime tool"
                .to_owned(),
        )
    })?;

    let command = SandboxedCommand {
        program: program.display().to_string(),
        args: vec!["-c".to_owned(), args.command.clone()],
        cwd: directory,
        env,
        read_only_paths: mounts,
    };

    let started = std::time::Instant::now();
    let mut process = sandbox.spawn(command).await.map_err(|error| {
        tracing::debug!(
            elapsed_ms = started.elapsed().as_millis(),
            "planning sandbox launch failed"
        );
        ToolError::Failed(format!(
            "the planning sandbox could not start the command ({error}); no command was run on \
             the host"
        ))
    })?;

    tracing::debug!(
        elapsed_ms = started.elapsed().as_millis(),
        "planning sandbox launched"
    );

    let timeout = args
        .timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(ctx.default_timeout);
    execute_sandboxed(
        &mut process.child,
        timeout,
        ctx.max_output_bytes,
        args.command.clone(),
        ctx.progress.clone(),
    )
    .await
}

fn plan_cwd(ctx: &ToolContext, requested: Option<&str>) -> Result<PathBuf, ToolError> {
    let dir = requested
        .map(|requested| paths::resolve(&ctx.launch_dir, requested))
        .unwrap_or_else(|| ctx.launch_dir.clone());
    let canonical = std::fs::canonicalize(&dir).map_err(|error| {
        ToolError::Failed(format!(
            "the planning working directory {} cannot be resolved: {error}",
            dir.display()
        ))
    })?;
    let project =
        std::fs::canonicalize(&ctx.project_root).unwrap_or_else(|_| ctx.project_root.clone());
    let covered = canonical.starts_with(&project)
        || ctx
            .read_scope
            .as_ref()
            .is_some_and(|scope| scope.roots().iter().any(|root| canonical.starts_with(root)));

    if !covered {
        return Err(ToolError::Failed(format!(
            "the planning working directory {} is outside the plan-mode read boundary",
            canonical.display()
        )));
    }

    Ok(canonical)
}

fn plan_mounts(ctx: &ToolContext) -> Result<Vec<PathBuf>, ToolError> {
    // The sandbox binds the whole host read-only, so only the roots that must
    // stay visible *after* the scratch tmpfs are listed here: a project under
    // /tmp or /var/tmp would otherwise be masked by the writable scratch mount.
    let mut mounts = vec![ctx.project_root.clone()];

    if let Some(scope) = &ctx.read_scope {
        mounts.extend(scope.roots().iter().cloned());
    }

    let mut unique = Vec::new();

    for mount in mounts {
        let canonical = std::fs::canonicalize(&mount).map_err(|error| {
            ToolError::Failed(format!(
                "cannot resolve the planning mount {}: {error}",
                mount.display()
            ))
        })?;

        if !unique.contains(&canonical) {
            unique.push(canonical);
        }
    }

    Ok(unique)
}

/// The environment a plan-mode command may receive.
///
/// Plan mode runs on behalf of a reader, so it does not inherit the ambient
/// credential set. Only locale, shell lookup, and timezone survive, plus the
/// context's deliberate extras; the deny list applies to both.
fn plan_env_for(ctx: &ToolContext) -> BTreeMap<String, String> {
    plan_env_from(ctx, std::env::vars_os())
}

fn plan_env_from(
    ctx: &ToolContext,
    ambient: impl Iterator<Item = (OsString, OsString)>,
) -> BTreeMap<String, String> {
    let filter = EnvFilter::new(&ctx.deny_env);
    let mut env = BTreeMap::new();

    for (name, value) in ambient {
        let Some(name) = name.to_str() else {
            continue;
        };

        if !plan_allows(name) || filter.denies(OsStr::new(name)) {
            continue;
        }

        if let Ok(value) = value.into_string() {
            env.insert(name.to_owned(), value);
        }
    }

    for (name, value) in &ctx.extra_env {
        if !filter.denies(OsStr::new(name)) {
            env.insert(name.clone(), value.clone());
        }
    }

    env
}

fn plan_allows(name: &str) -> bool {
    matches!(name, "PATH" | "HOME" | "LANG" | "TZ") || name.starts_with("LC_")
}

/// The environment a coding-mode shell command may receive.
fn env_for(ctx: &ToolContext) -> BTreeMap<OsString, OsString> {
    env_from(ctx, std::env::vars_os())
}

/// Filter inherited entries for a coding-mode command.
///
/// Names and values stay `OsString`, so a variable whose bytes are not UTF-8
/// still reaches the command as it does in the user's own shell. The deny list
/// applies to inherited variables and to the context's extras alike: an extra
/// can add a variable, never reintroduce one that was withheld.
fn env_from(
    ctx: &ToolContext,
    ambient: impl Iterator<Item = (OsString, OsString)>,
) -> BTreeMap<OsString, OsString> {
    let filter = EnvFilter::new(&ctx.deny_env);
    let mut env = ambient
        .filter(|(name, _)| !filter.denies(name))
        .collect::<BTreeMap<_, _>>();

    for (name, value) in &ctx.extra_env {
        if !filter.denies(OsStr::new(name)) {
            env.insert(OsString::from(name), OsString::from(value));
        }
    }

    env
}

fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;

    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);

        if candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

/// Reported on every sandboxed result so the model does not mistake a scratch
/// write for a change to the host or the project.
const SANDBOX_NOTE: &str = "[sandbox: the host is readable and read-only; writes fail except private /tmp, which is \
     discarded; no network]";

/// Keep a shell result within `limit` bytes, preserving its head (status and
/// sandbox notice) and its tail notes while trimming the output body on a
/// character boundary.
///
/// The output body is already bounded by the capture buffer; the head and notes
/// can still push the assembled result past the configured limit. When the
/// limit cannot hold every note, the compact truncation note wins over body
/// text and, for very small limits, over the status head too.
fn fit_shell_output(
    limit: usize,
    head: &str,
    body: &str,
    total_bytes: u64,
    extra_notes: &str,
    truncated: bool,
) -> (String, bool) {
    let limit = limit.max(1);
    let assemble = |kept: usize, note: &str| -> String {
        let mut content = String::with_capacity(head.len() + kept + note.len() + extra_notes.len());
        content.push_str(head);
        content.push_str(&body[..kept]);
        content.push_str(note);
        content.push_str(extra_notes);
        content
    };

    if !truncated && assemble(body.len(), "").len() <= limit {
        return (assemble(body.len(), ""), false);
    }

    let full_note = |kept: usize| {
        format!("\n[output truncated: kept the first {kept} of {total_bytes} bytes]\n")
    };
    let compact_note =
        |kept: usize| format!("[output truncated: kept {kept} of {total_bytes} bytes]\n");
    let note_for = |kept: usize| -> String {
        let full = full_note(kept);

        if head.len() + extra_notes.len() + full.len() < limit {
            full
        } else {
            compact_note(kept)
        }
    };

    let mut kept = body.len();

    for _ in 0..8 {
        let note = note_for(kept);
        let overhead = head.len() + extra_notes.len() + note.len();

        if overhead >= limit {
            break;
        }

        let mut end = (limit - overhead).min(body.len());

        while end > 0 && !body.is_char_boundary(end) {
            end -= 1;
        }

        if end == kept {
            break;
        }

        kept = end;
    }

    let note = note_for(kept);

    if head.len() + extra_notes.len() + note.len() <= limit {
        let mut end = (limit - head.len() - extra_notes.len() - note.len()).min(body.len());

        while end > 0 && !body.is_char_boundary(end) {
            end -= 1;
        }

        let content = assemble(end, &note_for(end));

        if content.len() <= limit {
            return (content, true);
        }
    }

    // Even the status line and notes cannot fit: keep the notes within the
    // limit rather than returning an oversized result.
    let minimal = format!("{}{}", compact_note(0), extra_notes);
    let (minimal, _) = dx_core::tool::truncate_output(minimal, limit);

    (minimal, true)
}

async fn execute_sandboxed(
    child: &mut Child,
    timeout: Duration,
    limit: usize,
    label: String,
    progress: Option<ProgressReporter>,
) -> Result<ToolOutput, ToolError> {
    let started = Instant::now();
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| ToolError::Failed("the sandboxed command has no stdout".to_owned()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| ToolError::Failed("the sandboxed command has no stderr".to_owned()))?;

    let stdout_output = Arc::new(Mutex::new(Collected::default()));
    let stderr_output = Arc::new(Mutex::new(Collected::default()));
    let budget = Arc::new(Mutex::new(limit.max(1)));
    let stdout_budget = Arc::clone(&budget);
    let stdout_progress = progress.clone();
    let stdout_shared = Arc::clone(&stdout_output);
    let stdout_stop = CancellationToken::new();
    let stdout_task_stop = stdout_stop.clone();
    let mut readers = vec![ReaderTask::new(
        stdout_stop,
        tokio::spawn(async move {
            read_bounded(
                &mut stdout,
                stdout_budget,
                stdout_progress,
                stdout_shared,
                stdout_task_stop,
            )
            .await
        }),
    )];
    let stderr_shared = Arc::clone(&stderr_output);
    let stderr_stop = CancellationToken::new();
    let stderr_task_stop = stderr_stop.clone();

    readers.push(ReaderTask::new(
        stderr_stop,
        tokio::spawn(async move {
            read_bounded(
                &mut stderr,
                budget,
                progress,
                stderr_shared,
                stderr_task_stop,
            )
            .await
        }),
    ));

    let waited = tokio::time::timeout(timeout, child.wait()).await;
    let timed_out = waited.is_err();

    let status = match waited {
        Ok(status) => status.map_err(|error| {
            ToolError::Failed(format!("cannot wait for the sandboxed command: {error}"))
        })?,
        Err(_) => terminate_sandboxed(child).await?,
    };

    // A descendant that inherited the pipes can outlive the command, so input
    // waits are bounded like the managed-process path; a reader blocked on
    // progress delivery is not cut off by that deadline.
    let output_incomplete = drain_readers(&mut readers, None, timed_out).await;

    let (out, out_total, out_error) = take_collected(&stdout_output);
    let (err, err_total, err_error) = take_collected(&stderr_output);

    if let Some(error) = out_error.or(err_error) {
        return Err(ToolError::Failed(error));
    }

    let total = out_total + err_total;
    let limit = limit.max(1);
    let out_text = dx_core::tool::lossy_text(&out, limit);
    let err_text = dx_core::tool::lossy_text(&err, limit.saturating_sub(out_text.len()));
    let truncated = out.len() < out_total || err.len() < err_total;
    let read_only_host =
        err_text.contains("Read-only file system") || err_text.contains("read-only file system");
    let mut body = out_text;

    body.push_str(&err_text);

    let elapsed = started.elapsed();
    let (kind, value) = status_parts(&status);
    let (exit_code, signal) = match kind {
        "signal" => (None, value),
        _ => (value, None),
    };
    let line = status_line(&output_status(timed_out, false, exit_code, signal), elapsed);
    let head = format!("{line}\n{SANDBOX_NOTE}\n");
    let mut extra = String::new();

    // The two failures a read-only host makes likely: a toolchain that is not
    // visible at the inherited PATH, and a command that tried to write.
    if exit_code == Some(127) {
        extra.push_str("\n[plan mode: the command is not on PATH]\n");
    }

    if read_only_host {
        extra.push_str("\n[plan mode: mounts are read-only]\n");
    }

    if output_incomplete {
        extra.push_str("\n[output may be incomplete: a descendant kept the output pipe open]\n");
    }

    let (content, truncated) = fit_shell_output(
        limit,
        &head,
        &body,
        u64::try_from(total).unwrap_or(u64::MAX),
        &extra,
        truncated,
    );

    Ok(ToolOutput {
        content,
        truncated,
        metadata: Some(json!({
            "sandboxed": true,
            "timed_out": timed_out,
            "exit_code": exit_code,
            "signal": signal,
            "total_bytes": total,
            "elapsed_ms": elapsed.as_millis(),
            "output_incomplete": output_incomplete,
            "command": label,
        })),
        images: Vec::new(),
        facts: Some(shell_facts(timed_out, false, exit_code, signal)),
    })
}

/// Stop a sandboxed command that overran its timeout.
///
/// `start_kill` alone reaches only the direct child, and bubblewrap's child is
/// the whole command: one descendant that inherited the output pipe keeps the
/// readers alive forever. The sandbox starts the command in its own process
/// group, so the group gets SIGTERM, a short grace period, then SIGKILL, before
/// the leader is reaped. A backend that did not make the child a group leader
/// falls back to killing the direct child, because signalling the inherited
/// group would reach dx itself.
async fn terminate_sandboxed(child: &mut Child) -> Result<std::process::ExitStatus, ToolError> {
    let group = child.id().filter(|pid| leads_process_group(*pid));

    if let Some(pid) = group {
        let _ = kill_group(pid, GroupSignal::Term);

        // The leader is still unreaped, so the group id stays allocated for
        // this sleep and the SIGKILL below cannot reach a recycled process.
        tokio::time::sleep(TERM_GRACE).await;
        let _ = kill_group(pid, GroupSignal::Kill);
    } else {
        let _ = child.start_kill();
    }

    match tokio::time::timeout(REAP_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(error)) => Err(ToolError::Failed(format!(
            "cannot reap the sandboxed command: {error}"
        ))),
        Err(_) => Err(ToolError::Failed(
            "timed out while reaping the sandboxed command".to_owned(),
        )),
    }
}

/// Whether `pid` leads its own process group, so a group signal reaches the
/// command's descendants instead of the group dx itself belongs to.
fn leads_process_group(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        use nix::unistd::{Pid, getpgid};

        getpgid(Some(Pid::from_raw(pid as i32)))
            .map(|group| group.as_raw() == pid as i32)
            .unwrap_or(false)
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;

        false
    }
}

/// Output one reader task collected, shared so aborting the task does not
/// discard what it already read.
#[derive(Debug, Default)]
struct Collected {
    kept: Vec<u8>,
    total: usize,
    error: Option<String>,
}

fn take_collected(collected: &Mutex<Collected>) -> (Vec<u8>, usize, Option<String>) {
    let mut collected = collected
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());

    (
        std::mem::take(&mut collected.kept),
        collected.total,
        collected.error.take(),
    )
}

async fn read_bounded<R>(
    reader: &mut R,
    budget: Arc<Mutex<usize>>,
    progress: Option<ProgressReporter>,
    collected: Arc<Mutex<Collected>>,
    input_stop: CancellationToken,
) -> bool
where
    R: AsyncRead + Unpin + ?Sized,
{
    let mut buffer = [0_u8; 8192];
    let mut progress = progress.map(Utf8Progress::new);

    loop {
        let read = tokio::select! {
            biased;
            read = reader.read(&mut buffer) => read,
            () = input_stop.cancelled() => return true,
        };

        let read = match read {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) => {
                collected
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .error = Some(format!("cannot read process output: {error}"));

                break;
            }
        };

        {
            let mut collected = collected
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            collected.total += read;

            let mut remaining = budget.lock().unwrap_or_else(|poison| poison.into_inner());
            let take = (*remaining).min(read);

            if take > 0 {
                collected.kept.extend_from_slice(&buffer[..take]);
                *remaining -= take;
            }
        }

        if let Some(progress) = &mut progress {
            progress.report(&buffer[..read]).await;
        }
    }

    if let Some(progress) = &mut progress {
        progress.finish().await;
    }

    false
}

fn status_parts(status: &std::process::ExitStatus) -> (&'static str, Option<i32>) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;

        if let Some(signal) = status.signal() {
            return ("signal", Some(signal));
        }
    }

    if status.success() {
        ("exit", Some(0))
    } else {
        ("exit", status.code())
    }
}

fn output_status(
    timed_out: bool,
    cancelled: bool,
    exit_code: Option<i32>,
    signal: Option<i32>,
) -> (&'static str, Option<i32>) {
    if timed_out {
        ("timeout", None)
    } else if cancelled {
        ("cancelled", None)
    } else if let Some(signal) = signal {
        ("signal", Some(signal))
    } else {
        ("exit", exit_code)
    }
}

fn status_line(status: &(&'static str, Option<i32>), elapsed: Duration) -> String {
    let seconds = elapsed.as_secs_f64();

    match status {
        ("timeout", _) => format!("[timed out after {seconds:.1}s]"),
        ("cancelled", _) => format!("[cancelled, {seconds:.1}s]"),
        ("signal", Some(signal)) => format!("[terminated by signal {signal}, {seconds:.1}s]"),
        ("exit", Some(code)) => format!("[exit code {code}, {seconds:.1}s]"),
        _ => format!("[finished, {seconds:.1}s]"),
    }
}

/// Typed outcome facts for one shell result.
fn shell_facts(
    timed_out: bool,
    cancelled: bool,
    exit_code: Option<i32>,
    signal: Option<i32>,
) -> ToolDisplayFacts {
    ToolDisplayFacts {
        shell: Some(Box::new(ShellFacts {
            exit_code,
            signal,
            timed_out,
            cancelled,
        })),
        ..ToolDisplayFacts::default()
    }
}

/// Build a Bash command with the filtered environment and resolved working
/// directory. Shared with the managed-process tools for consistency.
pub(crate) fn build(
    ctx: &ToolContext,
    command_text: &str,
    cwd: Option<&str>,
) -> Result<Command, ToolError> {
    let dir = match cwd {
        Some(cwd) => paths::resolve(&ctx.launch_dir, cwd),
        None => ctx.launch_dir.clone(),
    };

    if !dir.is_dir() {
        return Err(ToolError::Failed(format!(
            "working directory {} does not exist or is not a directory",
            dir.display()
        )));
    }

    let mut command = Command::new("bash");

    command.arg("-c").arg(command_text);
    command.current_dir(&dir);
    command.env_clear();
    command.envs(env_for(ctx));

    Ok(command)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::{OsStr, OsString};

    use dx_core::tool::ToolContext;

    use super::{build, env_from, plan_env_from};

    #[test]
    fn a_denied_extra_is_not_reintroduced_into_a_command() {
        let dir = tempfile::tempdir().expect("dir");
        let mut ctx = ToolContext::new(dir.path().into(), dir.path().into());

        ctx.deny_env = vec!["DX_TEST_SECRET".to_owned()];
        ctx.extra_env = vec![
            ("DX_TEST_SECRET".to_owned(), "leak".to_owned()),
            ("DX_TEST_ALLOWED".to_owned(), "ok".to_owned()),
            ("OPENROUTER_API_KEY".to_owned(), "router-leak".to_owned()),
            ("OPENCODE_GO_API_KEY".to_owned(), "go-leak".to_owned()),
        ];

        let command = build(&ctx, "true", None).expect("built");
        let command = command.as_std();
        let env = command.get_envs().collect::<Vec<_>>();

        for denied in [
            "DX_TEST_SECRET",
            "OPENROUTER_API_KEY",
            "OPENCODE_GO_API_KEY",
        ] {
            assert!(
                !env.iter().any(|(name, _)| *name == OsStr::new(denied)),
                "the deny list must win over an extra: {denied}"
            );
        }
        assert!(
            env.iter()
                .any(|(name, value)| *name == OsStr::new("DX_TEST_ALLOWED")
                    && *value == Some(OsStr::new("ok")))
        );
    }

    #[test]
    fn coding_mode_passes_non_utf8_names_and_values_through() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let dir = tempfile::tempdir().expect("dir");
        let mut ctx = ToolContext::new(dir.path().into(), dir.path().into());

        ctx.deny_env = vec!["DX_TEST_SECRET".to_owned()];
        ctx.extra_env = vec![("DX_TEST_ALLOWED".to_owned(), "ok".to_owned())];

        let ambient = [
            (OsString::from("PATH"), OsString::from("/bin")),
            (
                OsString::from("LATIN1_LANG"),
                OsString::from_vec(b"en_US.ISO-8859-1 caf\xe9".to_vec()),
            ),
            (
                OsString::from_vec(b"LATIN1_\xffNAME".to_vec()),
                OsString::from("named"),
            ),
            (
                OsString::from("OPENROUTER_API_KEY"),
                OsString::from("sk-or-secret"),
            ),
            (OsString::from("DX_TEST_SECRET"), OsString::from("leak")),
        ];

        let env = env_from(&ctx, ambient.into_iter());

        assert_eq!(
            env.get(OsStr::new("LATIN1_LANG"))
                .map(|value| value.as_bytes()),
            Some(&b"en_US.ISO-8859-1 caf\xe9"[..]),
            "a value that is not UTF-8 must survive byte-for-byte"
        );
        assert_eq!(
            env.get(OsStr::from_bytes(b"LATIN1_\xffNAME"))
                .map(|value| value.as_bytes()),
            Some(&b"named"[..]),
            "a name that is not UTF-8 must survive"
        );
        assert_eq!(
            env.get(OsStr::new("PATH")).map(|value| value.as_bytes()),
            Some(&b"/bin"[..])
        );
        assert_eq!(
            env.get(OsStr::new("DX_TEST_ALLOWED"))
                .map(|value| value.as_bytes()),
            Some(&b"ok"[..])
        );
        for denied in ["OPENROUTER_API_KEY", "DX_TEST_SECRET"] {
            assert!(
                !env.contains_key(OsStr::new(denied)),
                "the deny list still wins for a byte-transparent environment: {denied}"
            );
        }
    }

    #[test]
    fn plan_mode_keeps_only_the_environment_allowlist() {
        let dir = tempfile::tempdir().expect("dir");
        let mut ctx = ToolContext::new(dir.path().into(), dir.path().into());

        ctx.deny_env = vec!["EXTRA_SECRET".to_owned()];
        ctx.extra_env = vec![
            ("EXTRA_SECRET".to_owned(), "leak".to_owned()),
            ("EXTRA_ALLOWED".to_owned(), "ok".to_owned()),
        ];

        let ambient = [
            ("PATH", "/bin"),
            ("HOME", "/home/u"),
            ("LANG", "C.UTF-8"),
            ("LC_ALL", "C.UTF-8"),
            ("LC_CTYPE", "C.UTF-8"),
            ("TZ", "UTC"),
            ("AWS_SECRET_ACCESS_KEY", "secret"),
            ("OPENROUTER_API_KEY", "sk-or-secret"),
            ("OPENCODE_GO_API_KEY", "oc_sk-secret"),
            ("TERM", "xterm"),
        ]
        .into_iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)));

        let env = plan_env_from(&ctx, ambient);

        assert_eq!(
            env,
            BTreeMap::from([
                ("PATH".to_owned(), "/bin".to_owned()),
                ("HOME".to_owned(), "/home/u".to_owned()),
                ("LANG".to_owned(), "C.UTF-8".to_owned()),
                ("LC_ALL".to_owned(), "C.UTF-8".to_owned()),
                ("LC_CTYPE".to_owned(), "C.UTF-8".to_owned()),
                ("TZ".to_owned(), "UTC".to_owned()),
                ("EXTRA_ALLOWED".to_owned(), "ok".to_owned()),
            ])
        );
    }
}
