{
  description = "An AI agent harness";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    crane.url = "github:ipetkov/crane";
    ci = {
      url = "github:halo-org/ci";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
      ci,
      ...
    }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      inherit (pkgs) lib;
      craneLib = crane.mkLib pkgs;

      certificates = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";

      pluginNames = [
        "agents"
        "agy"
        "claude-code"
        "codemode"
        "host"
        "mcp"
        "openai"
        "registry"
        "roles"
        "sandbox"
        "skills"
        "sprites"
        "tasks"
        "tools"
      ];

      common = {
        pname = "fleet";
        version = "0.0.0";
        strictDeps = true;
        src = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.difference ./. (
            lib.fileset.unions [
              ./.github
              ./flake.lock
              ./flake.nix
            ]
          );
        };
        # aws-lc-sys builds with CMake. Wasm targets link with lld.
        nativeBuildInputs = [
          pkgs.cmake
          pkgs.lld
        ];
        dontUseCmakeConfigure = true;
        doInstallCargoArtifacts = false;
        # rquickjs-sys compiles QuickJS for wasm32-unknown-unknown, which the wrapped compilers
        # do not target.
        CC_wasm32_unknown_unknown = "${pkgs.llvmPackages.clang-unwrapped}/bin/clang";
        AR_wasm32_unknown_unknown = "${pkgs.llvmPackages.bintools-unwrapped}/bin/llvm-ar";
      };

      # Dependencies are symlinked into each build. Unpacking an archive of
      # them in every check at once is limited by how fast the builder's disk
      # writes.
      withDependencies =
        args:
        args
        // {
          cargoArtifacts = craneLib.buildDepsOnly (args // { installCargoArtifactsMode = "use-symlink"; });
        };

      # The whole workspace, as developers build and test it.
      workspace = withDependencies (
        common
        // {
          cargoExtraArgs = "--locked --workspace";
          CARGO_PROFILE = "dev";
          CARGO_PROFILE_DEV_DEBUG = "false";
        }
      );

      decoder = lib.getBin pkgs.ffmpeg-headless;
      decoderClosure = pkgs.closureInfo { rootPaths = [ decoder ]; };
      # Bubblewrap mounts its private root over /tmp, which the OCI image lacks.
      bubblewrap = pkgs.bubblewrap.overrideAttrs (prev: {
        postPatch = prev.postPatch + ''
          substituteInPlace bubblewrap.c \
            --replace-fail 'base_path = "/tmp";' 'base_path = "${pkgs.emptyDirectory}";'
        '';
      });
      sandbox = pkgs.writeShellScript "media-sandbox" ''
        mounts=()
        while read -r path; do
          mounts+=(--ro-bind "$path" "$path")
        done < ${decoderClosure}/store-paths
        exec ${lib.getExe bubblewrap} "''${mounts[@]}" "$@"
      '';
      mediaBin = pkgs.linkFarm "fleet-media-bin" {
        bwrap = sandbox;
        ffmpeg = "${decoder}/bin/ffmpeg";
        ffprobe = "${decoder}/bin/ffprobe";
        prlimit = lib.getExe' pkgs.util-linux "prlimit";
      };

      # The server alone, so it cannot rely on features unified from other crates.
      server = withDependencies (
        common
        // {
          cargoExtraArgs = "--locked --package fleet";
          FLEET_MEDIA_BIN = mediaBin;
          doCheck = false;
        }
      );

      claudeCodeBuild = {
        nativeBuildInputs = common.nativeBuildInputs ++ [ pkgs.nodejs ];
        FLEET_CLAUDE_CODE_NPM =
          let
            npmRoot = ./fleet-plugin-claude-code/runtime;
            lock = lib.importJSON (npmRoot + "/package-lock.json");
            # Don't fetch the SDK's optional platform binaries.
            packages = lib.mapAttrs (
              name: package:
              if lib.hasPrefix "node_modules/@anthropic-ai/claude-agent-sdk-" name then
                builtins.removeAttrs package [ "resolved" ]
              else
                package
            ) lock.packages;
          in
          pkgs.importNpmLock {
            inherit npmRoot;
            packageLock = lock // {
              inherit packages;
            };
          };
      };

      guest = withDependencies (
        common
        // claudeCodeBuild
        // {
          cargoExtraArgs =
            "--locked" + lib.concatMapStrings (name: " --package fleet-plugin-${name}") pluginNames;
          CARGO_BUILD_TARGET = "wasm32-unknown-unknown";
          doCheck = false;
        }
      );

      fleet = craneLib.buildPackage server;

      wasmFile = package: "${lib.replaceStrings [ "-" ] [ "_" ] package}.wasm";

      component =
        package:
        let
          args = withDependencies (
            common
            // lib.optionalAttrs (package == "fleet-plugin-claude-code") claudeCodeBuild
            // {
              pname = package;
              cargoExtraArgs = "--locked --package ${package}";
              CARGO_BUILD_TARGET = "wasm32-unknown-unknown";
              doCheck = false;
            }
          );
        in
        craneLib.buildPackage (
          args
          // {
            nativeBuildInputs = args.nativeBuildInputs ++ [ pkgs.wasm-tools ];
            installPhaseCommand = ''
              wasm-tools component new target/wasm32-unknown-unknown/release/${wasmFile package} -o $out
            '';
          }
        );

      # Native models need private provider workspaces before they can ship.
      nativeModels = [
        "agy"
        "claude-code"
      ];
      wasmComponents = lib.genAttrs' (lib.subtractLists nativeModels pluginNames) (
        name: lib.nameValuePair "fleet-plugin-${name}" (component "fleet-plugin-${name}")
      );

      # The shipped components and the test worker, which the tests load instead of building.
      testComponents = pkgs.linkFarm "fleet-test-components" (
        lib.mapAttrs' (package: lib.nameValuePair (wasmFile package)) (
          wasmComponents // { fleet-wasm-test-worker = component "fleet-wasm-test-worker"; }
        )
      );

      image = ci.lib.ociImage system {
        name = "fleet";
        entrypoint = [ (lib.getExe' fleet "fleet") ];
        env = {
          SSL_CERT_FILE = certificates;
          FLEET_DIR = "/var/lib/fleet";
        };
        layers = [
          pkgs.stdenv.cc.cc.lib
          pkgs.cacert
        ];
      };
    in
    {
      packages.${system} = {
        inherit fleet;
        default = fleet;
      };

      ociImages.${system}.fleet = image;

      wasmComponents.${system} = wasmComponents;

      devShells.${system}.default = craneLib.devShell {
        inherit (common) CC_wasm32_unknown_unknown AR_wasm32_unknown_unknown;
        FLEET_MEDIA_BIN = mediaBin;
        packages = common.nativeBuildInputs ++ [
          pkgs.nixfmt
          pkgs.nodejs
          pkgs.rust-analyzer
          pkgs.wasm-tools
        ];
      };

      checks.${system} = ci.lib.outputChecks self system // {
        agy = component "fleet-plugin-agy";
        claude-code = component "fleet-plugin-claude-code";

        fmt = craneLib.cargoFmt (common // { cargoExtraArgs = "--all"; });

        nix-fmt = pkgs.runCommand "fleet-nix-fmt" { nativeBuildInputs = [ pkgs.nixfmt ]; } ''
          nixfmt --check ${./flake.nix}
          touch $out
        '';

        clippy = craneLib.cargoClippy (
          workspace // { cargoClippyExtraArgs = "--all-targets -- --deny warnings"; }
        );

        clippy-plugins = craneLib.cargoClippy (guest // { cargoClippyExtraArgs = "-- --deny warnings"; });

        test = craneLib.cargoTest (
          workspace
          // {
            nativeBuildInputs = workspace.nativeBuildInputs ++ [
              pkgs.util-linux
              pkgs.python3
            ];
            SSL_CERT_FILE = certificates;
            FLEET_TEST_WASM = testComponents;
          }
        );

        doc = craneLib.cargoDoc (workspace // { RUSTDOCFLAGS = "--deny warnings"; });
      };
    };
}
