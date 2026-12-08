# Puck’s household front door

Michael’s plan of record is a standalone Rust terminal client for Puck. Its scope is conversations: list, open, restore, stream, send, and remember the selected thread. The App Server remains the shared record. Next.js Puck Chat is the behavior reference.

## Architecture

Use **Ratatui and Crossterm**. Ratatui fits the thread list, transcript, composer, and status bar into a keyboard-driven layout. Crossterm handles input, resize, and terminal modes. A worker owns the WebSocket and sends typed events to the UI loop. Keep the protocol adapter and transcript reducer reusable. Restore terminal modes on normal exit and panic.

Run on the App Server host. The Rust adapter connects directly to `ws://127.0.0.1:4610` using the wire subset exercised by the installed SDK. Puck Chat’s `app/api/` supplies the reference for credential handling and conversation checks, `lib/letta/` for projection and reduction, and `hooks/` for selection and scroll behavior. Use its fixtures to check parity.

**Local-first, loopback only, no accounts.** Pin the loopback destination and use the household OS launch context. Read a bounded regular bearer-token file on connect, validate one printable ASCII token without spaces, keep it in the transport, and display sanitized errors. **Patchwork on purpose.** One process and small local files for config, thread membership, and selection. The client opens no listener and stores no transcript.

## Build, install, and break-glass

The standalone TUI is the break-glass command. Build a locked release for the household Linux architecture with a Rust musl target, provisionally `x86_64-unknown-linux-musl`, and a pure-Rust WebSocket transport. Verify the binary has no dynamic dependencies and smoke-test in the household terminal. Install as `~/.local/bin/stoop-chat`, keep a previous build for rollback, and provision local agent, thread pin, and token-file settings independently of the web service’s environment.

Run `~/.local/bin/stoop-chat` on the App Server host. It has no companion service and connects to the loopback App Server itself, so it works when `puck-chat.service` is dead. The App Server and its backing runtime still provide conversation operations. If they are unreachable, show the failure and offer reconnect.

## App Server protocol

References below use **SDK** for `/srv/goodfellow/repos/puck-chat/node_modules/@letta-ai/letta-agent-sdk/dist/client-entry.js` (installed SDK 0.7.0, selected by the reference’s `@letta-ai/letta-agent-sdk/client` import). Rust speaks the narrow wire subset exercised by the SDK’s `backend: "remote"`; the backend setting describes the SDK transport choice. Use the SDK as the spike oracle and fixture source. The Rust client inherits lifecycle and reconciliation duties from Puck Chat’s wrapper. The standalone client has no Node runtime dependency. SDK L12179–12206, L12262–12279; Puck Chat `lib/letta/server-client.ts`.

- **Connection and correlation.** Base URL becomes `ws://127.0.0.1:4610/ws`. The SDK removes the `channel` query parameter, sends `Authorization: Bearer <token>` on upgrade, and uses one socket for control and stream on each client. Messages are JSON objects. Correlated requests carry top-level `type` and `request_id`; resolve only a matching ID and expected response type. SDK L3083–3100, L3167–3219, L3240–3269, L3392–3418, L3519–3531.

  **Rust lifecycle rule.** Close the management connection after use and explicitly close the live connection on terminal completion or teardown. The SDK pools its management socket without exposing a management close method. Its live iterator stops on a result. The session exposes a separate close method. Puck Chat handles management cleanup with `trackingWebSocket` and `releaseManagement`, and closes the live session in the chat route. SDK L3461–3595, L9648–9657, L9881–9898. Puck Chat `lib/letta/server-client.ts:181–275` and `app/api/chat/route.ts:107–110,142–154,226–235`.
- **Management.** The SDK facade maps the following operations to the remote commands. Each response uses the request’s type plus `_response` and is checked for `success`. SDK L3453–3458, L3493–3530, L11854–11893, L11914–11921.

| SDK operation | Wire request beyond `request_id` | Successful payload |
| --- | --- | --- |
| `conversations.list` | `conversation_list` with `query`: `agent_id`, `after`, `limit`, `order`, `order_by` (use `last_message_at`), `archive_status` (use `unarchived`). SDK also maps `summary_search`. | `conversations` |
| `conversations.retrieve` | `conversation_retrieve` with `conversation_id`. | `conversation` |
| `conversations.create` | `conversation_create` with `body` containing `agent_id`; optional `summary`, `description`, `model`, `model_settings`, `context_window_limit`, `hidden`. | `conversation` |
| `conversations.update` | `conversation_update` with `conversation_id` and `body`; use `summary` for rename or `archived: true` for archive. SDK also maps `description`, `model`, `model_settings`, `context_window_limit`. | `conversation` |
| `conversations.listMessages` | `conversation_messages_list` with `conversation_id` and `query` of `before`, `after`, `order`, `limit`. | Management facade returns `{messages}`. |

