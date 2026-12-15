# MyVived Architecture Plan: Plugins, Client Scripts, UIs & Voice

**Confirmed defaults (MyVived fork):**
- **Scripting runtime:** Luau (`mlua` with `luau` + `vendored` + `serialize`)
- **Wire protocol:** `PROTO = 1` (clean break for the MyVived fork)
- **Primary client plugin UI (Phase 3):** WebView2 NUI (transparent HTML/CSS/JS overlay + `WndProc` input capture, with existing Scaleform toasts as fallback)
- **Implementation order:** Phase 1 → Phase 2 → Phase 3 → Phase 4

---

## 1. High-Level Architecture & Thread Boundaries

```mermaid
flowchart LR
    subgraph Server["revived-server"]
        S_UDP["UDP Loop (20 Hz)\nServer::handle / tick"]
        S_LUA["Server Luau VM\n(mlua, per-plugin env)"]
        S_RES["Resource Registry\n(plugins/*/plugin.toml)"]
        S_HTTP["HTTP Asset Server\n(/manifest, /blob/:sha256)"]
        S_VOX["Voice Relay\n(proximity filter)"]

        S_RES --> S_LUA
        S_RES --> S_HTTP
        S_UDP <--> S_LUA
        S_UDP --> S_VOX
    end

    subgraph Client["revived.dll (inside larp)"]
        C_NET["Net Thread\n(ClientLink + UDP)"]
        C_DL["Resource Sync Thread\n(HTTP fetch + SHA-256 cache)"]
        C_GAME["Game Thread (<= 0.3 ms)\nSession + Client Luau VM + viper-rt"]
        C_UI["UI Thread\n(WebView2 Overlay + WndProc Hook)"]
        C_AUD["Audio Thread\n(WASAPI cpal + Opus + 3D Pan)"]

        C_NET <-->|"FromNet / ToNet"| C_GAME
        C_NET -->|"Manifest"| C_DL
        C_DL -->|"Verified bundle"| C_GAME
        C_GAME <-->|"UiToScript / ScriptToUi"| C_UI
        C_GAME -->|"Camera + Peer Pos"| C_AUD
        C_NET <-->|"Voice UDP frames"| C_AUD
    end

    S_UDP <-->|"UDP (RVV0, PROTO=1)"| C_NET
    S_HTTP <-->|"HTTP (TCP)"| C_DL
    S_VOX <-->|"UDP Voice"| C_NET
```

### Hard Invariants
- **Game thread budget**: Average tick $\le 0.3\text{ ms}$ (`client/src/core/budget.rs`). HTTP downloads, Opus encode/decode, and WebView2 rendering stay off the game thread.
- **UDP packet ceiling**: `MAX_PACKET = 1200` bytes and `MAX_RELIABLE_IN_FLIGHT = 8` (`crates/revived-proto/src/packet.rs`). Multi-KB scripts/UI assets go over HTTP, and real-time voice goes over unreliable UDP messages.
- **Offline title isolation**: Only `revived.dll` uses OS sockets; plugin client scripts and WebView2 UIs never make arbitrary outbound network requests or contact Rockstar/Xbox endpoints.

---

## 2. Workspace & Crate Layout

| Crate | Purpose | Tested without `larp`? |
|---|---|---|
| `crates/revived-proto` | Wire encoding (`PROTO = 1`): `PluginRpc`, `StateBag`, `ClientAction`, `ResourceManifest`, and later `Voice` | Yes (`cargo test`) |
| `crates/revived-net` | Urgent/bulk scheduling for plugin events + unreliable voice channel | Yes |
| `crates/revived-resources` | `plugin.toml` manifest parser, `config.json` loader, SHA-256 content-addressed bundle store, client cache | Yes |
| `crates/revived-script` | Shared Luau (`mlua` Luau) sandbox, instruction/time limiter, JSON payload bridge, timers, cross-plugin exports | Yes |
| `crates/revived-voice` | (Phase 4) Opus encode/decode, per-peer jitter buffer, 3D distance attenuation & stereo panner | Yes (DSP + jitter) |
| `server` | Wires `revived-resources`, `revived-script` (server host), HTTP asset server (Phase 2), and voice relay (Phase 4) | Yes |
| `client` | Wires `ClientAction` handlers, client Luau runtime + safe native bridge (Phase 2), `WndProc` input gate + WebView2 NUI (Phase 3), and WASAPI voice (Phase 4) | Core/script/UI bridge yes; natives live in `larp` |

---

## 3. Resource / Plugin Format (`plugins/<name>/`)

