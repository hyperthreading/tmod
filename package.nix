{
  lib,
  rustPlatform,
}:

let
  manifest = (lib.importTOML ./Cargo.toml).package;
in
rustPlatform.buildRustPackage {
  pname = manifest.name;
  inherit (manifest) version;

  # Only what the build reads, so that editing the README does not rebuild it.
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
      ./examples
    ];
  };

  cargoLock.lockFile = ./Cargo.lock;

  meta = {
    inherit (manifest) description;
    homepage = "https://github.com/hyperthreading/tmod";
    license = lib.licenses.mit;
    mainProgram = "tmod";
    platforms = lib.platforms.unix;
  };
}
