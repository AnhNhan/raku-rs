# The NixOS installer: put the enabled faces on the system and the declared download directory
# in the machine-owned file core reads last.
{
  config,
  lib,
  ...
}:
let
  cfg = config.programs.rakuten;
in
{
  imports = [ ./rakuten-module.nix ];

  config = lib.mkMerge [
    (lib.mkIf cfg.cli.enable {
      environment.systemPackages = [ cfg.cli.package ];
    })
    (lib.mkIf cfg.gui.enable {
      # The launcher entry and icon ride inside the package output, so NixOS merges
      # `share/applications` out of `environment.systemPackages` automatically.
      environment.systemPackages = [ cfg.gui.package ];
    })
    (lib.mkIf cfg.mcp.enable {
      environment.systemPackages = [ cfg.mcp.package ];
    })
    (lib.mkIf (cfg.settingsFile != "") {
      # Readable by everyone, writable by nobody: `Config::load` reads this as the lowest
      # layer and never writes it.
      environment.etc."rakuten-rs/config.toml".text = cfg.settingsFile;
      environment.etc."rakuten-rs/config.toml".mode = "0444";
    })
  ];
}
