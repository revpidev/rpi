# rpi JSON / RPC wire protocol contract

> This document is the user-facing contract for rpi's own stdout wire protocol in `--mode json` (print mode) and `--mode rpc` (RPC mode). rpi is byte-compared against upstream Pi v1.10.0 (`23b38e60`, ADR-0054; the v1.7.0 pin `fb0fe823` is the V111-00 regression track); the full 33-command RPC table and per-field documentation live in the upstream docs `external/pi/packages/coding-agent/docs/rpc.md` and `docs/json.md` — this document only pins the contract points verified on the rpi side (each has a corresponding test anchor). The v0.1.11 (Pi v1.10.0 parity) window changes no JSON/RPC wire method or payload shape: the upstream changes are provider, MCP, codemode, session, extension and TUI behavior covered by the other contracts, so this file remains a verification-only check for V111-07.

## Both modes share one conversion point

The event streams of print mode and RPC mode share the same conversion function (`crates/rpi/src/modes/json_event.rs::to_json_event`, mirroring upstream `json-event.ts`). The `message_update` wire format is therefore identical in both modes.

## First line: session header

The first line of both modes is the session header:

```json
{"type":"session","version":3,...}
```

## Event sequence

One prompt round emits `agent_start → message_start → message_update* → message_end → turn_end → … → agent_end` (retries/compaction/queued continuations may insert further rounds; `agent_settled` marks full quiescence).

