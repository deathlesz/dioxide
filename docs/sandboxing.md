# Sandboxing

[Usage](../README.md) · [Configuration](configuration.md) · [Troubleshooting](troubleshooting.md) · [Features](features.md#codemode)

## Coding mode is autonomous

Coding mode is the default. It runs model-requested shell commands and codemode scripts with your user permissions, with **no approval prompts and no shell sandbox**. Commands can write outside the project, read any file your user can read (including SSH keys, cloud credentials, `auth.json`, and session journals), and make network requests. Removing file-editing tools does not make shell commands read-only. Mode changes happen only on explicit user input (`Tab`, `/plan`, `/code`, `--mode`).

## Plan mode

Plan mode blocks mutating built-in tools (`write_file`, `edit_file`, `apply_patch`, and similar), but it is a safeguard rather than a complete security boundary:

- dx refuses to run planning shell commands or codemode if Bubblewrap cannot set up the sandbox — it fails closed.
- Shell commands (and any local MCP servers marked `plan = "read-only"`) run under Bubblewrap with read-only host mounts for the system and project, disposable scratch space in `/tmp` or `/var/tmp`, and no network or host sockets. The project directory stays readable after scratch mounts, including when the project lives under `/tmp` or `/var/tmp`.
- **Reads are not limited to the project.** Planning commands can read SSH keys, cloud credentials, `auth.json`, and session data because those paths are part of the read-only host view. The sandbox does not stop data a command reads from reaching the configured provider in a later coding-mode request or through its own output.
- Local planning MCP servers receive no `pass_env`; remote MCP servers enforce their own behavior, and marking one `plan = "read-only"` cannot make a mutating remote server safe. Only mark a server read-only when you trust it and know it is read-only.
- Planning is separate from project trust: a trusted project chooses configuration authority, while the sandbox constrains what shell/codemode execution can change. Coding mode is never sandboxed, even for trusted projects.

`DX_SANDBOX=disabled` disables sandbox discovery for the process (useful for diagnostics or hosts without namespaces); plan mode then fails closed for shell/codemode instead of running unsandboxed. `dx doctor` reports why the sandbox is unavailable and never weakens isolation.

## Bubblewrap requirements and limits

dx is Linux-only. Plan mode and codemode use `bwrap` (`bubblewrap`) with unprivileged user namespaces enabled. Common host limits:

- Ubuntu 24.04's AppArmor restriction blocks unprivileged user namespaces until enabled (`sysctl kernel.apparmor_restrict_unprivileged_userns=0`); the release CI does this. `dx doctor` reports this as `namespaces_denied`.
- Docker's default seccomp/namespace profile usually blocks namespace creation; use a runtime configuration that permits user namespaces or expect plan mode to fail closed.
- Container hosts without `/tmp` or `/var/tmp` scratch, or with read-only scratch mounts, fail as `scratch_unwritable`.

Run `dx doctor` to test production assumptions separately: the `sandbox` check verifies project reads, scratch writes, and that writes to the host project are rejected, and reports a machine-readable reason (`ready`, `disabled`, `missing`, `unsupported`, `launch_failed`, `probe_timeout`, `namespaces_denied`, `project_unreadable`, `scratch_unwritable`, `writes_allowed`, or `probe_failed`). If isolation is broken enough to allow a host write, the probe removes only the directory it created and reports `writes_allowed`.

## Codemode

Codemode lets the model combine tool calls in a sandboxed JavaScript script. The static `dx-codemode-worker` binary is discovered beside the real `dx` executable (no symlink following at discovery) and runs in Bubblewrap with an empty root, no host mounts, no `/proc` or `/dev`, a cleared environment, and worker seccomp. Nested tool calls keep the caller's permissions and mode; a script gets 32 call attempts and up to eight concurrent reads, and other calls run exclusively in submission order. Cancellation, timeout, and worker failure do not roll back earlier effects.

The worker is versioned against this `dx` build via the framed protocol handshake. `dx doctor` checks discovery, regular/executable file properties, handshake compatibility, and a trivial sandboxed operation (`return 1 + 1`) independently from the shell sandbox probe:

- A missing worker is reported as a **WARN** (`missing_worker`): codemode is an optional feature; install `dx-codemode-worker` beside `dx` (the installer, Nix, and Docker include it) or set `tools.disabled = ["codemode"]`; direct tools still work.
- An unusable (non-regular, empty, non-executable), incompatible, launch-failed, or probe-failed worker is a **FAIL** with repair guidance to install the matching worker from the same build or disable codemode.
- If `tools.disabled` includes `codemode`, the check is **SKIP** (`disabled`). If the sandbox itself is disabled or cannot start, codemode is skipped with the sandbox reason.

If Bubblewrap or the worker is unavailable, use direct tools or disable codemode in configuration:

```toml
[tools]
disabled = ["codemode"]
```

Codemode inherits the caller's permissions but cannot recurse, ask questions, present plans, or call `agent_wait`/`process_wait`. See [Features](features.md#codemode) and [Behavior](design.md#d06--tools-and-processes).
