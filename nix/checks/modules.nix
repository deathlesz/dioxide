# Check both modules without activation or a system rebuild.
{
  pkgs,
  system,
  dx,
  nixosModule,
  homeModule,
  nixosSystem,
  homeManagerConfiguration,
}:
let
  inherit (pkgs) lib;

  # A pinned skill source, the shape a flake input or fetchFromGitHub checkout
  # has. The modules only ever link to store paths.
  skill = pkgs.runCommand "demo-skill" { } ''
    mkdir -p "$out/references"
    echo Guide > "$out/references/guide.md"
    cat > "$out/SKILL.md" <<'EOF'
    ---
    name: demo
    description: Demo skill used by the dx module evaluation check.
    ---
    EOF
  '';

  mkHome =
    modules:
    homeManagerConfiguration {
      inherit pkgs;
      modules = [
        homeModule
        {
          home.username = "dx-check";
          home.homeDirectory = "/home/dx-check";
          home.stateVersion = "24.11";
        }
      ]
      ++ modules;
    };

  mkSystem =
    modules:
    nixosSystem {
      modules = [
        nixosModule
        {
          nixpkgs.hostPlatform = system;
          system.stateVersion = "24.11";
        }
      ]
      ++ modules;
    };

  # Settings with a mix of set and unset leaves. Only the set ones may reach the
  # file; `tools = []` is a choice ("no tools") and must survive, while a role
  # that omits `tools` inherits the parent's and must get no key at all.
  homeSettings = {
    provider.model = "litellm:vendor/test-model";
    agent.mode = "coding";
    provider.litellm_base_url = "http://gateway.example.test:4000";
    agent.reasoning_effort = "high";
    agent.compaction = {
      keep_recent_tokens = 0;
      background = false;
      threshold_percent = 80;
      models = {
        "opencode-go:deepseek-v4.1-flash" = 70;
        "openrouter:deepseek/deepseek-v4.1-flash" = 100;
      };
    };
    tools.lazy_mcp = false;
    telegram.allowed_user_ids = [ 123456789 ];
    network.proxy = "socks5h://127.0.0.1:1080";
    agents.roles = {
      empty = {
        instructions = "Hold no tools.";
        tools = [ ];
      };
      inheriting = {
        instructions = "Inherit every eligible tool.";
        isolation = "integration";
      };
    };
    swarm.budget_usd = "2.50";
    warming = {
      enabled = true;
      interval = "4m";
      duration = "30m";
    };
    mcp.servers.linear = {
      url = "https://mcp.linear.app/mcp";
      bearer_token_env = "LINEAR_TOKEN";
    };
  };

  homeWithoutProxy = builtins.removeAttrs homeSettings [ "network" ];

  nixosSettings = {
    agent.mode = "plan";
    provider.litellm_base_url = "http://gateway.example.test:4000";
    agent.reasoning_effort = "medium";
  };

  homeEnabled =
    (mkHome [
      {
        programs.dx = {
          enable = true;
          settings = homeSettings;
          skills.demo = skill;
        };
      }
    ]).config;

  homeDisabled = (mkHome [ { programs.dx.enable = false; } ]).config;

  # A skill the user installs by hand next to a module-managed one: the module
  # must link skills one by one, never the whole skills root.
  writableSkill = ".config/dx/skills/writable/SKILL.md";

  homeWritable =
    (mkHome [
      {
        programs.dx = {
          enable = true;
          skills.demo = skill;
          settings = homeWithoutProxy;
        };
        home.file.${writableSkill}.text = "A skill the user installs by hand.";
      }
    ]).config;

  nixosEnabled =
    (mkSystem [
      {
        programs.dx = {
          enable = true;
          settings = nixosSettings;
          skills.demo = skill;
        };
      }
    ]).config;

  nixosDisabled = (mkSystem [ { programs.dx.enable = false; } ]).config;

  # Only dx's own assertions count: a bare evaluated system always fails
  # NixOS's (no root file system, no boot loader).
  failedAssertion =
    config:
    lib.any (entry: !entry.assertion && lib.hasInfix "programs.dx" entry.message) config.assertions;

  # An undefined option throws as soon as the configuration is forced, and Home
  # Manager throws on a failed assertion while NixOS only records it, so either
  # outcome counts as rejected.
  rejected =
    config:
    let
      result = builtins.tryEval (failedAssertion config);
    in
    !result.success || result.value;

  homeRejects = modules: rejected ((mkHome modules).config);

  systemRejects =
    settings:
    rejected (
      (mkSystem [
        {
          programs.dx = {
            enable = true;
            inherit settings;
          };
        }
      ]).config
    );

  withSkill = name: {
    programs.dx = {
      enable = true;
      skills.${name} = skill;
    };
  };

  homeTargets = map (entry: entry.target) (lib.attrValues homeWritable.home.file);

  # Each entry is a failure message when its condition holds.
  expectations = [
    {
      failed = !lib.elem dx homeEnabled.home.packages;
      message = "Home Manager: the dx package is not installed";
    }
    {
      failed = "${homeEnabled.xdg.configFile."dx/skills/demo".source}" != "${skill}";
      message = "Home Manager: dx/skills/demo does not point at the pinned skill source";
    }
    {
      failed = homeDisabled.xdg.configFile ? "dx/config.toml" || lib.elem dx homeDisabled.home.packages;
      message = "Home Manager: a disabled module still installs dx or writes its config";
    }
    {
      failed = lib.any (target: lib.hasPrefix "${target}/" writableSkill) homeTargets;
      message = "Home Manager: a module-managed link covers the user's writable skill";
    }
    {
      failed = !homeRejects [ (withSkill "../escape") ];
      message = "Home Manager: a skill name with a path separator was accepted";
    }
    {
      failed = !homeRejects [ (withSkill ".hidden") ];
      message = "Home Manager: a hidden skill name was accepted";
    }
    {
      failed = !lib.elem dx nixosEnabled.environment.systemPackages;
      message = "NixOS: the dx package is not installed";
    }
    {
      failed = "${nixosEnabled.environment.etc."xdg/dx/skills/demo".source}" != "${skill}";
      message = "NixOS: /etc/xdg/dx/skills/demo does not point at the pinned skill source";
    }
    {
      failed =
        nixosDisabled.environment.etc ? "xdg/dx/config.toml"
        || lib.elem dx nixosDisabled.environment.systemPackages;
      message = "NixOS: a disabled module still installs dx or writes its config";
    }
    {
      failed = !rejected (mkSystem [ (withSkill "../escape") ]).config;
      message = "NixOS: a skill name with a path separator was accepted";
    }

    {
      failed = !rejected (mkSystem [ (withSkill ".hidden") ]).config;
      message = "NixOS: a hidden skill name was accepted";
    }

    # dx allows the LiteLLM endpoint from system configuration, unlike the
    # project-restricted settings below.
    {
      failed = systemRejects { provider.litellm_base_url = "http://gateway.example.test:4000"; };
      message = "NixOS: provider.litellm_base_url is rejected in the system scope";
    }
    {
      failed = !systemRejects { provider.model = "openrouter:test/model"; };
      message = "NixOS: provider.model is accepted in the system scope";
    }
    {
      failed = !systemRejects { agent.mode = "coding"; };
      message = "NixOS: coding mode is accepted in the system scope";
    }
    {
      failed = !systemRejects { network.proxy = "direct"; };
      message = "NixOS: network.proxy is accepted in the system scope";
    }
    {
      failed = !systemRejects { skills.active = [ "demo" ]; };
      message = "NixOS: skills.active is accepted in the system scope";
    }
    {
      failed = !systemRejects { skills.paths = [ "/srv/skills" ]; };
      message = "NixOS: skills.paths is accepted in the system scope";
    }
    {
      failed = !systemRejects { mcp.servers.demo.command = [ "demo" ]; };
      message = "NixOS: mcp.servers is accepted in the system scope";
    }
    {
      failed = !systemRejects { telegram.allowed_user_ids = [ 123 ]; };
      message = "NixOS: system configuration must not grant Telegram access";
    }
    {
      failed = !systemRejects { tools.lazy_mcp = false; };
      message = "NixOS: tools.lazy_mcp is accepted in the system scope";
    }
    {
      failed = !systemRejects { warming.enabled = true; };
      message = "NixOS: warming is accepted in the system scope";
    }
    {
      failed = !systemRejects { agent.compaction.threshold_percent = 80; };
      message = "NixOS: agent.compaction is accepted in the system scope";
    }
    {
      failed = !systemRejects { agent.compaction.models."openrouter:test/model" = 70; };
      message = "NixOS: agent.compaction.models is accepted in the system scope";
    }
  ];

  failures = map (entry: entry.message) (lib.filter (entry: entry.failed) expectations);
