# Re-pointing porch to /persist/puck (2026-11-26)

## Inventory (grep for /home/puck and other stale home paths)
- porch-gpui code: no /home/puck. Paths already come from $HOME (`~/.config/puck-chat/env`, `~/.config/porch-chat/registry.json`, `~/.local/state/porch-chat/state.json`), PORCH_CHAT_ENV_FILE, and env-file keys. One stale non-home literal: `src/config.rs:119`, the registry migration seed `/srv/goodfellow/repos/puck-chat/.data/puck-chat-state.json`, which no longer exists. Harmless, because a missing registry loads empty and the pin comes from PUCK_PORCH_CONVERSATION_ID. Left as is.
- porch: no /home/puck. `experiments/gpui-porch` reads XDG_CONFIG_HOME/HOME. The `/home/micgao` mentions are dated notes in RESULTS.md.
- nixcfg-puck-client-wt (nova/puck-client-env, fb3d5ec): code is already derived from `config.users.users.puck.home`. The only /home/puck mentions are dated docs and reports. The generated env evaluates to `PUCK_TOKEN_FILE=/persist/puck/.config/letta-app-server/token`.
- Outside the repos (live state, the real culprit): `/persist/puck/.config/puck-chat/env` still says `PUCK_TOKEN_FILE=/home/puck/.config/letta-app-server/token`. It only works because the old tree still exists.

## Changes
- porch-gpui f278c33: launch errors now name the env file and the token path, plus the OS cause. Before, a stale path showed only as "token file is unreadable". The token is still never printed, and a new test checks that.
- porch: none needed.
- nixcfg-puck-client-wt: none needed (fb3d5ec already does it).

## Build and test
- porch-gpui: `cargo test` 37/37 passed; `nix build .#porch-chat-static` OK.
- porch: experiments/gpui-porch `cargo test` 46 passed, 1 ignored. It was run through a copy of the flake, because nix refuses the muse-owned git repo.
- nixcfg worktree: XDDD toplevel builds (`nix build path:.#...toplevel`); the generated env content is correct.
- Live probe: `porch-chat --probe` gets HTTP 401. This happens with the env pointed at /persist/puck, with puck's own env, and with the pre-change binary. The letta-server journal shows "invalid websocket bearer token" for every client since the 2026-11-25 19:33 boot.

## Needs Michael's hand
1. Restart the App Server: `sudo systemctl restart letta-server`. Likely cause (inferred, not proven): at the 19:33 boot the token file was missing from /persist/puck, so ExecStartPre minted a new one and the server cached its hash. The rsync then restored the Nov 20 token, so the file and the server disagree. Then run `porch-chat --probe` to confirm.
2. Switch nova/puck-client-env (review and merge to nixcfg main yourself). Today the token is 600 puck:puck with no micgao ACL, so micgao cannot read it. The switch makes it 640 group goodfellow and links the generated env into micgao's `~/.config/puck-chat/env`.
3. Optional, Puck's own file: change PUCK_TOKEN_FILE in `/persist/puck/.config/puck-chat/env` to /persist/puck. It was out of scope here.

## Update 2026-11-27
- `/persist/puck/.config/puck-chat/env` was re-pointed at 2026-11-26 00:40 and now says `PUCK_TOKEN_FILE=/persist/puck/.config/letta-app-server/token`. Only `env.bak-20261122` and `env.bak-20261126-repoint` keep the `/home/puck` value.
- `/home/puck` is gone (removed by 2026-11-26), so "only works because the old tree still exists" no longer applies, and no `rmdir` is pending.
