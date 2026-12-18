{
  description = "Rust Glancer";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { nixpkgs, ... }:
    let
      inherit (nixpkgs.lib) fromTOML;
      inherit (nixpkgs.lib.attrsets) genAttrs;
      inherit (nixpkgs.lib.strings) readFile;

      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = f: genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          cargoToml = fromTOML (readFile ./Cargo.toml);

          rust-glancer = pkgs.rustPlatform.buildRustPackage {
            pname = "rust-glancer";
            version = cargoToml.workspace.package.version;
            src = ./.;

            cargoLock = {
              lockFile = ./Cargo.lock;
              outputHashes = {
                "edition-0.0.0" = "sha256-EKsvvSydG/DQnd6diQhQhrhJs1pzPWTDoHA36RO8nWk=";
              };
            };

            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.zstd ];
            nativeCheckInputs = [ pkgs.rustfmt ];

            cargoBuildFlags = [
              "--package"
              "rust-glancer"
            ];

            meta = {
              description = cargoToml.workspace.package.description;
              homepage = cargoToml.workspace.package.repository;
              license = with pkgs.lib.licenses; [
                mit
                asl20
              ];
              mainProgram = "rust-glancer";
            };
          };
        in
        {
          inherit rust-glancer;
          default = rust-glancer;
        }
      );

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = [
            pkgs.pkg-config
            pkgs.zstd
            pkgs.rustup
            pkgs.just
            pkgs.cargo-nextest
          ];
        };
      });
    };
}
