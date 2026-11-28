{
  description = "porch-chat: Puck's household front door (standalone Rust TUI over the loopback App Server)";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      mkPorchChat = pkgs: pkgs.rustPlatform.buildRustPackage {
        pname = "porch-chat";
        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
        src = pkgs.lib.cleanSource ./.;
        cargoLock.lockFile = ./Cargo.lock;
        meta = {
          description = "Standalone household terminal client for Puck";
          mainProgram = "porch-chat";
        };
      };
    in
    {
      packages = forAll (pkgs: rec {
        porch-chat = mkPorchChat pkgs;
        # Break-glass binary: static musl (x86_64-unknown-linux-musl on
        # x86_64), no dynamic dependencies. The musl toolchain is nixpkgs
        # pkgsStatic (substituted from the binary cache, not built).
        porch-chat-static = mkPorchChat pkgs.pkgsStatic;
        # What people run. The settings, token and state belong to the puck
        # account, so anyone else is re-executed as puck (sudo asks as usual) —
        # the same hop as the house's puck-letta. sudo drops PORCH_CHAT_*.
        launcher = pkgs.writeShellScriptBin "porch-chat" ''
          set -euo pipefail
          if [ "$(id -un)" != puck ]; then
            cd / 2>/dev/null || true
            exec sudo -u puck -H -- ${porch-chat}/bin/porch-chat "$@"
          fi
          exec ${porch-chat}/bin/porch-chat "$@"
        '';
        default = launcher;
      });

      # `nix run` builds and launches the TUI. It reads ~/.config/puck-chat/env
      # (PUCK_APP_URL, PUCK_TOKEN_FILE, PUCK_CHAT_AGENT_ID, PUCK_PORCH_CONVERSATION_ID).
      apps = forAll (pkgs: rec {
        porch-chat = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.launcher}/bin/porch-chat";
        };
        # `nix run .#install` installs the static build to
        # ${PORCH_CHAT_BIN_DIR:-~/.local/bin}/porch-chat, keeping the previous
        # binary as porch-chat.bak. Installing the same build twice changes
        # nothing (the .bak is not overwritten with an identical copy).
        # `nix run .#install -- --rollback` swaps porch-chat <-> porch-chat.bak,
        # so running it again undoes the rollback.
        install = let
          static = "${self.packages.${pkgs.stdenv.hostPlatform.system}.porch-chat-static}/bin/porch-chat";
          cu = "${pkgs.coreutils}/bin";
          cmp = "${pkgs.diffutils}/bin/cmp";
        in {
          type = "app";
          program = toString (pkgs.writeShellScript "porch-chat-install" ''
            set -euo pipefail

            dir="''${PORCH_CHAT_BIN_DIR:-$HOME/.local/bin}"
            dest="$dir/porch-chat"
            bak="$dir/porch-chat.bak"
            mode=install

            while [ $# -gt 0 ]; do
              case "$1" in
                --rollback) mode=rollback; shift ;;
                -h|--help)
                  echo 'usage: nix run .#install [-- --rollback]'
                  echo '  installs the static porch-chat to ''${PORCH_CHAT_BIN_DIR:-~/.local/bin}, keeping the'
                  echo '  previous build as porch-chat.bak; --rollback swaps the two.'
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
              tmp="$dir/.porch-chat.swap.$$"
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
            tmp="$dir/.porch-chat.new.$$"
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
        default = porch-chat;
      });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [ cargo rustc rustfmt clippy rust-analyzer ];
        };
      });
    };
}
