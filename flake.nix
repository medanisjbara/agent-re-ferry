{
  description = "arferry — move an agent's continuity across runtimes";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    # Rust build layer: dependency/source split and clippy/fmt/test as checks.
    crane.url = "github:ipetkov/crane";

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    nix-systems.url = "github:nix-systems/default";
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
      rust-overlay,
      nix-systems,
    }:
    let
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs (import nix-systems) (
          system:
          f rec {
            inherit system;
            pkgs = import nixpkgs {
              inherit system;
              overlays = [ (import rust-overlay) ];
            };
            # The Rust toolchain comes from rust-toolchain.toml, never from here,
            # and crane is pinned to that same derivation.
            rust = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
            craneLib = (crane.mkLib pkgs).overrideToolchain rust;

            version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;

            commonArgs = {
              pname = "arferry";
              inherit version;
              src = ./.;
              strictDeps = true;
            };

            # Compiled once per Cargo.lock, reused by the package and every check.
            cargoArtifacts = craneLib.buildDepsOnly commonArgs;

            arferry = craneLib.buildPackage (commonArgs // { inherit cargoArtifacts; });
          }
        );
    in
    {
      packages = forAllSystems ({ arferry, ... }: {
        inherit arferry;
        default = arferry;
      });

      checks = forAllSystems (
        { pkgs, craneLib, commonArgs, cargoArtifacts, ... }:
        {
          clippy = craneLib.cargoClippy (
            commonArgs
            // {
              inherit cargoArtifacts;
              cargoClippyExtraArgs = "--all-targets -- --deny warnings";
            }
          );
          fmt = craneLib.cargoFmt {
            inherit (commonArgs) pname version src;
          };
          test = craneLib.cargoTest (commonArgs // { inherit cargoArtifacts; });
        }
      );

      devShells = forAllSystems (
        { pkgs, rust, ... }:
        {
          default = pkgs.mkShell {
            packages = [
              rust
              pkgs.pkg-config
              # `cc` for build.rs-driven C dependencies (SQLite arrives with rusqlite later).
              pkgs.stdenv.cc
            ];
          };
        }
      );

      formatter = forAllSystems ({ pkgs, ... }: pkgs.nixfmt-rfc-style);
    };
}
