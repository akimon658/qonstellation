{
  inputs = {
    flake-utils.url = "github:numtide/flake-utils";
    nixpkgs.url = "github:nixos/nixpkgs/nixpkgs-unstable";
    rust-overlay.url = "github:oxalica/rust-overlay";
  };
  outputs = { nixpkgs, flake-utils, rust-overlay, ... }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        overlays = [
          (import rust-overlay)
        ];
        pkgs = import nixpkgs {
          inherit system overlays;
        };
        cargoToml = pkgs.lib.importTOML ./Cargo.toml;
        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-analyzer" "rust-src" ];
        };
      in
      {
        packages.default = pkgs.rustPlatform.buildRustPackage {
          pname = cargoToml.package.name;
          version = cargoToml.package.version;

          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./.sqlx
              ./migrations
              ./src
              ./Cargo.lock
              ./Cargo.toml
            ];
          };

          cargoLock.lockFile = ./Cargo.lock;

          SQLX_OFFLINE = "true";
        };

        apps = {
          fmt = {
            type = "app";
            program = toString (pkgs.writeShellScript "fmt" ''
              ${pkgs.taplo}/bin/taplo fmt *.toml
              ${rustToolchain}/bin/cargo fmt
            '');
          };
          test = {
            type = "app";
            program = pkgs.lib.getExe (pkgs.writeShellApplication {
              name = "test";
              runtimeInputs = [
                pkgs.stdenv.cc
                rustToolchain
              ];
              text = ''
                export SQLX_OFFLINE="true"
                export CARGO_INCREMENTAL="''${CARGO_INCREMENTAL:-0}"
                export CARGO_PROFILE_DEV_DEBUG="''${CARGO_PROFILE_DEV_DEBUG:-0}"
                export CARGO_PROFILE_TEST_DEBUG="''${CARGO_PROFILE_TEST_DEBUG:-0}"

                exec cargo test "$@"
              '';
            });
          };
        };
        devShells.default = pkgs.mkShell {
          packages =  [
            pkgs.sqlx-cli
            pkgs.taplo
            rustToolchain
          ];
          RUST_SRC_PATH = "${rustToolchain}/lib/rustlib/src/rust/library";
        };
      }
    );
}
