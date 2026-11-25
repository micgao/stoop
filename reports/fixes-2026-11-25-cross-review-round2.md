# Porch Chat reconnect follow-up, 2026-11-25

Fixed R1 and R2 from the re-integration review on `feature/targeting`, based on `8a4ffca`.

- **R1 — preserve lease and stop rights through replacement.** When the old socket disconnects during replacement, the worker drops that socket and retains its lease, ownership, and busy status until bootstrap finishes. A successful replacement inherits them. A failed replacement releases them before reporting the failure. Ordinary disconnects and catalog refreshes release the lease as before.
- **R2 — allow a follow-up after a terminal frame.** Completing a local turn now clears the worker's busy flag before it emits `TurnDone`. The App and worker therefore agree that a follow-up can send even if `WAITING_ON_INPUT` arrives later. The worker still gates sends during a running local, reattached, or externally observed busy turn. A reattached turn still waits for the authoritative idle status.

## Verification

| Regression | What the scripted server verified | On `8a4ffca` |
| --- | --- | --- |
| `replacement_inherits_lease_and_stop_rights_if_old_socket_dies` | The original socket disconnects after the replacement subscribes and before history completes. The replacement keeps the lease, sends `abort_message` on Escape's worker path, and releases the lease at idle. | Failed at the lease check. |
| `failed_replacement_releases_lease_if_old_socket_dies` | After the same disconnect, the replacement's history request fails. The worker reports no kept socket and releases the lease. | Passed. This covers cleanup of the handoff introduced here. |
| `terminal_turn_allows_follow_up_before_idle_status` | After `end_turn` and `TurnDone`, a follow-up starts before an idle status arrives. | Failed because the worker emitted `SendFailed`. |

The full `cargo test --offline` suite passed with **81 passed and four ignored** (three live, one timing). Grafting the same tests onto `8a4ffca` produced exactly the two expected failures. The scratch checkout was removed. Production sockets, state, and the installed binary were outside this pass. True socket loss with no subscriber left remains subject to the App Server's cancellation behavior.
