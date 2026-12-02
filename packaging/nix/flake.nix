{
  description = "systop - low-overhead continuous profiler in one static binary";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" ] (system:
      let
        pkgs = import nixpkgs { inherit system; };
        # Keep build outputs and editor state out of the Nix store path.
        src = pkgs.lib.cleanSourceWith {
          src = self;
          filter = path: type:
            let base = baseNameOf path;
            in !(base == "target" || base == "dist" || base == ".dist-work"
                 || base == ".git" || base == ".codebuddy" || base == ".claude");
        };
      in {
        packages.default = pkgs.callPackage ./default.nix { inherit src; };
        packages.systop = self.packages.${system}.default;
        devShells.default = pkgs.mkShell {
          inputsFrom = [ self.packages.${system}.default ];
          packages = with pkgs; [ rustc cargo rustfmt clippy ];
        };
      });
}