- **Resume and bootstrap.** `resumeSession(conversation_id)` constructs an App Server session. On initialization, retrieve the conversation for its `agent_id`, then send `runtime_start` with `agent_id`, `conversation_id`, `client_info`, `recover_approvals: false`, and `force_device_status: true`. For initial start, the SDK checks success and presence of `runtime` (L10519–10522). Rust must also verify that the returned agent and conversation IDs equal the requested scope before accepting the response. `bootstrapState({order,limit})` initializes that session then requests `conversation_messages_list` with that order and limit; the session path retains `hasMore`/`has_more` and `nextBefore`/`next_before` if present, alongside messages and initialized metadata. The remote core does not populate `hasPendingApproval`, although the Next.js route reads it with a false fallback. SDK L12262–12279, L3309–3317, L10509–10537, L10579–10595, L10624–10643, L9843–9879, L10435–10461; Puck Chat `app/api/conversations/route.ts:83–111`.
- **Send.** Send `{type:"input", runtime:{agent_id,conversation_id}, payload:{kind:"create_message", messages:[{role:"user",content,client_message_id,otid}], exclude_interactive_tools:true}}` for a text turn. The SDK reuses a supplied `otid` as `client_message_id` and generates a client message ID only when no OTID was supplied. Rust should mint one fresh OTID per new user message and share it across the optimistic row and both wire fields. The send path writes through `input()` without a top-level `request_id` or a persistence acknowledgment. The caller consumes `stream()` separately. SDK L3379–3381, L9050–9066, L9095–9117, L9603–9634, L10363–10388.
- **Stream.** Dispatch runtime-scoped `stream_delta` objects using `delta.message_type`; retain available identifiers, including `otid` and `seq_id` for text fragments. Translate `assistant_message` and `reasoning_message` to text fragments, `tool_call_message` and `approval_request_message` to tool rows, and `tool_return_message` to tool results keyed by tool call ID. Translate `error_message`/`loop_error` into failure. Read `stop_reason` and `update_loop_status.loop_status`; `WAITING_ON_APPROVAL` and `requires_approval` park an interactive turn, while terminal stop or `WAITING_ON_INPUT` after turn evidence can settle it. The SDK constructs its terminal `result` locally, so the Rust worker derives completion and ignores duplicate terminal signals. SDK L8864–8910, L9130–9169, L9252–9338, L9340–9479.

  **Rust projection rules.** Reset the abandoned attempt on `retry`. The SDK emits the event, and Puck Chat’s projection resets the accumulator and emits the reset to the browser. Ignore pings and admit only supported transcript event shapes, including recognized content-block text and reasoning. The SDK forwards unhandled deltas as `stream_event`, and its accumulator can render them when their nested delta contains text or reasoning. Rust must filter unknown shapes before they reach the transcript. SDK L9439–9456, L12476–12505, L12630–12635, L12783–12799. Puck Chat `lib/letta/sdk-rows.ts:43–47`.

## Rust chat contract

**Thread catalog.** Configure one Puck agent ID and a dedicated Porch conversation pin at migration. The catalog lists every unarchived conversation of the bound agent (Michael, 2026-11-26 adoption punch list: the active thread must be listable and joinable without registration). Page `conversation_list` with `after` until a short page, a page with no new IDs, or ten pages; the server returns archived rows inside each page, so a single page hides active threads. The local registry (pin, any seed, threads this client created) is retrieved and merged when missing from the pages. Validate membership in the registry or the last listed catalog, agent ID, and archive state on open, send, rename, and archive. Never adopt by title or resume the agent’s latest conversation. Treat the web registry as the source for migration because the reference observes the server dropping descriptions. Filter `archived` on returned rows in Rust before truncating or rendering the catalog: the deployed App Server ignores the archive-status query. Protect the pin from archive. If a first send creates a thread, keep the draft until the thread is created and registered. Keep the draft and surface failure if registration cannot finish. Resolve uncertain creation through the catalog before another create. Puck Chat `AGENTS.md`, `app/api/{porch,conversations}/route.ts`, and `app/api/_lib/{registry,web-conversation}.ts`; SDK request and response fields are cited in the management table.

