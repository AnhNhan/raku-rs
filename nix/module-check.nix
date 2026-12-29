# Flake check for `programs.rakuten`: verifies the rendered declarative config and the exact
# paths each installer writes against the contract with `rakuten_drive::config::Paths`:
#
#   environment.etc."rakuten-rs/config.toml"  ->  Paths::system_config_file (/etc/rakuten-rs/config.toml)
#   xdg.configFile."rakuten-rs/defaults.toml" ->  Paths::defaults_file      ($XDG_CONFIG_HOME/rakuten-rs/defaults.toml)
{ pkgs }:
let
  lib = pkgs.lib;

  declared = {
    _module.args.rakutenPackages = {
      rakuten-rs = pkgs.hello;
      rakuten-ui = pkgs.hello;
      rakuten-mcp = pkgs.hello;
    };
    programs.rakuten.cli.enable = true;
    programs.rakuten.gui.enable = true;
    programs.rakuten.mcp.enable = true;
    programs.rakuten.defaultDownloadDir = "/srv/rakuten";
  };

  expected = ''
    [defaults]
    target_dir = "/srv/rakuten"
  '';

  nixosStub = {
    options.environment.systemPackages = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [ ];
    };
    options.environment.etc = lib.mkOption {
      type = lib.types.attrsOf (
        lib.types.submodule {
          options.text = lib.mkOption {
            type = lib.types.str;
            default = "";
          };
          options.mode = lib.mkOption {
            type = lib.types.str;
            default = "0644";
          };
          options.source = lib.mkOption {
            type = lib.types.nullOr lib.types.path;
            default = null;
          };
        }
      );
      default = { };
    };
  };

  homeStub = {
    options.home.packages = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [ ];
    };
    options.xdg.configFile = lib.mkOption {
      type = lib.types.attrsOf (
        lib.types.submodule {
          options.text = lib.mkOption {
            type = lib.types.str;
            default = "";
          };
          options.source = lib.mkOption {
            type = lib.types.nullOr lib.types.path;
            default = null;
          };
        }
      );
      default = { };
    };
  };

  nixos =
    (lib.evalModules {
      modules = [
        nixosStub
        ./rakuten-nixos.nix
        declared
      ];
    }).config;

  home =
    (lib.evalModules {
      modules = [
        homeStub
        ./rakuten-home-manager.nix
        declared
      ];
    }).config;

  quiet =
    (lib.evalModules {
      modules = [
        nixosStub
        ./rakuten-nixos.nix
        {
          _module.args.rakutenPackages = {
            rakuten-rs = pkgs.hello;
            rakuten-ui = pkgs.hello;
            rakuten-mcp = pkgs.hello;
          };
        }
      ];
    }).config;

  stripped = text: lib.removeSuffix "\n" text;

  ok =
    assert stripped nixos.programs.rakuten.settingsFile == stripped expected;
    assert stripped nixos.environment.etc."rakuten-rs/config.toml".text == stripped expected;
    assert nixos.environment.etc."rakuten-rs/config.toml".mode == "0444";
    assert
      nixos.environment.systemPackages == [
        nixos.programs.rakuten.cli.package
        nixos.programs.rakuten.gui.package
        nixos.programs.rakuten.mcp.package
      ];
    assert stripped home.xdg.configFile."rakuten-rs/defaults.toml".text == stripped expected;
    assert
      home.home.packages == [
        home.programs.rakuten.cli.package
        home.programs.rakuten.gui.package
        home.programs.rakuten.mcp.package
      ];
    assert quiet.environment.etc == { };
    assert quiet.environment.systemPackages == [ ];
    true;
in
assert ok;
pkgs.runCommand "rakuten-module-check" { } ''
  mkdir -p $out
  cp ${pkgs.writeText "expected" expected} $out/expected
  cp ${pkgs.writeText "rendered" nixos.programs.rakuten.settingsFile} $out/rendered
''