```text
plugins/
  my-shop/
    plugin.toml          # manifest: name, version, entrypoints, capabilities
    config.json          # server-owner config (server-only by default)
    server.lua           # runs on revived-server
    client/
      main.lua           # downloaded & run in client Luau sandbox (Phase 2)
    ui/
      index.html         # served to client WebView2 via virtual host (Phase 3)
      app.js
      style.css
```

Example `plugin.toml`:
```toml
name = "my-shop"
version = "0.1.0"
api_version = 1

server_scripts = ["server.lua"]
client_scripts = ["client/main.lua"]
ui_page = "ui/index.html"
ui_files = ["ui/**"]

[capabilities]
natives = ["SET_ENTITY_COORDS"]
ui = true
keybinds = true
```

---

## 4. Phased Roadmap

### Phase 1: Protocol RPCs, StateBags & Server Luau Plugin Host
- Bump `PROTO = 1` in `crates/revived-proto`.
- Add reliable `Event` variants:
  - `Event::PluginRpc { plugin: String, channel: String, payload: Vec<u8> }` (bounded sizes to fit inside `MAX_PACKET`)
  - `Event::StateBag { scope: u8, target: u16, key: String, value: Vec<u8> }` (`0 = global`, `1 = player`, `2 = entity`; empty = delete)
  - `Event::ClientAction { action: u8, payload: Vec<u8> }` (`notify`, `teleport`, `heal`, `give_armor`, `spawn_vehicle`, `set_wanted`, `freeze`, `set_waypoint`)
  - `Event::ResourceManifest { http_port: u16, token: [u8; 16], hash: [u8; 32] }`
- Mark `PluginRpc`, `StateBag`, `ClientAction`, and `ResourceManifest` as `urgent` in `crates/revived-net/src/conn.rs`.
- Create `crates/revived-resources` (manifest parsing, `config.json`, SHA-256 content-addressed index, path safety, client cache verification).
- Create `crates/revived-script` (Luau VM wrapper, sandbox mode, JSON codec, timer scheduler, export registry).
- Integrate `server/src/plugins.rs` + `perms.rs` + `StateBag` store into `Server`, with `plugins_dir` and `http_port` in `revived-server.toml`.
- Wire incoming `ClientAction` / `PluginRpc` / `StateBag` / `ResourceManifest` plumbing in `client/src/core/session.rs` & `client/src/core/net.rs` so client + server compile and interoperate cleanly.
- Add end-to-end integration tests in `server/tests/plugins.rs`.

### Phase 2: Resource HTTP Sync & Sandboxed Client Luau Runtime
- Serve `/manifest.json` (token-gated) and `/blob/<sha256>` over HTTP on `revived-server` (`http_port`).
- Client background downloader fetches missing blobs into `%LOCALAPPDATA%\MyVived\cache\<sha256>` with strict size/hash/path checks.
- Client Luau sandbox on the game thread (`client/src/plugins/`): memory limit, per-frame instruction budget, safe game API (`player`, `world`, `input`, `revived.onServer`/`emitServer`, `StateBag` listeners), typed allowlisted native bridge (handling GTA VI 16-byte GUIDs and 16-byte Vec3s), and full `ResourceTracker` teardown on disconnect.

### Phase 3: Input Focus / Control Blocking & Client Plugin UIs
- Subclass `larp`'s game HWND (`WndProc` hook) with a `FocusStack` (`Game` vs. `UiCapture { keyboard, mouse, cursor }`) + emergency escape chord (`Shift+Esc`), plus `DISABLE_CONTROL_ACTION` (`0xF863094301664992`) for controller blocking.
- Dedicated UI thread hosting WebView2 in a transparent window owned by `larp` (click-through by default, interactive when focused), serving verified cached UI files via virtual host with strict offline CSP and bidirectional `ui.send` / `ui.onMessage` bridge to client Luau.
- Keep existing Scaleform alerts as zero-dependency fallback for `player:notify()`.

### Phase 4: Proximity Voice Chat
- Unreliable `Message::Voice { sender_id, seq, flags, opus }` with server-side proximity filtering (`voice_range_m`, default `25.0 m`) and plugin-controlled radio channels.
- `crates/revived-voice`: Opus VOIP codec, per-peer jitter buffer with PLC, 3D distance attenuation & stereo panning from camera right-vector, WASAPI `cpal` audio thread on client.
- Talking indicators in HUD/nametags and server Lua voice API (`setVoiceRange`, `setRadioChannel`, `setVoiceMuted`).
