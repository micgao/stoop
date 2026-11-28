# Porch Chat reconnect fixes, 2026-11-25

Implemented findings 3 and 4 and the related approval-recovery lease fix on `feature/targeting`. I fast-forwarded the feature branch to integration code revision `d03c4b2` because it contains the kept-socket behavior under review. The integration and master branch refs were left in place.

## Changes and regression coverage

| Finding | Fix | Regression |
| --- | --- | --- |
| Load Older can remain stuck after a failed reconnect keeps the old socket | Clear the history-in-flight flag when advancing the selection generation. The old page is still fenced out. The retained connection can immediately request reconciliation using the new generation, and manual paging works again after that page. | `failed_reconnect_with_kept_socket_replaces_fenced_history_request` sends an old-generation page and a kept-socket failure, then checks both reconciliation and the next manual page. The baseline queued neither reconciliation nor later paging. |
| The old socket starves while the replacement opens | Run the complete replacement handshake and bootstrap on a second socket while the worker continues polling and dispatching the old connection. The worker swaps sockets only after successful bootstrap and reports the retained socket’s latest state on failure. Both connections use the same approval replay cache. | `slow_failed_reconnect_services_old_socket_watchdog` delays the replacement’s runtime-start failure while the original subscriber answers three real WebSocket pings. It verifies that the original subscription survives, retains its lease, and settles the turn under the new generation. The baseline answered zero pings. |
| Catalog work can delay replacement or starve a subscribed socket | Ctrl-R queues the open before its catalog refresh. Catalog I/O also runs while the worker services the live socket, including after a failed reconnect. | `reconnect_starts_before_catalog_and_reloads_if_turn_finished_during_open` checks command order and post-idle reconciliation. `slow_catalog_refresh_services_live_socket_watchdog` delays the catalog response and checks three live-socket pongs. The baseline queued catalog first and answered zero pings during a slow catalog request. |
| Approval recovery can release the lease of a reattached turn | Keep the owned turn’s lease through both recovery acknowledgement and recovery-send failure. The lease is released once the turn is idle and any recovery response has cleared. | `reattached_turn_keeps_lease_after_approval_sync` drives a reattached turn through approval recovery and verifies lock contention before idle and release after idle. The baseline released the lease on acknowledgement. |

While exercising socket servicing I found one more handover case. A local turn can finish on the old socket while its events are already fenced out. If the replacement only replays idle, the app still schedules a fresh history read to pick up the completed turn. The second App regression above covers that sequence. The worker also checks carried ownership and busy status before a new send, and a catalog failure leaves a usable retained session online.

## Verification and scope

- `cargo test --offline` on the corrected branch content passed **78 tests**, with four ignored (three live and one timing). The server tests used disposable loopback fixtures.
- The same five tests added to an otherwise unchanged `d03c4b2` checkout all failed, with the original 73 still passing.
- Both temporary checkouts and their test state were removed. No production connections, messages, installs, or state changes were part of this pass.
- A catalog request already running can still delay command processing. It continues servicing the live socket during that wait. True socket loss and quit still depend on the server’s last-subscriber behavior and Michael’s ruling.
