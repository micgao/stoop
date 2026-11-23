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
        default = porch-chat;
      });

      # `nix run` builds and launches the TUI. It reads ~/.config/puck-chat/env
      # (PUCK_APP_URL, PUCK_TOKEN_FILE, PUCK_CHAT_AGENT_ID, PUCK_PORCH_CONVERSATION_ID).
      apps = forAll (pkgs: rec {
        porch-chat = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.porch-chat}/bin/porch-chat";
        };
        # `nix run .#install` installs the static build to ~/.local/bin with a
        # rollback copy (porch-chat.bak); `nix run .#install -- --rollback`
        # swaps back. Same logic as scripts/install.sh, binary baked in.
        install = {
          type = "app";
          program = toString (pkgs.writeShellScript "porch-chat-install" ''
            set -euo pipefail
            for a in "$@"; do
              if [ "$a" = "--rollback" ]; then exec ${pkgs.bash}/bin/bash ${./scripts/install.sh} "$@"; fi
            done
            exec ${pkgs.bash}/bin/bash ${./scripts/install.sh} --from ${self.packages.${pkgs.stdenv.hostPlatform.system}.porch-chat-static}/bin/porch-chat "$@"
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
