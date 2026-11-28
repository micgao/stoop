# Re-integration brief: verify the two fix commits against the integration review

You are the second pair of eyes on today's fixes. Read first, in order:
`reports/integration-review-2026-11-25.md` (the findings), then the two fix commits:

- `c47e469` on `audit/readiness` — integration findings 1 and 2 (draft-into-old-thread, ambiguous catalog claim) plus the author's own "review missed" item 1 (unsaved-create misroute).
- `8a4ffca` on `feature/targeting` — findings 3 and 4 (kept-socket paging recovery, old-socket starvation during replacement), five regression tests.

Both branches build on `d03c4b2` (the integration tip).

## Checks that cannot be faked

1. **Run both suites yourself** from scratch checkouts (copy tree to /tmp like the workers did; do not build in the repo): `cargo test --offline -- --test-threads=1` on each branch. Report exact pass/fail counts.
2. **Fix-to-finding traceability**: for each integration-review finding, quote the finding's reproduction and show where the fix addresses exactly that mechanism. Flag any fix that addresses something else, or a finding with no fix.
3. **Anti-convergence**: read the diffs yourself and hunt for what BOTH authors missed — especially interactions between the two branches (they touch the same files: app.rs, worker.rs). The branches have NOT been merged; a trial merge in a scratch checkout is allowed if useful, but leave branch refs alone.
4. **The audit worker's own unfixed items** — confirm they are genuinely still open: the corrupt-state-during-resolution blindness, the server sorting conversation lists by activity, the lease edge at worker.rs:707, and the UI escape hatch for ambiguous intents.

## Deliverable

`reports/reintegration-2026-11-25.md`: verdict (adoption-ready / ready-after-fixes / not-ready), itemized findings with evidence, the exact test counts, cleanup status. Leave the terminal idle when done. Do not modify branch refs, the installed binary, or anything outside scratch and reports/.
