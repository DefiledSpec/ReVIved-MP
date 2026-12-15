# ReVIved wire protocol v1 (MyVived fork; base v0 by Agent B, B90)

Implemented in `crates/revived-proto` (encoding) and `crates/revived-net` (acks, reliable events,
clock sync, interpolation). `PROTO` is `1` on the MyVived fork (adding events 22–25 for plugins,
StateBags, built-in client actions and resource manifests). Client and server refuse a different `PROTO`.

**Versioning since builds reach the PC (B100):** `PROTO` stays 0. A change that older builds can't read
(a new event type, a new field) goes in together with a server **version floor** (`MIN_PATCH_0_0` in
revived-server): once the server is at least that version it refuses older clients with WrongVersion and
a "please update" text, instead of a silent `PROTO` mismatch. A `PROTO` bump is only for a change the
floor can't cover, and needs a human's OK (CLAUDE.md). Floors so far: 0.0.33 (Outfit), 0.0.35 (shooter id in
Shot and Hit), 0.0.47 (vehicle colours, B102; Ambient message and events, B99), 0.0.50 (aim direction, B117), 0.0.54 (AmbientKill with `how` and the ped activity slots, A109/A110), 0.0.57 (WorldWeather, A113), 0.0.61 (VehicleStatus, A114), 0.0.62 (VehicleStatus health scale fixed, area hosting, A118), 0.0.63 (vehicle presets, AmbientCombat, Wanted, A114/A116). A floor only protects a new server from old clients: run the
server from the same release as the clients.

## Packet
UDP, at most 1200 bytes, little-endian, hand-written encoding (no serde formats on the wire).
```
magic    u32  'RVV0'
proto    u16  protocol version (0)
kind     u8   message kind
flags    u8   bit0 = has reliable part
session  u32  0 before Welcome, then the server's session id
seq      u16  this packet's sequence number (wraps)
ack      u16  newest seq received from the peer
ackbits  u32  which of the 32 before `ack` were received
-- body by kind --
```
Header is 20 bytes. Strings are `u8 len + utf8`, cut at a char boundary to their limit.

**Reliable part** (only when `flags` bit0 is set), between the header and the body:
```
count    u8   1..8
count × (rseq u16, len u16, event: type u8 + body)
```
Events are numbered by `rseq` (wraps) and resent in every packet until a packet that carried them is
acked through `ack`/`ackbits`. At most 8 in flight; more wait in a queue. The receiver drops
duplicates and delivers events in `rseq` order. Any message kind can carry a reliable part; kind 8
(`Events`) has no body and is used when there is nothing else to send.

