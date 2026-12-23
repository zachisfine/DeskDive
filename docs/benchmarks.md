# Benchmarks and Verified Platform Boundaries

All `v0.5.0` release measurements below come from verified stripped builds (`lto = "fat"`, `codegen-units = 1`, `opt-level = "s"`, `image`/`tiny-skia` `opt-level = 3`, `panic = "unwind"`, `strip = "symbols"`) and real platform runs. Unmeasured or hardware-gated paths are listed directly alongside passing numbers.

## Release binary sizes (`v0.5.0`, fat-LTO stripped)

All platforms share a single **`<= 21 MiB` (`22,020,096 B`)** unpacked stripped binary ceiling. Attribution review triggers above `19 MiB` or `+2 MiB` net growth over `v0.4.2`.

| Target | Stripped Bytes | MiB | Aligned `v0.4.2` Base | Delta vs `v0.4.2` | Headroom Below `21 MiB` |
| --- | ---: | ---: | ---: | ---: | ---: |
| **Linux x86_64** (`default`) | `17,144,432` | `16.350` | `14,388,472` | `+2,755,960` (`+2.628 MiB`) | `4,875,664` (`4.650 MiB`) |
| **Linux x86_64** (`--no-default-features`) | `16,088,144` | `15.343` | `13,438,720` | `+2,649,424` (`+2.527 MiB`) | `5,931,952` (`5.657 MiB`) |
| **Linux x86_64** (`--features wayland`) | `17,868,840` | `17.041` | `15,125,696` | `+2,743,144` (`+2.616 MiB`) | `4,151,256` (`3.959 MiB`) |
| **Linux x86_64** (`--no-default-features --features wayland`) | `17,483,768` | `16.674` | `14,730,320` | `+2,753,448` (`+2.626 MiB`) | `4,536,328` (`4.326 MiB`) |
| **Windows x64** (`x86_64-pc-windows-gnu`) | `15,110,144` | `14.410` | `12,515,328` | `+2,594,816` (`+2.475 MiB`) | `6,909,952` (`6.590 MiB`) |
| **macOS Apple Silicon** (`aarch64-apple-darwin`) | `14,140,840` | `13.486` | `11,756,616` | `+2,384,224` (`+2.274 MiB`) | `7,879,256` (`7.514 MiB`) |

Official CI-only targets (`aarch64-unknown-linux-gnu`, `x86_64-apple-darwin`, `x86_64-pc-windows-msvc`) are enforced against the same `22,020,096 B` unpacked ceiling in Release CI before artifact publication.

Growth attribution: all six targets stayed below the `19 MiB` watch line (`3.959` to `7.514 MiB` headroom) while crossing the `+2 MiB` growth review mark due to the unified `v0.5.0` adapters, `PolicyGate`, `ExternalSurface`, `SessionEventStream`, bounded operational logging, native Win32 ACL `private_fs`, `zeroize`, semantic snapshot providers, 8-locale UI copy, and safety audit fixes (`389` packages in `Cargo.lock`, `0` forbidden crates, `0` D-Bus crates under `--no-default-features`).

## Startup and peak RSS (CLI and helpers)

| Invocation | Platform | Wall Time | Peak RSS | Notes |
| --- | --- | ---: | ---: | --- |
| `deskdive --version` | Linux (`wayland` build) | `1.05 ms` | `6,236 KB` | `/usr/bin/time -v` |
| `deskdive doctor --json` | Linux (`wayland` build) | `1,701.84 ms` | `48,612 KB` | Full display and capability probe |
| Minimal evaluator subprocess (`/bin/sh`) | Linux | `2.39 ms` | `1,844 KB` | `printf '{"verdict":"pass"}\n'` baseline |
| `deskdive.exe --deskdive-uia-helper` | Windows 10 LTSC KVM | `69.09 ms` / `72.53 ms` | `11.57 MiB` (`12,128,256 B`) | End-to-end `FocusedEntry` and 27-node Notepad `Snapshot` |
| Linux AT-SPI2 semantic provider | Linux X11 / Wayland | In-process | No separate helper | Compiled out under `--no-default-features` |
| macOS AX semantic provider | Apple M4 (`macOS 27.0`) | `252.12 ms` timeout | In-process | Permanent hang containment check |

## Hold release and relinquishment timing (`t2 - t0 <= 100 ms`)

| Platform | Scenario | Measured `t2 - t0` | Status |
| --- | --- | ---: | --- |
| **Linux X11** (`native_linux_suite --features wayland`) | Release after XKB layout switch | `48.15 us` | PASS |
| **Linux X11** | Keymap invalidation | `808.796 us` | PASS |
| **Linux X11** | Cancel during drag | `637.557 us` | PASS |
| **Linux X11** | Priority release during drag | `395.116 us` | PASS |
| **Linux X11** | Cancel during Calm dwell | `702.964 us` | PASS |
| **Linux X11** | Remapped held key | `43.989 us` | PASS |
| **macOS Apple Silicon** (`macOS 27.0`) | `QuartzEventTap` release during permanent AX hang | `5.613708 ms` | PASS (synthetic tap) |
| **Windows 10 LTSC KVM** | Real QMP HID Escape during drag, modifier, and wait | `2.56667 ms` | PASS |
| **Linux Wayland** | Physical `evdev` hardware takeover | Not measured | Hardware-gated (no `/dev/input/event*` in container) |
| **macOS Apple Silicon** | Physical USB HID F8/Escape (`pid == 0`) | Not measured | Hardware-gated (remote host has no physical HID operator) |

## `PlaybackPrecision` behavior across platforms

