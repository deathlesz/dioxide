{
  description = "dx - a fast, personal Rust coding agent";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";

    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };

    crane.url = "github:ipetkov/crane";

    # Only the checks use these two: the module evaluation check and the RustSec
    # audit. Nix fetches inputs lazily, so building or installing dx never
    # downloads them.
    home-manager = {
      url = "github:nix-community/home-manager";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    advisory-db = {
      url = "github:rustsec/advisory-db";
      flake = false;
    };
  };

  outputs =
    inputs@{ flake-parts, ... }:
    flake-parts.lib.mkFlake { inherit inputs; } (
      { self, flake-parts-lib, ... }:
      let
        inherit (flake-parts-lib) importApply;

        build =
          pkgs:
          import ./nix/package.nix {
            inherit pkgs;
            revision = self.rev or self.shortRev or "unknown";
            craneLib = inputs.crane.mkLib pkgs;
            staticCraneLib = inputs.crane.mkLib pkgs.pkgsStatic;
          };
      in
      {
        # The planning sandbox is Bubblewrap, so dx is Linux-only.
        systems = [
          "x86_64-linux"
          "aarch64-linux"
        ];

        flake = {
          # Builds dx against the consumer's nixpkgs instead of this flake's.
          overlays.default = final: _prev: { dx = (build final).dx; };

          nixosModules = {
            dx = importApply ./nix/modules/nixos.nix { inherit self; };
            default = self.nixosModules.dx;
          };

          homeModules = {
            dx = importApply ./nix/modules/home-manager.nix { inherit self; };
            default = self.homeModules.dx;
          };
        };

        perSystem =
          { pkgs, system, ... }:
          let
            dx = build pkgs;
            craneLib = inputs.crane.mkLib pkgs;
          in
          {
            packages = {
              inherit (dx) dx;
              default = dx.dx;
            };

            checks = dx.checks // {
              # Known vulnerabilities in the locked dependencies. The database is
              # a pinned input: `nix flake update advisory-db` refreshes it.
              dx-audit = craneLib.cargoAudit {
                inherit (inputs) advisory-db;

                src = pkgs.lib.fileset.toSource {
                  root = ./.;
                  fileset = ./Cargo.lock;
                };
                pname = "dx";
                version = dx.dx.version;

                # Checking for yanked crates needs the crates.io index, which the
                # build sandbox cannot reach. crane's default `--ignore yanked`
                # names an advisory ID, so it does not turn that check off.
                cargoAuditExtraArgs = "--no-yanked";
              };

              dx-modules = import ./nix/checks/modules.nix {
                inherit pkgs system;
                inherit (dx) dx;

                nixosModule = self.nixosModules.dx;
                homeModule = self.homeModules.dx;
                inherit (inputs.nixpkgs.lib) nixosSystem;
                inherit (inputs.home-manager.lib) homeManagerConfiguration;
              };

              nix-format =
                pkgs.runCommand "dx-nix-format"
                  {
                    nativeBuildInputs = [ pkgs.nixfmt ];

                    src = pkgs.lib.fileset.toSource {
                      root = ./.;
                      fileset = pkgs.lib.fileset.fileFilter (file: file.hasExt "nix") ./.;
                    };
                  }
                  ''
                    find "$src" -name '*.nix' -exec nixfmt --check {} +
                    touch $out
                  '';
            };

            # `nix fmt` formats every Nix file with nixfmt; Rust stays with
            # `cargo fmt`.
            formatter = pkgs.nixfmt-tree;

            devShells.default = craneLib.devShell {
              packages = [
                pkgs.rust-analyzer
                pkgs.cargo-nextest
                pkgs.cargo-deny
                pkgs.cargo-audit
                pkgs.nixfmt-tree
                # The bare formatter, for editors; `nixfmt-tree` only ships `treefmt`.
                pkgs.nixfmt

                pkgs.git
                pkgs.python3

                pkgs.bubblewrap

                # `cargo run` should find the same notifier the package wraps.
                pkgs.libnotify
              ];

              # rust-analyzer needs the standard library's sources.
              RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
            };
          };
      }
    );
}
