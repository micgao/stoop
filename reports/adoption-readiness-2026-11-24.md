# porch-chat adoption readiness: audit (Claude), 2026-11-24

Branch `audit/readiness`, from fe11463. Targeting (named check 3) belongs to
Codex and was not audited or tested here.

**Verdict:** the build at de0fa9e was not safe as a daily chair. It could send
pasted text one line at a time, start a stray thread at launch, lose a draft on a
failed send, and offered no way to stop a reply. Those are fixed on this branch. Adoption still needs the targeting
work and cross-review of this branch. O1 needs one command from Michael; O3 and
O4 are a server limit.

## Named checks

| # | Check | Result |
| --- | --- | --- |
| 1 | `nix run . -- --probe` | Pass, exit 0, on this branch (37 s including build). The installed binary's `--probe` also passes (0.8 s). |
| 2 | Real message, real streamed reply | Pass. `--spike-turn` with the installed de0fa9e-era binary (multi-step, tools; local-conv-405) and with this branch's static build (local-conv-412). Create, open, send, stream, load older, rename and archive all succeeded. |
| 3 | Targeting semantics | **Not run.** Codex. |
| 4 | Full suite | Pass: 53 passed, 0 failed, 3 ignored (2 live, 1 timing). Baseline was 36. Both live tests pass when run explicitly. clippy is not on the `scripts/env.sh` toolchain and was not run. |
| 5 | Install and rollback | Pass: install, no-op reinstall, rollback and rollback-undo, checked by hash, **in a scratch `PORCH_CHAT_BIN_DIR`**. `~/.local/bin` was deliberately not changed; it still holds 6f0953e6. |

## Findings fixed

"Reproduced" means a test failed on the original code or the behavior was
observed. "By reading" means no failing run was made on the original code.

| # | Sev | Finding | Fix | Evidence |
| --- | --- | --- | --- | --- |
| F1 | High (latent) | Ctrl-R closed the old socket before opening the new one. The server cancels a turn when its last subscriber closes (`cleanupListenerConnection`, deployed 0.34.70 `letta.js:454259`). The stored reply was truncated. In the original app the keypress was refused mid-reply, so this was latent in `Worker::open`; allowing Ctrl-R mid-reply (F6) without this fix would have exposed it. | Make before break in `Worker::open`; lease carried over. | Live: before, 2 of 2 runs cut off (24 and 35 chars of reply), plus a first run also lost. After, 2 of 2 complete, to "400 DONE-AUDIT". `live_reconnect_mid_stream_keeps_the_turn`. |
| F2 | Critical | No bracketed paste: each pasted newline was Enter, so a multi-line paste sent its first line. | Bracketed paste; paste never submits. | Reproduced at key level; checked in a pty; `paste_never_submits`. |
| F3 | Critical | Enter before the catalog arrived, or after it failed, created a new thread. "No thread yet" and "new-thread mode" were the same state. | Explicit new-thread mode. | Reproduced, 2 tests. |
| F4 | High | After reopening a thread with a turn running, the app allowed a second send, and the part streamed before the reopen was missing. | Sends gated on loop status; history is reloaded when the turn ends. | By reading; `reconnect_mid_turn_blocks_send_then_reloads`. |
| F5 | High | Failed send lost the draft and left an unsent row in the transcript. | Draft restored, row removed, socket dropped unflushed. | Reproduced. |
| F6 | High | No way to stop a reply; a turn whose end never arrived could only be escaped by quitting. | Esc sends `abort_message` (SDK `AppServerClient.abort`); Ctrl-R works mid-turn. | Live: abort settled as interrupted in under 1 s and the next send worked. Unit test. |
| F7 | High | State: a corrupt file was silently replaced, and two instances overwrote each other's created-thread list, so threads left the sidebar. | Corrupt file set aside; locked save with union. | By reading; 2 tests. |
| F8 | High | Composer had no caret or cursor keys, and drafts past 6 lines were typed off-screen. | Caret, editing keys, scrolling. | Reproduced for visibility; tests. |
| F9 | Medium | All leading spaces were dropped by `wrap()`, and tabs vanished, so indented code was flattened. | Indent kept, tabs expanded. | Reproduced (tab expanded, indent still eaten); `tabs_keep_indentation`. |
| F10 | Medium | New output moved the view while scrolled back. | View anchored. | Reproduced. |
| F11 | Medium | Redraw at 20 Hz when idle, scanning full tool results each frame. | Draw on change; preview bounded to 4 KB. | Synthetic 1,000-row thread: 383 to 56 ms per frame. Idle on the real pin: 20 to 0 CPU ticks per 5 s. |
| F12 | Medium | A server that accepts but never answers wedged the worker, and quit waited on it. | 10 s connect/handshake/write timeouts; quit waits at most 2 s. | By reading; `silent_server_times_out` (handshake only). |
| F13 | Medium | Ctrl-C quit at once, losing a draft, and (see O3) stopping a running reply. | Asks twice in those cases. | Test; pty. |
| F14 | Low | Text typed while a first-send thread was being created was cleared on send. | Cleared only if unchanged. | By reading; test. |
| F15 | Low | Worker panic left a live-looking UI that dropped everything. | UI exits with an error. | By reading; not tested. |
| F16 | Low | `PORCH_CHAT_PERMISSION_MODE` was read from the process only, not the env file. | Read like other settings; see Rulings for the new default. | By reading; live for the process variable. |

## Open items

