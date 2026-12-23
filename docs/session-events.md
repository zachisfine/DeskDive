# Session Events Stream (Schema `1`)

DeskDive provides an optional, default-off, read-only ring buffer of structural session facts (`[session_events] enabled = true`). It lets local monitors, tests, and host tools observe execution lineage without capturing screen pixels, commands, or sensitive input.

## 1. Envelope and serialization

Every event is wrapped in `SessionEvent`:

```json
{
  "stamp": {
    "schema": 1,
    "instance_id": "00000000-0000-0000-0000-000000000000",
    "sequence": "1",
    "mono_us": "12345"
  },
  "session_id": "session-id",
  "fact": { }
}
```

- `SCHEMA = 1`.
- 64-bit identifiers and counters (`sequence`, `mono_us`, `review_id`, `policy_revision`, `first_missing`, `last_missing`, `report_id`, etc.) serialize as **decimal strings in JSON** and native integers in MessagePack.
- Cursor rule: callers start at `after = 0` and always advance their cursor to the last returned `stamp.sequence` (including `gap` records, whose `sequence` equals `last_missing`).

## 2. All 15 `SessionFact` variants

| Variant (`snake_case`) | Fields | Meaning |
| --- | --- | --- |
| `turn_opened` | `origin`, `binding` | A committed `ProposalOrigin` opened against `SurfaceBindingRef`. |
| `observation_published` | `observation`, `after_resume_of` | Clean `ObservationRef` published (linked to `PauseId` when resuming). |
| `view_delivered` | `view_id`, `delivery` | `FrameDelivery` receipt recorded for a delivered view. |
| `action_proposed` | `step`, `effect`, `evidence` | Resolved `StepRef` proposed with classified `Effect` and `EvidenceRefs`. |
| `policy_evaluated` | `step`, `decision`, `policy_revision` | `PolicyDecision` (`pass`, `require_review`, or `deny`) recorded for a step. |
| `review_settled` | `step`, `review_id`, `disposition`, `evidence` | `ReviewDisposition` (`accepted`, `rejected(ReviewRejection)`, or `unavailable`). |
| `actuation_settled` | `step`, `dispatch`, `adapter_received`, `application`, `held_inputs`, `evidence`, `reason` | Final dispatch outcome separated from adapter receipt, application settlement, held-input counts, and optional `RefusalCode`. |
| `verification_settled` | `step`, `disposition`, `evidence` | Post-action `VerificationDisposition` (`not_requested`, `confirmed`, `contradicted`, `uncertain`, `unavailable`). |
| `input_state_changed` | `step`, `held_inputs` | Transition in held key/button/modifier/unresolved counts during Hold or release. |
| `intervention` | `kind`, `interrupted_origin`, `prior_observation` | `InterventionKind::Paused` (with `PauseId` and `InterventionOrigin`) or `InterventionKind::Superseded` (with `SupersessionReason`). |
| `session_resumed` | `pause_id`, `resume_observation` | Closes a `PauseId` bracket upon explicit resume. |
| `authority_revoked` | `epoch` | `ExecutionEpoch` invalidated (stop, disconnect, or takeover). |
| `exchange_bound` | `origin`, `exchange` | Links a `ProposalOrigin` to its `ExchangeRef`. |
| `turn_closed` | `origin`, `outcome` | Terminal `CommandOutcome` recorded for a turn. |
| `gap` | `first_missing`, `last_missing` | Ring-buffer overrun dropped events in `[first_missing, last_missing]`. |

## 3. Core enums and bracketing rules

- **`HeldInputCounts`**: `{ state: HeldInputState, keys: u32, buttons: u32, modifiers: u32, unresolved: u32 }`. Reports counts only, never key identities.
- **`DispatchDisposition` (5 states)**: `not_dispatched`, `already_satisfied`, `dispatched`, `partial`, `uncertain`. Independent of `adapter_received`, `application` (`rejected | applied | partial | unknown`), and post-action verification.
- **`EntryEvidenceRef`**: `{ sampled_mono_us, source: EntrySource, state: EntryState, reason: Option<EntryReason> }` (closed enums only).
- **`PauseId` bracketing vs `Soft Preemption`**:
  - Physical takeover, operator pause, companion pause, monitor loss, and `ExternalOperator` signals emit `intervention.paused { pause_id, origin }`, closed later by `session_resumed { pause_id, resume_observation }`.
  - `Soft Preemption` (`committed_redirect`, `scene_invalidated`) emits `intervention.superseded { reason, retired_origin }` with **no** `PauseId` and no `session_resumed`.

## 4. Strict privacy exclusions

The event stream omits by construction:
- Screenshot rasters, crops, and image bytes
- Raw text commands, typed strings, and clipboard contents
- Held key identities or keycodes
- Free-form region labels, window titles, and verifier prose explanations
- Untrusted `ExternalSurface` feedback payloads

## 5. Reading events from the CLI or IPC

Enable collection in `deskdive.toml`:

```toml
[session_events]
enabled = true
```

Stream events from the running daemon with `deskdive events`:

```sh
# Start from sequence 0
deskdive events --jsonl --after 0

# Continue from the last seen stamp.sequence
deskdive events --jsonl --after 42
```

Programmatic IPC v2 clients call `ExternalRequest::ReadSessionEvents { client, after }` and advance their cursor to the final event's `stamp.sequence`.
