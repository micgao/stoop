# Fix brief: the three high findings from integration-review-2026-11-25.md

You are fixing named, reproduced findings. Read `reports/integration-review-2026-11-25.md`
in full first — it holds the reproductions and the file:line anchors. Work on your
existing branch; commit fixes with tests; do NOT merge to integration/adoption or
master. Report to `reports/fixes-2026-11-25-<role>.md` with: what you changed, the
test that fails without your fix, and anything you found that the review missed.

## Claude (audit branch) — findings 1 and 2 (the intent/ambiguity pair)

1. **Draft-into-old-thread** (`src/app.rs:630`, `:673`): a new draft in explicit
   new-thread mode, filed beside an unresolved intent, inherits the recovered
   thread as its target and auto-sends on `Opened`. Fix: register and recover an
   abandoned intent independently of the new draft; only a draft tied to the
   original operation auto-sends into its recovered conversation. Regression test
   with the synthetic-events harness you used in the audit.
2. **Ambiguous catalog claim** (`src/worker.rs:829`, `:895`): two unlocked intents
   sharing a title and overlapping window, one unregistered matching row — the
   first intent adopted it. Fix: treat rows that also match another outstanding
   intent as ambiguous; if the server can confirm create identity, prefer that.
   Regression test on the scripted loopback server.

## Codex (cross-review branch) — finding 3 plus the starvation item

3. **Paging stuck after failed reconnect** (`src/app.rs:301`, `:432`, `:520`):
   Load Older + Ctrl-R + failed replacement while the old socket lives leaves
   `loading_history` set and gates all further pagination. Fix: invalidate the
   request state alongside its generation, or track the in-flight request by
   generation. Regression: combined case with a KEPT socket (the review notes the
   kept-socket combination is the uncovered one).
4. **Old socket starves during replacement** (`src/app.rs:852`, `src/worker.rs:277`,
   `:340`; watchdog in letta-code `src/websocket/app-server.ts:37`): the worker
   waits synchronously for connect/retrieve/start/history on the replacement while
   the old socket cannot answer the 30-second protocol pings (watchdog kills at
   three misses). Service the old socket during replacement and keep catalog I/O
   out of that critical path. Test with a delayed/failing replacement and a short
   watchdog on the fake server — the review could not induce this on production.

## Both

- `cargo test --offline` green on your branch before you report (73 passed, 4
  ignored is the baseline).
- The lease edge the review found by inspection (`src/worker.rs:707`: reattach
  path drops the lease when `turn` is empty despite `owned: true`) — add a test
  if your branch touches that path; otherwise note it.
- Do not touch `integration/adoption` or `master`. The coordinator collects.
