# Using GTA VI Natives in MyVived

This guide explains how GTA VI (Xbox build 1.0.2.1 running under `larp`) native functions work, how to call them safely from client Luau plugins, and how to discover, verify, and add new natives to MyVived.

---

## 1. How GTA VI Natives Differ from GTA V

If you are coming from FiveM / ScriptHookV, keep these **four ABI differences** in mind (documented in [`docs/findings/a76-scripthookvi.md`](findings/a76-scripthookvi.md)):

1. **Entity handles are 16-byte GUIDs (`{ u64 lo, u64 hi }`), NOT 32-bit integers.**
   - Every native taking an entity/ped/vehicle handle consumes **two** 64-bit argument slots (`viper_rt::command::Args::handle(Handle(engine::script_handle(ptr)))`).
2. **`Vec3` is 16 bytes (`{ x, y, z, pad }`), pushed as two 64-bit slots**, not three separate floats.
3. **Headings are in radians**, not degrees (`0 = north (+Y)`, counter-clockwise).
4. **Native hashes are 64-bit** and match between Xbox 1.0.2.1 and PS5 01.002.001 (785 of 816 SHVI named natives match the 6,472-entry PS5 table in [`tools/ps5menu/ps5_native_table_01.002.001.json`](../tools/ps5menu/ps5_native_table_01.002.001.json)).

Because passing the wrong slot layout or an invalid GUID crashes the game immediately, **client Luau scripts never pass raw pointers or raw handles**. Instead, MyVived uses a **typed allowlist** in [`client/src/plugins/natives.rs`](../client/src/plugins/natives.rs) that injects verified local ped/vehicle handles automatically and marshals every parameter type safely.

---

## 2. Calling Natives from Client Luau Plugins

### Step 1: Declare the native in `plugin.toml`

Every native a plugin calls must be explicitly requested under `[capabilities]`:

```toml
[capabilities]
natives = [
  "FREEZE_ENTITY_POSITION",
  "SET_NEW_WAYPOINT",
  "SET_PED_MOVE_RATE_OVERRIDE",
]
```

If a plugin calls a native that is either **not in MyVived's allowlist** or **not listed in its own `capabilities.natives`**, `native.call(...)` raises a Lua runtime error instead of touching the game.

### Step 2: Call `native.call(name, ...)` in `client/*.lua`

Notice that `LocalPed` and `LocalVeh` handles are **injected automatically** — do **not** pass a ped or vehicle handle as the first argument:

```lua
-- Freeze the local player in place while a shop menu is open
native.call("FREEZE_ENTITY_POSITION", true)

-- Set a map waypoint to (x, y)
native.call("SET_NEW_WAYPOINT", -920.5, -1043.0)

-- Boost run speed to 1.35x and refill stamina
native.call("SET_PED_MOVE_RATE_OVERRIDE", 1.35)
native.call("RESET_PED_STAMINA")

-- Repair the local player's current vehicle (no-op if on foot)
native.call("SET_VEHICLE_FIXED")

-- Set velocity using a { x, y, z } table
native.call("SET_ENTITY_VELOCITY", { x = 0.0, y = 0.0, z = 8.0 })
```

---

## 3. Built-In Allowlisted Client Natives

All 14 natives currently verified and available in [`client/src/plugins/natives.rs`](../client/src/plugins/natives.rs):

| Native Name | Hash (1.0.2.1) | Auto-Injected Handle | Lua Call Signature | Notes |
|---|---|---|---|---|
| `SET_ENTITY_HEADING` | `0xBA3B9AE430D463F9` | Local Ped | `native.call("SET_ENTITY_HEADING", rad)` | Heading in **radians** |
| `SET_ENTITY_VELOCITY` | `0x91692E90E3664484` | Local Ped | `native.call("SET_ENTITY_VELOCITY", { x=0, y=0, z=5 })` | World m/s (`Vec3` table) |
| `FREEZE_ENTITY_POSITION` | `0x294E68AB82610485` | Local Ped | `native.call("FREEZE_ENTITY_POSITION", true)` | Freeze/unfreeze local ped |
| `SET_ENTITY_INVINCIBLE` | `0x3BD903475A3C78C9` | Local Ped | `native.call("SET_ENTITY_INVINCIBLE", true)` | Local entity invincibility |
| `CLEAR_PED_TASKS_IMMEDIATELY` | `0x8A0947B3918CD635` | Local Ped | `native.call("CLEAR_PED_TASKS_IMMEDIATELY")` | Cancels active animations/tasks |
| `RESET_PED_STAMINA` | `0x38FC39F2C9AEC500` | Local Ped | `native.call("RESET_PED_STAMINA")` | Refills stamina bar |
| `SET_PED_MOVE_RATE_OVERRIDE` | `0x5AF5C62EF7A407F0` | Local Ped | `native.call("SET_PED_MOVE_RATE_OVERRIDE", 1.5)` | Movement speed multiplier |
| `RESET_PED_MOVE_RATE_OVERRIDE` | `0xA61F8F084BE6748A` | Local Ped | `native.call("RESET_PED_MOVE_RATE_OVERRIDE")` | Restores normal movement speed |
| `SET_PED_ARMOUR_IN_SLOT` | `0xC3357AF4A6E5DEC9` | Local Ped | `native.call("SET_PED_ARMOUR_IN_SLOT", 0, 100)` | `(slot, amount)` |
| `SET_NEW_WAYPOINT` | `0x43D5F41AED047FF0` | None | `native.call("SET_NEW_WAYPOINT", x, y)` | Places pause-map waypoint |
| `SET_CLOCK_TIME` | `0x04D21127C5AD3A60` | None | `native.call("SET_CLOCK_TIME", h, m, s)` | Local clock (overridden by server clock sync) |
| `SET_WEATHER_TYPE` | `0x01F6A4A5A6E8B0E5` | None | `native.call("SET_WEATHER_TYPE", hash)` | 32-bit weather hash |
| `DISABLE_CONTROL_ACTION` | `0xF863094301664992` | None | `native.call("DISABLE_CONTROL_ACTION", pad, control, true)` | Must be called every tick (`onTick`) |
| `SET_VEHICLE_FIXED` | `0x562E51A9867EED7D` | Local Vehicle | `native.call("SET_VEHICLE_FIXED")` | Repairs current car; no-op on foot |