in
if failures != [ ] then
  throw "dx module check failed:\n${lib.concatStringsSep "\n" failures}"
else
  # The rendered files must hold exactly the settings that were set: parsed and
  # compared whole, so a stray default or a dropped key both fail.
  pkgs.runCommand "dx-modules-check"
    {
      nativeBuildInputs = [ pkgs.python3 ];

      homeToml = homeEnabled.xdg.configFile."dx/config.toml".source;
      homeExpected = builtins.toJSON homeSettings;
      homeWithoutProxyToml = homeWritable.xdg.configFile."dx/config.toml".source;
      homeWithoutProxyExpected = builtins.toJSON homeWithoutProxy;
      nixosToml = nixosEnabled.environment.etc."xdg/dx/config.toml".source;
      nixosExpected = builtins.toJSON nixosSettings;
    }
    ''
      demo=${homeWritable.home-files}/.config/dx/skills/demo
      test -L "$demo"
      test -f "$demo/references/guide.md"
      test ! -L "$demo/references/guide.md"

      python3 - <<'EOF'
      import json, os, sys, tomllib

      failed = False

      for layer in ("home", "homeWithoutProxy", "nixos"):
          with open(os.environ[f"{layer}Toml"], "rb") as file:
              actual = tomllib.load(file)

          expected = json.loads(os.environ[f"{layer}Expected"])

          if actual != expected:
              print(f"{layer}: rendered config differs", file=sys.stderr)
              print(f"  expected: {expected}", file=sys.stderr)
              print(f"  actual:   {actual}", file=sys.stderr)
              failed = True

      sys.exit(1 if failed else 0)
      EOF

      touch $out
    ''
