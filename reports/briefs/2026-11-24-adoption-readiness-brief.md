# BRIEF: porch-chat adoption-readiness pass (the daily chair)

**Commissioned by:** Michael, 2026-11-24 ~20:36 EST, via Puck (coordinator)
**Bar:** "actually build it properly as something I can use daily. Make no mistakes."
**Context:** porch-chat is COMPLETE and verified (36/36 tests, parity landed
2026-11-22, client at de0fa9e, installed at ~/.local/bin/porch-chat with rollback).
The ONLY remaining gate for the whole front-door program is Michael adopting it as
his daily chair. This pass makes that adoption safe.

## Workers and division (Claude and Codex review each other's work)

- **Claude (`audit`)**: hardening audit of the whole client against the
  daily-driver bar, then FIX what it finds on a branch.
- **Codex (`cross-review`)**: anti-convergence review of Claude's findings and
  fixes — verify each finding is real, each fix correct, and hunt for what Claude
  missed. Codex also IMPLEMENTS the targeting gap (below) if it is real.
- Both report to files under `reports/`; neither touches `trials/` on other repos;
  neither starts more workers.

## Named checks (the ones that cannot be faked)

1. `nix run . -- --probe` connects and reports cleanly against the live server.
2. A REAL message sent from porch-chat to the real agent streams a real reply
   (live wire, not mocked).
3. The targeting semantics PROVE OUT: bare `porch-chat` resumes the last
   *interactive* session; a headless/scheduled turn (door heartbeat) does NOT
   move the front-door pointer. Test with a real heartbeat-adjacent call.
4. Full test suite passes including any new tests for findings.
5. `nix run .#install` installs and `--rollback` undoes.

## Known gap to verify first (design requirement 2026-11-23)

Conversation targeting: bare launch should resume the last *interactive* session;
headless/scheduled turns must never claim the front-door LRU. The CLI bug
(`letta -p` persists last-session at startup; wake runners set
`LETTA_DISABLE_SESSION_PERSIST=1` as a workaround) must have its *right semantics
built into* porch-chat, not worked around. Determine: implemented, or gap? If
gap: implement with tests.

## Daily-driver checklist (audit against this)

- Streaming renders cleanly at real speed; scrollback holds long turns.
- Conversation list/open/restore/rename/archive all behave on real data.
- Disconnect/reconnect mid-stream recovers without losing a turn.
- The binary starts fast and the composer accepts the first send without
  ceremony (intent-match rule as built: exact match only, never adopt latest).
- No state is written outside the house's conventions; env comes from
  `~/.config/puck-chat/env` (env-fitz canonical; LETTA_AUTO_APPROVE_TOOLS
  pruning is BLOCKED pending the env-review ruling — do not prune it).
- Anything Michael does daily that the client makes harder than the CLI:
  name it and fix it, or report it as a deliberate tradeoff.

## Rules

- Commit work on branches; main only through review. Fixes reference findings.
- The report goes to `reports/adoption-readiness-2026-11-24.md` (Claude) and
  `reports/cross-review-2026-11-24.md` (Codex). State file paths when done.
- If a finding is uncertain, record it as uncertain — a wrong "fix" is worse
  than a named gap.
