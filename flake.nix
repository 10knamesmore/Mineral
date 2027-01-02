{
  description = "Mineral — a multi-source TUI music player";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      lib = nixpkgs.lib;
      cargoToml = fromTOML (builtins.readFile ./Cargo.toml);
      version = cargoToml.workspace.package.version;

      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];

      forAllSystems = lib.genAttrs systems;
      nixpkgsFor = forAllSystems (systemName: nixpkgs.legacyPackages.${systemName});
    in
    {
      packages = forAllSystems (platform:
        let
          pkgs = nixpkgsFor.${platform};
          mineral = pkgs.rustPlatform.buildRustPackage {
            pname = "mineral";
            inherit version;

            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;

            nativeBuildInputs = with pkgs; [
              pkg-config
              cmake
            ] ++ pkgs.lib.optional pkgs.stdenv.hostPlatform.isx86_64 pkgs.nasm;

            buildInputs = with pkgs; [
              openssl
              sqlite
              zlib
            ] ++ pkgs.lib.optional pkgs.stdenv.hostPlatform.isLinux pkgs.alsa-lib;

            cargoBuildFlags = [ "--package" "mineral" ];
            doCheck = false;

            installPhase = ''
              runHook preInstall
              install -Dm755 "target/${pkgs.stdenv.hostPlatform.rust.rustcTarget}/release/mineral" "$out/bin/mineral"
              install -Dm644 LICENSE "$out/share/licenses/mineral/LICENSE"
              runHook postInstall
            '';

            meta = with pkgs.lib; {
              description = "A multi-source TUI music player";
              homepage = "https://github.com/10knamesmore/Mineral";
              license = licenses.agpl3Plus;
              mainProgram = "mineral";
              platforms = platforms.linux ++ platforms.darwin;
            };
          };
        in
        {
          inherit mineral;
          default = mineral;
        });

      apps = forAllSystems (system: {
        default = {
          type = "app";
          program = "${self.packages.${system}.mineral}/bin/mineral";
        };
      });
    };
}