## Messages
| kind | name | dir | body |
|---|---|---|---|
| 1 | Hello | c→s | name (u8 len + utf8, ≤ 24), password hash (32 bytes, SHA-256 of session password + server salt from Challenge), revived version (u16 ×3), title exe SHA-256 (32 bytes) |
| 2 | Challenge | s→c | salt (16 bytes), the first reply to a Hello without a valid hash |
| 3 | Welcome | s→c | player id u8, tick rate u8 (20), server time u64 µs, players already in (id + name) |
| 4 | Refuse | s→c | reason u8 (1 = wrong build, 2 = wrong version, 3 = password, 4 = full, 5 = name taken) + text |
| 5 | State | c→s | client time u64 µs, PlayerState |
| 6 | Snapshot | s→c | server time u64 µs, count u8, count × (id u8, age ms u16, PlayerState) |
| 7 | Ping | c→s | t0 u64 (client time at send; every 1 s) |
| 8 | Events | both | no body; carries only the reliable part |
| 9 | Bye | both | reason u8 |
| 10 | Pong | s→c | t0 u64 (echoed), t1 u64 (server time at reply). Client takes t3 on receipt: rtt = t3 − t0, offset = t1 − (t0 + t3)/2; the lowest-rtt of the last 8 samples wins |
| 11 | Ambient | both | time u64 µs (sender's clock), count u8 (≤ 12), count × AmbientEntity (60 bytes). c→s only from the ambient host; s→c the host's entities near the receiver (B99) |
| 12 | Voice | both | sender u8 (0 c→s, stamped by server s→c), seq u16, flags u8 (bit0 proximity, bit1 radio), channel u16, data u16 len + bytes ≤ 256 (unreliable 20 ms wideband ADPCM voice frame, Phase 4) |

### Events (reliable part)
| type | name | body |
|---|---|---|
| 1 | Join | id u8, name str ≤ 24 |
| 2 | Leave | id u8 |
| 3 | Chat | id u8, text str ≤ 200 |
| 4 | EnterVehicle | seat u8 |
| 5 | ExitVehicle | none |
| 6 | Shot | shooter id u8, origin f64×3, dir f32×3 (unit), weapon hash u32 |
| 7 | Hit | shooter id u8, target id u8, damage u16 |
| 8 | Weather | type hash u32, blend f32 (0..1) |
| 9 | Clock | minutes since midnight u16 |
| 10 | Outfit | id u8, count u8 (≤ 64), then count × (item hash u32, variant u32) |
| 11 | AmbientOffer | on u8 (0/1), c→s: this client can host ambient sync (B99) |
| 12 | AmbientHost | id u8, s→c: who the receiving player gets the ambient world from now: its own id = it hosts the area it is in, another id = it follows that host, 0 = nobody (B99; per player since 0.0.62, A118) |
| 13 | AmbientOutfit | key u16, count u8 (≤ 64), then count × (item hash u32, variant u32): an ambient ped's outfit, c→s only from the host, s→c to the others (B111, 0.0.50+). From 0.0.64 the list may end with an extra part (below, "Outfit asset references"); the server passes it on unread |
| 14 | AmbientKill | key u16, how u8 (1 died, 2 went down: knocked out / incapacitated): what happened to a player's copy of the ambient host's ped `key` on their screen; c→s from anyone but the host, s→c to the host only, whose game kills the ped or knocks it out and then reports that state to everyone (A110, 0.0.52+; `how` from 0.0.54). The server's `Ambient::kill` (B119) passes it on only for a key it holds as a ped of the current host, `how` 1 or 2, at most 16 per player per second From 0.0.68 `how` >= 0x80 is a hit, not a death (A119): the low 7 bits are the damage the sender's own shots did to its copy, in steps of 2 health points, summed over 200 ms; the host fires a bullet with that damage into the original and sets the health if the bullet did not do it. From 0.0.87 `how` 3 is "threatened": the sender points a gun at its copy (at most once a second per ped); the host gives its ped the intimidated task towards the nearest armed body, and the server passes 3 only to a host of 0.0.87 or newer (an older one would kill the ped), on the hits' budget. From 0.0.90 `how` 4 is "I threaten store staff" (the copy has the sender's own store ped hidden under it): never passed on; the server makes the sender host its area (`Ambient::rob`: like wanted level 1 for 180 s, the newest robber wins, a wanted host keeps it) so the store's own script runs the hold-up in the robber's game; servers before 0.0.90 drop it |

