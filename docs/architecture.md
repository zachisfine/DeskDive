# Architecture and Extension Guide

DeskDive `v0.5.0` organizes the codebase into decoupled layers with unified execution lineage, explicit capability negotiation, and strict isolation between clean observations, human supervision, and external adapters.

## System overview

```mermaid
flowchart TB
  subgraph E["1. Entry Points"]
    UI["deskdive ui\n(Wizard + 4-view TUI)"]
    CLI["CLI commands\n(incl. events --jsonl, --json)"]
    MCP["deskdive mcp / connect\n(Persistent client registration)"]
    ACP["Local ACP uplinks\n(deprecated; frozen for removal)"]
    HUD["Native HUD & Tray\n(Pill, Companion, Confirm, AnnotationLayer)"]
  end

  subgraph C["2. Resident Daemon, Host & Policy"]
    IPC["Local IPC v2\n(0700 Unix socket / SID-locked Named Pipe)"]
    HOST["ExternalHost & ExternalTurn\n(Idempotency, ObservationViewport, priority Release)"]
    CLAIM["Single-writer DesktopClaim\n(runtime.lock)"]
    OWNER["Owner / Authority / PolicyGate / Motion\n(Execution lineage, Bounded Hold, Soft Preemption)"]
    EV["SessionEventStream\n(Schema 1, default off)"]
  end

  subgraph M["3. Five-Role Inference & Session Context"]
    CTX["SessionContext\n(Append-only prompt epochs, handover projections)"]
    CAT["Catalog & RoutePlan\n(version = 1 TOML, 0600 credentials)"]
    EX["Bounded HTTP & Realtime WebSocket\n(FrameDelivery barrier, VoiceOutput)"]
  end

  subgraph S["4. Surfaces & Supervised Helpers"]
    X11["Linux X11\n(MIT-SHM, XTest, XI2, AT-SPI2)"]
    WL["Linux Wayland\n(ScreenShot2 / Portal, layer-shell)"]
    MAC["macOS\n(ScreenCaptureKit, CGEvent, AX worker, AppKit)"]
    WIN["Windows\n(Win32, UIA Job Object helper, DWM, ShellExecuteExW)"]
    EXT["ExternalSurface\n(Fixed gestures, RGB3/I420/JPEG/REPT)"]
    TAP["Frame Tap & Recording\n(Default off, clean-only, revocable)"]
  end

  E --> IPC --> HOST --> CLAIM --> OWNER
  OWNER --> EV
  OWNER --> CTX --> CAT --> EX
  OWNER --> S
  HUD --> OWNER
```

## Core architectural boundaries

1. **Entry points (`src/cli/`, `src/tui/`, `src/mcp.rs`, `src/connect/`, `src/overlay/`, `src/tray/`)**
   All human and agent surfaces route through the same host and daemon contracts. `deskdive connect` uses a compiled host descriptor table with shared leading UTF-8 BOM handling and atomic replacement (preserving BOM bytes on edited files). `src/overlay/` separates `AnnotationLayer` (retained bounds across repaints and monitor switches, normalized rectangles, optional hover-clear, `PointerHint` rings) and independent HUD monitor selection (`[ui] hud_monitor` / `--hud-monitor`) from control authority. Guide mode renders annotations with zero desktop execution.

2. **Resident daemon, external host, and idempotency (`src/daemon/`, `src/host/`)**
   A single background process owns the active desktop session under `DesktopClaim` (`runtime.lock`). Local IPC v2 runs over a `0700` Unix domain socket (with `$XDG_RUNTIME_DIR` or `/tmp/deskdive-<uid>-<hash>` fallback when `$HOME` exceeds `SUN_LEN`) or a current-SID-restricted Windows Named Pipe. `ExternalHost` separates explicit persistent client registration (`RegisterClient` / `RetireClient`) from short-lived IPC requests, coordinates `ExternalTurn` lifecycles, preserves canonical mutation idempotency (`GetResult`), exposes `HostCapabilities` (including `SurfaceCapabilities` and `semantic_only`), and issues priority scoped `Release` / `ReleaseAll` without queueing behind an active Hold.

3. **Unified execution lineage, policy, and control (`src/control/`)**
   `Owner`, `Authority`, `PolicyGate`, and `Motion` track every step from `ProposalOrigin` and `StepRef` through `EvidenceRefs` (`EntryEvidenceRef` closed enums) and a 5-state `DispatchDisposition` (`not_dispatched`, `already_satisfied`, `dispatched`, `partial`, `uncertain`) separate from adapter receipt, application settlement, and post-action verification.
   - `PolicyGate` evaluates `[policy]` rules (plus optional supervised `[policy.external]` evaluator) and `require_verified_non_protected_entry` precedence before actuation while leaving cleanup and key release unblocked.
   - `Bounded Hold` (`Reserved -> Pressing -> Held -> Releasing -> Released / ReleasePending`) limits held input duration (`[control] max_hold_ms`, default `250`, hard max `1000`) and guarantees unconditional release.
   - `Soft Preemption` distinguishes `Superseded` (`committed_redirect`, `scene_invalidated`) from `Paused` (`PauseId` bracketing) so committed redirects keep deadlines and progress guards without inventing a physical pause.
   - Live effect-edge preflight checks target/hit/focus evidence right before press edges. Physical takeover (`Physical`) beats companion hints (`PointerHint`), synthetic inputs (`Synthetic`), and external injected input (`ExternalInjected`).