> **Tip:** For common server-driven actions (`notify`, `teleport`, `heal`, `giveArmor`, `spawnVehicle`, `setWanted`, `freeze`, `setWaypoint`, `setModel`), prefer the built-in server methods (`player:heal()`, `player:teleport(x, y, z)`, etc.) — they work even on server-only plugins without shipping client scripts.

---

## 4. Finding & Adding New GTA VI Natives (Rust Contributors)

### Where hashes live in this repository
1. **816 named GTA VI natives:** [`tools/shvi/shvi_native_names.json`](../tools/shvi/shvi_native_names.json) — searchable JSON mapping native names (`PLAYER`, `ENTITY`, `PED`, `VEHICLE`, `WEAPON`, `CAMERA`, `WORLD`, `HUD`, etc.) to 64-bit hashes.
2. **6,472-entry full native table:** [`tools/ps5menu/ps5_native_table_01.002.001.json`](../tools/ps5menu/ps5_native_table_01.002.001.json).
3. **Already-tested engine patterns in ReVIved:** search `const N_` across [`client/src/game/dedicated.rs`](../client/src/game/dedicated.rs), [`client/src/game/trainer.rs`](../client/src/game/trainer.rs), and [`client/src/game/cmd.rs`](../client/src/game/cmd.rs) to see exact argument signatures that have already been verified live in `larp`.

### How MyVived resolves & invokes natives at runtime
In [`client/src/game/dedicated.rs`](../client/src/game/dedicated.rs#L1019), `World::native(hash)` indexes the running game's native registration table once via `viper_rt::command::index_running_game()` (~50 ms one-time cost) and caches `hash -> handler_addr`. On each call, [`client/src/game/plugin_bridge.rs`](../client/src/game/plugin_bridge.rs) packs arguments into `viper_rt::command::Args` and invokes `cmd::invoke(handler, &args, ret_count)` **strictly on the game thread** (`CHEAT_PROCESS_PAD_INPUT` hook).

### Step-by-step: Adding a new native to the client Lua allowlist

1. **Confirm the hash & exact parameter types** (check `tools/shvi/shvi_native_names.json` and test in `larp`; treat SHVI names as hints until verified!).
2. **Add an entry to `ALLOWLIST`** in [`client/src/plugins/natives.rs`](../client/src/plugins/natives.rs):
   ```rust
   NativeSpec {
       name: "SET_PED_CAN_RAGDOLL",
       hash: 0xA95A_B1D5_4ED7_C88F,
       params: &[ParamKind::LocalPed, ParamKind::Bool],
       ret: ReturnKind::Void,
   },
   ```
3. **If your native needs a new parameter or return type** (e.g. a string or returning a `Bool`/`I32` synchronously), extend `ParamKind` / `NativeArg` in `natives.rs` and `exec_safe_native` in [`client/src/game/plugin_bridge.rs`](../client/src/game/plugin_bridge.rs).
4. **Never expose unsafe natives directly:**
   - Do **not** allowlist entity creation/deletion natives without tracking them in `ClientPluginHost`'s teardown tracker (or leaking entities will overflow GTA VI's internal 100-slot pending creation pool — see [`docs/findings/a106-pending-set-overflow.md`](findings/a106-pending-set-overflow.md)).
   - Never ask the game for script handles of arbitrary world objects in a loop (exhausts the script-handle pool after a few minutes of walking).
   - Keep `onTick` native calls minimal so the game thread stays under its **0.3 ms** budget ([`client/src/core/budget.rs`](../client/src/core/budget.rs)).
5. **Run unit tests:** `cargo test -p revived` verifies the allowlist, argument validation, and capability enforcement automatically.
