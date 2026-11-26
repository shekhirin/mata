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
          isDarwin = pkgs.stdenv.isDarwin;
          rustToolchain = pkgs.rust-bin.stable.latest.default.override {
            extensions = [ "rust-src" "clippy" "rustfmt" ];
            targets = pkgs.lib.optionals isDarwin [
              "aarch64-apple-darwin"
              "aarch64-apple-ios"
              "aarch64-apple-ios-sim"
            ];
          };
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
            ];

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
