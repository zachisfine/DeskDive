# macOS Setup and Display Capture

DeskDive ships prebuilt archives for macOS Apple Silicon (`aarch64-apple-darwin`, `14,140,840 B` / `13.486 MiB` stripped in `v0.5.0` local Apple M4 build) and Intel (`x86_64-apple-darwin`, built by Release CI) alongside source builds via `cargo`. All targets sit under the `21 MiB` (`22,020,096 B`) stripped binary ceiling.

## First launch and permissions

- **Gatekeeper on downloaded binaries**: If macOS warns on the downloaded `deskdive` binary because it is not notarized yet, inspect it in System Settings -> Privacy & Security (Open Anyway) or clear the quarantine attribute after verifying `SHA256SUMS`:
  ```sh
  xattr -d com.apple.quarantine "$(command -v deskdive)"
  ```
- **Screen Recording and Accessibility**: macOS prompts separately for Screen Recording (display capture) and Accessibility (pointer and keyboard control). After enabling DeskDive in System Settings -> Privacy & Security, quit and reopen your terminal or coding agent host so the updated permissions apply.
- **Notch, safe-area HUD, and menu bar tray**: DeskDive reads `NSScreen.safeAreaInsets` and AppKit `visibleFrame` automatically to keep the pill, popover, and bottom-right companion inside the usable display area. Add extra top padding with `--hud-top-offset <PX>`. Left-clicking the monochrome template `NSStatusBar` icon opens Quick Controls; right-clicking opens the native menu.
- **Headless runs (`--headless` / `--hud auto`)**: `deskdive run --headless`, `deskdive mcp --headless`, and `deskdive mcp --print-config` skip AppKit initialization when you do not need the floating HUD.

## Display capture (`ScreenCaptureKit` and Quartz fallback)

- Prebuilt release archives and source builds use `ScreenCaptureKit` (`SCScreenshotManager`) on macOS 14 and later with verified HUD window exclusion, and fall back to Quartz on older macOS releases.
- Build from source with the macOS 14 SDK or newer. The Objective-C bridge (`build.rs`) defaults to `MACOSX_DEPLOYMENT_TARGET=11.0`, matching the release workflow.
- If you override `MACOSX_DEPLOYMENT_TARGET`, keep it below `14.0` to retain the runtime Quartz fallback on older systems.

## Bounded AX snapshots, Quartz Hold/Release, and app exclusion (`v0.5.0`)

- **Bounded read-only AX semantic snapshot**: Semantic reads (`snapshot` and `focused_entry`) run through a bounded worker with a `250 ms` timeout so a permanently hung Accessibility provider cannot stall capture or input release. Under a synthetic permanent AX hang on Apple Silicon M4 (`macOS 27.0`), the snapshot timed out cleanly at `252.12 ms` while `QuartzEventTap` released active inputs in `5.61 ms` (`<= 100 ms` bound).
- **Quartz press-time Hold/Release & physical F8**: `Bounded Hold` retains exact press-time keycodes and modifier transitions across release/clone cleanup, and recognizes physical Quartz F8 down/up events for conversational pointing hints (always taking precedence over companion hints).
- **Bundle-ID app-exclusion coverage**: `[privacy] excluded_apps` checks foreground application bundle identifiers; untitled windows participate in app-exclusion coverage checks (an empty title alone does not reject a window when its bundle identity resolves cleanly).

## Focused text-entry checks and IME

- **AX focus evidence**: DeskDive distinguishes unsupported attributes (`-25205`) from `kAXErrorNoValue` (`-25212`) across both the system-wide and foreground-application focus queries. Secure input, secure fields, conflicting focus, timeouts, `-25205`, and mixed results always block text entry while keeping key and button releases unblocked.
- **UnknownFocus confirmation**: By default (`[control] unknown_text_focus = "block"`), ambiguous focus blocks typing, printable keys, and paste. Opting into `"confirm"` offers a named single-operation local confirmation card only when both queries return `-25212` for the same stable foreground application and window, rechecking focus before each character and dismissing idle reviews on focus drift or protection.
- **Inline IME composition**: `NSTextInputClient` preedit, underline, selection range, replacement range, UTF-16 surrogate pairs, single commit, Escape cancellation, and hide/restore preservation use dual-architecture (`x86_64` `objc_msgSend_stret`, `arm64` `objc_msgSend`) calling conventions.

## Verified on Apple Silicon (`v0.5.0`)

Tested on bare-metal Apple M4 (`macOS 27.0 (26A428)`, `4K 3840x2160` 2x Retina, `1920x1080` logical):
- `v0.5.0` release build: `14,140,840 B` (`13.486 MiB`) stripped (`strip -x`), `0` release warnings and `0` `fetch_update` warnings on `rustc 1.100.1`.
- Workspace & Aqua GUI suites: `lib 549/0/7`, `attached_failure_suite 2/0`, `control_suite 205/0`, `issue1_gemini_suite 44/0`, `logging_suite 28/0`, `models_brain_suite 113/0`, `realtime_suite 20/0`, `tui_suite 23/0` (`0` failed on final RC), plus prior `v0.5.0` Aqua GUI `3/3` `ScreenCaptureKit` lib `--ignored` checks (`0.52 s`, `0.19 s`, `0.50 s`), `6/6` automatable `native_macos_suite` `--ignored` checks (including `ime_input.m`, Quartz hold/release, AX secure field blocking, untitled/unidentified exclusion, and permanent AX hang containment).
- Live CLI, MCP, events, and recording: `doctor --json` `6/6 ok: true`, `self-check --json` all `true`, `desktop_observe(include_image=false)` returning live AX semantic tree, `overlay_annotate` + clean JPEG isolation (`0` HUD/shape pixels leaked), `events --jsonl --after 0` emitting Schema `1` `SessionFact` lines, VideoToolbox H.264 recording, and `connect` UTF-8 BOM preservation.
- Stress & visual inspection: `20/20` repeated start/stop cycles (RSS `213,440 -> 213,472 KB`), `5/5` `kill -9` socket recoveries (`KEYS=[] BTNS=[]` pre-cleanup), `12/12` concurrent IPC requests, `0` crash reports, and crisp 2x Retina Pill, Guide, `REC`, and German TUI renders.
- Hardware-gated items not exercised on this single-display remote host: physical USB HID keyboard F8/Escape (`pid == 0`), `screen_capture_kit_multiple_displays`, and native `x86_64-apple-darwin` hardware execution (Intel binaries are built in GitHub Release CI).

## Multi-display opt-in verification

With two extended displays connected and Screen Recording permission granted, leave a visible window on screen and run the live opt-in tests from the repository root:

```sh
cargo test --locked --lib screen_capture_kit_ -- --ignored --test-threads=1
```

If a display disappears mid-run or `ScreenCaptureKit` cannot identify every requested HUD window, capture fails explicitly instead of returning stale coordinates or capturing the visible HUD. Pass `monitor_id` in `desktop_observe` to target a single display.
