# Realtime Exchanges, Lifecycle Capabilities, and Voice Output

DeskDive keeps realtime voice/vision streaming deterministic by separating capability declaration, clean frame delivery synchronization, local-first cancellation, and playback precision.

## 1. Protocol-first capability declaration

Each interactive provider exposes `InteractiveCapabilities` (absent declarations confer no capabilities):

- Media & tools: `audio_input`, `audio_output`, `vision`, `tools`, `max_image_size`, `max_fps`
- Synchronization: `image_prerequisite`, `continuation` (`ToolResponse` or `ResponseCreate`)
- Control & retention: `cancellation`, `truncate`, `cumulative_ack`, `no_store`, `resume`, `usage` (`Live`, `PerRequest`, `Cumulative`, `Unknown`)

Lifecycle-capable HTTP/aggregate providers explicitly opt into operations via `[providers.<name>.lifecycle]`:

```toml
[providers.my_bridge.lifecycle]
install_snapshot = false
drain = false
frame_delivery = false
pointing = false
```

Unsupported operations return a typed unsupported error rather than silently dropping state.

## 2. `ImagePrerequisite` and action-dependent frame delivery

Realtime models differ on whether an image may precede user input on a fresh session:

- `ImagePrerequisite::None`: image upload is permitted immediately.
- `ImagePrerequisite::AudioSent`: requires a successful audio write on the current session first.
- `ImagePrerequisite::AudioOrTextSent`: requires either a successful audio or text write on the current session first (used where text turns are permitted before uploading images).

After an action executes, `PendingVisualContinuation` coordinates the model's continuation (`toolResponse` on Gemini Live, `response.create` on OpenAI/Qwen Realtime) using `FrameDelivery`:

- Matches exact `recipient`, `frame` (`FrameSequence`), `source` (`ObservationRef`), `view`, and optional `acknowledged_baseline` (`REPT`).
- Verifies that `exchange`, `origin`, and `scene_revision` still match the active response binding; retired bindings fail with `frame_delivery_unavailable` instead of resuming on a later speech stop.
- Enforces a **`1 s` deadline cap** (clamped to `turn_deadline`), returning `frame_delivery_timeout` on expiry without ever blocking voice interruption or local stop.

## 3. Local-first cancellation and `Soft Preemption`

- Spoken Stop, physical takeover, and cancel clear local playback and execution authority **before** sending upstream cancel frames.
- Stale responses from retired exchanges are fenced so delayed deltas or tool calls cannot mutate the new turn.
- `Soft Preemption` (`committed_redirect` or `scene_invalidated`) retires the superseded origin while keeping deadlines and progress guards intact, without synthesizing a physical pause.

## 4. Per-recipient adaptive frame pacing

Each frame recipient maintains its own `FrameMailbox` (`1` in-flight frame + `1` replaceable successor) and independent pacing rate (`max_fps` capped at `30`, default `15`). Slow recipients drop intermediate queued frames cleanly rather than stalling fast consumers or exceeding the `32 MiB` per-session `FrameBudget`.

## 5. Conversational mode (`tools = false`)

Setting `tools = false` under `[providers.<name>]` disables structured tool-execution routes cleanly so conversational voice/vision sessions can operate without triggering tool-capability validation errors.

## 6. Native Direct continuity and `supports_store_false`

Bounded HTTP and Native Direct exchanges project `Owner`-managed `SessionContext` onto append-only prompt epochs (no mid-epoch merge or pruning that would break prefix stability).

- Client-managed Responses replay is verified by `verify_client_replay()` before any payload leaves the host:
  - Requires `supports_store_false = true` explicitly confirmed in `[providers.<name>]`.
  - Requires `"store": false` in the outbound body.
  - Rejects bodies carrying `previous_response_id` or `conversation`.
- Missing confirmation fails configuration cleanly rather than assuming endpoint compliance.

## 7. Playback precision and optional `/v1/audio/speech` `VoiceOutput`

`PlaybackPrecision` tracks how accurately audio playback completion is known:
- `Confirmed`: actual audio hardware/output render confirmation reached the cursor.
- `Estimated`: wall-clock estimate only.
- `Unknown` (default): unconfirmed output.

Setting `strict_confirmed_playback = true` on a provider fails validation unless the route reports `PlaybackPrecision::Confirmed`.

Optional `[voice_output]` synthesizes committed final replies through an external `/v1/audio/speech` endpoint (PCM output) while remaining disabled by default and automatically suppressed whenever the active Brain emits audio itself. See [`configuration.md`](./configuration.md) for TOML fields.
