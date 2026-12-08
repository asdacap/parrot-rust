{
  description = "Parrot Rust workspace";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay.url = "github:oxalica/rust-overlay";
    crane.url = "github:ipetkov/crane";
  };

  outputs = {
    self,
    nixpkgs,
    rust-overlay,
    crane,
  }: let
    systems = [
      "aarch64-darwin"
      "x86_64-linux"
    ];
    forAllSystems = nixpkgs.lib.genAttrs systems;
    pkgsFor = system:
      import nixpkgs {
        inherit system;
        overlays = [rust-overlay.overlays.default];
      };
    toolchainFor = pkgs:
      pkgs.rust-bin.stable."1.99.1".default.override {
        extensions = ["clippy" "rustfmt"];
        targets = ["aarch64-apple-darwin" "x86_64-unknown-linux-musl"];
      };
  in {
    packages = forAllSystems (system: let
      pkgs = pkgsFor system;
    in
      import ./nix/packages {
        inherit pkgs crane toolchainFor;
        root = self;
      });

    devShells = forAllSystems (system: let
      pkgs = pkgsFor system;
      rust = toolchainFor pkgs;
    in {
      default = pkgs.mkShell {
        packages = with pkgs;
          [
            alejandra
            cargo-nextest
            clang
            coreutils
            git
            nodejs_22
            perl
            pkg-config
            protobuf
            (python3.withPackages (python: [python.pytest python.pytest-xdist]))
            rust
            sccache
          ]
          ++ lib.optionals stdenv.hostPlatform.isLinux [bubblewrap];
        RUSTC_WRAPPER = "${pkgs.sccache}/bin/sccache";
      };
    });

    checks = forAllSystems (system: let
      pkgs = pkgsFor system;
    in
      {
        nix-format =
          pkgs.runCommand "parrot-nix-format" {
            nativeBuildInputs = [pkgs.alejandra];
            src = self;
          } ''
            alejandra --check "$src/flake.nix"
            touch "$out"
          '';
      }
      // import ./nix/checks {
        inherit pkgs;
        root = self;
      });

    formatter = forAllSystems (system: (pkgsFor system).alejandra);
  };
}
