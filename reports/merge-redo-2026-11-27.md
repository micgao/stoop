# Merge redo, 2026-11-27

## Context

Master tip `17687e7` was a botched merge of `feature/targeting` (`ba92022`) into
master: conflict markers were literally committed in README.md, flake.nix,
src/app.rs, src/main.rs and src/worker.rs, and the tree mixed both sides
inconsistently. The merge was discarded (`git reset --hard e1a2a42`, the
pre-merge master) and redone from scratch: `git merge ba92022`, all conflicts
resolved by hand. The bad merge survives in the reflog and on the original
clone at /srv; nothing was pushed (no remote).

- Master side (`fe11463..e1a2a42`): catalog paging (`5195339` — thread list
  pages `conversation_list` with `after`, shows every unarchived conversation
  of the bound agent, merges registry members, remembers `listed` ids),
  composer wrap + Shift-Enter/Ctrl-J key work (`af5eb8d`, `a7abaa6`), clap CLI
  with `--env-file`/`--agent-id` (`0182b4d`), flake-only install
  (`6fb7839` — `scripts/` deleted, install app self-contained with
  `--rollback`).
- Targeting side (`fe11463..ba92022`): reconnect resilience — live sockets
  serviced through reconnect (`8a4ffca`, `while_servicing_live`,
  `TurnHandoff`, lease/ownership carried across reconnects, `open_failed`
  with `kept`), turn-handoff preservation when a reconnect loses the old
  socket (`ba92022`), cursor-aware composer editing (arrows, Home/End,
  Ctrl-A/E/U/W, bracketed paste), auto-approve by default
  (`approval::session_mode`), `new_thread_mode` state.

## What conflicted and how it was reconciled

### README.md
- Kept master's `--token-file` / `--env-file` / `--agent-id` flag paragraphs.
- Kept targeting's approval paragraph ("tool approvals are automatic …
  `PORCH_CHAT_PERMISSION_MODE` opts in to a stricter session") — it describes
  the merged `approval.rs`, which supersedes master's older
  "unset = no mode sent" wording.
- Kept targeting's Run block (`nix run /srv/...`, `nix profile add`) and its
  flake-launcher paragraph — the launcher package merged in from the targeting
  side, so it is current.
- Keys line: master's `Shift-Enter` newline (`Ctrl-J` fallback) plus
  targeting's `Esc` stop the reply; `Alt-Enter` dropped (master unbound it).
- Kept master's Install section (no `scripts/install.sh` bullet).

### flake.nix
The only conflict was the install app's script body. HEAD (master) wins: the
self-contained script with argument parsing, `--rollback` swap and
no-op reinstall; the targeting side still delegated to the deleted
`scripts/install.sh`, so its hunk could not be kept. Targeting's launcher
package and the `porch-chat` app pointing at the launcher had already
auto-merged (master never touched those lines) and are kept, so `nix run`
still re-executes as `puck` while `nix run .#install` installs to the calling
user's `${PORCH_CHAT_BIN_DIR:-~/.local/bin}`.

### src/main.rs
- Imports: combined master's kitty keyboard protocol imports
  (`KeyboardEnhancementFlags`, `Push/Pop…`, `AtomicBool`) with targeting's
  bracketed-paste imports (`Enable/DisableBracketedPaste`) — the merged
  terminal setup uses both.
- Kept both master's `KEYBOARD_ENHANCED` static and targeting's
  `session_mode()` helper; the merged `main` uses each.
- `--spike-turn` dispatch: master's clap path (`cli.spike_turn`,
  `cli.message`); targeting's hand-rolled `args` parsing (including its
  hard-coded `--help`) is superseded by clap.

### src/worker.rs
- `Worker::new`: targeting's `approvals: Arc::default()` (the approval handler
  is shared with the socket-servicing thread) plus master's `listed:
  Vec::new()`.
- `catalog` / `fetch_catalog`: targeting's `while_servicing_live` structure
  (catalog runs on its own socket while the live one is pumped) with master's
  paged catalog inside: `list_agent_catalog` (pages with `after`),
  member retrieves, re-filter with `filter_catalog_rows`, `catalog_threads`.
  `self.listed` (master's "ids the last catalog listed") is now set in
  `catalog()` from the returned threads, because the static
  `fetch_catalog(cfg, registry)` closure cannot touch `self`. Targeting's
  single-page inline catalog (which filtered the sidebar to registry members
  only) is superseded — the sidebar shows every unarchived thread of the
  bound agent again.
- `open()`: master's `is_member()` gate (registry members **plus** the ids the
  last catalog listed — this is the interaction point between the two sides:
  a thread the paged catalog shows but the registry does not contain stays
  openable) with targeting's `open_failed()` (a failed reconnect keeps the old
  socket and reports `kept`).

### src/app.rs
- Composer key handling: targeting's `on_composer_key` delegation (the richer
  cursor-aware editor: insert at caret, arrows, Home/End, Ctrl-A/E/U/W,
  Delete) with master's binding decisions folded into it: Shift-Enter inserts
  the newline, Ctrl-J the same, any other modified Enter (Alt included) does
  nothing, plain Enter sends. Master's inline append-only arms were dropped.
- `composer_view` titles: targeting's `connecting…` and `new_thread_mode`
  states combined with master's `Shift-Enter` wording on the new-thread title.
- `draw()` / `draw_composer()`: master's rendering (one `composer_layout`
  pass, `COMPOSER_MAX_ROWS` growth with scroll-to-cursor-row, prompt-aware
  view tuple), extended so the caret cell reflects the editing cursor:
  `composer_layout(text, cursor, width)` now takes the caret's byte offset
  (master's version always placed it at the end of the text) and computes the
  cell in the same pass, preserving master's exact end-of-text behavior.
  Prompts (append-only) pass the shown text's length. Targeting's
  `layout_composer` (char-wrap with a `width - 1` hack) was deleted —
  master's word-aware, wide-char-safe wrap supersedes it.

## Fixes outside the conflict hunks (semantic merge fallout)

- `src/worker.rs` tests (`Rig::new`, the mid-stream reconnect test) called the
  old `Config::load()`; updated to `Config::load(&config::Overrides::default())`
  for master's clap-based signature.
- `composer_layout` test call sites updated to the 3-arg form with the caret
  offset; new assertions cover a mid-text caret and caret-at-newline cells.

## Verification

- `grep -rn '^<<<<<<<\|^=======$\|^>>>>>>>' README.md flake.nix src/` — no
  matches.
- `nix develop -c cargo test` — **96 passed, 0 failed, 4 ignored** (the
  ignored ones are the `worker::live::*` tests that require a live App Server;
  they are `#[ignore]`d on both sides). No compiler warnings.
- `nix build .#porch-chat-static` — succeeded; the flake's static musl
  package builds and the self-contained install app evaluates
  (`nix eval .#packages.x86_64-linux.porch-chat-static.name` →
  `porch-chat-static-x86_64-unknown-linux-musl-0.1.0`).

## Uncertainties / notes

- Master's install app does not re-exec as `puck` (targeting's version did,
  via a sudo hop). Per the task, HEAD wins for the install app; the puck hop
  remains on the launcher (`nix run` / `nix profile add`), so installs land in
  the calling user's `~/.local/bin` unless `PORCH_CHAT_BIN_DIR` says otherwise.
- The composer box height is master's `COMPOSER_MAX_ROWS` (6) growth rather
  than targeting's `rows[0].height / 3` cap; master's render tests
  (`long_draft_stays_visible_with_the_cursor_after_it`) pin this behavior and
  pass.
- The `4 ignored` live tests predate the merge (same set on both parents) and
  were not run; they need a live App Server.
