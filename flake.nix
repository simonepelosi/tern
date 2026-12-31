{
  description = "Tern - a native multiplexing terminal on the Stencil engine and design system";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      fenix,
    }:
    let
      inherit (nixpkgs.lib.asserts) assertMsg;
      inherit (nixpkgs.lib.attrsets) genAttrs optionalAttrs;
      inherit (nixpkgs.lib.lists) map optional;
      inherit (nixpkgs.lib.strings) makeLibraryPath removePrefix;
      inherit (nixpkgs.lib.trivial) importTOML;

      # x86_64-darwin was dropped in nixpkgs 26.11.
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];

      forAllSystems = genAttrs systems;

      rustToolchain = (importTOML ./rust-toolchain.toml).toolchain;
      # Refresh after bumping rust-toolchain.toml:
      #   nix store prefetch-file https://static.rust-lang.org/dist/<date>/channel-rust-nightly.toml
      rustToolchainSha256 = "sha256-i0mrkMQ/hhONEe83hn/WkifA3/fNcY1UsOrEBGQjjR8=";

      toolchainOf =
        toolchainSet:
        let
          toolchain = toolchainSet.fromToolchainName {
            name = rustToolchain.channel;
            sha256 = rustToolchainSha256;
          };
          expectedDate = removePrefix "nightly-" rustToolchain.channel;
        in
        assert assertMsg (expectedDate == rustToolchain.channel || toolchain.manifest.date == expectedDate)
          "flake.nix: rustToolchainSha256 resolved ${toolchain.manifest.date}, expected ${expectedDate} for ${rustToolchain.channel}; refresh rustToolchainSha256";
        toolchain;

      mkTern =
        pkgs:
        let
          toolchain = (toolchainOf fenix.packages.${pkgs.stdenv.buildPlatform.system}).minimalToolchain;
        in
        pkgs.callPackage ./nix/package.nix {
          rustPlatform = pkgs.makeRustPlatform {
            cargo = toolchain;
            rustc = toolchain;
          };
        };
    in
    {
      overlays.default = final: _prev: {
        tern = mkTern final;
      };

      packages = forAllSystems (
        system:
        let
          tern = mkTern nixpkgs.legacyPackages.${system};
        in
        {
          inherit tern;
          default = tern;
        }
      );

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          fenixPkgs = fenix.packages.${system};

          devRustToolchain = fenixPkgs.combine (
            [
              ((toolchainOf fenixPkgs).withComponents (
                [
                  "cargo"
                  "rustc"
                  "rust-std"
                  "rust-src"
                ]
                ++ (rustToolchain.components or [ ])
              ))
            ]
            ++ map (target: (toolchainOf fenixPkgs.targets.${target}).rust-std) (rustToolchain.targets or [ ])
          );
        in
        {
          default = pkgs.mkShell {
            name = "tern-dev";

            packages = [
              devRustToolchain
              pkgs.bun
              pkgs.cargo-nextest
              pkgs.cmake
              pkgs.jq
              pkgs.just
              pkgs.python3
              pkgs.uv
            ]
            ++ optional pkgs.stdenv.hostPlatform.isLinux pkgs.mold
            ++ optional pkgs.stdenv.hostPlatform.isDarwin pkgs.apple-sdk_15;

            env = optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
              # For cargo-built binaries in target/ that dlopen runtime libraries.
              LD_LIBRARY_PATH = makeLibraryPath self.packages.${system}.tern.linuxRuntimeLibs;
            };
          };
        }
      );

      formatter = forAllSystems (system: nixpkgs.legacyPackages.${system}.nixfmt-tree);
    };
}