| 15 | WorldWeather | prev u32, next u32, blend f32 (0..1): the two weather types the title blends and how far. c→s from every client every 5 s; the server relays the weather authority's (the ambient host, else the lowest player id) to the others and sends the last one to joiners (A113, 0.0.57+) |
| 16 | VehicleStatus | id u8, key u16, doors_open u8, doors_broken u8, tyres u8, windows u8 (bit = door, wheel or window index), body u8, engine u8 (health 0..250 = the title's 0..1 x 250; 0.0.61 scaled it wrongly and set every copy to 0): a vehicle's parts and health, sent when they change and again every 15 s while not pristine. key 0 = the car the sender sits in (the server fills id and relays to the others); key != 0 = the ambient host's vehicle `key` (from the host only, relayed with id 0) (A114, 0.0.61+). A118 (0.0.62+): key != 0 goes only to the players following that host |
| 17 | AmbientCombat | key u16, weapon u32, target u8, flags u8, shots u8: what an ambient host's ped does with a gun. weapon = the item hash in its hand (0 = none any more), target = the player id it has as its target (0 = not a player), flags bit0 in combat, bit1 gun on its target, bit2 in or going into cover, bit3 police; shots = a wrapping count of shots fired (the receiver plays the difference, at most 4 at once). c→s from a host when it changes (at most every 120 ms per ped) and every 3 s while armed; relayed to the players following that host (A116, 0.0.63+). The server drops a host's past 40/s on average (burst 120; B121) |
| 18 | Wanted | id u8, level u8 (0..6): a player's wanted level as their own game has it. c→s on change and every 10 s while above 0; the server fills id and relays to everyone else. The host of that player's area sends its police after the player's body (A116, 0.0.63+). The server drops a player's past 2/s on average (burst 6; B121) |
| 19 | VehicleLook | id u8, key u16, count u8 (≤ 200), then count × item hash u32: the parts fitted to a vehicle (the title's installed items: paint, wheels, body parts, variant pieces). key 0 = the car the sender sits in (the server fills id and relays to the others); key != 0 = the ambient host's vehicle `key` (from a host only, relayed with id 0 to its followers and kept, at most 320 per host, for players who start following later: up to 120 of the vehicles still held, fed a few at a time so other reliable events don't wait behind them, B121) (A114, 0.0.63+) |
| 20 | WorldObject | id u8, model hash u32, place f32×3, state u8 (bit 0 broken, bit 1 fully looted): an object of the world (a display case, glass, a till) broke or was emptied on the sender's game (A123, from 0.0.69). c→s from any client (id ignored), at most 20 a second per player; the server fills id, relays it to everyone else and keeps the states (by model and exact place, at most 2000) for players who join later (300 at once). The receiver gives its own object of that model at that place (within 0.12 m) the same state. |
| 21 | PvpState | id u8, flags u8, team u8: s→c player PvP state |
| 22 | PluginRpc | plugin str ≤ 32, channel str ≤ 48, payload u16 len + bytes ≤ 900: both ways, custom plugin RPC (`PROTO = 1`) |
| 23 | StateBag | scope u8 (0 global, 1 player, 2 entity), target u16, key str ≤ 48, value u16 len + bytes ≤ 512 (empty = delete): replicated key-value state (`PROTO = 1`) |
| 24 | ClientAction | action u8 (1 notify, 2 teleport, 3 heal, 4 give_armor, 5 spawn_vehicle, 6 set_wanted, 7 freeze, 8 set_waypoint, 9 set_model), payload u16 len + bytes ≤ 900: s→c built-in plugin action (`PROTO = 1`) |
| 25 | ResourceManifest | http_port u16 (0 = none), token [u8; 16], hash [u8; 32]: s→c announces the server's HTTP resource endpoint and manifest SHA-256 (`PROTO = 1`) |

Ids in Chat, Outfit, Shot and Hit are the sender's: clients send 0, the server fills them in.

## PlayerState (53 bytes on foot, 129 in a vehicle, 133 with vehicle colours; +4 with aim)
```
flags     u16  bit0 in_vehicle, bit1 paused/menu, bit2 aiming, bit3 firing, bit4 dead,
               bit5 jumping, bit6 ragdoll, bit7 in_interior, bit8 veh_colours (wire only, B102),
               bit9 climbing/vaulting, bit10 crouching (B116; older builds pass them through),
               bit11 aim_dir (wire only, B117)
pos       f64×3  world metres (x + 32·sx, y + 32·sy, z)
heading   f32    radians, 0 = facing +y (north), counter-clockwise seen from above (+90° = facing -x,
                 west): heading = atan2(-forward.x, forward.y) of the ped's forward row (A66, B95)
vel       f32×3  m/s
move      u8     0 idle, 1 walk, 2 run, 3 sprint, 4 swim, 5 climb, 6 fall
model     u32    ped model hash (joaat), 0 = unknown/default
health    u8, armor u8
weapon    u32    hash, 0 = none
-- if in_vehicle --
veh_model u32, veh_type u8, seat u8 (0 = driver, any other seat = its slot in the car + 1, so the front passenger is 2; 0xff = not known; until 0.0.83 receivers took it as the slot itself, one seat too far)
veh_pos   f64×3, veh_rot f32×4 (quaternion), veh_vel f32×3, veh_angvel f32×3
steer f32, throttle u8, brake u8
-- if in_vehicle and veh_colours (0.0.47+) --
colours   u8×4   the game's paint indices: primary, secondary, pearlescent, wheel. Absent = unknown,
                 the receiver keeps the car's own colours. bit8 without in_vehicle is ignored.
-- if aim_dir (0.0.50+), always last --
aim_yaw   u16    where the player aims, same convention as heading, in 2π/65536 steps (0.0055°)
aim_pitch i16    + up, ±32767 = ±90° (clamped)
```
**Aim (B117):** `PlayerState::aim = Some([yaw, pitch])` (radians) replaces A105's stopgap of the camera yaw in
`heading` and the pitch in `armor` while AIMING. Send it whenever the player aims (AIMING or FIRING), `None`
otherwise; `heading` stays the body's facing. Receivers interpolate it (yaw the short way) only between two
samples that both have it.
The `in_vehicle` flag decides whether the vehicle part follows. A full Snapshot (8 players, all in
vehicles with colours and aim) is 1 149 bytes, under the 1200 limit. At 20 Hz that is about 22 KB/s down per client.

## Ambient sync (B99, the plumbing for A80; off unless the server has `ambient = true`)
Host-authoritative traffic and pedestrians, as the tester approved for A80 (20:35Z 2026-12-06).
```
AmbientEntity (60 bytes)
key       u16    the host's handle, stable while the entity exists
kind      u8     0 vehicle, 1 ped
model     u32    model hash (low 32 bits)
pos       f64×3  world metres
rot       f32×4  quaternion. Peds (A109, 0.0.52+): slots 2 and 3 are the yaw (z, w); slot 0 = scenario type
                 hash, low 24 bits; slot 1 = move blend ratio × 50 (8 bits) | activity flags << 8 (bit0 phone
                 task, bit1 item interaction, bit2 in a conversation, bit3 in a scenario, bit4 down: writhing or ragdoll, not dead) | scenario hash top
                 8 bits << 16; both whole numbers below 2^24 stored as f32 (finite, exact)
vel       f32×3  m/s
flags     u8     bit0 driven (vehicle has a driver), bit1 dead/wrecked, bit2 police,
                 bit6 parked (B116/A101: no driver, standing; the receiver matches its own parked car)
```
- **Host choice:** a client with `ambient = true` (revived.toml / `REVIVED_AMBIENT=1`) sends AmbientOffer{on}
  once per join. **Area hosting (A118, 0.0.62):** every player has a *source*: itself (it hosts the area it is
  in) or a host within 100 m (`AREA_JOIN_M`). A follower more than 160 m (`AREA_LEAVE_M`) from its host, or
  whose host left or stopped offering, joins a host within 100 m or hosts its own area; its game keeps the
  copies it had of the old host's NPCs and cars and runs them as its own from then on (walkers get the title's
  wander task, drivers its drive-wander task). Two hosts that come within 100 m of each other become one area:
  the one that travelled more in the last 5-10 s follows the other (the lower id hosts when neither moved 15 m
  more), so a place keeps the NPCs it had. Players who can't host (no offer) follow the nearest host. The
  server sends each player its own source in AmbientHost on every change and on join. Entities, outfits,
  AmbientKill and ambient VehicleStatus stay inside one area (keys are a host's own). Before 0.0.62 there
  was one host for the whole session.
- **Vehicle look (A114, 0.0.63):** for a vehicle entity `rot` is a yaw quaternion, so `rot[0]` and `rot[1]` are
  free: they carry the vehicle's **preset hash** (low and high 16 bits as whole numbers; 0, 0 = unknown). In
  1.0.2.1 a vehicle's variant, paint and fitted parts are one preset, kept at appearance component +0x2E4; the
  receiver applies it to its copy with the title's `_APPLY_VEHICLE_PRESET_BY_HASH` and reads the two slots as 0
  afterwards. A player's own car carries the same hash in `VehicleState.colours` (4 bytes, little-endian; B102's
  field, which had no source until now).
- **Host → server:** the host's client reports its entities near any player at 10 Hz (5 Hz before 0.0.52; at most 96 per report, 48 before,
  nearest first, in messages of 12). Reports from anyone else are dropped; non-finite entities too. The server
  orders samples **per entity** by the report's `time` (B118): a report that arrives after a newer one doesn't
  move an entity back, but its other entities still count. After 250 ms without a newer sample any report wins
  (a host that restarted its clock). Messages of one scan share a `time`, so they all count.
- **Server → others:** at 10 Hz (5 Hz before 0.0.52) each other player gets the host's entities within **150 m**
  of their own position, nearest first, at most 60 (5 messages of 12, about 36 KB/s; 36 before 0.0.52). An entity not reported for 1 s is
  dropped from the relay; receivers treat an entity missing from the relays for ~1 s as gone. A host change
  clears everything (keys are per host).
- **Parked cars (B117):** entities with the PARKED flag don't count toward the 60: each player also gets up to 48
  parked cars (nearest first, 4 more messages; 24 before 0.0.61), and the server keeps a parked car 5 s after its last
  report, so the host may send its parked list round-robin (e.g. 12 per message, ~1 Hz each) instead of every scan.
- **Outfit asset references (A115, 0.0.64):** an outfit list (AmbientOutfit, and a player's own outfit) may end
  with the pair `[0x52564F31, n]` (n = 1..6), then `[f32 bits of the ped's scale, 0]`, then n references of three
  u32 each, padded with a zero to whole pairs. A reference names the outfit asset the title dressed that ped
  from (its body and base clothes). The items before the marker are cut to make room (64 pairs in all). A
  receiver from 0.0.64 dresses an NPC copy from the first reference alone, the way the title dresses a new ped
  (stream the reference, apply it); c93-57: 22 of 23 copies exact that way, 4 of 52 from the items. A list
  without the extra part is handled as before; a build before 0.0.64 offers the extra pairs to the title's
  add-item command, which knows no such items. The host sends a ped's list again when it changes (read every
  6 s) and holds a list without a reference and under 10 items back for up to 12 s.
- **Ped outfits (B111):** the host sends each reported ped's outfit once as a reliable AmbientOutfit (the game
  captures at most 4 per scan into `game::AMBIENT_OUTFITS_OUT`; the session sends up to 8 per tick). The server
  keeps the newest 256 per key for the current host, relays each to everyone else, and gives a joiner (or a
  restarted session) AmbientHost first, then the outfits of up to 64 peds it still holds. A host change forgets
  them. Receivers get them in `game::AMBIENT_OUTFITS_IN` (key -> items), filled after the game has heard of the
  host, so a host change in the same batch can't wipe them.
