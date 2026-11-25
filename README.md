# porch-chat

Puck's household front door: a standalone terminal client for the loopback
App Server (`ws://127.0.0.1:4610`). Plan of record: [DESIGN.md](DESIGN.md).

## Run

```sh
nix run /srv/goodfellow/repos/porch-gpui   # launch, from any account
nix profile add /srv/goodfellow/repos/porch-gpui   # put porch-chat on your PATH
porch-chat              # the installed break-glass binary (~/.local/bin)
porch-chat --probe      # read-only wire check; prints shapes, never content
```

Settings come from `~/.config/puck-chat/env` (`PUCK_APP_URL`,
`PUCK_TOKEN_FILE`, `PUCK_CHAT_AGENT_ID`, `PUCK_PORCH_CONVERSATION_ID`).
Tool approvals are automatic (DESIGN.md). Optional: `PORCH_CHAT_PERMISSION_MODE`
(`acceptEdits`, `standard`, `strict`) opts in to a stricter session, in which
tool-approval requests that reach the client are denied.

The flake is how this repo is packaged and launched. Its launcher runs as the
`puck` account (sudo asks from any other), which owns the settings and token.

Keys: `Enter` send · `Alt-Enter`/`Ctrl-J` newline · `Esc` stop the reply · `Tab` threads/composer ·
`Ctrl-N` new thread (first message creates it) · `Ctrl-O` load older ·
sidebar `r` rename, `a` archive · `PgUp`/`PgDn` scroll · `Ctrl-R` reconnect ·
`Ctrl-C` quit.

## Install and roll back

```sh
nix run .#install                 # static musl build -> ~/.local/bin/porch-chat
nix run .#install -- --rollback   # one-command rollback to porch-chat.bak
```

- Installing keeps the previous binary as `~/.local/bin/porch-chat.bak`.
- Re-installing the same build is a no-op (the rollback copy is left alone).
- `--rollback` swaps the two, so running it again undoes the rollback.
- Without nix: `scripts/install.sh --from PATH` / `scripts/install.sh --rollback`.
- `PORCH_CHAT_BIN_DIR` overrides the destination.

The installed binary is static (no dynamic dependencies) and needs nothing but
the App Server: it works with `puck-chat.service` stopped.

## Develop

```sh
nix develop          # cargo, rustc, clippy, rust-analyzer
cargo test
porch-chat --spike-turn [--message TEXT]   # one live turn in a throwaway thread,
                                           # created via Ctrl-N + Enter, then archived
```
