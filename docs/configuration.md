# Configuration Guide (`deskdive.toml` v1)

DeskDive stores configuration in `~/.config/deskdive/deskdive.toml` (or pass `--config <FILE>` on any command). Secrets never belong in `deskdive.toml`.

See the annotated template in [`deskdive.example.toml`](../deskdive.example.toml).

## Why five roles (and why you only need one model)

DeskDive separates desktop automation into five independent roles under `[routing]`:

| Role | What it does | Built-in default (no model needed) |
| --- | --- | --- |
| `speech` | Turns voice into text or forwards realtime audio | `"disabled"` (or `"passthrough"` for realtime voice and screen models) |
| `brain` | Reads the goal and screenshot, plans the next step | **Required for standalone `deskdive run`** |
| `decide` | Fast yes/no/choice guardrails (addressability, risk checks) | `"local"` (built-in deterministic rules) |
| `motor` | Translates a target into pointer coordinates | `"direct"` (direct coordinates, zero CUDA) |
| `verify` | Checks whether an action changed the expected screen/window state | `"os"` (instant OS predicate checks, zero CUDA) |

You can reuse one provider across multiple roles and override `model` per role:

```toml
version = 1

[providers.shared]
kind = "deepseek-chat"
endpoint = "https://api.deepseek.com"
api_key_env = "DEEPSEEK_API_KEY"
credential_name = "work"
thinking = false

[routing]
speech = "disabled"
brain = { provider = "shared", model = "deepseek-chat" }
decide = "local"
motor = "direct"
verify = { provider = "shared", model = "deepseek-reasoner" }

[control]
model_timeout_secs = 60
action_block_enabled = false

[ui]
locale = "en"
hud_scale = 1.0
```

## Explicit model IDs (no hidden stale defaults)

Generic and local provider kinds do **not** silently inject hardcoded legacy model IDs. Set `model = "<your-model-id>"` explicitly (on `[providers.<name>]` or per role inside `[routing]`) for:

- `openai`, `openai-compat`, `openai-compatible`, `openai-responses`
- `anthropic`
- `gemini-http`
- `ollama`
- `openai-transcribe`
- `cerebras`
- `sglang-omni`, `openai-grounding`

If `model` is omitted on these kinds, DeskDive returns a configuration error. Official single-protocol endpoints keep aligned defaults: `deepseek-chat` -> `deepseek-chat`, `gemini-live` -> `gemini-4-live`, and `qwen-omni-realtime` -> `qwen3.8-omni-flash-realtime`.

## Storing API keys privately

Use environment variables (`DEEPSEEK_API_KEY`, `GEMINI_API_KEY`, `DASHSCOPE_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`) or DeskDive's owner-only credentials store (`~/.config/deskdive/env`, `chmod 600`):

```sh
# Preferred: reads one secret from stdin (never appears in process argv)
printf '%s\n' "$DEEPSEEK_API_KEY" | deskdive credential set work

# Inspect stored key names (values are never printed)
deskdive credential list
```

Local loopback endpoints (`127.0.0.1`, `localhost`) skip API keys unless you explicitly set `api_key_env` or `credential_name`.

## Execution modes, pacing, Hold, and HUD settings

Under `[control]`:
- `execution_mode`:
  - `"standard"` (default) runs routine actions directly and pauses risky actions at the local `Confirm` card.
  - `"step_confirm"` requires local confirmation before each desktop action and each still export.
  - `"dry_run"` plans and reports actions without touching the desktop (`executed = false`).
  - `"guide"` draws annotations and guidance with zero desktop input execution.
- `pacing`:
  - `"quick"`: minimal pause before clicking.
  - `"standard"` (default): balanced human-readable motion.
  - `"calm"`: adds a `300 ms` pre-click guard; user pointer movement past the guard threshold (`3 px` observed on 2x macOS) cancels the click cleanly.
