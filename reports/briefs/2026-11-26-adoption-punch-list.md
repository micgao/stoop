# Brief — adoption punch list (Michael's first hour in the chair)

From Michael's own words, 2026-11-26 17:42 ("surface level — the quirks from
~1h of use"). Ship all four; items 1, 2, 4 are the migration blockers, 3 is a
low-priority feature.

1. **Newline keybind.** Input newline is currently alt+enter — his compositor
   owns that bind (opens a new terminal). Make **shift+enter** insert the
   newline (the default everywhere else). Keep any other binding harmless;
   alt+enter should NOT newline anymore if it can be unbound cleanly.
2. **Conversation list is over-filtered.** The archive/list shows exactly ONE
   old conversation (titled "Porch") plus newly created ones. Michael cannot
   see or join `local-conv-430` (the current, very active thread). Find the
   client-side filter (DESIGN.md: archived filter is client-side) and fix it
   so all unarchived conversations for the bound agent list correctly —
   verify against the live server: `nix run . -- --probe` then the list path.
   Repro target: local-conv-430 must appear.
3. **(Low priority, feature) API account balance in the statusline.**
   Configurable/opt-in — only show when enabled; find the Letta API endpoint
   that reports credit/balance. Don't block the other fixes on this one.
4. **Input box doesn't wrap.** Text past the screen width is invisible while
   typing continues. The composer must wrap (ratatui Paragraph wrap or
   equivalent); cursor tracking must stay correct across wrapped lines.

Rules: branch `master`; keep the 36-test suite green; add tests for the list
filter and the keybind handling; DESIGN.md is the plan of record; commit
messages state what and why; do not start subagents; report findings with
`hc send $HC_TERMINAL_ID` when done or stuck.