**Restore and paging.** On first launch open the pin. Atomically save just the last successfully opened conversation ID in local state and restore it on relaunch. If the remembered thread is missing, archived, or outside the catalog, fall back to the pin. If restore fails, preserve the draft, disable send, and offer retry. Fetch 100 newest messages with descending order; Load Older requests one larger page (200, 300, up to the web cap of 1,000). Use the session’s pagination metadata when present. At the cap indicate that the displayed history is bounded. Rebase one fetched page so overlapping tools can reconcile. If a turn already owns the session, use its worker or a management-only history read with the same rebase semantics. Fence responses by conversation and selection generation so a slow restore cannot overwrite a different thread. Puck Chat `hooks/use-chat-session.ts` and `app/api/conversations/route.ts:24–36,83–111`; SDK L9843–9879, L10435–10461, L12638–12652.

**Transcript and send state.** Use a single ordered row store and derive an ordered list of text, reasoning, and consecutive tool groups. Match the SDK accumulator contract: join text by message family plus `otid` with same-family `uuid` fallback, suppress replayed sequence positions per run, and merge tool arguments/results by tool call ID. Normalized history replaces rows by identity in history order and keeps live-only rows after them. Serialize rebases with live updates so a stale snapshot cannot drop newer fragments. Retry removes only transient rows owned by that attempt and keeps the user row; terminal success settles unresolved tools and terminal failure marks them failed. History alone preserves unresolved status. Keep raw tool results in the worker, project explicit display fields, and strip injected timestamp and system-reminder tags from user text. Preserve manual scroll position, follow near the bottom, and keep composer and sidebar outside the scroll viewport. SDK L12506–12518, L12590–12693, L12732–12874; Puck Chat `lib/letta/{sdk-rows,browser-events,transcript}.ts` and `hooks/use-follow-output.ts`.

**One live doorway per conversation.** During overlap, give each conversation one designated live writer across the standalone TUI, web, any legacy Porch adapter, Letta Code, and headless jobs. Begin with a separate pinned spike thread. For shared threads, put the other surfaces in history-only mode or shut off their send and approval-recovery paths before transferring ownership. A per-conversation guard in the Rust worker backed by a local advisory lock across standalone instances rejects competing sends and keeps the lease through the turn and final cleanup. The web reference’s process-local `activeTurns` is a precedent and does not coordinate separate apps. Refresh reads the shared record and rebases; it never opens a second live turn or drives approvals from a passive surface. Close sockets and release the lease on completion, failure, or teardown. After a disconnect, treat the outcome as unknown, reconnect and reconcile history and pending state before enabling another send, and never automatically resend the draft. Puck Chat `app/api/chat/route.ts` and `docs/ARCHITECTURE.md`; SDK L9881–9898, L10420–10433, L10583–10595.

**Request guard.** The web guard runs before server access and requires `Content-Type: application/json` on mutations, including empty-body intents, alongside Host, Origin, and fetch-site validation. The Rust TUI has typed in-process commands and a native WS client. Apply destination, credential, membership, and payload validation before network actions. If a temporary HTTP adapter is used in the spike, keep it loopback-only and carry over the guard and explicit JSON media type on every mutation. Puck Chat `lib/letta/request-guard.ts` and `app/api/`.

## Automatic tool approval

Michael’s household policy remains automatic approval. The web route supports this with server-side `LETTA_AUTO_APPROVE_TOOLS=*` and its `canUseTool` callback. The standalone client carries the policy independently. Start live sessions in `mode:"unrestricted"` and automatically answer any tool approval requests still delivered. SDK L8679–8696, L10176–10220, L10583–10595; Puck Chat `app/api/chat/route.ts`.

Handle `control_request` with `request.subtype:"can_use_tool"`, scoped by agent, conversation, and request ID. Respond on that runtime with `input.payload:{kind:"approval_response",request_id,decision:{behavior:"allow",updated_input:null,selected_permission_suggestion_ids:[]}}`. Replay the same decision on duplicate delivery. Deny and permission suggestions are part of the compatibility contract. The client sends automatic allow without changing stored grants. SDK L8600–8621, L10222–10249, L10267–10340, L10298–10306, L3379–3381.

If a turn is parked, the live owner can recover it automatically with `sync` and `recover_approvals:true`, `force_device_status:true`. Install the control handler before starting the runtime. Surface recovery failures in the status bar. SDK L3329–3337, L9263–9338, L10420–10433, L10509–10521.

