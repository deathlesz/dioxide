# Home Manager module for dx.
#
# Writes the user layer: `$XDG_CONFIG_HOME/dx/config.toml` and one link per
# pinned skill under `$XDG_CONFIG_HOME/dx/skills`. Credentials are never
# written; dx reads `OPENROUTER_API_KEY`, `OPENCODE_GO_API_KEY`, and
# `GOOGLE_API_KEY` (or `GEMINI_API_KEY`) from the environment.
{ self }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.dx;

  dxLib = import ../lib.nix { inherit lib; };

  rendered = dxLib.render {
    inherit pkgs;
    settings = cfg.settings;
  };

  invalidSkills = dxLib.invalidSkillNames (builtins.attrNames cfg.skills);
in
{
  imports = [
    (import ./settings.nix {
      inherit lib;
      scope = "user";
    })
  ];

  options.programs.dx = {
    enable = lib.mkEnableOption "dx, a fast personal coding agent";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.dx;
      defaultText = lib.literalExpression "self.packages.\${pkgs.stdenv.hostPlatform.system}.dx";
      description = "The dx package to install.";
    };

    skills = lib.mkOption {
      type = lib.types.attrsOf lib.types.path;
      default = { };
      description = ''
        Pinned skill sources, linked one by one into
        `$XDG_CONFIG_HOME/dx/skills`. Linking each skill separately leaves the
        rest of that directory writable, so skills installed or edited by dx
        keep working alongside these.
      '';
      example = lib.literalExpression ''
        {
          commit = pkgs.fetchFromGitHub {
            owner = "example";
            repo = "dx-skill-commit";
            rev = "0123456789abcdef0123456789abcdef01234567";
            hash = "sha256-...";
          };
        }
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = invalidSkills == [ ];
        message = ''
          programs.dx.skills contains names that are not single path
          components: ${lib.concatStringsSep ", " invalidSkills}. Use only
          letters, digits, `.`, `_` and `-`, and avoid `.` and `..`.
        '';
      }
    ];

    home.packages = [ cfg.package ];

    xdg.configFile = lib.mkMerge [
      (lib.mkIf (rendered != null) {
        "dx/config.toml".source = rendered;
      })

      (lib.mapAttrs' (
        name: source:
        lib.nameValuePair "dx/skills/${name}" {
          inherit source;
          recursive = true;
        }
      ) cfg.skills)
    ];
  };
}
