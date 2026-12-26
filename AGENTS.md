# Developing dx

Read the relevant guide before changing dx:

- [Guidelines](docs/guidelines.md) — coding rules, tests, commits, worktrees, verification, Nix/CI policy.
- [Architecture](docs/architecture.md) — crates, control flow, runtime boundaries, invariants.
- [Behavior](docs/design.md) — user-visible behavior and limits.
- [Configuration](docs/configuration.md) — complete TOML schema, precedence, trust, env vars.
- [Nix](docs/nix.md) — flake outputs, packaging, modules, checks.

Repository skills for agents live in [`.agents/skills`](.agents/skills). Use them when the task matches:

- [Adding a provider](.agents/skills/adding-a-provider/SKILL.md) — use when adding or changing a provider route, endpoint, catalog, streaming behavior, auth/login flow, or settings wiring.
- [Adding a command](.agents/skills/adding-a-command/SKILL.md) — use when adding or changing a TUI slash command or a `dx` CLI subcommand.
- [Adding a tool](.agents/skills/adding-a-tool/SKILL.md) — use when adding or changing a model-callable tool: schema, effects, policy/plan behavior, registration, or prompt guidance.
- [Adding a frontend](.agents/skills/adding-a-frontend/SKILL.md) — use when adding or changing an interface powered by `dx-session` (TUI, headless, editor/ACP, or other frontend).
- [Verification](.agents/skills/verification/SKILL.md) — use before claiming work is complete, running final checks, or changing tests/build/Nix verification setup.
