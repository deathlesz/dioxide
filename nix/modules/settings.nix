# Typed `programs.dx.settings` for both module systems.
#
# The option names mirror the `config.toml` schema dx reads. Every leaf is
# nullable and defaults to unset, so the modules only write what was asked for
# and never override another configuration layer with a default.
#
# `scope = "system"` omits settings dx refuses to read from system
# configuration, or offers only their restricted form: system configuration
# may not choose the billing model, widen the skill roots, change when
# automatic compaction starts, or switch to coding mode; it may only set plan
# mode as a lower-priority default.
{
  lib,
  scope,
}:
let
  inherit (lib) mkOption optionalAttrs types;

  isSystem = scope == "system";

  optional =
    type: description:
    mkOption {
      type = types.nullOr type;
      default = null;
      description = description;
    };

  # The `[mcp]` options. `servers` is merged in with `//` inside this set
  # rather than at the top level, because a top-level `//` would replace the
  # whole subtree instead of adding one option to it.
  mcp = {
    startup_timeout_ms = optional types.ints.positive ''
      Per-server deadline for starting an MCP server and listing its tools, in
      milliseconds. Servers start concurrently, so this bounds the whole startup
      rather than each server in turn.
    '';

    servers = mkOption {
      type = types.attrsOf (
        types.submodule {
          options = {
            command = optional (types.listOf types.str) ''
              Program and arguments for a local server, for example
              `["npx" "-y" "@modelcontextprotocol/server-filesystem" "/work"]`.
              Mutually exclusive with `url`.
            '';
            cwd = optional types.str ''
              Working directory for a local server, relative to the project root
              unless absolute.
            '';
            pass_env = mkOption {
              type = types.listOf types.str;
              default = [ ];
              description = ''
                Environment variables a local server receives, given as variable
                *names* only. Never put a value here: the rendered file lives in
                the world-readable Nix store. dx reads the value from its own
                environment when it starts the server.
              '';
            };
            url = optional types.str ''
              Streamable HTTP endpoint for a remote server. Mutually exclusive
              with `command`.
            '';
            bearer_token_env = optional types.str ''
              Name of the environment variable holding the bearer token for a
              remote server.
            '';
            headers = mkOption {
              type = types.attrsOf types.str;
              default = { };
              description = ''
                Extra request headers for a remote server, mapped from header name
                to the *name* of the environment variable holding its value.
              '';
            };
            plan =
              optional
                (types.enum [
                  "read-only"
                  "mutating"
                ])
                ''
                  Whether this server's tools may run in plan mode. `mutating` (the
                  default) denies them there with an explanation naming the setting.
                '';
          };
        }
      );
      default = { };
      description = ''
        MCP servers. Only names of environment variables belong here; a
        credential value would be copied into the Nix store. dx refuses
        server definitions from system configuration, so this option is not
        written in the system scope.
      '';
      example = lib.literalExpression ''
        {
          filesystem = {
            command = ["npx" "-y" "@modelcontextprotocol/server-filesystem" "/work"];
            pass_env = ["HOME"];
            plan = "read-only";
          };
          linear = {
            url = "https://mcp.linear.app/mcp";
            bearer_token_env = "LINEAR_TOKEN";
          };
        }
      '';
    };
  };

  # A system layer may not define servers, so the option is withheld there.
  scopedMcp = if isSystem then { inherit (mcp) startup_timeout_ms; } else mcp;