- `max_hold_ms`: default `250`, allowed range `1` to `1000`. Bounds any `Bounded Hold` gesture before unconditional release.
- `unknown_text_focus`: `"block"` (default) or `"confirm"`. On macOS, `"confirm"` allows a named single-operation approval prompt only when both accessibility queries return `kAXErrorNoValue` (`-25212`) for the same stable foreground application and window. Secure input, secure fields, and query errors always block.
- `interrupt_on_external_input`: `false` by default. When enabled, external injected input may pause or trigger double-Escape, never approve confirmations, send F8 pointing, or restore monitor health.
- `conversational_pointing`: opt-in Hold-F8 pointing cue (disabled unless configured).
- `wayland_monitor`: `false` by default. Enables opt-in read-only evdev monitoring for physical interruption tracking on Linux Wayland.
- `wayland_restore_token`: `false` by default. Permits storing only the ScreenCast selection token privately so repeated Wayland captures can reuse the chosen screen. Grants no input or approval rights.

Under `[ui]`:
- `locale`: `"en"`, `"zh-cn"`, `"ja"`, `"ko"`, `"es"`, `"pt-br"`, `"ru"`, `"de"`
- `hud_style`: `"pill"`, `"companion"`, `"tray-only"`
- `hud_anchor`: `"top-left"`, `"top-right"`, `"middle-left"`, `"middle-right"`, `"bottom-left"`, `"bottom-right"`
- `hud_scale`: `0.5` to `3.0`
- `hud_monitor`: optional display identifier pinning HUD placement independently of the captured display. Can be overridden per invocation with `--hud-monitor <ID>`.
- `share_annotations`: `false` by default. On Windows, allows only the separate non-interactive passive annotation layer to be shared when display affinity exclusion is effective. Pill, Panel, Canvas, Confirm, review previews, and REC remain excluded.

CLI HUD overrides (per invocation):
- `--hud auto`: falls back gracefully without failing when no overlay surface is available (disclosed in host status).
- `--hud-monitor <ID>`: overrides `[ui] hud_monitor` for the invocation.
- `--locale`, `--hud-style`, `--hud-anchor`, `--hud-scale`, `--hud-top-offset`, `--skin`.

## Privacy, Policy, Surface, Frame Tap, Events, Companion, and Voice Output

All new `v0.5.0` extension sections are strictly optional and default-off / fail-closed where applicable. Unknown keys inside these tables are rejected (`deny_unknown_fields`).

```toml
[privacy]
# App identifiers excluded before semantic reads, observation crops, and frame sharing.
excluded_apps = []

[policy]
require_verified_non_protected_entry = false
allowed_apps = []
allowed_url_hosts = []

# Optional supervised external evaluator returning structured pass/review/deny decisions.
[policy.external]
program = "/path/to/evaluator"
args = []

[surface]
source = "native" # "native" or "external"

# Required only when source = "external". Control and text remain off unless opted in.
[surface.external]
program = "/path/to/surface-adapter"
args = []
allow_control = false
allow_text = false

[frame_tap]
enabled = false
max_fps = 15 # capped at 30

[session_events]
enabled = false

[logging]
level = "warn"
format = "text" # "text" or "jsonl"
max_file_bytes = 2097152 # 0 disables file writes; nonzero range is 4096 to 16777216
# file = "daemon.log" # optional relative or explicit path

[companion]
enabled = false
allow_prompts = false
voice_gate = false
allow_pointer_hint = false

[voice_output]
enabled = false
# endpoint = "https://..."
# model = "..."
# voice = "..."
# sample_rate = 24000
```

- `[privacy] excluded_apps`: checked before semantic reads and pre-crop observation publication; excluded or unidentifiable apps fail closed when coverage is required.
- `[policy]` and `[policy.external]`: restrict individual proposed effects without blocking key release or cleanup. See [`host-protocol.md`](./host-protocol.md) for `PolicyDecision` and refusal codes.
- `[surface]` / `[surface.external]`: binds either the native desktop or one exclusive external surface adapter (`allow_control = false` and `allow_text = false` by default).
- `[frame_tap]`: default-off local sharing of clean excluded frames only. Automatically revokes when capture exclusion is unverified, a protected field or review is active, or the session pauses/stops.
- `[session_events]`: enables the bounded Schema `1` ring buffer read via `deskdive events --jsonl --after <sequence>`. See [`session-events.md`](./session-events.md).
- `[logging]`: configures redacted operational logs across `level` (default `"warn"`, supports per-domain overrides such as `"warn,control=debug"`), `format` (`"text"` or `"jsonl"`), `max_file_bytes` (default `2097152`, `0` disables file writes, nonzero range `4096` to `16777216`), and optional `file`. Read rotated daemon logs with `deskdive daemon logs`. Global CLI flags (`--log`, `--log-format`, `--log-file`) override individual fields.
- `[companion]`: gates companion prompts, fail-closed `VoiceGateHint`, and `PointerHint` cues. Physical takeover and F8 always supersede companion hints.
- `[voice_output]`: optional `/v1/audio/speech` PCM synthesis for committed final replies (suppressed when the Brain itself emits audio).

