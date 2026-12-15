# Creating Resources (Plugins) in MyVived

MyVived resources are self-contained plugin folders on the server that can run **server-side Luau scripts**, **sandboxed client-side Luau scripts**, and **transparent HTML/CSS/JS WebView2 UIs** (NUI).

A complete working example lives in [`examples/plugins/demo-shop/`](../examples/plugins/demo-shop/plugin.toml).

---

## 1. Quick Start

### Server configuration (`revived-server.toml`)

```toml
port = 7777
bind = "0.0.0.0"
plugins_dir = "plugins"   # folder containing plugin subfolders
http_port = 7778          # TCP port for client script & UI downloads (0 = server-only plugins)
voice = true              # enable proximity & radio voice relay
voice_range_m = 25.0      # default proximity voice radius (metres)
```

Or pass CLI flags:
```powershell
revived-server.exe --plugins examples\plugins --http-port 7778
```

### Folder Layout

Every subfolder inside `plugins_dir` is one resource:

```text
plugins/
  my-resource/
    plugin.toml          # manifest (optional if only server.lua + config.json exist)
    config.json          # server-only JSON config (auto-loaded into server `config` global)
    server.lua           # runs on revived-server
    client/
      main.lua           # downloaded by joining clients (SHA-256 cached) & run in Luau sandbox
    ui/
      index.html         # served to WebView2 at http://nui.localhost/my-resource/ui/index.html
      style.css
      app.js
```

> **Server-only shorthand:** If a folder has a `server.lua` (and optional `config.json`) without a `plugin.toml`, MyVived automatically loads it as a server-only plugin named after the folder.

---

## 2. Manifest Format (`plugin.toml`)

```toml
name = "my-resource"              # 1..=32 chars: lowercase a-z, 0-9, '-', '_'
version = "0.1.0"
api_version = 1

server_scripts = ["server.lua"]
client_scripts = ["client/main.lua"]
ui_page = "ui/index.html"         # initial page loaded in WebView2 when capabilities.ui = true
ui_files = ["ui/**"]              # recursive glob or explicit relative file paths

[capabilities]
natives = ["FREEZE_ENTITY_POSITION", "SET_NEW_WAYPOINT"]  # explicit native allowlist
ui = true                         # allows ui.* calls and loading ui_page
keybinds = true                   # allows input.bindKey(...)
```

### Limits & Security Rules
- Plugin names must be `1..=32` lowercase alphanumeric / `-` / `_` characters.
- Relative paths cannot contain `..`, `\`, `:`, or leading `/` (path traversal is rejected).
- Single client/UI file cap: **8 MiB**. Total server client-asset bundle cap: **64 MiB**.
- All client scripts and UI files are hashed with **SHA-256** and verified before caching in `%LOCALAPPDATA%\MyVived\cache`.
- `config.json` stays **server-only** — send only the fields clients actually need via RPC or StateBags.

---

## 3. Server-Side Luau API (`server.lua`)

Each plugin runs in an isolated Luau environment (`mlua` Luau sandbox, 64 MiB VM limit, 50 ms per-call runaway guard) with `config` (parsed `config.json`), `print(...)` (forwarded to the server log with `[plugin-name]` prefix), and the `revived` table:

### Lifecycle, Chat & Commands

```lua
-- Player joined / left
revived.on("playerJoin", function(player)
    player:notify("Welcome, " .. player.name .. "!")
end)

revived.on("playerLeave", function(player, reason)
    revived.broadcastChat(player.name .. " left (" .. reason .. ")")
end)

-- Chat filter (return false to block public broadcast)
revived.on("chat", function(player, message)
    if string.find(message, "blocked") then
        player:chat("Message blocked.")
        return false
    end
end)

-- Slash commands (optional permission node checked against server/src/perms.rs roles)
revived.command("healme", function(player, args)
    player:heal()
end)

