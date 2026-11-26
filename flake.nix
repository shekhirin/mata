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
            ] ++ appleTools;

            shellHook = ''
              export RUSTC_WRAPPER="${pkgs.sccache}/bin/sccache"
            '';
          };
        });

      checks = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        {
          tidy-check-script = pkgs.runCommand "mata-check-script-syntax" { } ''
            ${pkgs.bash}/bin/bash -n ${./scripts/check}
            touch $out
          '';
        });
    };
}
