# CLI, TUI Console, MCP, and Local ACP Guide

DeskDive `v0.5.0` provides an interactive terminal console (`deskdive ui`), scriptable CLI subcommands (including `events --jsonl` and `--json`), native MCP integration, and local ACP uplinks.

## 1. Terminal console (`deskdive ui`)

Run `deskdive ui` in any terminal (local or over SSH):

- **First-run wizard** (when no `deskdive.toml` exists yet):
  1. Choose interface language (auto-selects from your system locale across 8 languages: `en`, `zh-cn`, `ja`, `ko`, `es`, `pt-br`, `ru`, `de`).
  2. Pick a model provider preset, select an auto-detected local ACP CLI tool, or skip for later.
  3. Choose execution mode (`Standard`, `Confirm all`, `Dry run`) and pacing.
- **Four console views** (switch with `1`-`4` or `Tab`, exit with `q`):
  - **`1 Live`**: Resident daemon status, `[s] Start daemon`, typed pause reason when paused, active route, execution defaults, local recording toggle (`v`), transient path-free still-export notices, and most recent run.
  - **`2 Models`**: Manage named providers, assign the 5 roles (`Brain`, `Decide`, `Motor`, `Verify`, `Speech`), set credentials, and test reachability. When a shared provider omits a provider-level `model`, the detail pane displays `Model override`.
  - **`3 Activity`**: Recent 7-day execution history (`u` opens usage and estimated cost).
  - **`4 System`**: Persistent preferences (8 locales, desktop HUD style/anchor/skin, execution mode, pacing, recording settings), memory browser (`g`), diagnostics (`h`), and session reset (`x`).

On narrow terminals (including 79 columns), the layout switches to a single-column view with compact tabs and printable ASCII fallbacks for Windows Console compatibility.

![DeskDive v0.4 terminal console Models view](../assets/deskdive-tui-models.png)

## 2. Full CLI reference

Most commands accept `--json` for machine-readable output (always English), plus global flags: `--config <TOML>`, `--log <SPEC>`, `--log-format <text|jsonl>`, `--log-file <PATH>`, `--locale`, `--hud-style`, `--hud-anchor`, `--hud-scale`, `--hud-top-offset`, `--hud auto`, `--hud-monitor <ID>`, `--skin`, and on Linux `--session <wayland|x11>` / `--forget-session`.

| Group | Commands | Purpose |
| --- | --- | --- |
| **Console & interactive** | `deskdive ui`<br>`deskdive run [--prompt TEXT] [--text-only] [--headless] [--dev]` | Open the terminal console or start a direct voice/text session. `--dev` writes redacted standalone model diagnostics to `stderr` only (incompatible with `--json` and attached sessions). |
| **Daemon, session & recording** | `deskdive daemon start\|stop\|status\|run\|logs`<br>`deskdive session status\|pause\|resume\|stop\|reset`<br>`deskdive record start\|status\|stop` | Manage the single-writer background service, read bounded rotated operational logs (`daemon logs`), inspect or control the live session (including `confirmation_unavailable`, `hold`, `frame_tap`, `hud_visible`, and `error_pause` fields), or toggle default-off local screen recording. |
| **Events** | `deskdive events --jsonl [--after N]` | Stream Schema `1` read-only `SessionFact` JSON lines from the daemon ring buffer after sequence `N` (requires `[session_events] enabled = true`). |
| **Config & models** | `deskdive config show\|migrate`<br>`deskdive provider list\|add\|edit\|remove\|route\|test`<br>`deskdive credential list\|set\|remove` | Inspect/migrate `deskdive.toml`, wire named providers to roles, test reachability without leaking secrets, and store keys privately via stdin. |
| **Host integration & MCP** | `deskdive connect <claude-code\|codex\|opencode\|cursor\|antigravity\|github-copilot>`<br>`deskdive disconnect <host>`<br>`deskdive mcp [--headless] [--print-config]` | Register/remove DeskDive cleanly in coding agent configs, or serve the 6 desktop tools over JSON-RPC stdio. |
| **Local ACP uplinks (deprecated)** | `deskdive uplink list\|prompt\|cancel\|steer\|progress` | Deprecated in `v0.5.0` and frozen for removal in the next release. Lists auto-detected local ACP CLI agents, sends jobs, steers active jobs, reads cursor-based progress, or cancels running work. |
| **Memory & diagnostics** | `deskdive memory list\|add\|forget\|edit\|reload`<br>`deskdive self-check`<br>`deskdive doctor [--all-routes] [--auth]` | Manage private persistent memory, verify local capture/HUD/input monitoring, and check environment health. |
| **Records & benchmarks** | `deskdive usage [--days N]`<br>`deskdive history [--days N]`<br>`deskdive bench --output <DIR> [--gui]`<br>`deskdive register [--overwrite]` | Summarize token usage and cost, list recorded runs, benchmark capture/models, or register KWin Wayland desktop authorization. |

### Host config BOM handling (`deskdive connect`)

`deskdive connect` uses a compiled descriptor table covering standard JSON hosts, GitHub Copilot CLI JSON, OpenCode JSON, and Codex TOML. When Windows PowerShell or other editors write JSON configuration files with a leading UTF-8 BOM (`EF BB BF`), DeskDive parses the file cleanly, updates only its own entry via atomic replacement, and preserves the original BOM header on disk.

