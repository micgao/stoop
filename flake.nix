{
  description = "stoop-chat: Puck's household front door (standalone Rust TUI over the loopback App Server)";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      mkStoopChat = pkgs: pkgs.rustPlatform.buildRustPackage {
        pname = "stoop-chat";
        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
        src = pkgs.lib.cleanSource ./.;
        cargoLock.lockFile = ./Cargo.lock;
        meta = {
          description = "Standalone household terminal client for Puck";
          mainProgram = "stoop-chat";
        };
      };
      # The GPUI front-end: same crate, the `gpui-ui` feature, binary
      # stoop-gpui. Native set is the verified gpui-porch set (porch
      # flake.nix); GPUI dlopens several of these at runtime, so the
      # wrapper puts them on LD_LIBRARY_PATH.
      gpuiLibs = pkgs: with pkgs; [
        libxkbcommon wayland fontconfig freetype openssl alsa-lib
        libxcb libx11 vulkan-loader zlib zstd bzip2 expat brotli
        libxau libxdmcp
      ];
      mkStoopGpui = pkgs: pkgs.rustPlatform.buildRustPackage {
        pname = "stoop-gpui";
        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
        src = pkgs.lib.cleanSource ./.;
        cargoLock.lockFile = ./Cargo.lock;
        buildFeatures = [ "gpui-ui" ];
        cargoBuildFlags = [ "--bin" "stoop-gpui" ];
        nativeBuildInputs = with pkgs; [ pkg-config cmake makeWrapper ];
        buildInputs = gpuiLibs pkgs;
        postFixup = ''
          wrapProgram $out/bin/stoop-gpui \
            --set LD_LIBRARY_PATH "${pkgs.lib.makeLibraryPath (gpuiLibs pkgs)}"
        '';
        meta = {
          description = "Standalone household chat client for Puck (GPUI)";
          mainProgram = "stoop-gpui";
        };
      };
    in
    {
      packages = forAll (pkgs: rec {
        stoop-chat = mkStoopChat pkgs;
        stoop-gpui = mkStoopGpui pkgs;
        # Break-glass binary: static musl (x86_64-unknown-linux-musl on
        # x86_64), no dynamic dependencies. The musl toolchain is nixpkgs
        # pkgsStatic (substituted from the binary cache, not built).
        stoop-chat-static = mkStoopChat pkgs.pkgsStatic;
        # No launcher: the binary reads its own profile from
        # ~/.config/stoop (see README), so the raw package is what runs.
        default = stoop-chat;
      });

      # `nix run` builds and launches the TUI. It reads the selected
      # profile in ~/.config/stoop, or ~/.config/puck-chat/env with no profile.
      apps = forAll (pkgs: rec {
        stoop-chat = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.stoop-chat}/bin/stoop-chat";
        };
        # `nix run .#install` installs the static build to
        # ${STOOP_CHAT_BIN_DIR:-~/.local/bin}/stoop-chat, keeping the previous
        # binary as stoop-chat.bak. Installing the same build twice changes
        # nothing (the .bak is not overwritten with an identical copy).
        # `nix run .#install -- --rollback` swaps stoop-chat <-> stoop-chat.bak,
        # so running it again undoes the rollback.
        install = let
          static = "${self.packages.${pkgs.stdenv.hostPlatform.system}.stoop-chat-static}/bin/stoop-chat";
          cu = "${pkgs.coreutils}/bin";
          cmp = "${pkgs.diffutils}/bin/cmp";
        in {
          type = "app";
          program = toString (pkgs.writeShellScript "stoop-chat-install" ''
            set -euo pipefail

            dir="''${STOOP_CHAT_BIN_DIR:-$HOME/.local/bin}"
            dest="$dir/stoop-chat"
            bak="$dir/stoop-chat.bak"
            mode=install

            while [ $# -gt 0 ]; do
              case "$1" in
                --rollback) mode=rollback; shift ;;
                -h|--help)
                  echo 'usage: nix run .#install [-- --rollback]'
                  echo '  installs the static stoop-chat to ''${STOOP_CHAT_BIN_DIR:-~/.local/bin}, keeping the'
                  echo '  previous build as stoop-chat.bak; --rollback swaps the two.'
                  exit 0 ;;
                *) echo "install: unknown argument: $1" >&2; exit 2 ;;
              esac
            done

            ${cu}/mkdir -p "$dir"

            if [ "$mode" = rollback ]; then
              if [ ! -f "$bak" ]; then
                echo "rollback: no $bak to roll back to" >&2
                exit 1
              fi
              # Swap, so a rollback can itself be undone with another --rollback.
              tmp="$dir/.stoop-chat.swap.$$"
              ${cu}/cp -p "$bak" "$tmp"
              if [ -f "$dest" ]; then ${cu}/cp -p "$dest" "$bak"; fi
              ${cu}/mv -f "$tmp" "$dest"
              ${cu}/chmod 0755 "$dest"
              echo "rolled back: $dest <- previous build (the replaced one is now $bak)"
              exit 0
            fi

            if [ -f "$dest" ] && ${cmp} -s ${static} "$dest"; then
              if [ -f "$bak" ]; then note="rollback copy kept"; else note="no rollback copy"; fi
              echo "up to date: $dest (unchanged; $note)"
              exit 0
            fi

            if [ -f "$dest" ]; then
              ${cu}/cp -p "$dest" "$bak"
              echo "previous build kept as $bak"
            fi
            tmp="$dir/.stoop-chat.new.$$"
            ${cu}/cp ${static} "$tmp"
            ${cu}/chmod 0755 "$tmp"
            ${cu}/mv -f "$tmp" "$dest"   # atomic replace on the same filesystem
            echo "installed: $dest"
            case ":$PATH:" in
              *":$dir:"*) ;;
              *) echo "note: $dir is not on PATH in this shell" ;;
            esac
          '');
        };
        default = stoop-chat;
      });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [ cargo rustc rustfmt clippy rust-analyzer ];
        };
      });
    };
}