in
{
  options.programs.dx.settings = mkOption {
    type = types.submodule {
      options = {
        provider = {
          catalog_timeout_ms = optional types.ints.positive ''
            Deadline for the model catalog request, in milliseconds.
          '';
          litellm_base_url = optional types.str ''
            LiteLLM gateway base URL, default `http://localhost:4000/v1`. The
            `LITELLM_BASE_URL` environment variable and a URL saved by
            `dx login litellm` take precedence.
          '';
        }
        // optionalAttrs (!isSystem) {
          model = optional types.str ''
            Default model pin in `route:model-id` form, for the
            `litellm`, `openrouter`, `opencode-go`, or `chatgpt` route, e.g.
            `chatgpt:<id>`.
            A model can also come from the global `--model` flag or `DX_MODEL`.
            When neither is set, the terminal interface remembers the last
            selected model and otherwise starts without one; a new headless run
            refuses to start, and a resume uses the session's saved pin. Only
            user configuration may select the billing model, so the option is
            offered in the user scope only.
          '';
        };

        agent = {
          max_steps = optional (types.ints.between 1 100000) ''
            Maximum number of tool steps in a single turn. Unlimited when unset.
          '';
          max_output_tokens = optional (types.ints.between 1 4294967295) ''
            Output token budget. It is sent as the request cap on Chat Completions
            routes and applied locally only on ChatGPT subscriptions.
          '';
          context_limit = optional types.ints.positive ''
            Explicit context window for the active model. Overrides catalog metadata.
          '';
          context_limit_fallback = optional types.ints.positive ''
            Context limit assumed when the provider does not report one.
          '';
          reasoning_effort =
            optional
              (types.enum [
                "default"
                "off"
                "minimal"
                "low"
                "medium"
                "high"
                "xhigh"
                "max"
              ])
              ''
                Reasoning effort sent to the provider where the selected model offers it.
                `default` sends no reasoning field.
              '';
          mode =
            optional
              (types.enum (
                if isSystem then
                  [ "plan" ]
                else
                  [
                    "coding"
                    "plan"
                  ]
              ))
              ''
                Interaction mode. `plan` denies file mutation and runs shell commands in a sandbox.
                System configuration may only set `plan`, as a lower-priority default.
              '';
          system_prompt_extra = optional types.lines ''
            Extra text appended to the built-in system prompt.
          '';
        }
        // optionalAttrs (!isSystem) {
          compaction = {
            keep_recent_tokens = optional types.ints.unsigned ''
              Optional recent context to retain during automatic compaction
              or unfinished work (default 20000). Zero still protects live input.
            '';
            background = optional types.bool ''
              Prepare automatic checkpoints near the trigger (default false).
              Discarded requests can still incur model charges.
            '';
            threshold_percent = optional (types.ints.between 1 100) ''
              Start automatic compaction once the estimated input reaches this
              percentage of the model's context window and that is earlier than
              the built-in reserve trigger. `100` opts a model out of a global
              earlier trigger; it never disables compaction. Only a trusted layer
              may set it, so the option is offered in the user scope only.
            '';
            models = mkOption {
              type = types.attrsOf (types.ints.between 1 100);
              default = { };
              description = ''
                Per-model percentages keyed by an exact canonical
                `route:model-id` pin, for example
                `"opencode-go:deepseek-v4.1-flash"`. An exact entry wins over
                `threshold_percent`, and the same model id on another route
                never matches it. Only a trusted layer may set it, so the
                option is offered in the user scope only.
              '';
            };
          };
        };

        agents = {
          enabled = optional types.bool ''
            Whether the agent may start child agents. Enabled by default.
          '';
          max_concurrent = optional types.ints.positive ''
            Child agents allowed to run at the same time.
          '';
          max_spawns_per_turn = optional types.ints.positive ''
            Total child agents one root turn may start.
          '';
          worktree_root = optional types.str ''
            Directory isolated agents' worktrees are created under. Defaults to
            the state directory, deliberately outside the project.
          '';
          shared_target_dir = optional types.str ''
            A `CARGO_TARGET_DIR` exported to child agents, so parallel builders
            share one warm cache instead of each paying a full cold build.
          '';
          wake_on_finish = optional types.bool ''
            Start a turn on an idle agent to deliver a finished child's report.
            This spends money with nobody typing, so it can be turned off; the
            report is then delivered with the next message.
          '';
          roles = mkOption {
            type = types.attrsOf (
              types.submodule {
                options = {
                  instructions = optional types.lines ''
                    Extra instructions prepended to the child's system prompt.
                  '';
                  tools = optional (types.listOf types.str) ''
                    Tools the role may use, applied to the tools the parent has.
                    Omit to inherit every eligible parent tool; `[]` gives the role
                    no tools at all. A plain list replaces the inherited set with
                    the eligible tools it names, while a list of `"+name"` and
                    `"-name"` entries edits that whole set — `["-bash"]` keeps
                    every other tool. A role can never gain a tool the parent
                    lacks.
                  '';
                  isolation =
                    optional
                      (types.enum [
                        "shared"
                        "worktree"
                        "integration"
                      ])
                      ''
                        Whether the role edits the parent's tree, gets its own Git
                        worktree based on HEAD, or (inside a swarm) runs in the
                        swarm's integration worktree.
                      '';
                };
              }
            );
            default = { };
            description = ''
              Reusable child-agent profiles by name. `general`, `researcher`,
              `reviewer`, `architect`, `verifier`, and `implementer` are built
              in; a role defined under one of those names replaces the built-in
              in full.
            '';
          };
        };

        shell = {
          default_timeout_ms = optional types.ints.unsigned ''
            Default timeout for shell commands, in milliseconds. `0` allows a
            command to run without a timeout.
          '';
          max_output_bytes = optional types.ints.positive ''
            Maximum captured bytes of shell output.
          '';
          deny_env = mkOption {
            type = types.listOf types.str;
            default = [ ];
            description = ''
              Environment variables removed from every shell command dx runs.
            '';
          };
        };

        swarm = {
          budget_usd = optional types.str ''
            Budget for one `/swarm` run, in US dollars, written as a decimal string
            (`"5"`, `"12.50"`). It covers the coordinator's turns and every swarm
            member; exhaustion pauses the working members. Five dollars when unset.
            An untrusted project may lower it but not raise it.
          '';
        };

        tools = {
          disabled = mkOption {
            type = types.listOf types.str;
            default = [ ];
            description = ''
              Tools withheld from the model. Unknown built-in names are a
              startup error; an `mcp__server__tool` name is resolved against
              the servers that actually started. Withholding a tool removes it
              from the provider's tool list and from every child agent's
              inherited tool set.
            '';
          };
        }
        // optionalAttrs (!isSystem) {
          lazy_mcp = optional types.bool ''
            Defer MCP tool schemas until the model discovers them with
            `tool_search` (the default). Set false to send every MCP schema
            eagerly. This does not change server startup or authorization.
          '';

          codemode_timeout_ms = optional (types.ints.between 1000 3600000) ''
            Hard wall for one codemode script, in milliseconds, including nested
            tool calls. Five minutes when unset. An untrusted project may shorten
            it but not lengthen it.
          '';
        };

        mcp = scopedMcp;

        ui = {
          max_image_encoded_bytes = optional types.ints.positive ''
            Maximum size of an encoded image attachment, in bytes.
          '';
          mouse = optional types.bool ''
            Capture mouse events for wheel scrolling in the TUI.
          '';
          show_reasoning = optional types.bool ''
            Show provider reasoning as dim italic text.
          '';
        };
      }
      // optionalAttrs (!isSystem) {
        network.proxy = optional types.str ''
          Outbound HTTP proxy: "env" (default), "direct", or an HTTP(S) or
          SOCKS4/4a/5/5h proxy URL. Never include credentials in the URL.
        '';

        telegram.allowed_user_ids = optional (types.listOf types.ints.positive) ''
          Numeric Telegram user IDs allowed to control dx in private chats.
        '';

        skills.active = optional (types.listOf types.str) ''
          Ordered skill names to keep in the system prompt.
        '';

        skills.paths = mkOption {
          type = types.listOf types.path;
          default = [ ];
          description = ''
            Extra trusted skill roots. dx ignores this from system
            configuration, so the option is only offered in the user scope.
          '';
        };

        warming = {
          enabled = optional types.bool ''
            Send periodic keep-alive requests while an interactive TUI session
            is idle to preserve provider-side prompt caches. Disabled by
            default; only offered in the user scope.
          '';
          interval = optional types.str ''
            Idle time between warming requests (for example `"4m"` or `"90s"`).
          '';
          duration = optional types.str ''
            Active warming window measured from the latest normal request (for
            example `"30m"` or `"1h"`).
          '';
          prompt = optional types.str ''
            Transient keep-alive prompt appended to each warming request.
          '';
        };
      };
    };
    default = { };
    description = ''
      Non-secret settings written to dx's `config.toml`. Unset options are not
      written at all, so lower-priority configuration layers keep their values.
      Credentials are never written: set `LITELLM_API_KEY`,
      `OPENROUTER_API_KEY` or `OPENCODE_GO_API_KEY` in the environment instead,
      save a key with `dx login litellm` / `dx login openrouter` /
      `dx login opencode-go`, sign in to ChatGPT with `dx login chatgpt`, or
      use `/login` in the dashboard.
    '';
  };
}
