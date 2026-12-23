# Windows Setup, UIA Helper, and Capture Isolation

DeskDive supports Windows 10 and Windows 11 (`x86_64`) with a current-SID-locked Named Pipe IPC endpoint, DPI-aware layered HUD rendering, supervised out-of-process UI Automation (UIA) reads, and native URL launching. Stripped `x86_64-pc-windows-gnu` builds measure `15,110,144 B` (`14.410 MiB`), well below the `21 MiB` (`22,020,096 B`) ceiling.

## Suspended Job Object helper supervision (`src/subprocess/windows.rs`)

External evaluators, external surface adapters, and the out-of-process UIA helper run under a Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`:

- Child processes start suspended, are assigned to the Job Object (`CreateJobObjectW` + `SetInformationJobObject` + `AssignProcessToJobObject`) before resuming, and run with a cleared environment allowlist.
- Closing or cancelling the supervisor terminates the entire job (`TerminateJobObject`), reaping both the leader process and any descendants holding stdout/stderr handles so pipe reads never hang.

## Out-of-process UIA semantic snapshot (`deskdive.exe --deskdive-uia-helper`)

To isolate COM/MTA stalls and protect sensitive fields, Windows semantic snapshots (`snapshot` and `focused_entry`) run inside a supervised helper invoked with `--deskdive-uia-helper`:

- Reads properties via `windows` `0.62.2` `GetCurrentPropertyValueEx` and checks unsupported attributes with `CheckNotSupported` (no manual COM vtable offset arithmetic).
- Separates `Unavailable` (helper/query unsupported or failed) from `Protected` (confirmed password or sensitive field) so privacy protection persists rather than collapsing into generic missing data.
- Enforces `[privacy] excluded_apps` using native process/window identity; untitled windows participate in app-exclusion coverage checks (an empty title alone does not reject the window when identity resolves cleanly).
- On Windows 10 Enterprise LTSC KVM (`19044`), live `FocusedEntry` and `Snapshot` queries against foreground `notepad.exe` returned the exact HWND, app name, PID, process lifetime, `protected: false`, and all 27 Notepad UIA nodes (`69.09 ms` end-to-end `FocusedEntry`, `72.53 ms` end-to-end `Snapshot`, working set `11,501,568 B`, peak working set `12,128,256 B` / `11.57 MiB`).

## Window geometry and exact-HWND focus checks

- **`DWMWA_EXTENDED_FRAME_BOUNDS` separation**: Visible window bounds read via `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)` (alongside `DWMWA_CLOAKED`) are exposed as separate visible metadata and never silently shift screenshot capture coordinates.
- **Exact-HWND foreground verification**: Foreground focus checks reconcile the exact window handle before admitting text entry or re-evaluating pending confirmation cards, preventing title-collision ambiguity across windows or multi-monitor setups.

## Capture exclusion and Hide fallback

- When Windows display affinity (`SetWindowDisplayAffinity` / `GetWindowDisplayAffinity`) is effective, optional `[ui] share_annotations = true` allows sharing only the separate non-interactive passive annotation layer. Pill, Panel, Canvas, Confirm, review previews, and `REC` remain strictly excluded.
- When `GetWindowDisplayAffinity` returns `0` (for example on virtual basic display adapters such as `Microsoft Basic Display Adapter` inside offline VMs), DeskDive refuses passive-layer sharing and falls back to hiding every HUD layer during capture.

## Native `open_url` (`ShellExecuteExW`)

`open_url` invokes `ShellExecuteExW` directly (`src/desktop/win32/launcher.rs`) instead of spawning a shell script, allowing clean launch and foreground activation of the registered default handler without shell quoting hazards.

## UTF-8 BOM preservation in `deskdive connect`

Windows PowerShell and editors frequently write JSON config files starting with a UTF-8 BOM (`EF BB BF`). `deskdive connect` normalizes the BOM when parsing, updates only the DeskDive entry atomically, and restores the original BOM bytes on write.

## Native Win32 ACL private storage (`src/private_fs/windows.rs`)

DeskDive enforces private file and directory permissions directly through Win32 security descriptor APIs without spawning PowerShell:

- New directories use a protected `OICI` user-only DACL (`O:{user}D:P(A;OICI;GA;;;{user})`), while new files use a protected non-inheritable user-only DACL (`O:{user}D:P(A;;GA;;;{user})`).
- Credential files remain strict (`TokenUser`-only protected DACL, single link, no reparse point).
- Existing logs, telemetry ledgers, and memory files created by earlier releases with inherited DACLs upgrade cleanly in place on opt-in open, including populated legacy directories (preserving child access via `OICI` propagation) and elevated Administrator tokens whose default object owner is `TokenOwner` (migrated to `TokenUser` only after checking identity, link count, reparse status, and absence of explicit non-user allow ACEs). Already `TokenUser`-owned files and directories upgrade without requesting `WRITE_OWNER`.

## Annotation accessibility boundaries

Passive overlay annotations are visual-only by default. See [`ACCESSIBILITY.md`](../ACCESSIBILITY.md) for current screen-reader limits on Windows. Live MSAA live-region delivery probing confirmed event delivery without stealing window activation (`73.26 ms` Russian, `101.89 ms` English), while end-to-end NVDA speech output remains untested in offline automation.

## Verified Windows 10 KVM baseline (`v0.5.0`) and gated items

Tested on offline Windows 10 Enterprise LTSC (`19044`, `1920x1080`, `144.0 DPI` / `1.50x`, `EnableLUA=0`):
- `doctor --json`: `6/6 ok: true` (physical input monitoring, input injection, DPI scaling, Hide fallback capture exclusion, Media Foundation H.264 recording).
- `native_win32_suite.exe`: `61/0/15` default plus `8/8` live Session 1 `--ignored` tests (including MSAA live-region delivery probe, sub-120 wheel deltas, `1,000` interleaved `SendInput` reports in `309.53 ms`, file reparse-point refusal, suspended Job Object reaping, untitled-window exclusion coverage, exact-HWND + DWM visible bounds, ineffective-WDA Hide fallback), plus `private_fs::` lib suite `8/0/0` verifying populated legacy directory `OICI` propagation, elevated `TokenOwner` migration, and `WRITE_OWNER`-free upgrades on NTFS.
- Physical escape & hardware topology: real QMP HID Escape relinquishment `t2 - t0 = 2.57 ms <= 100 ms`; `xhci-hotplug` (`MICE 2 -> unplug qahid.0 -> MICE 1 -> plug -> MICE 2`) kept daemon PID `4388` and nonce `ready`; `no-mouse` boot passed `doctor 6/6` and daemon `ready`.
- Stress & visual: `10/10` start/stop cycles (working set `47,149,056 -> 47,194,112 B`), `5/5` forced-kill (`taskkill /F`) named-pipe recoveries (`0` stuck keys pre-cleanup), and crisp `1.50x` DPI Pill and console TUI captures.
- Gated items: positive GPU-backed `WDA_EXCLUDEFROMCAPTURE` readback, multi-display excluded-foreground verification, live default-browser `ShellExecuteExW` launch (offline image lacks an HTTP handler), end-to-end NVDA speech output, Windows-host-built UIA helper integration test binaries (cross-compiled test exe embeds the Linux host `CARGO_BIN_EXE_deskdive` path), and CI unpacked release archive sizing (`x86_64-pc-windows-msvc`).
