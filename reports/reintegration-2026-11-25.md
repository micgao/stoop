# Porch Chat re-integration check, 2026-11-25

**Verdict: ready after fixes.** All four integration findings are fixed at the mechanism the review described, and the two branches work together once one test-only merge conflict is resolved. But `8a4ffca` adds two regressions, both reproduced here: R1 (lost lease and stop rights) and R2 (send refused after a finished turn). R1 should be fixed before adoption. R2 should be fixed, or explicitly accepted. The last-subscriber question (socket loss or quit mid-reply) is still Michael's ruling and was not re-examined.

Reviewed: `c47e469` (`audit/readiness`), `8a4ffca` (`feature/targeting`). The brief says both build on `d03c4b2`. `8a4ffca` does directly; `c47e469`'s parent is `5f6ab46`, which is `d03c4b2` plus one report file, so the code base is the same.

## Test counts

`git archive` copies in scratch, cargo/rustc 1.99.1, `cargo test --offline -- --test-threads=1`:

| Tree | Passed | Failed | Ignored | Exit |
| --- | --- | --- | --- | --- |
| `c47e469` | 78 | 0 | 4 | 0 |
| `8a4ffca` | 78 | 0 | 4 | 0 |
| `d03c4b2` (baseline) | 73 | 0 | 4 | 0 |
| Trial merge, conflict resolved | 83 | 0 | 4 | n/r |

n/r: exit status not recorded for that run. The merge also passed 83/0/4 in three default parallel runs. The four ignored tests (three live, one timing) were not run.

## Finding-to-fix traceability

