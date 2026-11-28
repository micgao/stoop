# SDK Changelog Watch Brief: `@letta-ai/letta-agent-sdk` (`0.7.0` → `0.8.90`) & Live App Server (`letta-code 0.34.70`)

**Date:** 2026-11-24  
**Scope:** Backlog item 2 — wire-protocol, message-shape, input-disposition, and streaming-semantics audit for `porch-chat` (`/srv/goodfellow/repos/porch-gpui`) against installed and upstream `@letta-ai/letta-agent-sdk` and `@letta-ai/letta-code` releases since `0.7.0`.  
**Baseline:** `porch-chat` implements the loopback `backend: "remote"` wire subset modeled against `@letta-ai/letta-agent-sdk@0.7.0` (`DESIGN.md:21`).

---

## Executive Summary

- **Protocol version:** `APP_SERVER_PROTOCOL_VERSION` remains **`1`** across `0.7.0 → 0.8.79 → 0.8.90` and the live App Server (`@letta-ai/letta-code@0.34.70`). WebSocket upgrade auth (`Authorization: Bearer <token>` on `/ws`), `request_id` correlation, all five conversation management RPCs (`conversation_list`, `conversation_retrieve`, `conversation_create`, `conversation_update`, `conversation_messages_list`), the tool-approval `control_request`/`approval_response` handshake, and `transcript-accumulator.ts` (byte-for-byte identical from `0.7.0` through `0.8.90`) are **unbroken**.
- **Two behavior-shifting / breaking divergences are ALREADY LIVE against `letta-code@0.34.70`** because the host runs `0.34.70` while `porch-chat` implements `0.7.0` turn-termination rules:
  1. **Breaking (error-recovery turns) — `v0.8.41` (PR #334):** Structured `error_message` deltas carrying `run_id` + `error_type` are now **non-terminal** run errors (the harness may retry), and `WAITING_ON_INPUT` after a run error is no longer allowed to settle a turn as success. `porch-chat` still terminates the turn immediately on every `error_message` (`src/transcript.rs:177-184`, `src/worker.rs:638-640`) and allows `WAITING_ON_INPUT` to settle as success (`src/worker.rs:567-569`).
  2. **Watch / Behavior-shifting — `v0.7.2` (PR #277) + `v0.8.3` (PR #309):** The SDK inverted failure stop-reason classification from a 6-string denylist (still copied in `porch-chat` `src/worker.rs:636`) to a 3-string success allowlist (`end_turn`, `tool_rule`, `requires_approval`), adopted top-level `turn_finished` as an authoritative terminal frame, and added `settledRunIds` (256-entry LRU) to drop late deltas from finished/aborted runs so they cannot poison the next turn.
- **Input-disposition & server-started turn rules (`v0.8.74` PR #337 + `letta-code@0.34.45–0.34.70`):** The live App Server enforces a durable 60-minute deduplication ledger keyed by `(runtimeKey, "input", client_message_id)` and emits `input_accepted` (only when `request_id` is sent on `input`) and `update_queue` (`removed[].disposition: "dequeued" | "cancelled"`). `porch-chat` mints a fresh `otid` per send (safe against duplicate suppression), but sends `input` without `request_id` and ignores `update_queue`/`turn_finished`, creating a silent-hang hazard on rejected inputs and a premature-completion hazard if a user sends while a server-originated turn (cron/task/door) is streaming.
- **No immediate breakage between doors (`0.8.79`) and latest npm (`0.8.90`):** The 11 SDK releases after `0.8.79` (`0.8.80–0.8.90`) touch external-tool cancellation (`v0.8.80`), Cloud WS upgrade tickets (`v0.8.82`), local-spawn `LETTA_CONFIG_DIR` isolation (`v0.8.85`), and `AppServerClient` connect-timeout hardening (`dist/client-entry.js`). None break `porch-chat` or the remote door clients.

---

## 1. Installed & Upstream Version Inventory

| Component / Location | Package | Declared Spec | Installed / Running Version | Notes |
|---|---|---|---|---|
| **Live App Server** (`letta-server.service`, PID `1085`) | `@letta-ai/letta-code` | NixOS unit (`ExecStart`) | **`0.34.70`** (latest on npm) | `/nix/store/qayh9zls90k4ccl8cfckgcci7k5bmd1m-letta-code-0.34.70/bin/letta server --backend local --listen ws://127.0.0.1:4610 --ws-auth capability-token` |
| **`porch-chat`** (`/srv/goodfellow/repos/porch-gpui`) | Rust native client | N/A (modeled on `0.7.0`) | Wire target **`0.7.0`** | No Node dependency; `DESIGN.md:21` cites `puck-chat`'s `0.7.0` `dist/client-entry.js` |
| **`puck-chat` web reference** (`/srv/goodfellow/repos/puck-chat`) | `@letta-ai/letta-agent-sdk` | `"0.7.0"` (exact pin) | **`0.7.0`** (2026-08-12) | Bundled `@letta-ai/letta-code@0.30.11` |
| **`slork-door`** (`/home/puck/slork-door`) | `@letta-ai/letta-agent-sdk` | `"^0.8.79"` | **`0.8.79`** (2026-11-10) | Uses `LettaAgentClient({ backend: "remote", requestTimeoutMs: 600_000 })`; also has `@letta-ai/letta-code@0.34.49` in `node_modules` |
| **`puck-door`** (`/home/puck/puck-door`) | `@letta-ai/letta-agent-sdk` | `"^0.8.79"` | **`0.8.79`** (2026-11-10) | Byte-for-byte identical SDK tree to `slork-door` (`diff -rq` clean); `.npmrc` sets `legacy-peer-deps=true` (no local `letta-code`); uses `backend: "remote"` |
| **Local `letta-code` checkout** (`/srv/goodfellow/repos/letta-code`) | `@letta-ai/letta-code` | source checkout | **`0.34.45`** | 25 patches behind the running `0.34.70` Nix binary |
| **npm registry (`latest`)** | `@letta-ai/letta-agent-sdk` | `dist-tags.latest` | **`0.8.90`** (2026-11-13) | 99 releases after `0.7.0` (`0.7.0–0.7.8`, `0.8.0–0.8.90`); `peerDependencies["@letta-ai/letta-code"] = ">=0.34.60 <0.35.0"` |
| **npm registry (`latest`)** | `@letta-ai/letta-code` | `dist-tags.latest` | **`0.34.70`** | Matches running `letta-server.service`; 10 patches ahead of SDK `0.8.90`'s peer minimum and 21 patches ahead of `0.8.79`'s `0.34.49` |

### Methodology & Diff Scope
- **Registry & releases:** Queried `registry.npmjs.org/@letta-ai%2Fletta-agent-sdk` (100 versions `0.7.0..0.8.90`), GitHub releases (`v0.7.0..v0.8.90`), and `compare/v0.7.0...v0.8.90` (141 commits). Most releases without PR bullets (e.g., `0.8.5–0.8.10`, `0.8.42–0.8.73`, `0.8.86–0.8.90`) are automated `@letta-ai/letta-code` dependency bumps that rebuild `dist/client-entry.js` (`AppServerClient` and presets).
- **Direct source + dist diffs:**
  - `src/*.ts`: diffed installed `0.7.0` (`puck-chat/node_modules`) vs installed `0.8.79` (`puck-door/node_modules`) vs downloaded npm tarball `0.8.90`.
  - `dist/client-entry.js`: extracted and diffed bundled `node_modules/@letta-ai/letta-code/dist/app-server-client.js` across `0.7.0` (365 lines), `0.8.79` (467 lines), and `0.8.90` (495 lines); total bundle grew from 12,968 lines (`0.7.0`) → 18,281 (`0.8.79`) → 18,386 (`0.8.90`).
  - **Live server delta:** diffed `@letta-ai/letta-code` `dist/app-server-client.js` and `dist/types/types/*.d.ts` between `0.34.49` (`slork-door/node_modules`) and running `0.34.70` (`/nix/store/...-letta-code-0.34.70`), and inspected `letta.js` (`0.34.70`) alongside `0.34.45` listener sources.

---

## 2. Risk Table (`breaking` / `watch` / `safe`)

| # | Area | Version(s) & PR | Risk | Summary & Impact on `porch-chat` |
|---|---|---|---|---|
| **1** | **Recoverable `error_message` & `WAITING_ON_INPUT` after run error** | `v0.8.41` (PR #334, `4c77ad0a`) | **BREAKING** | Structured `error_message` (`run_id` + `error_type`) is now **non-terminal**; `porch-chat` still terminates the turn immediately (`src/transcript.rs:177-184`, `src/worker.rs:638-640`), dropping the lease mid-recovery. Also, `porch-chat` allows `WAITING_ON_INPUT` after a non-terminal `loop_error` to settle as **success** (`src/worker.rs:567-569`). Active against live `0.34.70`. |
| **2** | **Failure `stop_reason` classification (denylist → allowlist)** | `v0.7.2` (PR #277, `4f6d66d5`) | **WATCH** | SDK replaced 6-item `FAILURE_STOP_REASONS` with 3-item `SUCCESS_STOP_REASONS` (`end_turn`, `tool_rule`, `requires_approval`). `porch-chat` still uses the old 6-item denylist (`src/worker.rs:636`); any other stop reason (e.g., `context_window_overflow_in_system_prompt`, `invalid_llm_response`, `max_tokens_exceeded`, `stream_closed`) is misreported as success. |
| **3** | **Top-level `turn_finished` frame & `settledRunIds` stale-delta guard** | `v0.7.2` (PR #277), `v0.8.3` (PR #309, `38fe6923`) | **WATCH** | Live server emits `turn_finished` (`protocol_v2.d.ts:356-364`). `porch-chat` drops it (`src/worker.rs:592`) and has no `settledRunIds` filter, so late deltas from an ended/aborted run can taint the next turn's `evidence` or `TurnUsage` ledger. Required counterpart before adding the `observedRunError` guard in #1. |
| **4** | **Server durable input-disposition ledger (`client_message_id` dedupe) & `input_accepted`** | `letta-code` `0.34.x` (`0.34.45–0.34.70`) | **WATCH** | Server deduplicates `(runtimeKey, "input", client_message_id)` for 60 min (`input-disposition.ts:52-81`, `inbound-dispatch.ts:164-184`). `porch-chat` mints fresh `otid` per send (safe), but sends `input` without `request_id` (`src/worker.rs:443-451`), so the server suppresses `input_accepted` (`input-ack.ts:187`). If an input is rejected (`admission.kind === "full"` / teleport / shutdown), `porch-chat` hangs in `replying…` with no turn timeout. |
| **5** | **Server-originated turns (`origin`) & `update_queue` removal dispositions** | `v0.8.74` (PR #337, `0867d3aa`) | **WATCH** | Server emits `update_queue` with `removed[].disposition: "dequeued" \| "cancelled"` + `source` (`queue-update-protocol.d.ts:3-7`). `porch-chat` ignores `update_queue` (`src/worker.rs:592`). If a user sends while a server/cron/door turn is already streaming on the same thread, the user's input is `queued` and the prior turn's `stop_reason` prematurely settles `live.turn`. |
| **6** | **Session-level `tool_policy` on `runtime_start` vs per-message `exclude_interactive_tools`** | `v0.8.74` (PR #337), `letta-code@0.34.70` | **WATCH** | SDK now sends `tool_policy: { exclude_interactive: true }` on `runtime_start` (`app-server-session.ts:845`). Live `0.34.70` still honors `porch-chat`'s per-message `exclude_interactive_tools: true`, so user turns are safe, but server-started/recovered turns while `porch-chat` is attached won't inherit `exclude_interactive` (approval gate in `src/approval.rs:44-45` still denies as backstop). |
| **7** | **Per-conversation `model` override in `runtime_start_response`** | `v0.7.5` (PR #296), `v0.8.20` (PR #322) | **WATCH** | SDK falls back to `response.conversation?.model` / `model_settings` (`app-server-session.ts:727-736`), and named conversations can override the agent model (`types.ts:620-623`). `porch-chat` reads `model` / `context_window` only from `rs.get("agent")` (`src/worker.rs:392-398`), which can misreport telemetry on overridden threads. |
| **8** | **Trailing `usage_statistics` after `stop_reason` (100ms grace)** | `v0.7.3` (PR #293, `482bf7c6`), `v0.8.3` (PR #309) | **SAFE** (minor watch) | SDK delays `result` up to 100ms (`TRAILING_USAGE_GRACE_MS`) for trailing `usage_statistics`. `porch-chat`'s `TurnUsage` ledger already outlives `TurnDone` (`src/worker.rs:85-92, 601-609`), so telemetry is preserved. Minor race if a second send fires within ~100ms before `settledRunIds` exists. |
| **9** | **Turn timeout changed from total-turn cap to stream-inactivity timer** | `v0.8.78` (PR #340, `0b009ba5`) | **SAFE** (watch for doors) | SDK resets turn timeout on every turn-evidence delta (`remote-turn-coordinator.ts:309, 385-391`). `porch-chat` has no turn timer (`safe`). Both doors already run `0.8.79` with this behavior (`puck-door/common.mjs:192` accounts for it; `slork-door/talk.mjs:33` `600_000` is now 10 min of silence, not total wall time). |
| **10** | **Transcript accumulator, stream deltas & approval handshake** | `0.7.0 → 0.8.90` | **SAFE** | `transcript-accumulator.ts`, `stream-events.ts`, `interactiveToolPolicy.ts`, and `request-ids.ts` are **byte-for-byte identical** across `0.7.0`, `0.8.79`, and `0.8.90`. `control_request`/`can_use_tool`, `approval_response`, and `normalizePermissionMode` wire shapes are unchanged (except SDK-internal auto-allow of `StructuredOutput` in `v0.8.17`). |
| **11** | **Management RPCs (`conversation_*`) & `archive_status`** | `0.7.0 → 0.8.90`, `letta-code@0.34.70` | **SAFE** | All 5 conversation RPCs and responses are unchanged. `v0.7.4` (`conversation_fork`) and `v0.8.0` (`conversations.enqueue`, Cloud-only) are purely additive. `v0.8.4` (PR #311) added `ManagementTransport.close()` (already done in `porch-chat`). Confirmed `archive_status` is still absent in live `0.34.70` `letta.js`, so `porch-chat`'s client-side filter (`src/worker.rs:288`) remains required. |
| **12** | **Bundled `AppServerClient` (`dist/client-entry.js`) & `0.8.79 → 0.8.90` releases** | `0.7.0 → 0.8.90`, `letta-code@0.34.70` | **SAFE** | Protocol version still `1`; WS URL/Bearer auth/correlation unchanged. `0.8.79 → 0.8.90` adds external-tool cancel (`v0.8.80`, PR #342), Cloud WS upgrade tickets (`v0.8.82`, PR #343), local-spawn `LETTA_CONFIG_DIR` isolation (`v0.8.85`, PR #345), and socket-open timeout (`app-server-client.js`). `letta-code@0.34.70` adds optional `runtime_tool_policy_foreground_yield` / `foreground_yield_ms`. None affect `porch-chat`'s remote wire subset. |

---

## 3. Detailed Technical Findings & Evidence

### 3.1 BREAKING: Recoverable `error_message` Deltas & Premature `WAITING_ON_INPUT` Settlement (`v0.8.41`, PR #334)

**What changed in SDK (`v0.8.41`, commit `4c77ad0a`):**
- In `0.7.0`, `transformStreamDelta()` treated every `error_message` and `loop_error` as an immediate terminal `SDKErrorMessage` (`src/remote-turn-coordinator.ts:458-473` in `0.7.0`).
- In `v0.8.41`, the SDK split structured run errors from legacy terminal errors (`0.8.79`/`0.8.90` `src/remote-turn-coordinator.ts:747-758`):
  ```ts
  // API errors end runs, not necessarily the enclosing harness turn. Keep
  // diagnostics observable without making consumers abandon active recovery.
  // Unstructured legacy errors retain their existing terminal behavior.
  if (
    (messageType === "error_message" && runId !== undefined &&
      typeof delta.error_type === "string") ||
    (messageType === "loop_error" && delta.is_terminal === false)
  ) {
    if (this.activeTurn) this.activeTurn.observedRunError = true;
    return { type: "stream_event", event: delta as SDKStreamEventPayload, uuid };
  }
  ```
- Simultaneously, `handleLoopStatusMessage()` was hardened so an idle transition after a run error cannot falsely claim success (`0.8.79`/`0.8.90` `src/remote-turn-coordinator.ts:499-506`; `src/remote-session-protocol.ts:162-163`):
  ```ts
  if (status === "WAITING_ON_INPUT" && active.observedTurnEvidence) {
    if (active.pendingTerminal || active.observedRunError) return;
    this.completeActiveTurn({ ... });
  }
  ```

**Why this breaks `porch-chat` against live `letta-code@0.34.70`:**
1. `porch-chat` previously patched `loop_error` (`is_terminal: false`) in commit `7dd3d23`, **but** explicitly kept every `error_message` terminal (`src/transcript.rs:177-184`, asserted in unit test `src/transcript.rs:640-641`):
   ```rust
   let terminal = mt != Some("loop_error") || d.get("is_terminal").and_then(Value::as_bool) != Some(false);
   ```
   When the live server emits a structured `error_message` with `run_id` + `error_type` during a recoverable provider/API run failure, `src/worker.rs:619-640` calls `self.complete(false, ...)` immediately: it clears `live.turn`, releases the cross-instance send lease (`src/worker.rs:483`), marks tools `Failed`, and tells the user the turn failed — while the server is still retrying and streaming follow-up frames on the same turn.
2. When a non-terminal `loop_error` (`is_terminal: false`) *does* arrive, `porch-chat` keeps `live.turn` open, but `src/worker.rs:567-569` has no `observed_run_error` flag:
   ```rust
   if status == "WAITING_ON_INPUT" && turn.evidence {
       self.complete(true, None, None);
   }
   ```
   If the server transitions to `WAITING_ON_INPUT` before emitting a terminal failure (e.g., terminating via `turn_finished` with `stop_reason: "error"`, which `porch-chat` ignores), `porch-chat` settles the turn with **`success: true`**.

**Recommended fix in `porch-chat`:** Implement all three pieces together (do not add `observed_run_error` without also handling `turn_finished`, or a turn ending via `turn_finished` + `WAITING_ON_INPUT` without a `stop_reason` delta would hang):
1. In `src/transcript.rs:177-184`: mark `error_message` with both `run_id.is_some()` and non-empty string `error_type` as `terminal: false` (matching `v0.8.41`).
2. Add `observed_run_error: bool` to `Turn` (`src/worker.rs:80-83`), set it on any `SdkMsg::Error { terminal: false, .. }`, and block `WAITING_ON_INPUT` auto-success when `turn.observed_run_error` is true.
3. Consume top-level `turn_finished` frames in `src/worker.rs::dispatch()` (see §3.2).

---

### 3.2 WATCH: Stop-Reason Allowlist, `turn_finished` Frame & `settledRunIds` (`v0.7.2` PR #277, `v0.8.3` PR #309)

**What changed in SDK & Server:**
1. **Allowlist stop reasons (`v0.7.2`, `4f6d66d5`):**
   - `0.7.0` (`src/remote-session-protocol.ts:145-152`) used `FAILURE_STOP_REASONS = {"error", "llm_api_error", "max_steps", "interrupted", "cancelled", "canceled"}`.
   - `0.7.2+` (`0.8.79` `src/remote-session-protocol.ts:175-179, 256-258`) replaced it with:
     ```ts
     const SUCCESS_STOP_REASONS = new Set(["end_turn", "tool_rule", "requires_approval"]);
     export function isFailureStopReason(value: string | null | undefined): boolean {
       return value != null && !SUCCESS_STOP_REASONS.has(value);
     }
     ```
   - `porch-chat` (`src/worker.rs:636`) still hardcodes the `0.7.0` 6-item denylist. Any newer Letta `StopReasonType` (e.g., `context_window_overflow_in_system_prompt`, `invalid_llm_response`, `invalid_tool_call`, `max_tokens_exceeded`, `no_tool_call`, `stream_closed`, `structured_output_error`) is misclassified as `failed = false` → `self.complete(true, ...)`.
2. **Top-level `turn_finished` frame (`v0.7.2` PR #277; refined `v0.8.3` PR #309; live server `0.34.70`):**
   - Wire schema (`letta-code@0.34.70` `dist/types/types/protocol_v2.d.ts:356-364`; emitted in `src/websocket/listener/turn-terminal.ts:126-145, 416-431`):
     ```ts
     export interface TurnFinishedMessage extends RuntimeEnvelope {
       type: "turn_finished";
       turn_id: string;
       stop_reason: StopReasonType;
       terminal_consumer_ids?: string[];
       run_id?: string;
       error?: string;
       usage?: LettaStreamingResponse.LettaUsageStatistics;
     }
     ```
   - SDK parses it via `turnFinishedRecord()` (`remote-session-protocol.ts:528-541`) and handles it in `handleTurnFinished()` (`remote-turn-coordinator.ts:276-280, 509-556`): ignores `requires_approval` when auto-handling approvals, derives `success = !isFailureStopReason(stopReason)`, preserves `error` detail, and settles the turn (or starts the 100ms trailing-usage grace timer if `stop_reason` already arrived).
   - `porch-chat` ignores `turn_finished` at `src/worker.rs:592-594`.
   - **`turn_finished_ack` (`dist/types/types/turn-finished-protocol.d.ts:3-11`):** Only required for durable consumers that attach `terminal_consumer_id` on `input` (Cloud / channel gateways). `porch-chat` does not send `terminal_consumer_id`, so it does not need to emit `turn_finished_ack`.
3. **Settled-run suppression (`v0.7.2` + `v0.8.3`, `remote-turn-coordinator.ts:45, 71, 231-232, 449-457`):**
   - SDK tracks the last 256 settled `run_id`s and drops any late `stream_delta` or `turn_finished` carrying a settled `run_id`, plus refuses to let `usage_statistics` or `stop_reason` activate a queued turn or count as new turn evidence (`remote-turn-coordinator.ts:288-305`).
   - `porch-chat` sets `turn.evidence = true` on *any* `stream_delta` (`src/worker.rs:596-598`) — including pings, trailing `usage_statistics`, or late deltas from the previous run — which risks premature settlement or cross-turn usage contamination if a second message is sent quickly.

---

### 3.3 WATCH: Input-Disposition Rules, `input_accepted`, Queue Removals & Runtime-Started Turns (`letta-code 0.34.x` + `v0.8.74` PR #337)

**Server-side durable input-disposition rules (`letta-code@0.34.45–0.34.70`):**
- On every `input` (`kind: "create_message"`), the listener extracts `identity = ordinaryInputIdentity(client_message_id)` (`inbound-dispatch.ts:127`) and reserves it in an on-disk durable ledger (`input-disposition.ts:52-81`, `DurableStore` v4, TTL = 60 min, cap = 4,096/scope, 65,536 global, 128 MiB store cap).
- **Deduplication rule:** Re-sending the same `client_message_id` on the same `(agent_id, conversation_id)` within 60 minutes hits `admission.kind === "duplicate"` (`inbound-dispatch.ts:164-184`): the server does **not** run or queue the message again; it only sends a refresh-only `input_accepted` re-ack (if `request_id` was present).
  - *`porch-chat` status:* **Safe on normal sends** — `src/app.rs:394` mints a fresh `new_otid()` per send (`src/worker.rs:448` sets both `client_message_id` and `otid` to it), and `DESIGN.md:50` forbids auto-resending after disconnect. Keep this invariant strict: never retry a failed/uncertain send with a reused `otid` unless you explicitly inspect `input_accepted`.
- **Rejection & queueing dispositions (`protocol_v2.d.ts:406-414`, `input-ack.ts:116-207`, `inbound-dispatch.ts:185-274`):**
  ```ts
  export interface InputAcceptedResponseMessage {
    type: "input_accepted";
    request_id: string;
    runtime: ConversationRuntimeScope;
    accepted: boolean;
    disposition?: "started" | "queued";
    duplicate_owner_live?: boolean;
    error?: string;
  }
  ```
  - **Crucial detail (`input-ack.ts:187`):** `if (!frame.request_id) return;` — the server **only emits `input_accepted` when the client includes top-level `request_id` on the `input` command.**
  - `porch-chat` (`src/worker.rs:443-451`) follows the SDK's `client.input()` and omits `request_id`. Consequently:
    - If the server rejects the input (`admission.kind === "full"`, teleport pending, listener shutting down, or schema error), `porch-chat` receives no `input_accepted { accepted: false }`. Because `porch-chat` also has no turn-inactivity timeout, it remains stuck in `replying…` holding its lease until manual `Ctrl-R`.
    - If the server accepts with `disposition: "queued"` (because a background/cron/door turn is already active on that thread), `porch-chat` does not know its message was queued rather than started.
- **`update_queue` removal dispositions & runtime-started turns (`v0.8.74`, PR #337, `0867d3aa`):**
  - `queue-update-protocol.d.ts:3-7`: `update_queue` carries `removed?: Array<{ client_message_id: string; disposition: "dequeued" | "cancelled"; source?: QueueItemSource }>`.
  - `remote-turn-coordinator.ts:47-49, 155-184, 299-302` (`0.8.79`/`0.8.90`): SDK observes `update_queue` to identify turns started by the runtime (`origin: "task_notification" | "cron" | "subagent" | "system" | "channel" | "user" | "unknown"`), tracks them separately via `startServerTurn()`, and does not let a server-started turn's `result` end `session.stream()` for the caller's own turn (`remote-client-session-core.ts:300-301`).
  - *`porch-chat` watch hazard:* `porch-chat` ignores `update_queue` (`src/worker.rs:592`) and its advisory lock only coordinates standalone `porch-chat` processes (`src/lease.rs`), not `puck-door` or server-triggered cron/task turns. If the user sends in `porch-chat` while a server-started turn is actively streaming on that conversation, the user's send is `queued` by the server, and the *prior* turn's `stop_reason` arrives and completes `porch-chat`'s `live.turn` prematurely (`src/worker.rs:628-637`). Adding `request_id` to `input` (handling `input_accepted`) or tracking `update_queue` `dequeued`/`cancelled` for the active `otid` would eliminate both hazards.

---

### 3.4 WATCH: Session `tool_policy` on `runtime_start` & Per-Conversation Model Override (`v0.8.74`, `v0.7.5`, `letta-code@0.34.70`)

1. **`tool_policy` vs `exclude_interactive_tools` (`v0.8.74` PR #337; `src/runtime-tool-policy.ts:10-62`, `src/app-server-session.ts:444, 711, 845`):**
   - SDK now sends `tool_policy: { exclude_interactive: true, ... }` on `runtime_start` and probes `app_server_info.capabilities.runtime_tool_policy`. If supported, it omits per-message `exclude_interactive_tools` (because the server applies `tool_policy` to *every* turn on that runtime while connected, including server-started turns).
   - Verified in live `letta-code@0.34.70` (`letta.js`, `init_input_tool_selection` + turn resolver): `const excludeInteractiveTools = turn.excludeInteractiveTools ?? policy?.exclude_interactive;` — **per-message `exclude_interactive_tools: true` is still honored**, so `porch-chat`'s user turns (`src/worker.rs:449`) remain safe.
   - *Gap:* Server-started or approval-recovered turns on a `porch-chat`-owned thread do not inherit `exclude_interactive: true` unless `porch-chat` also adds `"tool_policy": {"exclude_interactive": true}` to `runtime_start` (`src/worker.rs:353-362`). (`src/approval.rs:44-45` still hard-denies `AskUserQuestion` and `ExitPlanMode` as a defense-in-depth backstop.)
   - *Live `0.34.70` addition (ahead of SDK `0.8.90`):* `app_server_info` adds `capabilities.runtime_tool_policy_foreground_yield: true` and `RuntimeToolPolicy.foreground_yield_ms?: number` (default 10s, clamped 1–30s) (`app-server-info.d.ts:25`, `external-tool-protocol.d.ts:71`). Optional; no client impact.
2. **Per-conversation model override (`v0.7.5` PR #296; `v0.8.20` PR #322; `app-server-session.ts:727-736`):**
   - Named conversations can carry conversation-scoped `model` / `model_settings` (`types.ts:620-623`). `porch-chat` reads `model` and `context_window` exclusively from `rs.get("agent")` (`src/worker.rs:392-398`). Falling back to (or preferring) `rs.get("conversation")` when non-null keeps the telemetry strip accurate on conversations with model overrides.

---

### 3.5 SAFE: Confirmed Unchanged Surfaces & Non-Impacting Changes (`0.7.0 → 0.8.90`)

- **Transcript & stream delta shapes (`cmp -s` verified byte-for-byte identical across `0.7.0`, `0.8.79`, `0.8.90`):**
  - `src/transcript-accumulator.ts`
  - `src/stream-events.ts`
  - `src/interactiveToolPolicy.ts`
  - `src/request-ids.ts`
  - All content extraction, `otid`/`uuid` coalescing, `(run_id, seq_id)` replay suppression, tool-call argument fragment merging, `tool_return_message` pairing, and `rebase()` semantics match `porch-chat/src/transcript.rs` with zero drift.
- **Tool approval protocol:** `control_request` (`subtype: "can_use_tool"`), `input.payload` (`kind: "approval_response"`, `decision: { behavior: "allow" | "deny", ... }`), `RUNTIME_USER_INPUT_TOOLS` (`["AskUserQuestion", "ExitPlanMode"]`), `normalizePermissionMode` (`standard | acceptEdits | unrestricted | strict`), and `sync` (`recover_approvals: true, force_device_status: true`) are unchanged in `0.7.0 → 0.8.90` and `letta-code@0.34.70`.
- **Management RPCs (`conversation_list`, `conversation_retrieve`, `conversation_create`, `conversation_update`, `conversation_messages_list`):** Wire request/response shapes unchanged (`app-server-management.ts`, `protocol_v2.d.ts:1005-1045, 1270-1323`). Verified `archive_status` still does not appear anywhere in live `letta-code@0.34.70`'s `letta.js`, so `porch-chat`'s client-side `archived` filter (`src/worker.rs:288`) remains necessary.
- **Trailing `usage_statistics` (`v0.7.3` PR #293, `v0.8.3` PR #309):** `porch-chat`'s `TurnUsage` ledger (`src/worker.rs:85-92, 601-609`) already survives `TurnDone` and deduplicates by `(run_id, seq_id)`.
- **Bundled `AppServerClient` (`dist/client-entry.js`) & `0.8.79 → 0.8.90` deltas:**
  - `0.7.0 → 0.8.79`: Expanded `app_server_info_response` optional capability flags; reads HTTP error body on WS upgrade failure; adds RPC methods `stopMonitor`, `launchSubagent`, `sendSubagentMessage`, `readSubagentEvents`, `stopSubagent`, `resumeQueue`.
  - `0.8.79 → 0.8.90`:
    - `v0.8.80` (PR #342): `external_tool_call_cancel` + `capabilities: { external_tool_call_cancel: true }` (`src/external-tools.ts:10, 78-119`) — only applies to clients registering external tools.
    - `v0.8.82` (PR #343): Cloud status WS `webSocketAuth: "ticket"` (`src/cloud-session.ts:559-597`) — Cloud backend only.
    - `v0.8.85` (PR #345): Isolates `LETTA_CONFIG_DIR` to `~/.letta/agent-sdk/local` for SDK-spawned `backend: "local"` app servers (`src/local-app-server.ts:124-137`) — does **not** affect `backend: "remote"` (used by `porch-chat`, `puck-door`, and `slork-door`).
    - Bundled `app-server-client.js` (`0.8.79 → 0.8.90` and `letta-code@0.34.70`): adds `timeoutMs` and `close`-before-open rejection to `waitForSocketOpen()`. (Minor hardening note: `porch-chat`'s `TcpStream::connect` at `src/transport.rs:38` has no connect timeout, though loopback `127.0.0.1` fails fast.)
  - Other `0.7.0 → 0.8.79` non-impacting additions: `conversation_fork` (`v0.7.4`), `session.ready()` (`v0.7.6`), Cloud sandbox files (`v0.7.7`), Cloud `conversations.enqueue()` (`v0.8.0`), stateless conversations / `createAgent({ skills })` (`v0.8.1`), `ManagementTransport.close()` (`v0.8.4`), structured output / `outputFormat` (`v0.8.17`), agent-free local `query()` (`v0.8.20–0.8.24`), shared local app-server (`v0.8.36`), `letta-code` peerDependency cycle break (`v0.8.38`), `registerComputer` (`v0.8.79`).
- **Stale `client-entry.js` line citations (cosmetic):** `DESIGN.md` and comments in `src/transport.rs:2`, `src/transcript.rs:2-3`, `src/approval.rs:3` cite `0.7.0` `dist/client-entry.js` line numbers (`L3167–3418`, `L9340–9479`, `L10176–10340`, `L12506–12898`). In `0.8.79`/`0.8.90` `client-entry.js`, `app-server-client.js` is at `L9424–9918`, `remote-turn-coordinator.ts` at `L13403–14070`, `app-server-session.ts` at `L14768–15353`, and `transcript-accumulator.ts` at `L17920–18353`.

---

## 4. Recommended Actions for the House

1. **Fix in `porch-chat` (High Priority — addresses active live-server behavior):**
   - **Recoverable run errors + `turn_finished` + allowlist stop reasons:** Update `src/transcript.rs:177-184` (non-terminal structured `error_message` with `run_id` + `error_type`), `src/worker.rs:80-83, 567-569` (`observed_run_error` guard on `WAITING_ON_INPUT`), `src/worker.rs:592-640` (handle top-level `turn_finished`, switch `src/worker.rs:636` to the `end_turn | tool_rule | requires_approval` allowlist, and add a bounded `settled_run_ids` ring buffer so late deltas/usage from finished runs cannot contaminate the next turn).
2. **Harden in `porch-chat` (Medium Priority — watch items):**
   - Send `"tool_policy": {"exclude_interactive": true}` on `runtime_start` (`src/worker.rs:353-362`) alongside existing per-message `exclude_interactive_tools: true`.
   - Attach a `request_id` to `input` (`src/worker.rs:443-451`) and handle `input_accepted` (`accepted: false` → `Event::SendFailed`; `disposition: "queued"` → notice) so rejected inputs never strand the UI in `replying…`.
   - Check `rs.pointer("/conversation/model")` (and `conversation/model_settings/context_window_limit`) as override/fallback in `src/worker.rs:392-398`.
3. **Door clients (`puck-door`, `slork-door`):**
   - Staying on `0.8.79` is **safe** right now; upgrading to `0.8.90` is also **safe** (no breaking changes for `backend: "remote"`, and adds connect-timeout hardening).
   - Note for `slork-door/talk.mjs:33`: since `0.8.78`, `requestTimeoutMs: 600_000` is a 10-minute *inactivity* timeout rather than a 10-minute total wall-clock cap (already documented in `puck-door/common.mjs:192`).
4. **Reference repo (`puck-chat`):** Remains pinned to `0.7.0`. If `puck-chat` is ever upgraded or used as a parity oracle again, note that `porch-chat` should track `0.8.x` / live `letta-code@0.34.70` turn semantics rather than `0.7.0`.