4. **Session context, five-role inference, and realtime sync (`src/context/`, `src/models/`, `src/config/`)**
   `Owner`-managed `SessionContext` maintains typed task state, objectives, and pinned anchors outside append-only prompt epochs, projecting role-specific handovers without leaking raw rasters or adapter payloads. `Catalog` resolves `deskdive.toml` (`version = 1`) into a `RoutePlan` across bounded HTTP and interactive WebSocket exchanges. Realtime adapters enforce `ImagePrerequisite`, recipient-specific `FrameDelivery` barriers (1 s fallback without blocking voice interruption), local-first cancellation, per-recipient adaptive pacing, verified `supports_store_false` client replay, and optional `/v1/audio/speech` `VoiceOutput`.

5. **Surfaces, framing, semantic snapshots, and supervised helpers (`src/desktop/`, `src/surface/`, `src/subprocess/`)**
   - `ObservationIndex` and `ObservationViewport` track up to 64 pixel-free observation records and up to 16 half-open `ViewRegion` tiles with integer rounding for both pixel-center projection and half-open crop coverage, rejecting stale or expired contexts (`stale_context`, `observation_expired`, `stream_stalled`).
   - Shared local frame records (`src/surface/frame.rs`) carry MessagePack metadata plus `RGB3`, `I420`, `JPEG`, or `REPT` payloads under a 32 MiB per-session budget with a 1-in-flight / 1-successor mailbox per recipient.
   - `ExternalSurface` binds one exclusive surface (`ExternalCapture` or opt-in `ExternalControl` with fixed gestures only, zero dynamic ops, `<= 4 KiB` read-only feedback, `SceneInvalidated`, and `ExternalOperator` signals).
   - Default-off `Frame Tap` shares clean excluded frames only when HUD visibility and exclusion coverage are verified, revoking immediately on protection, review, pause, takeover, or stop.
   - `src/subprocess/` supervises external evaluators, UIA helpers, and external surface adapters with `env_clear()` allowlists, Unix process groups, or Windows suspended Job Objects (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), bounded I/O, and clean reaping.
   - Fault-contained semantic snapshots (`src/desktop/semantic/`) separate `snapshot` from `focused_entry` across X11/Wayland AT-SPI2 (`zbus`, disabled under `--no-default-features`), macOS bounded AX worker, and Windows out-of-process UIA helper. `[privacy] excluded_apps` rejects excluded or unidentified windows before semantic reads or crops.
   - Operator recording (`src/recording/`) and Still Export (`src/screenshots.rs`) remain completely separate from AI observations and memory.

6. **Passive event stream, operational logging, and private storage (`src/session_events/`, `src/logging/`, `src/private_fs/`, `src/telemetry/`)**
   When `[session_events] enabled = true`, `LocalSessionEvents` emits Schema `1` read-only `SessionFact` records (15 variants including `InputStateChanged` and `Gap`) while excluding rasters, raw commands, key identities, region labels, and adapter payloads. Operational logs (`src/logging/`) run off a bounded background writer with redaction, rotation, domain filters (`--log` / `[logging]`), and diskless fallback (`max_file_bytes = 0` or `stderr` defaults for management commands). Secrets live in environment variables or `0600` / native Win32 ACL storage (`src/private_fs/`) with `zeroize` buffer clearing on drop. Realtime barge-in recovery allows bare `Inspect` and `Wait` rebinding (`src/control/owner/dialogue.rs`), and Wayland physical takeover tracks clickpad buttons and slow motion rings (`src/control/owner/intervention.rs`). Local ACP uplinks (`src/daemon/acp.rs`) are frozen and deprecated for removal in the next release.

## Where to extend DeskDive

| Task | Primary files |
| --- | --- |
| Add or adjust a model provider protocol | `src/models/catalog.rs`, `src/models/brain/`, `src/models/exchange/` |
| Add a local decision or verify backend | `src/models/decider/`, `src/models/verify/`, `engine/vlx/` |
| Adjust execution lineage, policy, or Hold | `src/control/lineage.rs`, `src/control/policy.rs`, `src/control/hold.rs`, `src/control/owner/` |
| Extend external host IPC or MCP dispatch | `src/host/external.rs`, `src/host/external/`, `src/mcp.rs`, `src/daemon/server.rs` |
| Implement an external surface adapter or frame format | `src/surface/external.rs`, `src/surface/frame.rs`, `src/surface/pacing.rs`, `src/surface/tap.rs` |
| Adjust supervised subprocess containment | `src/subprocess/mod.rs`, `src/subprocess/unix.rs`, `src/subprocess/windows.rs` |
| Fix semantic snapshot providers | `src/desktop/semantic/atspi.rs`, `src/desktop/semantic/ax.rs`, `src/desktop/semantic/uia.rs` |
| Fix platform desktop or overlay backends | `src/desktop/{x11,wayland,macos,win32}/`, `src/overlay/` |
| Adjust CLI, TUI, or host config registration | `src/cli/`, `src/tui/`, `src/connect/` |
| Update 8-locale UI copy | `src/i18n/catalog.rs`, `src/ui_copy.rs` |

See also [`host-protocol.md`](./host-protocol.md), [`realtime.md`](./realtime.md), [`session-events.md`](./session-events.md), [`windows.md`](./windows.md), [`macos.md`](./macos.md), and [`wayland.md`](./wayland.md).
