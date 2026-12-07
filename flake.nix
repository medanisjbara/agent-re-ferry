{
  description = "arferry — move an agent's continuity across runtimes";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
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
            # The Rust toolchain comes from rust-toolchain.toml, never from here.
            rust = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
            rustPlatform = pkgs.makeRustPlatform {
              cargo = rust;
              rustc = rust;
            };
            version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
          }
        );
    in
    {
      packages = forAllSystems (
        { pkgs, rustPlatform, version, ... }:
        let
          arferry = rustPlatform.buildRustPackage {
            pname = "arferry";
            inherit version;
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [ pkgs.pkg-config ];
            meta = {
              description = "Move an agent's continuity across runtimes";
              mainProgram = "arferry";
            };
          };
        in
        {
          inherit arferry;
          default = arferry;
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