revived.command("announce", { perm = "players.kick" }, function(player, args)
    revived.broadcastChat("[ADMIN] " .. table.concat(args, " "))
end)
```

### Timers & Cross-Plugin Exports

```lua
-- Deterministic server timers (milliseconds; setInterval minimum is 10 ms)
local id = revived.setTimeout(5000, function()
    print("5 seconds elapsed")
end)
local tick = revived.setInterval(60000, function()
    revived.broadcastChat("Payday!")
end)
revived.clearTimer(tick)

-- Export a function for other plugins to call
revived.export("getBalance", function(playerId)
    return 500
end)

-- Call another plugin's export
local cash = revived.call("wallets", "getBalance", player.id)
```

### RPCs & Replicated StateBags

```lua
-- Global StateBag (replicated to all online players and future joiners)
revived.state:set("currency", "$")
local sym = revived.state:get("currency")

-- Per-player StateBag (automatically cleaned up when the player leaves)
player.state:set("cash", 500)
local bal = player.state:get("cash")
player.state:set("temp_flag", nil) -- nil deletes the key

-- Client -> Server RPC (payload is JSON, max 900 bytes)
revived.onClient("buy", function(player, data)
    player:emit("receipt", { ok = true, item = data.id })
end)

-- Server -> Client RPC
player:emit("catalog", { items = config.items })
revived.emitClient(player.id, "catalog", { items = config.items })
revived.broadcast("eventStart", { countdown = 10 })
```

### Player Handle Reference

Every player passed to callbacks or looked up via `revived.player(id_or_name)` / `revived.players()` exposes:

| Field / Method | Description |
|---|---|
| `player.id` | Numeric player ID (`1..=255`) |
| `player.name` | Player's display name |
| `player.state:get(k)` / `:set(k, v)` | Replicated per-player StateBag (JSON value <= 512 bytes; `nil` deletes) |
| `player:pos()` | `{ x, y, z }` world position, or `nil` if no state yet |
| `player:role()` | `"host"`, `"admin"`, `"moderator"`, `"player"`, or `"guest"` |
| `player:hasPerm(node)` | Checks permission node against `revived-server.toml` roles |
| `player:chat(text)` | Sends a private server chat line (`id = 0`) to this player |
| `player:emit(channel, payload)` | Sends a `PluginRpc` scoped to the calling plugin |
| `player:notify(text)` | Built-in HUD toast alert (works even without WebView2) |
| `player:teleport(x, y, z)` | Teleports the player (or their current vehicle) |
| `player:heal()` | Restores full health |
| `player:giveArmor(amount)` | Sets body armor (`0..=100`) |
| `player:spawnVehicle(model)` | Spawns a vehicle by model name or hex hash |
| `player:setWanted(level)` | Sets/clears wanted level (`0` clears) |
| `player:freeze(on)` | Freezes/unfreezes the local ped |
| `player:setWaypoint(x, y)` | Places a map waypoint |
| `player:setModel(model)` | Switches ped model (`"default"` restores original character) |
| `player:setVoiceRange(metres)` | Sets proximity voice radius (`1.0..=200.0` m) |
| `player:setRadioChannel(ch)` | Assigns a voice radio channel (`0` = off, `1..=65535` = channel) |
| `player:setVoiceMuted(muted)` | Server-side voice mute (`true`/`false`) |

---

## 4. Client-Side Luau API (`client/*.lua`)

Client scripts run in a strictly sandboxed Luau VM on the game thread:
- **Memory cap:** 16 MiB total.
- **Frame budget:** 250 µs / 50,000 interrupts per call (staying within ReVIved's 0.3 ms game-thread budget).
- **Circuit-breaker:** If an `onTick` callback exceeds its budget **3 frames in a row**, it is automatically disabled so it can never tank FPS.
- **Automatic cleanup:** On disconnect or reload, every blip, keybind, timer, and UI created by a plugin is torn down automatically.

### Client Globals

```lua
-- Server RPC & StateBags
revived.plugin                                  -- current plugin name
revived.onServer("catalog", function(data) end) -- receive server RPC for this plugin
revived.emitServer("buy", { id = "medkit" })    -- send RPC to server (<= 900 bytes JSON)
revived.state:get("currency")                   -- read global StateBag
revived.onStateChange(function(scope, target, key, val) end)

-- Timers & per-frame tick (keep onTick tiny!)
revived.onTick(function(dt) end)
local t = revived.setTimeout(1000, function() end)
local i = revived.setInterval(250, function() end)
revived.clearTimer(i)

-- Local player & world
player.id()                                     -- local player id (u8)
player.pos()                                    -- { x, y, z } or nil
player.state:get("cash")                        -- read own player StateBag
world.players()                                 -- array of { id, name, pos = { x, y, z } }
local blip = world.addBlip(x, y, z, "Shop", 0x74EDCC)
world.removeBlip(blip)

-- Keybinds (requires capabilities.keybinds = true)
-- Supported keys: A-Z, 0-9, F1-F7, F9-F12, TAB, SPACE (F8 is reserved for the ReVIved menu)
input.bindKey("E", function()
    ui.show(true)
    ui.setFocus(true, true)
end)

-- Safe allowlisted GTA VI natives (requires capabilities.natives grant; see docs/NATIVES-GUIDE.md)
native.call("FREEZE_ENTITY_POSITION", true)
```

---

## 5. WebView2 Plugin UIs (`ui/`)

When `capabilities.ui = true` and `ui_page = "ui/index.html"` are set in `plugin.toml`, the client loads your UI inside a transparent WebView2 overlay owned by `larp`'s game window.

### Client Script ↔ HTML/JS Bridge

**From `client/main.lua`:**
```lua
ui.show(true)                       -- show/hide the WebView (click-through while unfocused!)
ui.setFocus(true, true)             -- capture (keyboard, cursor); blocks input from reaching GTA VI
ui.send({ type = "open", cash = 500 })

ui.onMessage("buy", function(data)
    revived.emitServer("buy", data)
end)
```

**Inside `ui/app.js`:**
```js
// Receive messages sent by `ui.send(...)`
window.addEventListener("message", (event) => {
  const msg = event.data;
  if (msg?.type === "__escape") {
    // Player pressed Shift+Esc emergency release — close cleanly
    window.revived.post("close", {});
    return;
  }
  if (msg?.type === "open") {
    console.log("Cash:", msg.cash);
  }
});

// Send a message back to `ui.onMessage("buy", ...)` in client/main.lua
window.revived.post("buy", { id: "medkit" });
```

### UI Rules & Best Practices
- **Transparent backgrounds:** Set `html, body { background: transparent; }` so the game world shows through.
- **Offline CSP:** WebView2 enforces `connect-src 'none'` and blocks all external URLs (`https://`, `http://`, `file://`). Bundle all JS, CSS, fonts, and SVGs inside `ui/` (`ui_files = ["ui/**"]`).
- **HUD vs. Modal:** Leave `ui.setFocus(false, false)` for always-on HUDs (speedometers, cash counters) so clicks and movement stay in GTA VI. Call `ui.setFocus(true, true)` only when opening an interactive window.
- **Emergency Escape:** `Shift+Esc` is hardwired in the `WndProc` hook to release UI focus back to the game even if a script hangs — always handle `msg.type === "__escape"` and `Escape` in JS to close your panel cleanly.
- **Client env switches:** `REVIVED_NUI=0` disables WebView2 overlays; `REVIVED_VOICE=0` disables voice; `REVIVED_VOICE_KEY=F3` sets Push-to-Talk key; `REVIVED_VOICE_MODE=vad` enables voice activation.

---

## 6. Testing Your Plugin Without Launching GTA VI

You can test server + client Lua scripts, HTTP syncing, StateBags, RPCs, and UI asset routing directly with `cargo test` using the harness in [`client/tests/demo_shop.rs`](../client/tests/demo_shop.rs) and [`server/tests/plugins.rs`](../server/tests/plugins.rs):

```powershell
cargo test -p revived-server --test plugins
cargo test -p revived --test demo_shop
```