| Finding (review's reproduction) | Fix | Judgment |
| --- | --- | --- |
| 1. "`first_send_create` stores that new draft next to the existing intent. A successful resolution then sets the old thread as the draft's target and automatically sends it on `Opened`." | `c47e469` `app.rs:634` sets `own` only if the text equals `intent_draft`. `register_created` (`:687`) sets a target and opens only for an own draft; otherwise it registers the thread and gives the draft its own create. Ctrl-N, settling the intent and an intent from an earlier run all leave no match. | Addresses exactly this mechanism. |
| 2. "two unlocked intents sharing a title and an overlapping time window, and a single unregistered matching row. Resolving the first intent adopted the row" | `c47e469` `resolve_intent` (`worker.rs:906`) refuses a row that also matches another pending intent, and prefers a `porch-create:<id>` tag. | Addresses exactly this mechanism, and takes the review's suggested identity route. |
| 3. "The old page is correctly ignored by the generation fence, but `loading_history` remains set." | `8a4ffca` `app.rs:307` clears it when `open` advances the generation. | Addresses exactly this mechanism. |
| 4 (open item 2). "takes the old connection out of its pump and waits synchronously"; "keep catalog I/O out of that critical path" | `8a4ffca` `while_servicing_live` (`worker.rs:223`) wraps open (`:385`) and catalog (`:303`); Ctrl-R queues open first. | Addresses exactly this mechanism, but causes R1. |
| Audit's own item 1: created-but-unregistered id takes any draft | Same `own` rule on the `unregistered_id` path. | Addressed. |

The review's open items 1 and 3 have no fix, as expected: 1 awaits a ruling, 3 was outside the fix brief (see Still open).

Changes in `8a4ffca` beyond findings 3 and 4: the lease edge (now fixed there), `reconcile = reattached` on `Opened`, catalog errors not marking a usable session offline, `kept` including `owned`, and the send gate on `owned || busy` (R2).

The tests are real. Grafting `8a4ffca`'s tests onto `d03c4b2`'s code gave 73 passed and exactly the five new tests failed. Five mutations of `c47e469` (draft tie, Ctrl-N cut, other-intent check, other-tag exclusion, sending the tag) each failed the suite in the tests its report names. I did not repeat the sixth mutation, the tie on an unregistered id alone.

## Merge

Trial merge of `8a4ffca` into `c47e469` in a scratch clone, refs untouched. `app.rs` merges automatically. `worker.rs` has **one conflict, in the fake server only**: the `conversation_list` arm, where `c47e469` adds a `conversation_create` arm and `8a4ffca` adds `wait_for_heartbeat()`. Keeping both resolves it. I found no incompatibility between the two fixes' production code by reading and by the merged suite. The regressions below come from `8a4ffca` alone and reproduce there and in the merge.

## New findings

**R1. High: the old socket dying during a replacement drops the lease and stop rights of a running turn.** Before, the old `Live` was held aside unread, so its lease and ownership always carried over. Now `pump` runs on it during the open; a read error takes `self.live`, and the success path finds nothing and uses `(None, false, false)` (`8a4ffca` `worker.rs:450-455`).
- Reproduced on the fake server: start a turn, reopen, close the old socket after the new one subscribed (so the server never reaches zero subscribers), then report busy. The new session opened, but the lease was free. The test panicked there, so the next assertion (`owned`) did not run; by the code above it is false. The same probe **passes on `d03c4b2`** and fails on `8a4ffca` and the merge.
- Effect: a second porch-chat can take the send lease while the reply runs; by inspection Esc answers "no reply of ours is running to stop". The `Disconnected` event carries the old generation, so the app drops it. This is most likely when the user presses Ctrl-R because the old connection is already failing.
- Suggested fix: save the lease and ownership when the old socket dies during a replacement and give them to the new `Live` on success; release them if the replacement also fails. Add this as a regression test.

**R2. Medium: a send is refused between `TurnDone` and the idle status.** `stop_reason` completes the turn and the app re-enables sending, but `busy` stays true until `WAITING_ON_INPUT`, and `send` now rejects `busy` (`8a4ffca` `worker.rs:505`). The check was `turn.is_some()` before.
- Reproduced: turn, `stop_reason: end_turn`, send, then `SendFailed`. Passes on `d03c4b2`; fails on `8a4ffca` and the merge. The draft returns to the composer, so nothing is lost.
- The length of the window on the live server is not measured. In the checked-out letta-code, `turn.ts` awaits `completeSuccessfulListenerTurn` before `finishTurn` on `end_turn`. I did not trace when the `stop_reason` delta reaches clients.
- Suggested fix: gate the app on the same condition, or limit the new worker check to sessions with carried state (`owned`). Add a regression test for whichever is chosen.

**R3. Low: creates and other one-off requests still do not service the live socket.** `create`, `resolve_create`, `archive` and `rename` use a short-lived connection on the worker thread without `while_servicing_live`; `load_older` polls its own socket. Each is a single request with a 30 s limit plus connection setup, and the worker pumps between commands, so I do not expect one to reach the 90 s pong limit. By inspection. Startup recovery (`ResolveCreate`) can run with a thread open.

**R4. Low: commands wait during a replacement or catalog.** `while_servicing_live` pumps frames, not commands, so Esc, send and quit wait for it. The catalog's per-member retrieves are each allowed 30 s, and every `TurnDone` queues a catalog. The author disclosed the catalog case. Audit's `register_created` also queues `Catalog` before `Open`, so a slow catalog delays a first send; no live socket starves there.

**R5. Low: an intent from a tagging build can still adopt an untagged row** with the same title in its window. Nothing on the intent records that a tag was sent, so the fallback always applies. By inspection.

## Audit worker's unfixed items

| Item | Status |
| --- | --- |
| Corrupt state during resolution | **Open, reproduced on the merge.** With two matching intents the resolver refuses; with the state file replaced by malformed JSON the same call returns `Ok(Some("conv-x"))`. `LocalState::load` (`c47e469` `worker.rs:833`) reads it as empty, so the other-intent, owner and registered-id checks see nothing. It should be an error. |
| Server sorts lists by activity | **Open, confirmed.** The installed 0.34.70 bundle (`letta.js:101706-101724`) ignores `order`/`order_by` and sorts by `last_message_at ?? updated_at ?? created_at`. A create more than 100 rows down reads as "not created", and the app clears the intent and creates again. Tags do not help with a row that is not on the page. A process from that store path is running; I did not query it. |
| Lease edge, `worker.rs:707` | **Not open on `feature/targeting`.** `8a4ffca` `worker.rs:740` requires `!live.owned`, `:696` covers the send-failure path, and `reattached_turn_keeps_lease_after_approval_sync` fails without the change. Still present on `c47e469` (`:714`); the merge takes the fix. R1 is a separate lease loss. |
| Escape hatch for ambiguous intents | **Open, reproduced on the merge.** With resolution always failing, three Ctrl-N plus new drafts each sent `ResolveCreate` and never `Create`. Finding 2's refusal is correct but makes this state easier to reach: two untagged same-title intents over one untagged row refuse each other on every attempt. |

The tag approach checks out by reading 0.34.70: create stores `tags`, and an update leaves them alone unless it sends its own (`letta.js:101753`, `:101820`). I did not create a conversation to test it.

## Before adoption

1. Fix R1 with a regression test.
2. Fix or accept R2.
3. Merge, keeping both fake-server arms, and re-run the suite.
4. Decide whether the three open items above block daily use. I would make the corrupt-state read an error now, since it is small and it defeats finding 2's protection.

## Method and limits

Probes were added to scratch copies only: old-socket death, send after `stop_reason`, corrupt state, escape hatch. They use the fake server or synthetic App events. Nothing was sent to the production server, and install, rollback and live tests were not rerun. R1's likelihood on a real server is judgment, not measurement.

## Cleanup

Scratch checkouts, the clone, builds and logs were in the session scratchpad and are removed. Branch refs (`c47e469`, `8a4ffca`, `5f6ab46`, `fe11463`) and the installed binary were not changed. This file is the only addition to the repo; the four untracked files already in `reports/` were left alone.

## Round two: `ba92022`

**R1 and R2 are fixed as committed.** `ba92022` (on `8a4ffca`; `src/worker.rs` and its report only) clears both items this report put before adoption. What remains is the merge and the decisions on the open items. R2's fix brings back one older edge (R6).

Suites, `cargo test --offline -- --test-threads=1` in scratch copies: `ba92022` **81 passed, 0 failed, 4 ignored**, exit 0. Trial merge into `c47e469`: **86 / 0 / 4**, exit 0, plus three parallel runs at 86/0/4. The ignored tests (three live, one timing) were not run.

### R1

Round one's scratch files were gone, so I rebuilt the reproduction from the same test body and harness edits. It and eight further probes ran on three revisions:

| Probe (fake server) | `d03c4b2` | `8a4ffca` | `ba92022` |
| --- | --- | --- | --- |
| a. R1 as in round one: old socket dies after the new one subscribes; lease and `owned` kept | pass | **fail** | pass |
| b. Same; `owned` asserted on its own, and Esc's worker path sends one `abort_message` | pass | **fail** | pass |
| c. Same, then a second reconnect: lease and `owned` kept, send refused, released at idle, next send works | fail* | **fail** | pass |
| d. Old socket dies and replacement fails at `runtime_start`: `OpenFailed kept: None`, lease released, no live socket | fail* | pass | pass |
| e. Old socket dies before the new one subscribes (no subscriber left): handed off, then released at idle | pass | **fail** | pass |
| f. Turn finished before the death: no lease or ownership comes back | pass | pass | pass |
| g. Replacement fails, old socket alive: kept, lease held | pass | pass | pass |
| h. R2: send after `stop_reason`, before idle | pass | **fail** | pass |
| i. Late frames of turn one (observation, see R6) | - | - | - |

\* Expected: `d03c4b2` has no worker send gate for carried turns, and does not read the old socket during an open, so it never reports the death.

Probe b closes a gap in round one, where the lease assertion panicked before `owned` was checked.

Adjacent behaviors, by reading and by probe:

- **Success-path handoff.** With the old socket alive, `take_handoff` carries the same values as before (lease; `owned || turn`; `busy`) and is now used for both cases. The existing repeated-reconnect test also passes.
- **Release when the replacement also fails.** `open` drops the saved handoff before emitting `OpenFailed`. Probe d covers an early failure; the author's test covers a failure after subscription.
- **Other disconnects.** The run loop and the catalog drop what `pump` returns, so an ordinary disconnect still releases the lease.

**Residual, low, by reading:** a socket that dies during a catalog or between commands, before the queued reconnect starts, gets no handoff. `d03c4b2` also released the lease on a disconnect seen by the pump. No replacement exists yet at that point, so the server may be left without a subscriber, which is the pending last-subscriber question.

### R2 as committed

Fixed in the worker by clearing `busy` in `complete`, not by changing the app or the gate. Probe h passes. `send` still refuses `turn`, `owned` and `busy`, so a carried turn (probe c) is still gated, and a later busy status sets `busy` again.

**R6. Low to medium: late frames from the finished turn can settle the follow-up early.** After `stop_reason`, send a follow-up; if a late `usage_statistics` delta and then turn one's idle arrive, `TurnDone` (success) fires for the follow-up. Reproduced on `ba92022` and on `d03c4b2`; on `8a4ffca` the follow-up was refused, which hid it. A bare late idle does not do it, since the turn needs evidence first. So this is inherited, not new. The code comment says usage can follow the terminal signal, but I did not check that order on a real server. The effect would be an early "done" and an early lease release while the reply is still coming. Not a blocker in my view; ignoring evidence from the previous turn's run would close it.

### Author's claims

- Grafting `ba92022`'s tests onto `8a4ffca`'s code: 79 passed, 2 failed. The failures are exactly the two the author names.
- Mutations of `ba92022`, one named test failing each: discarding the handoff on success, leaking it on failure, not clearing `busy`.

### Merge

Still one conflict, in the fake server only, now covering the `conversation_messages_list` arm too. Keep `ba92022`'s `conversation_messages_list` and `conversation_list` arms and add `c47e469`'s `conversation_create` arm.

### Unchanged

R3, R4, R5, the corrupt-state read, the activity sort and the escape hatch are not touched by `ba92022`. The corrupt-state recommendation stands.

Probes ran in scratch only, against the fake server; no production server, live or install checks. The scratch copies are removed. Branch refs, the installed binary and the other files in `reports/` were not changed by this pass.
