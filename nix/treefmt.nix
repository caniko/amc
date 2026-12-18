{
  harbor-meta,
  harbor-rs,
  rustfmtPackage,
}: _: {
  projectRootFile = "flake.nix";
  imports = [
    harbor-meta.treefmtModules.nix
    harbor-meta.treefmtModules.toml
    harbor-rs.treefmtModules.rust
  ];
  programs.rustfmt = {
    edition = "2024";
    package = rustfmtPackage;
  };
}
