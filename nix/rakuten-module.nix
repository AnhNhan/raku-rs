# The `programs.rakuten` interface, shared by the NixOS and home-manager modules so both
# installers agree on every option name and rendered declarative config file.
#
# `rakutenPackages` arrives via `_module.args`, set by the flake's module closures, so a host
# on a different nixpkgs still runs this repo's locked build. Override `cli.package` / `gui.package`
# to use another build.
{
  config,
  lib,
  rakutenPackages,
  ...
}:
let
  cfg = config.programs.rakuten;

  quote = value: builtins.toJSON (toString value);

  lines = lib.optionals (cfg.defaultDownloadDir != null) [
    "[defaults]"
    "target_dir = ${quote cfg.defaultDownloadDir}"
    ""
  ];

  settingsText = lib.optionalString (lines != [ ]) (lib.concatStringsSep "\n" lines);
in
{
  options.programs.rakuten = {
    cli.enable = lib.mkEnableOption "the `rakuten-rs` CLI on PATH";

    cli.package = lib.mkOption {
      type = lib.types.package;
      default = rakutenPackages.rakuten-rs;
      defaultText = lib.literalExpression "rakutenPackages.rakuten-rs";
      description = "The package that provides `rakuten-rs`.";
    };

    gui.enable = lib.mkEnableOption "the `rakuten-ui` desktop window, with its launcher entry and icon";

    gui.package = lib.mkOption {
      type = lib.types.package;
      default = rakutenPackages.rakuten-ui;
      defaultText = lib.literalExpression "rakutenPackages.rakuten-ui";
      description = ''
        The package that provides `rakuten-ui`. Its output carries
        `share/applications/rakuten-ui.desktop` and the hicolor icon, so installing the package
        is the whole launcher integration via `environment.systemPackages` / `home.packages`.
      '';
    };

    mcp.enable = lib.mkEnableOption "the `rakuten-mcp` stdio MCP server on PATH";

    mcp.package = lib.mkOption {
      type = lib.types.package;
      default = rakutenPackages.rakuten-mcp;
      defaultText = lib.literalExpression "rakutenPackages.rakuten-mcp";
      description = "The package that provides `rakuten-mcp`.";
    };

    defaultDownloadDir = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "/srv/rakuten";
      description = ''
        Default output directory when `--out` is omitted: `[defaults].target_dir` of the
        declarative config layer. `--out` beats it, and a user-set path in
        `~/.config/rakuten-rs/config.toml` (or `ui.toml` for the GUI) beats it.
      '';
    };

    settingsFile = lib.mkOption {
      type = lib.types.lines;
      default =
        lib.warnIf (settingsText != "" && !cfg.cli.enable && !cfg.gui.enable && !cfg.mcp.enable)
          "programs.rakuten declares defaultDownloadDir but installs no face: set programs.rakuten.{cli,gui,mcp}.enable."
          settingsText;
      internal = true;
      description = "The declarative config layer, rendered.";
    };
  };
}
