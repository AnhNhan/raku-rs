# The home-manager installer: put the enabled faces in the user's profile and the declared
# download directory in a separate file that only home-manager writes.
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
      home.packages = [ cfg.cli.package ];
    })
    (lib.mkIf cfg.gui.enable {
      # The launcher entry and icon ride inside the package output; `~/.nix-profile/share`
      # is already on XDG_DATA_DIRS.
      home.packages = [ cfg.gui.package ];
    })
    (lib.mkIf cfg.mcp.enable {
      home.packages = [ cfg.mcp.package ];
    })
    (lib.mkIf (cfg.settingsFile != "") {
      # `defaults.toml`, never `config.toml`: the user's own `config.toml` remains writable
      # and takes precedence over this module-owned layer.
      xdg.configFile."rakuten-rs/defaults.toml".text = cfg.settingsFile;
    })
  ];
}
