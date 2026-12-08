# stoop-chat

Puck's household front door: a standalone terminal client for the loopback
App Server (`ws://127.0.0.1:4610`). Plan of record: [DESIGN.md](DESIGN.md).

## Run

```sh
nix run /srv/goodfellow/repos/stoop   # launch, from any account
nix profile add /srv/goodfellow/repos/stoop   # put stoop-chat on your PATH
stoop-chat              # the installed break-glass binary (~/.local/bin)
stoop-chat --probe      # read-only wire check; prints shapes, never content
```

Settings come from a profile in `~/.config/stoop/`. Each profile is a
`<name>.env` file there, in the same format as the old env file
(`PUCK_APP_URL`, `PUCK_TOKEN_FILE`, `PUCK_CHAT_AGENT_ID`,
`PUCK_PORCH_CONVERSATION_ID`, and optionally `STOOP_CHAT_STATE` /
`STOOP_CHAT_REGISTRY`; without those two, state and registry are
per-profile under `~/.local/state/stoop-chat/<name>/` and
`~/.config/stoop-chat/<name>/`). Select one at launch:

```sh
stoop-chat --profile slork     # or STOOP_PROFILE=slork
stoop-chat --list-profiles     # names, agent ids, and the default
```

`~/.config/stoop/config` may set `DEFAULT_PROFILE=<name>`; with no
profile selected at all, the legacy `~/.config/puck-chat/env` is read,
exactly as before. `--token-file <path>` overrides `PUCK_TOKEN_FILE`
for that run, so a caller can always supply the token path itself.
`--env-file <path>` overrides the env file path for that run (beats
`STOOP_CHAT_ENV_FILE`, then the profile/default above). `--agent-id
<id>` binds a different agent than the env file's `PUCK_CHAT_AGENT_ID`,
so one shared env file can serve several residents. `stoop-chat --help`
lists every flag.
Tool approvals are automatic (DESIGN.md). Optional: `STOOP_CHAT_PERMISSION_MODE`
(`acceptEdits`, `standard`, `strict`) opts in to a stricter session, in which
tool-approval requests that reach the client are denied.

The flake is how this repo is packaged and launched. There is no
launcher and no account hop: the binary runs as whoever invokes it and
reads that user's own profiles and token files.

Keys: `Enter` send · `Shift-Enter` newline (`Ctrl-J` where the terminal lacks the kitty keyboard protocol) · `Esc` stop the reply · `Tab` threads/composer ·
`Ctrl-N` new thread (first message creates it) · `Ctrl-O` load older · `Ctrl-B` sidebar ·
sidebar `r` rename, `a` archive · `PgUp`/`PgDn` scroll · `Ctrl-R` reconnect ·
`Ctrl-C` quit.

## Install and roll back

```sh
nix run .#install                 # static musl build -> ~/.local/bin/stoop-chat
nix run .#install -- --rollback   # one-command rollback to stoop-chat.bak
```

- Installing keeps the previous binary as `~/.local/bin/stoop-chat.bak`.
- Re-installing the same build is a no-op (the rollback copy is left alone).
- `--rollback` swaps the two, so running it again undoes the rollback.
- `STOOP_CHAT_BIN_DIR` overrides the destination.

The installed binary is static (no dynamic dependencies) and needs nothing but
the App Server: it works with `puck-chat.service` stopped.

## Develop

```sh
nix develop          # cargo, rustc, clippy, rust-analyzer
cargo test
stoop-chat --spike-turn [--message TEXT]   # one live turn in a throwaway thread,
                                           # created via Ctrl-N + Enter, then archived
```
