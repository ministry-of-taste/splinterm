{
  description = "Splinterm — persistent Wayland terminal and headless session daemon";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-25.11";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
          package = pkgs.callPackage ./nix/package.nix {
            src = ./.;
            sourceRevision =
              self.rev or (if self ? dirtyRev then nixpkgs.lib.removeSuffix "-dirty" self.dirtyRev else null);
            sourceDirty = !(self ? rev);
          };
        in
        {
          default = package;
          splinterm = package;
          splinterm-no-gpu = package.override { withGpu = false; };
          splinterm-with-mcp = package.override { withMcp = true; };
          # Graphical acceptance is opt-in, never part of ordinary flake check.
          desktop-test = import ./nix/desktop-test.nix { inherit self pkgs; };
          desktop-smoke = import ./nix/desktop-test.nix {
            inherit self pkgs;
            smokeOnly = true;
          };
        }
      );

      # Without this, `nix develop` reuses the package build environment and
      # every development build would claim the package's provenance.
      devShells = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        {
          default = pkgs.mkShell {
            inputsFrom = [ self.packages.${system}.default ];
            packages = with pkgs; [
              clippy
              dbus
              rustfmt
              shellcheck
              nodejs_22
              (python3.withPackages (ps: [
                ps.jsonschema
                ps.referencing
                ps.pillow
                ps.pytest
              ]))
            ];
            FONTCONFIG_FILE = pkgs.makeFontsConf {
              fontDirectories = with pkgs; [
                nerd-fonts.jetbrains-mono
                noto-fonts-cjk-sans
                noto-fonts-color-emoji
              ];
            };
          };
        }
      );

      nixosModules.default = import ./nix/module.nix { inherit self; };
      nixosModules.splinterm = self.nixosModules.default;

      checks = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        {
          package = self.packages.${system}.default;
          headless = import ./nix/headless-test.nix { inherit self pkgs; };
          module = import ./nix/module-check.nix {
            inherit
              self
              nixpkgs
              pkgs
              system
              ;
          };
        }
      );
    };
}