## Telemetry strip

Reserve a bottom status bar outside the transcript and composer. Display connection and turn state alongside model, context usage, and per-turn tokens and cost. For example, `online | model-name | ctx 24k/128k (19%) | last turn 3.2k in / 640 out | ~$0.02`. Wrap to two rows at narrow widths.

- **Model and context.** Read runtime-start model metadata. Show latest verified occupancy against the effective context limit. Aggregate prompt tokens across a multi-step turn are a different measure. Mark prior readings stale after reconnect and show unknown for absent fields. SDK L10530–10536, L8773–8777.
- **Per-turn tokens.** The SDK forwards unrecognized deltas as `stream_event`. The checked-out server has a `usage_statistics` consumer for prompt/completion/total tokens and a listener usage builder with optional context tokens. Verify which signals the deployed server emits and whether readings are incremental or cumulative. Correlate by conversation and turn/run, deduplicate replays, account for retries, and distinguish live totals from the last completed turn. SDK L9449–9479. Server references are `letta-code/src/websocket/app-server-openai-turn.ts:314–329` and `letta-code/src/websocket/listener/turn-terminal.ts:43–55`.
- **Per-turn cost.** Prefer a verified authoritative value. Otherwise estimate with a dated local rate table when the required model rates and input, output, and cache counts are available. Show currency, prefix estimates with `~`, and show `—` for missing data. Check one ordinary turn and one multi-step turn before replacing the old statusline.

Use the terminal’s font and truecolor where available. Use charcoal `#16181a`, `#1d1f22`, and `#26292d`, cream `#ece2d4`, and amber `#e2a65c`, with terminal palette fallbacks and text labels.

## Nova’s Porch (optional future integration)

Nova owns Porch and decides whether and when to integrate. The standalone client ships independently. If she wants a Puck entry, her HOUSEHOLD door can launch the binary in a terminal or embed a view over the shared Rust adapter and reducer. An embedded view could replace the Puck CLI route in `experiments/gpui-porch/src/{chat.rs,household/}` and sit alongside Slork and Nova’s corridor. Either choice follows the one-live-doorway rule. Placement, group routing, appearance, and release stay with Nova.

The home scene and portrait, Pi house data on port 8901, gadget status, Gazette and published pages, static links, launcher, and update workflow stay under Nova’s ownership. Her journal is excluded. The local-first, loopback-only, no-accounts, and patchwork conventions apply to any integration. References are `porch/README.md`, `porch/porch`, `porch/web/index.html`, `porch/experiments/gpui-porch/src/{main,house,net}.rs`, and `porch/decisions/0004-household-merge.md` through `0006-original-art.md`.

## Phasing and Letta Code TUI retirement

1. **Spike.** Use a dedicated conversation to check Rust wire behavior against SDK 0.7.0. Verify bootstrap, send, streaming, reconnect, automatic tool approval and recovery, deployed telemetry, and the static break-glass build.
2. **Conversation parity and cutover.** Compare list filtering, thread restore, send, paging, stream rebase, and uncertain outcomes against Puck Chat. Check contention and refresh convergence. Migrate confirmed thread IDs and pin, then transfer live ownership.
3. **Retire Letta Code’s interactive TUI** after Michael verifies the checklist. Rollback transfers live ownership back to a single designated writer.

| Check | Replacement and proof |
| --- | --- |
| Statusline telemetry | The standalone strip replaces it. Compare model, context, per-turn tokens, and cost against known runs. |
| Crew watching | Existing `hc` / `herdr` crew terminals are independent and stay. Open one with Letta Code’s TUI closed and verify visibility. |
| Break-glass | Run the installed binary with `puck-chat.service` stopped and verify a restore and completed turn via the App Server. |
| Headless runs | Existing door and SDK invocations stay as they are. Verify a representative scheduled run with Letta Code’s interactive TUI closed. |

## Open questions

### Michael

1. Which dedicated thread pin and confirmed web thread IDs should carry over, and when should each legacy client relinquish live ownership?
2. Which host and OS account should receive the binary and independent token-file access?
3. Which usage and rate sources should we compare for telemetry parity, and which door or SDK job should we use for the retirement check?

### Nova

1. If you want a future Puck entry in Porch, would you prefer a terminal launch or a panel over the shared adapter?
2. If you choose a panel, where should it sit and how should group sends that include Puck route?
3. What appearance and release handoff would fit your Porch ladder?
