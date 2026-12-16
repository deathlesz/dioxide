# The dx package and its Cargo checks, built with crane.
#
# Shared by the flake's `packages` and `checks` and by `overlays.default`, so an
# overlay consumer builds dx against their own nixpkgs with the same recipe.
{
  pkgs,
  craneLib,
  staticCraneLib,
}:
let
  inherit (pkgs) lib;
  inherit (lib) fileset;

  version = (lib.importTOML ../Cargo.toml).workspace.package.version;

  # Runtime tools the binary shells out to: bash for the shell tool, git for
  # root discovery and worktrees, coreutils for ordinary commands run through
  # the wrapped environment, Bubblewrap for the planning sandbox, and libnotify
  # for desktop notifications.
  runtimeTools = [
    pkgs.bash
    pkgs.git
    pkgs.coreutils
    pkgs.bubblewrap
    pkgs.libnotify
  ];

  crateNames = lib.attrNames (
    lib.filterAttrs (_: type: type == "directory") (builtins.readDir ../crates)
  );

  # Test data is an input too: `dx-mcp` spawns a shell-script MCP server, and
  # the ChatGPT auth tests embed a JWKS and a DER key at compile time. Every
  # crate's `tests/fixtures` and `tests/support` directory is kept wholesale, so
  # this cannot become a per-file list that silently drops the next fixture.
  testData = lib.concatMap (
    name:
    map (directory: fileset.maybeMissing (../crates + "/${name}/tests/${directory}")) [
      "fixtures"
      "support"
    ]
  ) crateNames;

  # Only build inputs belong in the store: the root manifests, the workspace's
  # Rust sources and manifests, its test data, and the files tests embed or
  # read. An explicit allow-list keeps scratch files and untracked credentials
  # out even when the tree is not read through Git.
  sourceFiles = fileset.unions (
    [
      ../Cargo.toml
      ../Cargo.lock
      # Read and embedded by the metrics contract tests.
      ../evals/fixtures/usage-v1.json
      ../crates/dx-codemode-worker/src/bridge.js
      (fileset.fileFilter (file: file.name == "Cargo.toml" || file.hasExt "rs") ../crates)
    ]
    ++ testData
  );

  src = fileset.toSource {
    root = ../.;
    fileset = sourceFiles;
  };

  # crane vendors every crate as its own store path, and Nix bind-mounts each
  # input store path into the build sandbox. The planning sandbox re-binds every
  # host mount on each launch, so ~500 extra mounts made each sandboxed test
  # command take seconds. One flat copy keeps the vendored sources to a single
  # store path (and a single mount). This relies on the layout of crane's vendor
  # directory: a `config.toml` that names the vendor path, plus one directory or
  # symlink per registry.
  cargoVendorDir =
    let
      vendor = craneLib.vendorCargoDeps { cargoLock = ../Cargo.lock; };
    in
    pkgs.runCommand "dx-vendor-flat" { } ''
      mkdir $out

      if [ ! -f ${vendor}/config.toml ]; then
        echo "crane's vendor directory has no config.toml; its layout changed" >&2
        exit 1
      fi

      for entry in ${vendor}/*; do
        name=$(basename "$entry")

        if [ "$name" = config.toml ]; then
          sed "s|${vendor}|$out|g" "$entry" > "$out/config.toml"
        else
          cp -rL "$entry" "$out/$name"
        fi
      done
    '';

  commonArgs = {
    inherit src cargoVendorDir version;

    pname = "dx";
    strictDeps = true;
  };

  # Only this derivation targets musl. The related probe is a separate
  # output used by tests and never copied into the package.
  muslTarget = pkgs.pkgsStatic.stdenv.hostPlatform.rust.rustcTarget;
  machine = if pkgs.stdenv.hostPlatform.isAarch64 then "AArch64" else "X86-64";
  staticWorker = staticCraneLib.mkCargoDerivation (
    commonArgs
    // {
      pname = "dx-codemode-worker";
      cargoArtifacts = null;
      doInstallCargoArtifacts = false;
      outputs = [
        "out"
        "probe"
      ];

      CARGO_BUILD_TARGET = muslTarget;
      CARGO_BUILD_RUSTFLAGS = "-C target-feature=+crt-static";
      nativeBuildInputs = [ pkgs.binutils ];

      buildPhaseCargoCommand = ''
        cargo build --release --locked -p dx-codemode-worker \
          --bin dx-codemode-worker --example sandbox_probe
      '';

      installPhaseCommand = ''
        worker=target/${muslTarget}/release/dx-codemode-worker
        example=target/${muslTarget}/release/examples/sandbox_probe
        for binary in "$worker" "$example"; do
          headers=$(LC_ALL=C readelf -hlWd "$binary")
          echo "$headers" | grep -E 'Machine:.*${machine}' >/dev/null
          if echo "$headers" | grep -E 'INTERP|NEEDED'; then exit 1; fi
        done
        install -Dm755 "$worker" "$out/bin/dx-codemode-worker"
        install -Dm755 "$example" "$probe/bin/sandbox_probe"
      '';
    }
  );

  # Every third-party crate, compiled once for the package and clippy.
  cargoArtifacts = craneLib.buildDepsOnly commonArgs;

  # The package does not run the suite; `checks.dx-tests` does, so a package
  # build after a source edit only compiles the workspace.
  dx = craneLib.buildPackage (
    commonArgs
    // {
      inherit cargoArtifacts;

      doCheck = false;
      cargoBuildExtraArgs = "--package dx";

      nativeBuildInputs = [ pkgs.makeWrapper ];

      # Suffixed, so the user's own tools win and these are only a fallback.
      postInstall = ''
        install -m755 ${staticWorker}/bin/dx-codemode-worker $out/bin/dx-codemode-worker
        wrapProgram $out/bin/dx \
          --suffix PATH : ${lib.makeBinPath runtimeTools}
      '';

      meta = {
        description = "A fast, personal Rust coding agent for the terminal";
        homepage = "https://github.com/deathlesz/dioxide";
        license = with lib.licenses; [
          mit
          asl20
        ];
        mainProgram = "dx";
        platforms = lib.platforms.linux;
      };
    }
  );

  # The suite builds with the `fast` profile (optimized dependencies, cheap
  # workspace codegen, no LTO) instead of release, so a source edit recompiles
  # quickly. Its dependencies are a separate cached derivation. Incremental
  # artifacts are useless in a one-shot build, and the profile's
  # `incremental = true` would otherwise win over crane's default.
  testArgs = commonArgs // {
    CARGO_PROFILE = "fast";
    CARGO_INCREMENTAL = "0";
  };

  testArtifacts = craneLib.buildDepsOnly testArgs;
in
{
  inherit dx runtimeTools;

  checks = {
    inherit dx;

    # The hermetic workspace suite. nextest runs every test binary concurrently
    # instead of one after another, and runs each test in its own process. The
    # runtime tools are on `PATH` because the tests drive the real shell, Git,
    # and Bubblewrap; the sandbox tests use Python to probe seccomp. Failures
    # are never retried.
    dx-tests = craneLib.cargoNextest (
      testArgs
      // {
        cargoArtifacts = testArtifacts;

        # Report every failing test, not just the first.
        cargoNextestExtraArgs = "--no-fail-fast";
        DX_TEST_CODEMODE_WORKER = "${staticWorker}/bin/dx-codemode-worker";
        DX_TEST_CODEMODE_PROBE = "${staticWorker.probe}/bin/sandbox_probe";

        nativeBuildInputs = runtimeTools ++ [
          pkgs.python3
          pkgs.util-linux
        ];
      }
    );

    dx-clippy = craneLib.cargoClippy (
      commonArgs
      // {
        inherit cargoArtifacts;

        cargoClippyExtraArgs = "--all-targets --all-features -- --deny warnings";
      }
    );

    dx-fmt = craneLib.cargoFmt {
      inherit (commonArgs) src pname version;
    };

    # Licenses, banned crates, and crate sources. Advisories need a network
    # database, so they are covered by the `dx-audit` check instead.
    dx-deny = craneLib.cargoDeny (
      commonArgs
      // {
        src = fileset.toSource {
          root = ../.;
          fileset = fileset.unions [
            sourceFiles
            ../deny.toml
          ];
        };
      }
    );
  };
}
