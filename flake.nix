{
  description = "rakuten-rs — Rakuten Drive share-link downloader";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };
      in
      {
        devShells.default = pkgs.mkShell {
          packages = with pkgs; [
            rustc
            cargo
            rustfmt
            clippy
            rust-analyzer
            # Linker / C toolchain. nixpkgs rustc uses clang as its linker driver;
            # native crates (e.g. ring via rustls) also need a C compiler.
            clang
            stdenv.cc
            pkg-config
          ];

          # rust-analyzer needs the Rust source for std-library navigation.
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
      });
}
