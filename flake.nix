{
  description = "Mata — Anki replacement with Rust core, RWKV-Instant Metal GPU scheduler, Anki Sync v11, AnkiConnect, and SwiftUI Apple clients";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
    let
      systems = [ "aarch64-darwin" "x86_64-darwin" "aarch64-linux" "x86_64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f system);
    in
    {
      devShells = forAllSystems (system:
        let
          overlays = [ (import rust-overlay) ];
          pkgs = import nixpkgs { inherit system overlays; };
          isDarwin = pkgs.stdenv.hostPlatform.isDarwin;
          rustToolchain = pkgs.rust-bin.stable.latest.default.override {
            extensions = [ "rust-src" "clippy" "rustfmt" ];
            targets = pkgs.lib.optionals isDarwin [
              "aarch64-apple-darwin"
              "aarch64-apple-ios"
              "aarch64-apple-ios-sim"
            ];
          };

          # Swift/SwiftUI builds need the host Xcode (Nix ships no Swift toolchain for Apple
          # platforms), but the dev shell exports DEVELOPER_DIR/SDKROOT/NIX_* for the Nix
          # Apple SDK, which makes /usr/bin/swift and xcodebuild fail. Run them in a clean
          # environment pointed at the host Xcode instead. Override with MATA_XCODE_DIR.
          xcodeRun = pkgs.writeShellScriptBin "xcode-run" ''
            set -euo pipefail
            if [ $# -eq 0 ]; then
              echo "usage: xcode-run <tool> [args...]  (e.g. xcode-run xcrun simctl list)" >&2
              exit 2
            fi
            dev_dir="''${MATA_XCODE_DIR:-}"
            if [ -z "$dev_dir" ]; then
              dev_dir="$(env -i PATH=/usr/bin:/bin /usr/bin/xcode-select -p 2>/dev/null || true)"
              case "$dev_dir" in
                ""|*CommandLineTools*) dev_dir=/Applications/Xcode.app/Contents/Developer ;;
              esac
            fi
            if [ ! -d "$dev_dir" ]; then
              echo "xcode-run: Xcode not found at $dev_dir (set MATA_XCODE_DIR)" >&2
              exit 1
            fi
            tool="$1"
            shift
            case "$tool" in
              */*) ;;
              *) tool="/usr/bin/$tool" ;;
            esac
            exec env -i \
              HOME="$HOME" USER="''${USER:-}" TERM="''${TERM:-dumb}" TMPDIR="''${TMPDIR:-/tmp}" \
              PATH=/usr/bin:/bin:/usr/sbin:/sbin \
              DEVELOPER_DIR="$dev_dir" \
              "$tool" "$@"
          '';
          xcodeTool = name: pkgs.writeShellScriptBin name ''
            exec ${xcodeRun}/bin/xcode-run ${name} "$@"
          '';
          appleTools = pkgs.lib.optionals isDarwin [
            xcodeRun
            (xcodeTool "swift")
            (xcodeTool "xcodebuild")
            (pkgs.writeShellScriptBin "sourcekit-lsp" ''
              exec ${xcodeRun}/bin/xcode-run xcrun sourcekit-lsp "$@"
            '')
            # App projects are generated from checked-in project.yml files so the
            # .xcodeproj never needs merging.
            pkgs.xcodegen
          ];
        in
        {
          default = pkgs.mkShell {
            packages = [
              rustToolchain
              pkgs.jujutsu
              pkgs.sccache
              pkgs.protobuf
              pkgs.sqlite
              pkgs.zstd
              pkgs.pkg-config
              pkgs.cargo-bloat
              # Differential oracles: scripts/fetch-oracles installs pinned upstream Anki with uv.
              pkgs.uv
              pkgs.jq
              # diff/answers freezes upstream's clock (mata-fuzz reads MATA_LIBFAKETIME).
              pkgs.libfaketime
              # scripts/fetch-oracles sparse-fetches the pinned anki-rwkv reference vectors.
              pkgs.git
              # scripts/fuzz-issues files and updates fuzz failure issues.
              pkgs.gh
              # Without it, python3 resolves to /usr/bin/python3, an xcrun shim that fails
              # under the dev shell's DEVELOPER_DIR. Scripts and agents use it for scratch work.
              pkgs.python3
            ] ++ appleTools;

            shellHook = ''
              export RUSTC_WRAPPER="${pkgs.sccache}/bin/sccache"
              # nixpkgs installs the Darwin build under lib/faketime/ and the Linux one in lib/.
              export MATA_LIBFAKETIME="${pkgs.libfaketime}/lib/${if isDarwin then "faketime/libfaketime.1.dylib" else "libfaketime.so.1"}"
            '';
          };
        });

      # Linux container for the box deployment (box-infra kubernetes/apps/mata), built
      # with the dev shell's pinned toolchain so the deployed binary matches what
      # `scripts/check` tested. The image carries only the binary: the server makes no
      # outbound TLS connections and keeps all state under --data-dir.
      packages = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; overlays = [ (import rust-overlay) ]; };
          lib = pkgs.lib;
          rustToolchain = pkgs.rust-bin.stable.latest.minimal;
          rustPlatform = pkgs.makeRustPlatform { cargo = rustToolchain; rustc = rustToolchain; };
          # The SM113 model mata-ffi embeds (crates/mata-ffi/build.rs), which the server's
          # replay checks run: the anki-rwkv commit oracles/pins.json pins, laid out as that
          # checkout so MATA_RWKV_REFERENCE_DIR can point at it.
          sm113 =
            let
              rev = "0afd90e6d15b0b0bb91f8f52c0de46206f42e6fe";
              dir = "qt/aqt/rwkv_inference/sm113";
              file = name: hash: {
                name = "${dir}/${name}";
                path = pkgs.fetchurl {
                  url = "https://raw.githubusercontent.com/JSchoreels/anki/${rev}/${dir}/${name}";
                  inherit hash;
                };
              };
            in
            pkgs.linkFarm "anki-rwkv-sm113" [
              (file "architecture.json" "sha256-m9QfEYncARMnfTcSI86AVhKq7AcQGAQWD+hjEu7RXeM=")
              (file "manifest.json" "sha256-UTjHofhHk173dZHInUCTdpqzY/T91PM6xqDYSPblVDw=")
              (file "weights.f32.bin" "sha256-zIfwgOtfJUBaoq/IX+UyufWYiKprvxRk4aRFy5LEI4g=")
            ];
          mata-server = rustPlatform.buildRustPackage {
            pname = "mata-server";
            version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
            src = lib.fileset.toSource {
              root = ./.;
              fileset = lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./crates ];
            };
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [ "--package" "mata-server" ];
            # nixpkgs' cargo hook links SQLite and zstd from the system; the bundled copies
            # Cargo.toml pins are what `scripts/check` and the apps run, so use those.
            preBuild = "unset LIBSQLITE3_SYS_USE_PKG_CONFIG ZSTD_SYS_USE_PKG_CONFIG";
            MATA_RWKV_REFERENCE_DIR = sm113;
            # Tests run in `scripts/check`; here they would only rebuild the workspace.
            doCheck = false;
            meta.mainProgram = "mata-server";
          };
        in
        { inherit mata-server; default = mata-server; }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          mata-server-image = pkgs.dockerTools.buildLayeredImage {
            name = "mata-server";
            tag = "latest";
            # On PATH so `kubectl exec … mata-server user add` works without a shell.
            contents = [ mata-server ];
            # The server creates --data-dir itself; /tmp exists for any library that
            # assumes it.
            extraCommands = "mkdir -m 1777 tmp";
            config = {
              Entrypoint = [ "${mata-server}/bin/mata-server" ];
              User = "1000:1000";
              ExposedPorts = { "8080/tcp" = { }; "8765/tcp" = { }; };
            };
          };
        });

      checks = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        {
          # Offline-safe: these need only bash/coreutils/grep from the store, never the
          # crates.io registry (Rust builds and tests run in `scripts/check --full`).
          # `runCommandCC` reuses the dev shell's stdenv; `runCommand`'s stdenvNoCC
          # would need a bootstrap that is not in the store offline.
          scripts-syntax = pkgs.runCommandCC "mata-scripts-syntax" { } ''
            for script in ${./scripts/check} ${./scripts/flake-check} ${./scripts/fetch-oracles} ${./scripts/fuzz} ${./scripts/fuzz-issues} ${./scripts/build-xcframework.sh} ${./e2e/run}; do
              ${pkgs.bash}/bin/bash -n "$script"
            done
            touch $out
          '';

          # AGENTS.md crate-boundary and safety invariants, checked from the manifests
          # alone so they hold even where the Rust toolchain is unavailable.
          workspace-invariants = pkgs.runCommandCC "mata-workspace-invariants"
            {
              nativeBuildInputs = [ pkgs.gnugrep ];
            } ''
            set -euo pipefail
            root=${./.}
            grep -q 'unsafe_code = "forbid"' "$root/Cargo.toml"
            for crate in mata-core mata-sync mata-ankiconnect mata-scheduler; do
              manifest="$root/crates/$crate/Cargo.toml"
              if grep -v '^[[:space:]]*#' "$manifest" | grep -E '^(mata-ffi|mata-metal|objc2|uniffi)\b'; then
                echo "crate boundary leak in crates/$crate/Cargo.toml" >&2
                exit 1
              fi
            done
            # Lockfile present and committed: every check runs with --locked.
            test -s "$root/Cargo.lock"
            touch $out
          '';
        });
    };
}