- **O1. Launcher: ruled, done in the flake; one step for Michael.** See Rulings.
- **O2. Approval policy: ruled, done.** See Rulings.
- **O3. An unexpected socket loss, or quitting mid-reply, still stops the
  reply.** That is server behavior when no other connection is subscribed.
  Partial text is kept. After the loss, reconnect is manual (Ctrl-R). A standby
  second subscriber could cover a socket loss; not built.
- **O4. The brief's item "disconnect mid-stream without losing a turn"** is
  therefore met for a client reconnect (F1), not for a true disconnect.

## Rulings (Michael, 2026-11-24 20:56 and 21:56 EST)

**Approval: automatic by default.** With `PORCH_CHAT_PERMISSION_MODE` unset,
sessions start `mode: "unrestricted"` and delivered approvals are allowed, per
DESIGN.md. `acceptEdits`, `standard` and `strict` are the opt-in stricter modes;
delivered approvals are then denied. An unrecognized value stops at startup, so a
typo in a strict mode cannot become unrestricted. `AskUserQuestion` and
`ExitPlanMode` are still denied. Live: default ran Bash (local-conv-413); `strict`
delivered `can_use_tool` and the client denied it (local-conv-414). Consequence,
by reading the server source (0.34.45 checkout): the mode is kept per conversation
and marked explicitly chosen, so opening a thread here sets it for other clients.
`LETTA_AUTO_APPROVE_TOOLS` is untouched.

**Packaging: house rule.** Every repo gets a `flake.nix` at its root the moment it
is created, and that flake is how it is packaged and launched. No nixcfg wrapper
was added. The flake's default package is now a launcher that re-runs the binary
as puck (which owns the env file and token) through `sudo -u puck -H`, the same
hop `puck-letta` makes. `.#install` hops too, unless `PORCH_CHAT_BIN_DIR` is set.
sudo normally drops `PORCH_CHAT_*` variables set by another account.

- Launch: `nix run /srv/goodfellow/repos/porch-gpui`
- On PATH: `nix profile add /srv/goodfellow/repos/porch-gpui`
- **Needed once, as micgao** (unless already set; I cannot read that config):
  `git config --global --add safe.directory /srv/goodfellow/repos/porch-gpui`.
  Nix refuses a git flake owned by another account. Verified in the mirror case
  (puck reading a micgao-owned repo): it fails, an exact entry fixes it, and the
  `/srv/goodfellow/repos/*` glob does not, although git accepts it.
- Checked as puck: `nix run . -- --probe`, and `nix profile add` to a scratch
  profile. Checked with stand-in `id` and `sudo`: both hops build the intended
  command. **Not checked:** a real launch from Michael's account.
- `nix run` on the checkout builds whatever is checked out, including uncommitted
  edits. `git+file:///srv/goodfellow/repos/porch-gpui?ref=master` pins master.

## Incidents during this work

1. My first worktree had been removed while I was idle (by what, I do not know).
   A script whose `cd` failed then ran in the main checkout, on Codex's
   uncommitted `feature/targeting` work, and changed `src/approval.rs` and
   `src/main.rs`. I reversed only my own hunks by exact text; Codex's three
   modified files remained and `cargo check` passed. **Codex should confirm
   `src/main.rs`**, and discard anything read or built there around 20:57 EST.
   A stray `repos/e7.pl` was also removed.
2. A cleanup glob of mine would have deleted `/tmp/porch-audit-review.SyQGxN`,
   which is not mine. A safety check blocked it and nothing was deleted.

## Cleanup status

- Worktrees: both of mine are gone.
- Branch: `audit/readiness` is kept until merged, then
  `git branch -d audit/readiness`.
- `/tmp`: my test directories are removed, by their process ids. Tests now write
  under `target/`. Logs and undo backups remain in my session scratchpad.
- `~/.local/bin` and `~/.local/state/porch-chat` are unchanged. Throwaway threads
  are archived, not deleted.

## Harder than the CLI (reported, not built)

Cannot switch threads or queue a message while a reply runs (switching would
stop it, per O3); no input history recall; no markdown rendering; tool results
show one line; no slash commands; interactive questions (`AskUserQuestion`) are
excluded; no mouse scroll. The sidebar disappears below 70 columns, as before.
Esc stops only replies this client started, so a scheduled turn cannot be
cancelled by accident from here.

## Uncertain

- Another surface's turn in the same thread while ours is queued: its
  `stop_reason` may settle our turn early. By reading; not tested. Gating (F4)
  makes it less likely.
- `pending_create` is still last-writer-wins across two instances.
- Only the first call or result is read from a frame that carries several tool
  calls. The SDK has the same rule; whether this server sends several is unknown.
- F4's in-place reload was tested with simulated events, and its wire sequence
  was seen live, but the full App was not driven through a live reconnect.
- Resize and terminal restore under SIGHUP or
  SIGTERM was not tested. Nothing was tested in Michael's own terminal.
- Frame cost was measured on synthetic data; very large threads (56 ms in that
  worst case) may still feel slow while streaming.

## Reviewer notes

- Merge overlap with `feature/targeting` is likely in `state.rs` (load, save) and
  `app.rs` (`on_event` Catalog/Opened, `open`). Save now unions
  `created_conversation_ids` only; `last_conversation_id` is still last writer.
- Throwaway threads local-conv-405 to local-conv-414 were created and archived.
  All runs used a scratch `PORCH_CHAT_STATE`; `~/.local/state/porch-chat` is
  unchanged. Two TUI launches opened the pin without sending.
- Live tests: `PORCH_CHAT_STATE=/tmp/x/state.json cargo test live_ -- --ignored
  --nocapture --test-threads=1`.