> **GitHub Copilot CLI**: `deskdive connect github-copilot` (alias `copilot`) writes `mcpServers.deskdive` as `{"type":"local","command":"<absolute path>","args":["mcp"],"tools":["*"]}` to the user-level `~/.copilot/mcp-config.json`. If `COPILOT_HOME` is set it must be an absolute directory (blank is treated as unset, relative paths are rejected) and the file moves to `$COPILOT_HOME/mcp-config.json`. `--host-config <PATH>` overrides both. `deskdive disconnect github-copilot` removes only that exact entry; a customized `tools`, `env`, or `args` is left untouched. VS Code workspace config (`.vscode/mcp.json`) is not covered.

### `--hud auto` and `--hud-monitor`

- `--hud auto` lets headless or non-composited environments keep running without failing when an overlay surface cannot be created; `daemon status --json` reports `hud_visible: false` and `confirmation_available: false` honestly.
- `--hud-monitor <ID>` pins HUD rendering to a specific display independently of the display being observed, overriding `[ui] hud_monitor` for that command.
- `deskdive mcp --print-config` preserves `--session`, `--hud-monitor`, and `--hud auto` flags in the printed command.

### Common CLI examples

```sh
# Check host readiness in JSON
deskdive doctor --json

# Stream Schema 1 session facts starting from sequence 0
deskdive events --jsonl --after 0

# Add an OpenAI-compatible provider (explicit --model required) and route brain to it
deskdive provider add local_vllm --kind openai-compat --endpoint http://127.0.0.1:8000/v1 --model my-model
deskdive provider route brain local_vllm

# Store a secret via stdin without placing it in shell argv
printf '%s\n' "$MY_API_KEY" | deskdive credential set work

# Register DeskDive inside a coding agent host (preserves UTF-8 BOM if present)
deskdive connect opencode

# Preview v0.3 -> v0.4/v0.5 config migration before applying
deskdive config migrate
```

## 3. Compact status and refusal output

`deskdive daemon status --json` exposes concise capability and state fields for scripts and operators:
- `protocol_version`: `2`
- `confirmation_available`: `true` only when a trusted local confirmation surface is live
- `frame_tap`: availability of clean-only local Frame Tap sharing
- `hold`: active Hold state (`free` when idle)
- `hud_visible`: whether a live HUD surface is attached
- `surface`: bound surface kind (`native`, `external_capture`, or `external_control`)

When an action requires local approval while trusted confirmation is unavailable, DeskDive fails closed with `confirmation_unavailable` rather than waiting indefinitely or weakening local review. Policy denials and evaluator reviews report typed reasons (`PolicyReason` / `ReviewSource` / `ReviewReason`). Note that while structured status JSON preserves `source` and `reason` verbatim, compact HUD/TUI badges may render generic reviewing text during active escalation.

## 4. Deprecated local ACP uplinks (`deskdive uplink`)

**ACP (Agent Client Protocol)** lets DeskDive talk to local command-line agents over stdin/stdout JSON-RPC without configuring a separate API key. DeskDive checks `PATH` for `codex-acp`, `claude-agent-acp`, `qwen --acp`, `gemini --acp`, and `qodercli --acp`. Choosing one adds an `[uplinks.<name>]` entry so you can dispatch jobs via `deskdive uplink prompt` while approval requests route through DeskDive's native desktop approval card.

`deskdive uplink` and `[uplinks.*]` are **deprecated in `v0.5.0`**, frozen without new features, and scheduled for removal in the next release. Starting an ACP uplink prints a deprecation warning on `stderr`.

- **Windows launch troubleshooting**: DeskDive does not run `.cmd` or `.bat` shims through a shell for ACP uplinks. If a global npm shim fails to spawn on Windows, point `[uplinks.<name>]` directly at `node.exe` and the package entry script path (for example `program = "C:\\Program Files\\nodejs\\node.exe"` and `args = ["C:\\path\\to\\agent\\index.js", "--acp"]`).

### Operational logging flags

Use `--log <SPEC>` (for example `warn,control=debug`), `--log-format text|jsonl`, and `--log-file <PATH>` to control operational logs. `deskdive daemon logs` reads the bounded rotated log without opening a writer lock. Management and interactive client commands (`ui`, `daemon stop`, `daemon status`, `session`, `record`, and `mcp`) default to `stderr` unless `--log-file` is passed explicitly, so they do not seize the daemon's configured log lock, and `daemon stop` falls back to `stderr` if opening a requested log file fails.

## 5. MCP desktop tools (`deskdive mcp`)

DeskDive keeps the 6-tool MCP surface while enforcing `ExternalHost` registration, `ObservationViewport`, idempotency, and capability negotiation underneath (see [`host-protocol.md`](./host-protocol.md)):

| Tool | Purpose |
| --- | --- |
| `desktop_observe` | Capture a clean HUD-excluded observation (`monitor_id`, `roi`, `max_size`, or semantic-only `include_image = false` where supported; image selectors are rejected when `include_image = false`). |
| `desktop_act` | Submit one action or update bound to the observed envelope (`post_action` defaults to `automatic`; `client_managed` skips optional verification for moves, clicks, and scrolls while keeping policy, review, and progress guards; `return_observation` returns a fresh post-action frame when uncropped). |
| `overlay_annotate` | Draw click-through Guide-mode highlights (`circle`, `box`, `arrow`, `label`, `normalized_rect`) that retain source bounds across repaints and monitor switches, support hover-to-clear when configured, and clear with an empty list. |
| `session_status` | Read current state (`Active`, `Paused`, `Reviewing`, etc.), capabilities, Hold state, and revision counters. |
| `session_resume` | Resume a paused or stopped session explicitly. |
| `session_stop` | Halt automation, release held inputs immediately, and flush pending audio. |

Pass `--headless` or `--hud auto` when no floating HUD pill is needed.
