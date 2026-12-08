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

Settings come from a profile in `~/.config/porch/`. Each profile is a
`<name>.env` file there, in the same format as the old env file
(`PUCK_APP_URL`, `PUCK_TOKEN_FILE`, `PUCK_CHAT_AGENT_ID`,
`PUCK_PORCH_CONVERSATION_ID`, and optionally `PORCH_CHAT_STATE` /
`PORCH_CHAT_REGISTRY`; without those two, state and registry are
per-profile under `~/.local/state/porch-chat/<name>/` and
`~/.config/porch-chat/<name>/`). Select one at launch:

```sh
porch-chat --profile slork     # or PORCH_PROFILE=slork
porch-chat --list-profiles     # names, agent ids, and the default
```

`~/.config/porch/config` may set `DEFAULT_PROFILE=<name>`; with no
profile selected at all, the legacy `~/.config/puck-chat/env` is read,
exactly as before. `--token-file <path>` overrides `PUCK_TOKEN_FILE`
for that run, so a caller can always supply the token path itself.
`--env-file <path>` overrides the env file path for that run (beats
`PORCH_CHAT_ENV_FILE`, then the profile/default above). `--agent-id
<id>` binds a different agent than the env file's `PUCK_CHAT_AGENT_ID`,
so one shared env file can serve several residents. `porch-chat --help`
lists every flag.
Tool approvals are automatic (DESIGN.md). Optional: `PORCH_CHAT_PERMISSION_MODE`
(`acceptEdits`, `standard`, `strict`) opts in to a stricter session, in which
tool-approval requests that reach the client are denied.

The flake is how this repo is packaged and launched. There is no
launcher and no account hop: the binary runs as whoever invokes it and
reads that user's own profiles and token files.

Keys: `Enter` send · `Shift-Enter` newline (`Ctrl-J` where the terminal lacks the kitty keyboard protocol) · `Esc` stop the reply · `Tab` threads/composer ·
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
