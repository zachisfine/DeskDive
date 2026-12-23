# Host Protocol, ExternalSurface, and Companion Reference

DeskDive's IPC v2 protocol connects persistent external clients (such as MCP hosts or local orchestrators), headless runners, companion UIs, and exclusive `ExternalSurface` adapters to the single-writer `Owner`.

## 1. Persistent client lifecycle and `ExternalRequest`

Short-lived IPC requests do not define client identity. External hosts register explicitly via `RegisterClient`, receive `ExternalReply::Registered(HostCapabilities)`, and clean up with `RetireClient`. All 64-bit identifiers (`RequestId`, `ViewId`, `surface_id`, `binding_generation`, `sequence`, `turn_id`, `proposal_id`, `report_id`) serialize as **decimal strings in JSON** and native integers in MessagePack.

`ExternalRequest` variants (`snake_case`, `deny_unknown_fields`):

| Variant | Purpose |
| --- | --- |
| `register_client` / `retire_client` | Allocate or retire a `ClientId` scope. |
| `begin_turn` / `take_command` / `finish` | Coordinate `ExternalTurn` lifecycle (`Working`, `Executing`, `Reviewing(ReviewId)`, `Finished`, `Cancelled`). Grants and approvals always stay with `Owner`. |
| `observe` | Capture image + `ObservationViewport` (`include_image` defaults to `true`). Setting `include_image: false` requests a semantic-only `SemanticSnapshot` where supported and **rejects** `monitor_id`, `roi`, `max_size`, and `since_observation_id`. |
| `crop` | Request a region crop from an existing `ObservationRef` (retains original raster before delivery scaling). |
| `annotate` | Update Guide-mode `AnnotationLayer` with zero execution authority. |
| `act` | Submit `ExternalAction` (`update` or bounded `hold`) bound to `ObservationRef`, `CoordinateSpace`, and `SubmitOptions`. |
| `release` / `release_all` | Priority scoped release of one `StepRef` or all held inputs. Never queues behind an active Hold. |
| `wait` / `verify` | Wait up to `duration_ms` or run verification for a `StepRef`. |
| `get_result` | Look up canonical mutation state (`pending`, `in_flight`, `begun`, `command`, `submitted`, `completed`, `refused`) by `RequestId`. |
| `companion` | Send sequenced `CompanionSignal` hints (never grants approval). |
| `read_session_events` | Read Schema `1` `SessionEvent` records after cursor `after`. |

`ExternalReply` returns `registered`, `image` (`ObserveResult` + `ObservationViewport`), `semantic` (`SemanticSnapshot`), `result` (`RequestState`), `status` (`SecondaryStatus`), or `events` (`Vec<SessionEvent>`).

## 2. `HostCapabilities`, `SurfaceCapabilities`, and `action_admission`

`HostCapabilities::for_client(client)` negotiates capabilities down from `Owner` and the bound surface:

- `surface`: `SurfaceCapabilities { kind, binding_generation, gestures, max_hold_ms, frame_formats, regions }`.
  - `kind`: `native`, `external_capture`, or `external_control`.
  - `gestures`: `{ move, click, drag, scroll, key, hold, text }`.
  - `max_hold_ms`: capped at `1000` (`0` when Hold or priority `Release` is unavailable).
- `operations` (`HostOperations`): `observe`, `semantic_only`, `crop`, `annotate`, `act`, `release`, `wait`, `verify`, `get_result`, `external_turn`, `take_command`, `companion`, `read_session_events`.
  - `semantic_only` is enabled only when `observe` is true and `kind == native`.
  - On `external_capture`, `gestures` are cleared and `act`, `release`, and `action_admission` are forced to `false`.
- Top-level flags: `intervention`, `confirmation`, `preflight`, `client_scope`, `action_admission`, `text_entry`.

Headless `Standard` mode keeps `observe`, `act`, and `release` available as supported by the surface, while setting `confirmation: false`. Any action requiring local approval immediately returns `confirmation_unavailable` instead of blocking indefinitely or bypassing review.

## 3. Canonical mutation idempotency

Mutations (`BeginTurn`, `TakeCommand`, `Annotate`, `Act`, `Release`, `Finish`) compare exact normalized `CanonicalMutation` payloads within `(instance, session, client, turn)`. Replaying an identical `RequestId` returns the existing `RequestState` without double-dispatch; reusing a `RequestId` with a different payload returns `idempotency_conflict`.

## 4. `RefusalCode` and `PolicyDecision`

Exact `RefusalCode` values (`snake_case`):

- Admission & review: `confirmation_unavailable`, `input_unavailable`, `intervention_unavailable`, `protected_entry`, `entry_evidence_required`
- Freshness & preflight: `stale_target`, `stale_context`, `observation_expired`, `stream_stalled`, `preflight_unavailable`
- Policy & adapters: `policy_denied`, `policy_unavailable`, `surface_revoked`, `adapter_unavailable`, `helper_containment_unavailable`
- Protocol & delivery: `idempotency_conflict`, `result_unavailable`, `frame_delivery_unavailable`, `frame_delivery_timeout`

