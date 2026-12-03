# Porch catalog fix — implementation report (2026-12-02)

Brief: `/srv/goodfellow/link/porch-catalog-fix-design-muse.md` (Nova, 2026-11-28).
Status: **done**. All five design parts are in, all acceptance tests pass, and the
existing tests pass unchanged. Nothing is committed yet (the dispatch did not
ask for a commit). The working tree on `master` holds the change.

## Two things that did not go as briefed

1. **The live repro (`--list`, `src/main.rs:170`) was not run against the live
   App Server.** This session's sandbox gives each command a private network
   namespace, so `127.0.0.1:4610` is not the host's server. The command failed
   in 0.01s with `connection refused`, which says nothing about the server. To
   run it for real, outside the sandbox:
   `nix develop -c cargo run --release -- --list` (or the installed `porch-chat --list`).
   With this fix it now ends within 30s whatever the server does.
2. **`nix develop -c cargo test` cannot run in this sandbox**: no Unix sockets,
   so no nix-daemon, and `.gitmodules` is masked. Instead I used the
   devshell's toolchain straight from the store (cargo/rustc 1.99.1,
   gcc-wrapper 16.2.0), with crates fetched into a temp `CARGO_HOME`. Please
   re-run `nix develop -c cargo test` once outside the sandbox to confirm.

## Diagnosis refinement (from reading, since the repro could not run)

The brief's "no timeout is visible" is close but not exact.
`transport::REQUEST_TIMEOUT` (30s) already capped *each* request. What had no
bound was the **whole fetch**: 10 pages plus one retrieve per registry member,
each allowed 30s, all on the single worker loop. It also ran on a *scoped*
thread, which must be joined, so even a stuck handshake held the loop. The
fixes below match the design as written.

## What changed, by design part

1. **Bound the fetch** (`worker.rs`, `transport.rs`):
   - `CATALOG_REQUEST_TIMEOUT` = 10s per request.
   - `CATALOG_DEADLINE` = 30s for connect + every page + every retrieve.
   - `Conn` gained `set_request_timeout` / `set_deadline`, so
     `list_agent_catalog` / `page_catalog` are untouched.
   - The fetch now runs on a detached thread. The worker waits with
     `recv_timeout`, pumping the live socket meanwhile. On expiry it moves on
     and drops the late result, so the loop is never held past the deadline.
   - Errors name the wait: `timed out after 10s waiting for conversation_list_response`
     or `timed out after 30s (whole thread list)`.
   - Side effect: every request timeout now says how long it waited
     (`timed out after 30s waiting for …`). Before it said `timed out waiting for …`.
2. **Catalog as state** (`app.rs`):
   - `Catalog::{Unknown, Loading{since, retry}, Ready{at}, Failed{at, error}, Stale{since, error}}`.
   - All catalog requests go through `request_catalog()`.
   - A failed refresh over a good list becomes `Stale`, and the list stays shown.
   - The status line shows `threads: ok | loading 5s | retrying | failed — Ctrl-R retries | stale 12m — Ctrl-R retries both`
     next to the connection state.
   - The sidebar title shows `threads · stale 12m` / `· failed` / `· loading…`.
3. **Reconnect contract**:
   - Ctrl-R records a `Reconnect` with a chat half (the reopen's gen) and a
     threads half (its catalog request number).
   - The worker answers catalog requests FIFO, one each, so an older refresh in
     flight cannot answer for Ctrl-R's.
   - Notice: `chat: reconnected · threads: failed (timed out after 10s …) — Ctrl-R retries`.
     It says "reconnected" only once both halves have resolved.
   - A catalog failure leaves a good open untouched, and a good list does not
     mask a failed open.
4. **Startup retry**:
   - If the first fetch fails (no good list yet), there is one automatic retry
     after 2s.
   - The state shows `retrying` during it, and the notice says `— retrying in 2s`.
   - A Ctrl-R during the backoff replaces the retry. Only after the retry also
     fails does the state become `Failed`.
   - `App::tick(now)` drives the backoff and age labels. The main loop calls it
     each pass.
5. **Empty state**:
   - With no thread open and not in new-thread mode, the composer title reads
     ` still loading the thread list… 5s ` (after 3s),
     ` thread list failed once; retrying… `, or ` thread list failed: <error> `,
     each followed by `· draft kept · Ctrl-R retries`.
   - It no longer looks like new-thread mode.
   - A fast start still shows ` connecting… `.
   - Enter-before-catalog still never creates (the tests at the old `app.rs:1732` are unchanged and pass).

## Tests

`cargo test`: **104 passed, 0 failed, 4 ignored** (the live tests, as before).
That is 96 existing tests, unchanged (the diff removes no test lines), plus 8
new ones. Three back-to-back runs all passed.

New tests (the acceptance tests from the brief, in bold):
- **Hang**: `app::catalog_tests::hung_catalog_surfaces_a_failure_within_the_deadline_and_ctrl_r_retries`
  - Real App + Worker against a stub that accepts and never answers `conversation_list`.
  - The failure surfaces within the deadline; after the hung retry the state is `Failed`.
  - Nothing retries on its own after that; Ctrl-R then loads the list and opens the pin.
- **Error**: `app::catalog_tests::catalog_error_stays_visible_until_a_fetch_succeeds`
  - The stub returns `success:false`.
  - `Failed` survives a later notice and a failed Ctrl-R, and clears on the first success.
- **Split reconnect**: `app::catalog_tests::split_reconnect_keeps_chat_marks_the_list_stale_and_names_both_halves`
  - Chat stays usable (`Send` goes out).
  - The list is kept and marked stale in both the sidebar and the status line.
  - The notice names both halves, and an older refresh in flight is not taken as Ctrl-R's.
  - The reverse split is covered by `split_reconnect_reports_a_failed_chat_half_over_a_good_list`.
- **conv-436 regression**: `app::catalog_tests::remembered_thread_opens_after_a_hung_startup_catalog`
  - The remembered `conv-436` is in local state, the first `conversation_list` hangs, and the retry answers.
  - `Cmd::Open{conv-436}` goes out with no key pressed.
- `app::catalog_tests::no_thread_screen_says_what_the_thread_list_is_doing` (part 5)
- `worker::fake_server::hung_catalog_fails_within_the_deadline`: with and without a live session.
- `worker::fake_server::stalled_paging_ends_at_the_overall_deadline`: slow full pages are cut at the
  whole-fetch deadline, and the live session survives.

Test builds use short bounds (1s per request, 2s whole fetch, 200ms backoff),
following the existing `HANDSHAKE_TIMEOUT` `cfg(test)` pattern.

## Non-goals respected

- Paging, filtering and ordering are unchanged (`page_catalog`,
  `filter_catalog_rows`, `list_agent_catalog`, `catalog_threads` are untouched).
- No App Server changes.
- Ctrl-R's chat behaviour is unchanged apart from the reporting line.