Realtime and speech-output paths report `PlaybackPrecision` honestly (`Confirmed`, `Estimated`, or `Unknown` default). Setting `strict_confirmed_playback = true` on a provider fails configuration unless the backend confirms actual playback completion (`PlaybackPrecision::Confirmed`). Unconfirmed paths never fabricate completion timestamps or silently satisfy strict confirmation requirements.

## Four-platform verification summary (`v0.5.0`)

- **Linux (`default` and `--features wayland`)**: `2,118` top-level passed / `0` failed / `12` ignored (`+61` nested) on `default`; `2,258` top-level passed / `0` failed / `13` ignored (`+69` nested) on `--features wayland`; `--bin deskdive` `14/0/0` (`default`) and `15/0/0` (`wayland`); `fault_matrix_suite` `16/0/2` and `compound_stress_suite` `7/0/1` (incl. `48` fault cycles, `100k` log flood/rotation, `SIGKILL` recovery); isolated `dbus-run-session` `native_linux_suite --features wayland` `48/0/1` (incl. X11 AT-SPI2 live window identity protection, `1 kHz` XTEST burst, slow XI2 cadence); `engine/vlx` pytest `74 passed, 3 skipped`.
- **macOS (`macOS 27.0`, Apple M4, 4K 2x Retina)**: `lib 549/0/7`, `attached_failure_suite 2/0`, `control_suite 205/0`, `issue1_gemini_suite 44/0`, `logging_suite 28/0`, `models_brain_suite 113/0`, `realtime_suite 20/0`, `tui_suite 23/0` (`0` failed, `0` release warnings), plus Aqua GUI `3/3` `ScreenCaptureKit` lib `--ignored` passes, `20/20` start/stop stress (RSS `213,440 -> 213,472 KB`), `5/5` `kill -9` recoveries (`KEYS=[] BTNS=[]`), `12/12` concurrent IPC, `0` crash reports.
- **Windows 10 Enterprise LTSC KVM (`19044`, `1920x1080`, `1.50x`, `EnableLUA=0`)**: `native_win32_suite.exe` `61/0/15` plus `8/8` live Session 1 `--ignored` passes (MSAA live-region delivery `73.26 ms` / `101.89 ms`, sub-120 wheel deltas, `1,000` `SendInput` reports in `309.53 ms`, reparse-point refusal, suspended Job Object reaping, untitled-window exclusion coverage, exact-HWND + DWM visible bounds, ineffective-WDA Hide fallback, `2.57 ms` QMP Escape), `private_fs::` lib suite `8/0/0` (populated legacy directory `OICI` propagation, elevated `TokenOwner` migration, `WRITE_OWNER`-free upgrades), live UIA helper (`69.09/72.53 ms`, `PeakWS 11.57 MiB`), `xhci-hotplug` (`DEVICE_DELETED`, PID `4388` preserved), `no-mouse` (`doctor 6/6`), `10/10` start/stop (`47,149,056 -> 47,194,112 B`), `5/5` `taskkill /F` (`0` stuck keys).
- **Linux Wayland Docker (`--network none --session wayland`)**: KWin `5.27.11` (`hud_visible: true`, `confirmation_available: false`, `frame_tap: "unavailable"`), GNOME Shell `46.0` (`hud_visible: false`, `frame_tap: "unavailable"`), and Sway `1.10.1` (`via grim`, `hud_visible: true`, `frame_tap: "unavailable"`, `record start` -> `no_ffmpeg`). Hyprland remains gated in headless Docker (`CBackend::create() failed`).

## Earlier `v0.4.x` reference baselines

Prior `v0.4.0` to `v0.4.2` reference benchmarks remain unchanged for historical comparison:
- Live X11 `1920x1080` `MIT-SHM` capture: `5.74 ms p50` / `8.71 ms p95`.
- Live X11 focus check: `2.3 us p50`.
- `SteelmanLabs/Dexter-1-0.8B` (`engine/dexter`, RTX 4090): `40.97 ms` cold -> `24.83 ms` paired-cache.
- `omlab/VLX-Decide-1.0-2B` (`engine/vlx`, RTX 4090): `403.71 ms p50`.
- Decider comparison (RTX 4090, 46-case fixture): `LiquidAI/d1-2B` `41/46` (`9.5 ms` text / `111.3 ms` vision), `StrandsAgents/strands-decider-E2B` `40/46` (`48.7 ms` / `135.0 ms`), `omlab/VLX-Decide-1.0-2B` `38/46` (`36.6 ms` / `171.7 ms`).

## Uncovered environments and gated items

- Wayland native input actuation (Stage 3), trusted confirmation (Stage 4), and physical `evdev` `t2 - t0` measurements.
- Windows effective `WDA_EXCLUDEFROMCAPTURE` positive readback (KVM basic display adapter returns `0`, exercising only the full-HUD Hide fallback), multi-display Windows exclusion, default-browser `open_url` delivery (offline image has no HTTP browser), end-to-end NVDA speech output, and Windows-host-built UIA helper test binaries (cross-compiled exe embeds Linux build-host `CARGO_BIN_EXE_deskdive`).
- macOS physical USB HID (`pid == 0`), multi-display spanning Retina capture, and native `x86_64-apple-darwin` hardware execution.
- Live physical-microphone acoustic clap gating, spoken Stop/redirect, and real-app protected-entry Frame Tap revocation (covered via synthetic-PCM and loopback suites).
- Hyprland on physical GPUs and GNOME without `wlr-layer-shell`.

Issues and PRs with `deskdive doctor --json` output are welcome.