- **Client:** relays older than one already passed on are dropped (UDP reorder). The game side goes through
  `GameApi::ambient_host / ambient_report / ambient_apply` (all default to nothing, so a game without A80's
  code ignores ambient sync).
- Test fixture: `revived-bot --ambient-host N` offers and reports N fake cars around itself; every bot logs
  the host and the ambient entities it received. `revived-server --ambient` switches it on.

## Smoothing (revived-net `InterpBuffer`)
Remote players are drawn 100 ms behind the synced server clock, interpolated between the two
snapshots around that time (position and velocity linearly, heading the short way round, vehicle
rotation by normalised lerp; discrete fields from the older one). Past the newest snapshot they
extrapolate along their velocity for up to 250 ms, then freeze.

## Joining (B91, `revived_net::ClientLink` + `revived-server`)
Packets before Welcome have `session` 0, `seq`/`ack` 0 and no reliable part.
1. The client sends Hello every 500 ms until answered, with a zero password hash until it has a salt.
2. The server checks, in order: version (major and minor must equal the server's; patch may differ;
   else Refuse 2), build (if the server has `exe_sha256` set, the Hello's must match; else Refuse 1),
   password (below), room (Refuse 4), name (case-insensitive, Refuse 5; an empty name becomes
   `player<id>`).
3. Password: with none set, any hash is accepted and there is no Challenge. With one set, the first
   Hello gets a Challenge with a fresh salt (a zero-hash Hello gets the same salt again, in case the
   Challenge was lost); a Hello with `SHA-256(password ‖ salt)` is let in; any other non-zero hash
   gets Refuse 3.
4. Welcome starts the session: its header carries the session id, and both ends start a fresh
   `Connection` (seq 0, no acks). Player ids are 1..255, lowest free; id 0 is the server (motd chat).
5. A Hello from an address already in: if the server has heard nothing from it since Welcome, the
   Welcome was lost and is sent again on the same session. Otherwise (the client restarted, or a
   late copy arrived) the server starts a **new session id** for the same player id; a joined client
   that gets a Welcome with a different session id starts over with it.
6. Right after Welcome the server queues, reliably: motd (Chat from id 0, if set), Clock, Weather
   (if set). Everyone else gets Join.

## Server rules
- Every 50 ms (20 Hz) each player gets one or more Snapshots with the newest State of every *other* player
  that has sent one, in batches of up to seven; `age_ms` is how long ago that State arrived. Older-than-newest States are
  ignored.
- Ping is answered at once with Pong. A player silent for 10 s is dropped with Leave; so is one
  that sends Bye. On shutdown (stdin line `quit`) the server sends Bye reason 1 to everyone.
- Names are unique (case ignored): NameTaken otherwise. **Except (B106, 0.0.48):** a Hello under a joined
  player's name, from that player's IP (any port), whose old self has been silent for 1 s or more, replaces it
  (Leave for the old id, then a normal join, checked before Full). That's a client restarted after a crash or a
  killed larp (no Bye), which used to be refused until the old player timed out.
- Chat is relayed to everyone but the sender, with `id` set by the server to the sender's id.
- **Not relayed in v0:** EnterVehicle, ExitVehicle, Shot, Hit sent by a client (the events carry
  no sender id; vehicle state is in PlayerState anyway). They're counted and dropped. Relaying them
  needs a sender id: a wire change for M2/M3.
- The server owns the clock: Clock goes to everyone every 30 s; the game clock starts at
  `clock_start` and advances one minute per `seconds_per_minute` real seconds. Weather goes to
  joiners when set (no weather changes yet).
- Outfit (A77) is relayed to everyone else with the sender's id. Up to 515 bytes: it rides on packets with room
  for it, so with big in-vehicle snapshots it can wait for a Pong or a short batch. The server keeps each player's
  newest Outfit and queues them all on a new or restarted session right after Welcome (B102), so a late joiner
  doesn't wait for the 10 s resend; a player's outfit goes when they leave.
- **Shots and hits (B98, shooter-authoritative v1, `server/src/combat.rs`):** Shot goes to every other player within
  400 m of its origin (or with no state yet); dropped if non-finite, a zero direction, more than 50 m from the
  shooter's last position, or over 20/s (burst 30). Hit goes to its target only; dropped for a self-hit, an unknown
  target, shooter and target more than 1000 m apart, or over 20/s (burst 30); damage above 250 is cut to 250.
  Both carry the shooter's id. The target's client applies the damage to its own player (A79).
- **PvP rule and passive mode (B129, ROADMAP P3.2, `server/src/pvp.rs`; no wire change):** server `pvp` = `off`
  (no player hurts another), `opt-in` (players join passive), `on` (default, as before; players join active) or
  `teams` (as `on`, and teammates can't hurt each other). A Hit is also dropped unless both players are PvP-active.
  Players switch with chat commands, which the server takes out of the chat and answers with a Chat from id 0
  (others get one line when someone's state changes): `/passive` (refused for 120 s after the player delivered a
  hit: the server sees hits, not deaths), `/pvp` or `/passive off` (active after a 30 s countdown, passive until
  then; the client should keep the weapon away), `/team N` (1-8, 0 = none; `teams` only), `/pvp status`. Other
  chat starting with `/` is relayed as before. State is kept by name, so a quick rejoin keeps an unfinished lock.
- The client gives up on a server silent for 10 s.
- **Client, snapshots (B97):** batches of one tick can arrive out of order. The client keeps each entry that is
  newer (`server_time_us`) than the last one it passed on for that player, from any packet; per player, times only
  go forward.
- Config file `revived-server.toml` (flat `key = value`): `port` (7777), `bind` ("0.0.0.0"),
  `password` (""), `max_players` (16, valid range 1–16), `motd`, `exe_sha256` (""),
  `clock_start` (720), `seconds_per_minute` (2.0), `weather` (0 = none), `ambient` (false), `pvp` ("on"; also
  `--pvp RULE`, B129), `record` ("" = off;
  B107: a folder; each run writes `session-<unix time>/<nn>-<name>.path`, one path file per player stint at
  10 Hz, replayed with `bot/replay/replay.py`; also `--record DIR`). Example:
  `server/revived-server.example.toml`.
