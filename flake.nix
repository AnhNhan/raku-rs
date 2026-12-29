{
  description = "rakuten-rs — Rakuten Drive share-link downloader (CLI & desktop UI)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      lib = nixpkgs.lib;
      version = (lib.importTOML ./Cargo.toml).workspace.package.version;
      # Libraries dlopen'd or linked by Dioxus Native / winit / vello / rfd on Linux.
      # The headless CLI needs none of them.
      guiLibs =
        pkgs:
        lib.optionals pkgs.stdenv.hostPlatform.isLinux (
          with pkgs;
          [
            dbus
            fontconfig
            libxkbcommon
            wayland
            vulkan-loader
            libx11
            libxcursor
            libxi
            libxrandr
            libglvnd
          ]
        );
    in
    (flake-utils.lib.eachSystem systems (
      system:
      let
        pkgs = import nixpkgs { inherit system; };
        workspaceSrc = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [
            ./Cargo.toml
            ./Cargo.lock
            ./crates
            ./vendor
          ];
        };
      in
      {
        packages = {
          rakuten-rs = pkgs.rustPlatform.buildRustPackage {
            pname = "rakuten-rs";
            inherit version;
            src = workspaceSrc;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [
              "-p"
              "rakuten-rs"
            ];
            cargoTestFlags = [
              "-p"
              "rakuten-drive"
              "-p"
              "rakuten-rs"
            ];
            meta = {
              description = "CLI for downloading Rakuten Drive share links";
              license = with lib.licenses; [
                mit
                asl20
              ];
              mainProgram = "rakuten-rs";
            };
          };

          rakuten-ui = pkgs.rustPlatform.buildRustPackage {
            pname = "rakuten-ui";
            inherit version;
            src = workspaceSrc;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [
              "-p"
              "rakuten-ui"
            ];
            cargoTestFlags = [
              "-p"
              "rakuten-ui"
            ];
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.makeWrapper
              pkgs.python3
            ]
            ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.copyDesktopItems ];
            buildInputs = lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.fontconfig ];

            desktopItems = lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              (pkgs.makeDesktopItem {
                name = "rakuten-ui";
                desktopName = "Rakuten RS";
                genericName = "Share-link downloader";
                comment = "Download Rakuten Drive share links directly to disk";
                exec = "rakuten-ui %U";
                icon = ./crates/rakuten-ui/assets/rakuten-ui.svg;
                categories = [
                  "Network"
                  "FileTransfer"
                ];
                keywords = [
                  "rakuten"
                  "drive"
                  "download"
                  "share"
                ];
                startupNotify = true;
                startupWMClass = "rakuten-ui";
              })
            ];

            postInstall = lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
              wrapProgram $out/bin/rakuten-ui \
                --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath (guiLibs pkgs)} \
                --suffix PATH : ${lib.makeBinPath [ pkgs.xdg-utils ]}

              install -D -m 644 ./crates/rakuten-ui/assets/rakuten-ui.svg \
                $out/share/icons/hicolor/scalable/apps/rakuten-ui.svg
            '';

            meta = {
              description = "Minimal cross-platform desktop UI for rakuten-rs on Dioxus Native";
              license = with lib.licenses; [
                mit
                asl20
              ];
              mainProgram = "rakuten-ui";
            };
          };

          rakuten-mcp = pkgs.rustPlatform.buildRustPackage {
            pname = "rakuten-mcp";
            inherit version;
            src = workspaceSrc;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [
              "-p"
              "rakuten-mcp"
            ];
            cargoTestFlags = [
              "-p"
              "rakuten-mcp"
            ];
            meta = {
              description = "MCP server (stdio) for downloading Rakuten Drive share links";
              license = with lib.licenses; [
                mit
                asl20
              ];
              mainProgram = "rakuten-mcp";
            };
          };

          default = self.packages.${system}.rakuten-rs;
        };

        apps = {
          rakuten-rs = {
            type = "app";
            program = "${self.packages.${system}.rakuten-rs}/bin/rakuten-rs";
          };
          rakuten-ui = {
            type = "app";
            program = "${self.packages.${system}.rakuten-ui}/bin/rakuten-ui";
          };
          rakuten-mcp = {
            type = "app";
            program = "${self.packages.${system}.rakuten-mcp}/bin/rakuten-mcp";
          };
          default = self.apps.${system}.rakuten-rs;
        };

        checks = {
          rakuten-module = import ./nix/module-check.nix { inherit pkgs; };
        };

        devShells.default = pkgs.mkShell {
          packages =
            (with pkgs; [
              rustc
              cargo
              rustfmt
              clippy
              rust-analyzer
              # Linker / C toolchain + python3 (required by stylo's build script).
              clang
              stdenv.cc
              pkg-config
              python3
            ])
            ++ guiLibs pkgs;

          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";

          shellHook = ''
            ${lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''export LD_LIBRARY_PATH="${lib.makeLibraryPath (guiLibs pkgs)}:''${LD_LIBRARY_PATH:-}"''}
          '';
        };
      }
    ))
    // {
      nixosModules.rakuten =
        { pkgs, ... }:
        {
          imports = [ ./nix/rakuten-nixos.nix ];
          _module.args.rakutenPackages =
            self.packages.${pkgs.stdenv.hostPlatform.system}
              or (throw "rakuten-rs builds no packages for ${pkgs.stdenv.hostPlatform.system}");
        };
      nixosModules.default = self.nixosModules.rakuten;

      homeManagerModules.rakuten =
        { pkgs, ... }:
        {
          imports = [ ./nix/rakuten-home-manager.nix ];
          _module.args.rakutenPackages =
            self.packages.${pkgs.stdenv.hostPlatform.system}
              or (throw "rakuten-rs builds no packages for ${pkgs.stdenv.hostPlatform.system}");
        };
      homeManagerModules.default = self.homeManagerModules.rakuten;
    };
}
