# Accessibility Statement

DeskDive aims to remain usable across keyboard-only terminals, assistive environments, and multiple display scales. This document summarizes what is currently supported, known limitations, and how to report barriers.

## Keyboard navigation and pointing alternatives

- The terminal console (`deskdive ui`) is fully operable from the keyboard (`1`-`4` or `Tab` to switch views, arrow keys and Vim-style navigation within lists, `Enter` to activate, `Esc` to back out, `q` to quit).
- All 19 CLI subcommands work non-interactively over stdin/stdout with `--json` output, and `deskdive run --text-only --headless` operates without voice input or floating desktop overlays.
- The ordinary HUD Pill starts at the top center until you reposition it. `[ui] hud_anchor` or `--hud-anchor` sets the docking anchor when the Pill is docked or dragged.
- Native backends disable keyboard confirmation shortcuts. To approve, click `Confirm` directly with the pointer. Press `Esc` to cancel a confirmation or pause automation. Press `Esc` twice in quick succession for an immediate emergency Stop.

## Languages, contrast, and text rendering

- DeskDive supports 8 UI locales: English (`en`), Simplified Chinese (`zh-cn`), Japanese (`ja`), Korean (`ko`), Spanish (`es`), Brazilian Portuguese (`pt-br`), Russian (`ru`), and German (`de`).
- The terminal console respects `NO_COLOR`, provides printable ASCII fallbacks for limited consoles (such as Windows `conhost`), and reflows cleanly at narrow widths (including 79 columns).
- Desktop HUD scaling honors display DPI and user scale settings (`[ui] hud_scale` from `0.5` to `3.0`).
- HUD chrome provides high-contrast visual states on both light and dark wallpapers, and `Stop` stays at a fixed position during voice-preview updates.

## Known limitations

- Native Wayland currently remains capture-only; trusted desktop confirmation cards and native actuation are unavailable there. GNOME does not provide `wlr-layer-shell` overlay support.
- DeskDive does not bundle a screen reader or standalone text-to-speech synthesizer.
- On Windows, `overlay_annotate` labels are currently visual-only. DeskDive does not expose them as a screen-reader live region or announce them automatically to NVDA. The overlay passes pointer events through to the underlying app, so hovering over a label exposes no separate screen-reader target. Ask the connected assistant to include equivalent hints in its text reply. [Issue #255](https://github.com/lymvista/DeskDive/issues/255) remains open for future opt-in accessibility work.
- Hardware testing of floating HUD announcements and live IME accessibility is still pending on macOS and Windows.
- On macOS, `UnknownFocus` text-entry confirmation requires explicit opt-in (`[control] unknown_text_focus = "confirm"`) and still blocks secure fields.

## Reporting accessibility barriers

If you encounter a keyboard trap, unreadable contrast, broken scaling, missing localized label, or screen-reader obstacle, open an issue in the repository issue tracker with:

1. Operating system, desktop session or terminal emulator, and display scale.
2. Active locale (`[ui] locale`) and whether `NO_COLOR` or ASCII mode is set.
3. Steps to reproduce and `deskdive doctor --json` output (redacting any private paths or identifiers).