`agent_settled` carries `aborted` (v0.1.7 / #10607): `true` when the run was cancelled (for example an Escape-triggered `abort`), `false` when it finished on its own — integrations can tell a cancelled run from a completed one without inspecting the transcript.

```json
{"type":"agent_settled","aborted":false}
```

## `message_update`: delta-only (v0.11 breaking change)

Since v0.11, `message_update` carries **only incremental deltas and constant-size metadata** — no cumulative fields:

- the top-level cumulative `message` field is gone, replaced by a constant-size `usage` (v0.1.4 / c93ea6ccf): the **cumulative** usage from the most recent provider report; when the provider only reports usage at completion, it stays zero during streaming;
- `assistantMessageEvent.partial` is gone;
- `toolcall_start` deltas carry a constant-size `id` and `toolName` (v0.1.4 / 830a0a59e), taken from the toolCall block of the stripped `partial.content[contentIndex]` — clients can label the tool call before the first argument delta arrives.

```json
{"type":"message_update","usage":{...},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Hello "}}
```

Key order is pinned: top level `type → usage → assistantMessageEvent`; `toolcall_start` deltas `type → contentIndex → id → toolName` (both match upstream's returned literals; `json_event.rs` unit tests assert them byte-for-byte).

Delta type table (`assistantMessageEvent.type`):

| Type | Meaning |
|------|---------|
| `text_start` / `text_delta` / `text_end` | text block start / increment / end |
| `thinking_start` / `thinking_delta` / `thinking_end` | thinking block start / increment / end |
| `toolcall_start` / `toolcall_delta` / `toolcall_end` | tool call start (with `id`/`toolName`) / argument increment / end |

Note: **`start` / `done` / `error` are no longer delta-type table entries** (removed in v0.11). `toolcall_end` carries the complete `toolCall` object (including optional `namespace`); `toolcall_delta` must be buffered and joined by the client per `contentIndex`.

### Client assembly rules

Clients that need live partial messages must assemble them: `message_start` provides the initial message, subsequent deltas apply by `contentIndex`; **`message_end.message` is the authoritative terminal state**. Do not rely on cumulative snapshots in intermediate events (they no longer exist on the wire).

## Prompt dispositions (`prompt` / `steer` / `follow_up`)

A successful `prompt` response means the prompt was accepted, queued, or handled — not that model work completed or started. The authoritative success response carries a per-input `data.disposition`:

```json
{"id":"req-1","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}
```

- `prompt` → `"handled"` (an extension command or an input handler consumed it; **no run started, so do not wait for `agent_settled` for this prompt**), `"queued"` (queued during streaming via `streamingBehavior`), or `"started"` (a run was launched).
- `steer` / `follow_up` → `"handled"` (an input handler consumed the message) or `"queued"`.

`prompt` accepts the optional `streamingBehavior` field (`"steer" | "followUp"`); when the agent is already streaming, one of the two is required and the message is queued accordingly:

```json
{"type":"prompt","message":"New instruction","streamingBehavior":"steer"}
```

`success: false` means the prompt was rejected before acceptance; failures after acceptance surface through the event stream, never as a second response for the same request id. After the response, keep consuming events — `agent_end` ends one run, while retries/compaction/queued work may follow; `agent_settled` (`{"type":"agent_settled","aborted":bool}`) marks quiescence and reports whether the run was cancelled.

## Queue commands and the Esc combination (`abort` / `clear_queue`)

### `abort`: responds only once idle

`abort` cancels the current run and **waits for the session to be fully idle (including compaction) before responding** (v0.1.4 / bea67d90d):

```json
{"type": "abort"}
```

Response:

```json
{"type": "response", "command": "abort", "success": true}
```

Note: `abort` itself does **not** drain the queue — steering/followUp items left in the queue keep driving the session after the abort. Send `clear_queue` first when a clean slate is needed.

### `clear_queue`: retrieve and drain the queues (v0.1.4 / a79b37334)

Takes out and clears the steering and follow-up queues, returning their texts:

```json
{"type": "clear_queue"}
```

Response:

```json
{
  "type": "response",
  "command": "clear_queue",
  "success": true,
  "data": {
    "steering": ["Change direction"],
    "followUp": ["Summarize when finished"]
  }
}
```

**Interactive Esc semantics**: a client implementing Esc should send `clear_queue` then `abort`, and restore the returned texts into its editor (the recommended combination per upstream docs/rpc.md:155-158). `clear_queue` only reads and drains the queues — it triggers no turn and is not coupled to abort; response ordering and queue-consumption semantics are the client's to compose.

## Extension text output (`ui.emitText`, v0.1.8 / ADR-0040)

`ui.emitText {text, validateOnly?}` is the command-text output channel for extensions (for example the statusline configuration/help text). It is **not** gated on `hasUI`:

- **RPC mode** (`--mode rpc`) emits the same fire-and-forget frame shape as `ui.notify`:

  ```json
  {"type":"extension_ui_request","id":"<uuid>","method":"notify","message":"statusline: help","notifyType":"info"}
  ```

- **`--mode json`** (print) emits the same frame on the raw stdout stream, interleaved with the session event stream; it does not invent a new event type.
- **`--mode text`** (print) writes the text plus one trailing newline to stdout.
- `validateOnly:true` checks the channel and writes nothing; use it before fetching data, opening an editor, or writing files.
- Write failures are fire-and-forget (like `ui.notify`): a broken stdout is recorded by the mode's output guard. RPC exits immediately with code 1 on the error notification; print maps it to exit code 1 at the end of the run. `emitText` itself does not report the write error.
- **TUI** routes the text to the notification area.
- **NullUi / subagent hosts** answer a structured `call` error whose message is exactly `unsupported-output`; callers must fall back instead of assuming output happened.

`hasUI` keeps its existing meaning: print/json bridges are output-capable but report `hasUI = false` (`is_noop`); only the interactive/RPC bridges report `hasUI = true`.

## Extension structured output (`ui.emitStructured`, v0.1.8 / ADR-0039)

`ui.emitStructured {method, data, validateOnly?}` is the machine-readable output channel for usage reports (V18-10). `method` is fixed:

- `usageText`: `data` is a string (multi-line report text).
- `usageReport`: `data` is a JSON object (single provider) or array (`all`). It is never encoded as a string.

Other methods, or a mismatched `data` type, answer a structured `invalidRequest` error before any output. The output matrix:

| Mode | `usageText` | `usageReport` |
|---|---|---|
| TUI | notification text | notification body is pretty-printed JSON |
| RPC | `extension_ui_request{method:"notify",message}` | `extension_ui_request{id,method:"usageReport",data}` |
| `--mode json` | same notify frame on raw stdout | same `usageReport` frame |
| `--mode text` | text plus one trailing newline | one compact JSON line, no wrapper |
| NullUi / subagent | `call` error `unsupported-output` | same |

Report objects always contain `schemaVersion:1`, `provider` and `stale`; `current`, `source`, `envelope` and `error` are optional. `source` is `network`, `cache` or (for the current-session token-only fallback) `local`; a cache miss keeps the three required fields and only omits `source`/`envelope`. Errors carry a fixed `kind` and an actionable `action`; no raw provider body, stderr, token or account id is included. `displayText`/`label`/`plan`/`unit` are script-authored display text: the host drops unknown envelope fields but does not content-filter script-chosen text, so provider scripts must not write credentials there.

`validateOnly:true` checks the output channel without producing anything. Commands call it **before** fetching usage data, so a NullUi/subagent session fails with `unsupported-output` before running a script or touching the network. Command output is not gated on `hasUI`.

TE53 consumers (`rpi-usage`): the plain `/usage` report is one `usageText` payload; `--json` is one `usageReport` object (or an array for `all`). A cache miss still carries `schemaVersion`/`provider`/`stale` plus a `cache-miss` error and omits `source`/`envelope`; a stale force failure carries `source:"cache"`, `stale:true`, the old envelope and the classified error. The unsupported-current-provider fallback is a `usageReport` with `source:"local"` and `localTokens:{input,output,cacheRead,cacheWrite,used}`, no envelope/error/quota fields, and it never runs a script. xAI is explicit-only: automatic footer refreshes never emit a supplier request, and only a non-cached user command can run its user→billing pair.

```json
{"type":"extension_ui_request","id":"<uuid>","method":"usageReport","data":{"schemaVersion":1,"provider":"deepseek","stale":false,"source":"network","envelope":{"schemaVersion":1,"provider":"deepseek","displayText":"CNY 9.99"}}}
```

## Backpressure and write errors

- Event writes in print/rpc mode go through a unified backpressure write path (`crates/rpi/src/core/output_guard.rs::RawStdout`): when the pipe peer consumes slowly, event sources are throttled naturally — events are never dropped, merged, or buffered unboundedly.
- On write failure (e.g. the peer closes the pipe) the process exits with **exit code 1**: RPC mode exits immediately on the first write error; print mode maps it to exit code 1 when the run ends naturally.

## Test anchors

| Contract | Anchor |
|------|------|
| delta-only conversion + `usage`/`id`/`toolName` increments (key order pinned) | `json_event.rs` unit tests (7) |
| quadratic-output regression (#7290) | `crates/rpi/tests/regression_7290_json_stream_linear.rs` |
| backpressure against a slow consumer | `crates/rpi/tests/json_rpc_backpressure_test.rs` |
| `ui.emitText` RPC/JSON frame + print newline + `validateOnly` + `unsupported-output` | `crates/rpi/src/modes/rpc/ui_bridge.rs` tests, `crates/rpi/src/modes/print_mode.rs` tests, `crates/rpi-ext-host/src/wasm/ui_dispatch.rs` tests |
| `ui.emitStructured` usageText/usageReport RPC/JSON/print/TUI/NullUi routing, `validateOnly`, one compact stdout line | `crates/rpi/src/modes/rpc/ui_bridge.rs` tests, `crates/rpi/src/modes/print_mode.rs` tests, `crates/rpi/src/modes/interactive/interactive_mode.rs` tests, `crates/rpi-ext-host/src/wasm/ui_dispatch.rs` tests |
| 33-command contract | `crates/rpi` `rpc_mode_test.rs` (20 contract tests) |
| `clear_queue` retrieve/drain + Esc combination (idle after clear_queue + abort; drained steering not consumed) | `rpc_mode_test.rs` `clear_queue_returns_and_purges_queues` |
| `prompt` disposition (`handled`/`queued`/`started`) + `streamingBehavior`; `steer`/`follow_up` two-state disposition; this document's field names/shapes | `rpc_mode_test.rs` `prompt_lifecycle_messages_state_stats`, `steer_follow_up_abort_during_streaming`, `prompt_extension_command_reports_handled_without_agent_settled`, `json_rpc_doc_pins_prompt_dispositions` |

## Ask-user-question inbound answer channel (TUI only)

The `rpi:ask-user:answer` extension-bus event is accepted only by the TUI host, which routes it to the open questionnaire by `toolCallId` and emits one `rpi:ask-user:answer-result` verdict (`ok`/`not_found`/`invalid_payload`/`invalid_answer`). RPC and print hosts answer every attempt with `unsupported_host`; they never synthesize dialog input. The channel is additive and does not change the JSON/RPC frame shapes above.
