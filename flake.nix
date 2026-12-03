{
  description = "Run a terminal program with its width capped at a fixed number of columns";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];
      forEachSystem = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forEachSystem (pkgs: rec {
        tmod = pkgs.callPackage ./package.nix { };
        default = tmod;
      });

      overlays.default = final: _prev: {
        tmod = final.callPackage ./package.nix { };
      };

      devShells = forEachSystem (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.tmod ];
          packages = [
            pkgs.clippy
            pkgs.rustfmt
            pkgs.python3
          ];
        };
      });
    };
}