## Provider-level options (`[providers.<name>]`)

- `timeout_secs`: optional positive integer (`>= 1`).
- `vision_max_edge`: optional positive pixel limit (`>= 1`); HTTP Brain defaults to `1280` without upscaling.
- `vision_detail`: optional image detail (`auto`, `low`, `high`, or `original`); Gemini Live maps `low`/`high` to `mediaResolution`.
- `http_headers`: optional map of non-secret public HTTP headers sent on HTTP model and transcription requests only (never on proxy handshakes or WebSocket upgrades).
- `transcription_language`: optional BCP 47 tag sent only on Speech transcription requests, independent of `[ui] locale`.
- `supports_store_false`: opt-in confirmation that a Responses endpoint actually honors `store: false` for client-managed replay (unverified endpoints refuse replay).
- `tools`: explicit toggle for conversational mode (`tools = false` disables tool execution routes).
- `strict_confirmed_playback`: when `true`, fails configuration unless the provider supports confirmed playback timing (`PlaybackPrecision::Confirmed`).
- `[providers.<name>.lifecycle]`: optional capability declarations (`install_snapshot`, `drain`, `frame_delivery`, `pointing`, all `false` by default) for realtime/lifecycle endpoints. See [`realtime.md`](./realtime.md).
- `[providers.<name>.cache]`: optional prompt caching fields (`prompt_cache_key`, `anthropic_breakpoint`, `gemini_prefix`, `cache_prompt`, `id_slot`, `keep_alive`).

Ollama Cloud credentials: only HTTPS requests targeting `ollama.com` resolve the default Ollama Cloud API key; HTTP, localhost, custom endpoints, and lookalike hostnames never receive a default cloud key unless `api_key_env` or `credential_name` is set explicitly.

## Optional local recording, screenshots, watch, and EOT

- `[recording]` (human-initiated only via CLI/TUI/popover; never exposed to AI models or MCP): `output_dir`, `include_hud` (`true` by default), `max_disk_mb` (optional cap; old recordings are never auto-deleted).
- `[screenshots]` (Still Export, off by default): set `dir` to enable one clean frame export per turn via `save_screenshot` in `"standard"` or `"step_confirm"`. Paths and image bytes never enter model feedback or memory.
- `[watch]`: optional passive monitor (`enabled = false`, `interval_ms = 2000`, `allow_remote = false`, optional `max_calls`, `condition`).
- `[control.speech_eot]`: optional external HTTP end-of-turn sidecar (`enabled = false`, optional `endpoint`, `timeout_ms`, `threshold`).

## Network proxies

Model HTTP requests and WebSocket upgrades honor `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` (and lowercase variants) plus `NO_PROXY`, supporting `http://` CONNECT tunnels and `socks5://` / `socks5h://` proxies. Unsupported proxy schemes fail cleanly without leaking credentials. Provider-configured `http_headers` are never attached to proxy handshakes or WebSocket upgrade requests. Connectivity probes used by `doctor` and `provider test` stay direct without auth headers.

## Upgrading from v0.3

Existing `v0.3` configs (`[profiles.*]` + string `[routing]`) continue to load automatically in `v0.5.0`. To convert to `version = 1`:

```sh
# Preview the exact unified diff without modifying anything
deskdive config migrate

# Apply the migration after saving a private backup
deskdive config migrate --apply
```

Run `deskdive config show --json` afterwards to verify the resolved providers and role bindings.