`PolicyDecision` evaluates to `pass`, `require_review { source, reason }` (`source`: `local_policy | entry_evidence | external_evaluator`; `reason`: `action_restricted | unknown_focus | evaluator_requested`), or `deny(PolicyReason)` (`app_not_allowed`, `url_host_not_allowed`, `action_not_allowed`, `identity_unavailable`, `protected_entry`, `entry_evidence_required`, `external_denied`, `evaluator_unavailable`, `expired`). Cleanup and key release bypass policy evaluation.

## 5. `ObservationViewport` and `ViewRegion`

Every image observation carries an `ObservationViewport`:
- `view_id`, `source` (`ObservationRef`), `source_bounds` (`Rect`), `source_raster` `(u32, u32)`, `crop` (`Rect`, half-open in source raster pixels before delivery scaling), `delivered_raster` `(u32, u32)`, `topology_revision`, `layout_revision`, and up to `16` non-overlapping half-open `ViewRegion` tiles (`{ id, x, y, w, h, source_width, source_height }`).
- `CoordinateSpace` selects either `source_normalized` or `view_normalized(ViewId)`.
- Pixel centers project with inclusive endpoint integer rounding; crop coverage uses half-open ceil/floor integer rounding so partial edge pixels are never lost.
- Up to `64` pixel-free observation records stay indexed in `ObservationIndex` to detect `stale_context`, `observation_expired`, and `stream_stalled`.

## 6. `ExternalSurface` wire contract and local frame framing

An external surface binds exclusively via a lock file (`ExternalSurface::attach`) as either `external_capture` or opt-in `external_control` (`[surface.external] allow_control = true`, text separately gated by `allow_text = true`).

- **Fixed gestures only** (`SurfaceGesture`): `Move`, `Click`, `Drag`, `Scroll`, `Key`, `Hold`, and literal `Text` (no dynamic ops).
- **Control messages (`RuntimeMessage`)**: `describe`, `capture`, `dispatch`, `cancel { binding, step }`, `release_all`, `revoke`, `health_challenge`, `frame_ack`, `close`.
- **Adapter messages (`AdapterMessage`)**: `description`, `frame` (followed immediately by one binary `LocalFrame` record), `received`, `settled` (`AdapterSettlement`), `invalidated` (`SceneInvalidated`), `external_operator` (`binding`, `report_id`), `health_response`, `frame_ack`, `close`.
- **Read-only feedback cap**: `AdapterSettlement.feedback` is flat untrusted `BTreeMap<String, Scalar>` (`bool | number | string`), capped at **`4,096` bytes** and **`32` fields**.
- **Binary `LocalFrame` record (`src/surface/frame.rs`)**:
  - Header: `u32be length` (excluding itself), `u16be metadata_length`, MessagePack `FrameMetadata` (`<= 8 KiB`), 4-byte format tag (`RGB3`, `I420`, `JPEG`, or `REPT`), and payload (`<= 8 MiB`).
  - Limits: `MAX_PIXELS = 2,097,152`, `MAX_DIMENSION = 8,192`, `MAX_FPS = 30` (default `15`), shared per-session `FrameBudget = 32 MiB`.
  - Each recipient uses a `1`-in-flight / `1`-successor `FrameMailbox` with explicit `FrameAck::Delivered(seq)` or `FrameAck::Skipped(seq)`.
  - `REPT` references an acknowledged base sequence (`repeat_base`) with matching binding, bounds, dimensions, `layout_revision`, and `source_revision`. Passive frames keep observation ID `0` on the metadata struct and cannot establish a foreground repeat base; wire frame sequence IDs start at `1`.

## 7. `Frame Tap` sharing and revocation

Default-off (`[frame_tap] enabled = false`) local frame sharing emits clean excluded frames only when the HUD is visible and capture exclusion is verified. It revokes immediately and discards queued/repeat-base frames on protected entry, confirmation review, pause, takeover, or stop.

## 8. `CompanionSignal`, `PointerHint`, and IPC v2 error reporting

`CompanionSignal` (`snake_case`, `deny_unknown_fields`): `request_status`, `pause`, `stop`, `submit_prompt { text }`, `voice_gate_hint { open }`, and `pointer_hint(PointerHint)`.

`PointerHint` binds to `{ source, display_id, bounds, topology_revision, point, ttl_ms }` (TTL measured from local receipt, independent of the companion clock). Physical F8 and takeover always preempt companion hints. `SecondaryStatus` returns `{ state, pause_cause, active, recording, microphone_active, pending_review }`.

Local IPC remains at `IPC_PROTOCOL_VERSION = 2`. `DaemonStatus` exposes `prompt_report: true` so attached clients can send `PromptWithReport { text, nonce }` (matching the active daemon instance nonce) and receive both the terminal `CommandOutcome` and any typed `FailureDetail`, including when a terminal failure follows `AppliedUnverified`. Session status snapshots also expose `error_pause: bool`, distinguishing an error-triggered pause (when `pause_cause` is `None`) from an operator or physical takeover pause.

See [`session-events.md`](./session-events.md) for the read-only event stream and [`realtime.md`](./realtime.md) for interactive model synchronization.
