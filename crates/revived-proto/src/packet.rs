//! Packet header, messages and events (docs/protocol.md).

use crate::codec::{Error, Reader, Result, Writer};
use crate::{AmbientEntity, PlayerState, MAX_AMBIENT_PER_MSG};

/// 'RVV0' as the first four bytes on the wire.
pub const MAGIC: u32 = u32::from_le_bytes(*b"RVV0");
/// Protocol version. Any wire change bumps it; peers refuse a different one.
/// 1: MyVived plugin RPCs, StateBags, built-in ClientActions and ResourceManifest.
pub const PROTO: u16 = 1;
/// Largest UDP payload we send or accept.
pub const MAX_PACKET: usize = 1200;
/// Header bytes before the reliable part and the body.
pub const HEADER_LEN: usize = 20;
/// Most reliable events in flight (and so in one packet).
pub const MAX_RELIABLE_IN_FLIGHT: usize = 8;
pub const MAX_NAME: usize = 24;
pub const MAX_CHAT: usize = 200;
pub const MAX_REFUSE_TEXT: usize = 200;
pub const MAX_PLUGIN_NAME: usize = 32;
pub const MAX_CHANNEL_NAME: usize = 48;
pub const MAX_PLUGIN_PAYLOAD: usize = 900;
pub const MAX_STATE_KEY: usize = 48;
pub const MAX_STATE_VALUE: usize = 512;
pub const MAX_VOICE_PAYLOAD: usize = 256;

/// Bits of [`Message::Voice::flags`].
pub mod voice_flags {
    /// Delivered to nearby players within the sender's proximity voice range.
    pub const PROXIMITY: u8 = 1;
    /// Delivered to every player tuned to `channel` (`channel != 0`), without distance attenuation.
    pub const RADIO: u8 = 2;
}

/// `flags` bit 0: the packet carries a reliable part.
pub const FLAG_RELIABLE: u8 = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Header {
    pub session: u32,
    pub seq: u16,
    pub ack: u16,
    pub ack_bits: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RefuseReason {
    WrongBuild = 1,
    WrongVersion = 2,
    Password = 3,
    Full = 4,
    NameTaken = 5,
}

impl RefuseReason {
    fn from_u8(v: u8) -> Result<Self> {
        Ok(match v {
            1 => Self::WrongBuild,
            2 => Self::WrongVersion,
            3 => Self::Password,
            4 => Self::Full,
            5 => Self::NameTaken,
            _ => return Err(Error::BadValue("refuse reason")),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotEntry {
    pub id: u8,
    /// How old the player's newest state was when the server sent this, ms.
    pub age_ms: u16,
    pub state: PlayerState,
}

/// The unreliable body of a packet; one per packet.
#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    Hello { name: String, password_hash: [u8; 32], version: [u16; 3], exe_sha256: [u8; 32] },
    Challenge { salt: [u8; 16] },
    Welcome { player_id: u8, tick_rate: u8, server_time_us: u64, players: Vec<(u8, String)> },
    Refuse { reason: RefuseReason, text: String },
    State { client_time_us: u64, state: PlayerState },
    Snapshot { server_time_us: u64, players: Vec<SnapshotEntry> },
    /// Clock sync request: `t0` = client send time.
    Ping { t0: u64 },
    /// Clock sync reply: `t0` echoed, `t1` = server time when it answered.
    Pong { t0: u64, t1: u64 },
    /// No body: a packet that only carries reliable events and acks.
    Events,
    Bye { reason: u8 },
    /// B99/A80, both ways: the ambient host's vehicles and peds (c→s, only from the host), or the ones
    /// near the receiver (s→c). At most [`MAX_AMBIENT_PER_MSG`] per message; `time_us` is the sender's
    /// clock. An entity missing from the reports for a while is gone (docs/protocol.md).
    Ambient { time_us: u64, entities: Vec<AmbientEntity> },
    /// MyVived (Phase 4), both ways, unreliable: a single encoded voice frame (20 ms wideband ADPCM).
    /// Clients send `sender = 0`; the server stamps the sender's id and forwards by proximity/radio.
    Voice { sender: u8, seq: u16, flags: u8, channel: u16, data: Vec<u8> },
}

impl Message {
    pub fn kind(&self) -> u8 {
        match self {
            Message::Hello { .. } => 1,
            Message::Challenge { .. } => 2,
            Message::Welcome { .. } => 3,
            Message::Refuse { .. } => 4,
            Message::State { .. } => 5,
            Message::Snapshot { .. } => 6,
            Message::Ping { .. } => 7,
            Message::Events => 8,
            Message::Bye { .. } => 9,
            Message::Pong { .. } => 10,
            Message::Ambient { .. } => 11,
            Message::Voice { .. } => 12,
        }
    }

    fn encode(&self, w: &mut Writer) {
        match self {
            Message::Hello { name, password_hash, version, exe_sha256 } => {
                w.str(name, MAX_NAME);
                w.bytes(password_hash);
                version.iter().for_each(|v| w.u16(*v));
                w.bytes(exe_sha256);
            }
            Message::Challenge { salt } => w.bytes(salt),
            Message::Welcome { player_id, tick_rate, server_time_us, players } => {
                w.u8(*player_id);
                w.u8(*tick_rate);
                w.u64(*server_time_us);
                w.u8(players.len() as u8);
                for (id, name) in players {
                    w.u8(*id);
                    w.str(name, MAX_NAME);
                }
            }
            Message::Refuse { reason, text } => {
                w.u8(*reason as u8);
                w.str(text, MAX_REFUSE_TEXT);
            }
            Message::State { client_time_us, state } => {
                w.u64(*client_time_us);
                state.encode(w);
            }
            Message::Snapshot { server_time_us, players } => {
                w.u64(*server_time_us);
                w.u8(players.len() as u8);
                for e in players {
                    w.u8(e.id);
                    w.u16(e.age_ms);
                    e.state.encode(w);
                }
            }
            Message::Ping { t0 } => w.u64(*t0),
            Message::Pong { t0, t1 } => {
                w.u64(*t0);
                w.u64(*t1);
            }
            Message::Events => {}
            Message::Bye { reason } => w.u8(*reason),
            Message::Ambient { time_us, entities } => {
                w.u64(*time_us);
                let n = entities.len().min(MAX_AMBIENT_PER_MSG);
                w.u8(n as u8);
                entities[..n].iter().for_each(|e| e.encode(w));
            }
            Message::Voice { sender, seq, flags, channel, data } => {
                w.u8(*sender);
                w.u16(*seq);
                w.u8(*flags);
                w.u16(*channel);
                w.blob(data, MAX_VOICE_PAYLOAD);
            }
        }
    }

    fn decode(kind: u8, r: &mut Reader) -> Result<Self> {
        Ok(match kind {
            1 => Message::Hello {
                name: r.str(MAX_NAME)?,
                password_hash: r.array()?,
                version: [r.u16()?, r.u16()?, r.u16()?],
                exe_sha256: r.array()?,
            },
            2 => Message::Challenge { salt: r.array()? },
            3 => {
                let (player_id, tick_rate, server_time_us) = (r.u8()?, r.u8()?, r.u64()?);
                let n = r.u8()?;
                let players = (0..n).map(|_| Ok((r.u8()?, r.str(MAX_NAME)?))).collect::<Result<_>>()?;
                Message::Welcome { player_id, tick_rate, server_time_us, players }
            }
            4 => Message::Refuse { reason: RefuseReason::from_u8(r.u8()?)?, text: r.str(MAX_REFUSE_TEXT)? },
            5 => Message::State { client_time_us: r.u64()?, state: PlayerState::decode(r)? },
            6 => {
                let server_time_us = r.u64()?;
                let n = r.u8()?;
                let players = (0..n)
                    .map(|_| Ok(SnapshotEntry { id: r.u8()?, age_ms: r.u16()?, state: PlayerState::decode(r)? }))
                    .collect::<Result<_>>()?;
                Message::Snapshot { server_time_us, players }
            }
            7 => Message::Ping { t0: r.u64()? },
            8 => Message::Events,
            9 => Message::Bye { reason: r.u8()? },
            10 => Message::Pong { t0: r.u64()?, t1: r.u64()? },
            11 => {
                let time_us = r.u64()?;
                let n = r.u8()? as usize;
                if n > MAX_AMBIENT_PER_MSG {
                    return Err(Error::BadValue("ambient count"));
                }
                let entities = (0..n).map(|_| AmbientEntity::decode(r)).collect::<Result<_>>()?;
                Message::Ambient { time_us, entities }
            }
            12 => Message::Voice {
                sender: r.u8()?,
                seq: r.u16()?,
                flags: r.u8()?,
                channel: r.u16()?,
                data: r.blob(MAX_VOICE_PAYLOAD)?,
            },
            k => return Err(Error::UnknownKind(k)),
        })
    }
}

/// Reliable events (kind 8 on the wire, or riding in any packet's reliable part).

/// A116: bits of `Event::AmbientCombat::flags`.
pub mod combat_flags {
    /// In a fight (the title's combat task runs).
    pub const COMBAT: u8 = 1;
    /// The gun is up, pointed at its target.
    pub const AIMING: u8 = 2;
    /// In or going into cover.
    pub const COVER: u8 = 4;
    /// A police officer (the title's law relationship group).
    pub const LAW: u8 = 8;
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Join { id: u8, name: String },
    Leave { id: u8 },
    Chat { id: u8, text: String },
    EnterVehicle { seat: u8 },
    ExitVehicle,
    /// A shot fired (B98/A78). `id` is the shooter: clients send 0, the server fills in the sender's id
    /// and relays it to players in range. `dir` is a unit vector, `weapon` the weapon hash.
    Shot { id: u8, origin: [f64; 3], dir: [f32; 3], weapon: u32 },
    /// The shooter's client saw its shot hurt `target` (B98/A79, shooter-authoritative for v1). `id` is
    /// the shooter, filled by the server; the server delivers it to `target` only.
    Hit { id: u8, target: u8, damage: u16 },
    /// `blend` 0..1 towards the new weather.
    Weather { hash: u32, blend: f32 },
    /// Minutes since midnight, 0..1440.
    Clock { minutes: u16 },
    /// A player's outfit (A77): clothing items `[hash, variant]`, at most [`MAX_OUTFIT`]. The server
    /// fills `id` with the sender's id and relays it.
    Outfit { id: u8, items: Vec<[u32; 2]> },
    /// B99, c→s: this client can be the ambient host (`on`), or no longer (`off`, e.g. switched off).
    AmbientOffer { on: bool },
    /// B99, s→c: player `id` is now the ambient host; 0 = nobody (ambient sync off on the server, or no
    /// player offered). Sent to everyone on a change and to a new player on join.
    AmbientHost { id: u8 },
    /// B111, both ways: the outfit of the ambient host's ped `key` (items as in [`Event::Outfit`]). c→s only
    /// from the host, once per ped; s→c to everyone else, and to joiners for the peds the server still holds.
    AmbientOutfit { key: u16, items: Vec<[u32; 2]> },
    /// A110, both ways: a player's copy of the ambient host's ped `key` died on their screen. c→s from
    /// anyone but the host; s→c to the host only, whose game kills its ped (and then reports it dead to all).
    /// A114, both ways: the state of a vehicle's parts, sent when it changes. `key` 0: the car the sender
    /// sits in (the server fills `id` with the sender and relays it); `key` != 0: the ambient host's vehicle
    /// `key` (c→s from the host only, relayed with `id` 0). Bits: doors fully open, doors broken off, tyres
    /// burst, windows gone (door/wheel/window index = bit number).
    /// `body` and `engine`: health as 0..250 (the title's 0..1000 divided by 4); 250 = undamaged.
    VehicleStatus { id: u8, key: u16, doors_open: u8, doors_broken: u8, tyres: u8, windows: u8, body: u8, engine: u8 },
    /// A116, c→s from an ambient host, relayed to the players who follow it: what its ped `key` does with a
    /// gun. `weapon`: the weapon in its hand (0 = none); `target`: the player id it has as its target (0 = not
    /// a player); `flags`: see [`combat_flags`]; `shots`: a counter of shots fired (wraps), the receiver plays
    /// the difference. Sent when any of it changes and every few seconds while the ped is armed.
    AmbientCombat { key: u16, weapon: u32, target: u8, flags: u8, shots: u8 },
    /// A116, both ways: a player's wanted level (0..6) as their own game has it. c→s when it changes and every
    /// 10 s while above 0 (`id` ignored); the server fills `id` and relays it to everyone else, so the host of
    /// their area can turn its police on that player's body.
    Wanted { id: u8, level: u8 },
    /// A114, both ways: the parts fitted to a vehicle (the title's "installed items": paint, wheels, body
    /// parts, variant pieces), as item hashes, at most [`MAX_LOOK`]. `key` 0: the car the sender sits in (the
    /// server fills `id` and relays it); `key` != 0: an ambient host's vehicle `key` (from a host only,
    /// relayed with `id` 0 to the players following it, and kept for players who start following later).
    VehicleLook { id: u8, key: u16, items: Vec<u32> },
    /// A113, both ways: the weather as the title holds it (the two weather types it blends and how far,
    /// 0..1). c→s from every client every few seconds; the server relays the weather authority's (the
    /// ambient host, else the lowest player id) to the others and gives the last one to joiners.
    WorldWeather { prev: u32, next: u32, blend: f32 },
    /// `how`: 1 = died, 2 = went down (knocked out / incapacitated), so the host knocks its ped out instead.
    AmbientKill { key: u16, how: u8 },
    /// A123 (0.0.69), both ways: an object of the world changed state on the sender's game: `state` bit 0 =
    /// broken (a smashed display case, glass), bit 1 = fully looted (its valuables taken). The object is named
    /// by its model hash and where it stands; every other player finds its own object of that model at that
    /// place and gives it the same state. c→s `id` ignored; the server fills it and relays to everyone else,
    /// and keeps the states for players who join later.
    WorldObject { id: u8, model: u32, pos: [f32; 3], state: u8 },
    /// A137/A140 (0.0.79), s→c only: player `id`'s PvP state as the server's rule and passive mode have it
    /// (bits in [`pvp_flags`]; `team` 0 = none). Sent on every change and to a joiner for everyone (itself
    /// included). The server sends it only to clients 0.0.79 or newer: older decoders refuse unknown events.
    PvpState { id: u8, flags: u8, team: u8 },
    /// MyVived (PROTO 1), both ways: custom plugin RPC (`payload` is UTF-8 JSON or raw bytes, <= [`MAX_PLUGIN_PAYLOAD`]).
    PluginRpc { plugin: String, channel: String, payload: Vec<u8> },
    /// MyVived (PROTO 1), s→c (and future c→s): replicated key-value state bag entry.
    /// `scope` is in [`state_scope`]; empty `value` deletes the key.
    StateBag { scope: u8, target: u16, key: String, value: Vec<u8> },
    /// MyVived (PROTO 1), s→c only: built-in server-to-client plugin action (`action` in [`client_action`]).
    ClientAction { action: u8, payload: Vec<u8> },
    /// MyVived (PROTO 1), s→c only: announces the server's HTTP resource endpoint, per-session token and
    /// manifest SHA-256 so clients can sync missing client scripts and UI bundles.
    ResourceManifest { http_port: u16, token: [u8; 16], hash: [u8; 32] },
}

/// Scopes for [`Event::StateBag`].
pub mod state_scope {
    pub const GLOBAL: u8 = 0;
    pub const PLAYER: u8 = 1;
    pub const ENTITY: u8 = 2;
}

/// Action ids for [`Event::ClientAction`].
pub mod client_action {
    pub const NOTIFY: u8 = 1;
    pub const TELEPORT: u8 = 2;
    pub const HEAL: u8 = 3;
    pub const GIVE_ARMOR: u8 = 4;
    pub const SPAWN_VEHICLE: u8 = 5;
    pub const SET_WANTED: u8 = 6;
    pub const FREEZE: u8 = 7;
    pub const SET_WAYPOINT: u8 = 8;
    pub const SET_MODEL: u8 = 9;
}

/// Bits of [`Event::PvpState`]'s `flags`.
pub mod pvp_flags {
    /// The player may hurt and be hurt by other players now (rule not off, not passive).
    pub const ACTIVE: u8 = 1;
    /// In passive mode (also during the countdown out of it).
    pub const PASSIVE: u8 = 2;
    /// Hurt a player recently: may not go passive yet.
    pub const LOCKED: u8 = 4;
    /// Leaving passive mode: PvP turns on when the countdown ends.
    pub const COUNTDOWN: u8 = 8;
    /// The server's rule in bits 4-5: 0 off, 1 opt-in, 2 on, 3 teams.
    pub const RULE_SHIFT: u8 = 4;
    pub const RULE_MASK: u8 = 0x30;
    pub fn rule(flags: u8) -> u8 {
        (flags & RULE_MASK) >> RULE_SHIFT
    }
}

/// Most outfit items an [`Event::Outfit`] carries.
pub const MAX_OUTFIT: usize = 64;
/// A114: most item hashes in one `VehicleLook` (804 bytes).
pub const MAX_LOOK: usize = 200;

/// Outfit items: count u8 (at most [`MAX_OUTFIT`], more are cut), then `[hash u32, variant u32]` each.
fn encode_items(w: &mut Writer, items: &[[u32; 2]]) {
    let n = items.len().min(MAX_OUTFIT);
    w.u8(n as u8);
    for [hash, variant] in &items[..n] {
        w.u32(*hash);
        w.u32(*variant);
    }
}

fn decode_items(r: &mut Reader) -> Result<Vec<[u32; 2]>> {
    let n = (r.u8()? as usize).min(MAX_OUTFIT);
    let mut items = Vec::with_capacity(n);
    for _ in 0..n {
        items.push([r.u32()?, r.u32()?]);
    }
    Ok(items)
}

impl Event {
    pub fn type_id(&self) -> u8 {
        match self {
            Event::Join { .. } => 1,
            Event::Leave { .. } => 2,
            Event::Chat { .. } => 3,
            Event::EnterVehicle { .. } => 4,
            Event::ExitVehicle => 5,
            Event::Shot { .. } => 6,
            Event::Hit { .. } => 7,
            Event::Weather { .. } => 8,
            Event::Clock { .. } => 9,
            Event::Outfit { .. } => 10,
            Event::AmbientOffer { .. } => 11,
            Event::AmbientHost { .. } => 12,
            Event::AmbientOutfit { .. } => 13,
            Event::AmbientKill { .. } => 14,
            Event::WorldWeather { .. } => 15,
            Event::VehicleStatus { .. } => 16,
            Event::AmbientCombat { .. } => 17,
            Event::Wanted { .. } => 18,
            Event::WorldObject { .. } => 20,
            Event::VehicleLook { .. } => 19,
            Event::PvpState { .. } => 21,
            Event::PluginRpc { .. } => 22,
            Event::StateBag { .. } => 23,
            Event::ClientAction { .. } => 24,
            Event::ResourceManifest { .. } => 25,
        }
    }

    pub fn encode(&self, w: &mut Writer) {
        w.u8(self.type_id());
        match self {
            Event::Join { id, name } => {
                w.u8(*id);
                w.str(name, MAX_NAME);
            }
            Event::Leave { id } => w.u8(*id),
            Event::Chat { id, text } => {
                w.u8(*id);
                w.str(text, MAX_CHAT);
            }
            Event::EnterVehicle { seat } => w.u8(*seat),
            Event::ExitVehicle => {}
            Event::Shot { id, origin, dir, weapon } => {
                w.u8(*id);
                w.f64s(origin);
                w.f32s(dir);
                w.u32(*weapon);
            }
            Event::Hit { id, target, damage } => {
                w.u8(*id);
                w.u8(*target);
                w.u16(*damage);
            }
            Event::Weather { hash, blend } => {
                w.u32(*hash);
                w.f32(*blend);
            }
            Event::Clock { minutes } => w.u16(*minutes),
            Event::Outfit { id, items } => {
                w.u8(*id);
                encode_items(w, items);
            }
            Event::AmbientOutfit { key, items } => {
                w.u16(*key);
                encode_items(w, items);
            }
            Event::AmbientKill { key, how } => {
                w.u16(*key);
                w.u8(*how);
            }
            Event::WorldWeather { prev, next, blend } => {
                w.u32(*prev);
                w.u32(*next);
                w.f32(*blend);
            }
            Event::VehicleStatus { id, key, doors_open, doors_broken, tyres, windows, body, engine } => {
                w.u8(*id);
                w.u16(*key);
                w.u8(*doors_open);
                w.u8(*doors_broken);
                w.u8(*tyres);
                w.u8(*windows);
                w.u8(*body);
                w.u8(*engine);
            }
            Event::AmbientCombat { key, weapon, target, flags, shots } => {
                w.u16(*key);
                w.u32(*weapon);
                w.u8(*target);
                w.u8(*flags);
                w.u8(*shots);
            }
            Event::Wanted { id, level } => {
                w.u8(*id);
                w.u8(*level);
            }
            Event::WorldObject { id, model, pos, state } => {
                w.u8(*id);
                w.u32(*model);
                w.f32s(pos);
                w.u8(*state);
            }
            Event::VehicleLook { id, key, items } => {
                w.u8(*id);
                w.u16(*key);
                let n = items.len().min(MAX_LOOK);
                w.u8(n as u8);
                for i in &items[..n] {
                    w.u32(*i);
                }
            }
            Event::PvpState { id, flags, team } => {
                w.u8(*id);
                w.u8(*flags);
                w.u8(*team);
            }
            Event::PluginRpc { plugin, channel, payload } => {
                w.str(plugin, MAX_PLUGIN_NAME);
                w.str(channel, MAX_CHANNEL_NAME);
                w.blob(payload, MAX_PLUGIN_PAYLOAD);
            }
            Event::StateBag { scope, target, key, value } => {
                w.u8(*scope);
                w.u16(*target);
                w.str(key, MAX_STATE_KEY);
                w.blob(value, MAX_STATE_VALUE);
            }
            Event::ClientAction { action, payload } => {
                w.u8(*action);
                w.blob(payload, MAX_PLUGIN_PAYLOAD);
            }
            Event::ResourceManifest { http_port, token, hash } => {
                w.u16(*http_port);
                w.bytes(token);
                w.bytes(hash);
            }
            Event::AmbientOffer { on } => w.u8(*on as u8),
            Event::AmbientHost { id } => w.u8(*id),
        }
    }

    pub fn decode(r: &mut Reader) -> Result<Self> {
        Ok(match r.u8()? {
            1 => Event::Join { id: r.u8()?, name: r.str(MAX_NAME)? },
            2 => Event::Leave { id: r.u8()? },
            3 => Event::Chat { id: r.u8()?, text: r.str(MAX_CHAT)? },
            4 => Event::EnterVehicle { seat: r.u8()? },
            5 => Event::ExitVehicle,
            6 => Event::Shot { id: r.u8()?, origin: r.f64s()?, dir: r.f32s()?, weapon: r.u32()? },
            7 => Event::Hit { id: r.u8()?, target: r.u8()?, damage: r.u16()? },
            8 => Event::Weather { hash: r.u32()?, blend: r.f32()? },
            9 => Event::Clock { minutes: r.u16()? },
            10 => Event::Outfit { id: r.u8()?, items: decode_items(r)? },
            11 => Event::AmbientOffer { on: r.u8()? != 0 },
            12 => Event::AmbientHost { id: r.u8()? },
            13 => Event::AmbientOutfit { key: r.u16()?, items: decode_items(r)? },
            14 => Event::AmbientKill { key: r.u16()?, how: r.u8()? },
            15 => Event::WorldWeather { prev: r.u32()?, next: r.u32()?, blend: r.f32()? },
            16 => Event::VehicleStatus { id: r.u8()?, key: r.u16()?, doors_open: r.u8()?, doors_broken: r.u8()?, tyres: r.u8()?, windows: r.u8()?, body: r.u8()?, engine: r.u8()? },
            17 => Event::AmbientCombat { key: r.u16()?, weapon: r.u32()?, target: r.u8()?, flags: r.u8()?, shots: r.u8()? },
            18 => Event::Wanted { id: r.u8()?, level: r.u8()? },
            19 => {
                let (id, key) = (r.u8()?, r.u16()?);
                let n = (r.u8()? as usize).min(MAX_LOOK);
                let mut items = Vec::with_capacity(n);
                for _ in 0..n {
                    items.push(r.u32()?);
                }
                Event::VehicleLook { id, key, items }
            }
            20 => Event::WorldObject { id: r.u8()?, model: r.u32()?, pos: r.f32s()?, state: r.u8()? },
            21 => Event::PvpState { id: r.u8()?, flags: r.u8()?, team: r.u8()? },
            22 => Event::PluginRpc {
                plugin: r.str(MAX_PLUGIN_NAME)?,
                channel: r.str(MAX_CHANNEL_NAME)?,
                payload: r.blob(MAX_PLUGIN_PAYLOAD)?,
            },
            23 => Event::StateBag {
                scope: r.u8()?,
                target: r.u16()?,
                key: r.str(MAX_STATE_KEY)?,
                value: r.blob(MAX_STATE_VALUE)?,
            },
            24 => Event::ClientAction {
                action: r.u8()?,
                payload: r.blob(MAX_PLUGIN_PAYLOAD)?,
            },
            25 => Event::ResourceManifest {
                http_port: r.u16()?,
                token: r.array()?,
                hash: r.array()?,
            },
            t => return Err(Error::UnknownEvent(t)),
        })
    }

    /// Bytes this event takes in the reliable part, `rseq` and length prefix included.
    pub fn wire_len(&self) -> usize {
        let mut w = Writer::default();
        self.encode(&mut w);
        4 + w.buf.len()
    }
}

/// A whole UDP payload.
#[derive(Clone, Debug, PartialEq)]
pub struct Packet {
    pub header: Header,
    /// Reliable events with their `rseq`, at most `MAX_RELIABLE_IN_FLIGHT`.
    pub events: Vec<(u16, Event)>,
    pub msg: Message,
}

impl Packet {
    /// Encodes the packet. Errors if it would exceed `MAX_PACKET` or carry too many events.
    pub fn encode(&self) -> Result<Vec<u8>> {
        if self.events.len() > MAX_RELIABLE_IN_FLIGHT {
            return Err(Error::BadValue("too many reliable events"));
        }
        let mut w = Writer { buf: Vec::with_capacity(256) };
        w.u32(MAGIC);
        w.u16(PROTO);
        w.u8(self.msg.kind());
        w.u8(if self.events.is_empty() { 0 } else { FLAG_RELIABLE });
        w.u32(self.header.session);
        w.u16(self.header.seq);
        w.u16(self.header.ack);
        w.u32(self.header.ack_bits);
        if !self.events.is_empty() {
            w.u8(self.events.len() as u8);
            for (rseq, ev) in &self.events {
                w.u16(*rseq);
                let at = w.buf.len();
                w.u16(0);
                ev.encode(&mut w);
                let len = (w.buf.len() - at - 2) as u16;
                w.buf[at..at + 2].copy_from_slice(&len.to_le_bytes());
            }
        }
        self.msg.encode(&mut w);
        if w.buf.len() > MAX_PACKET {
            return Err(Error::TooBig(w.buf.len()));
        }
        Ok(w.buf)
    }

    /// Reads just enough to tell whether bytes are a ReVIved packet of our `PROTO`.
    pub fn peek_proto(buf: &[u8]) -> Result<u16> {
        let mut r = Reader::new(buf);
        if r.u32()? != MAGIC {
            return Err(Error::BadMagic);
        }
        r.u16()
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() > MAX_PACKET {
            return Err(Error::TooBig(buf.len()));
        }
        let mut r = Reader::new(buf);
        if r.u32()? != MAGIC {
            return Err(Error::BadMagic);
        }
        let proto = r.u16()?;
        if proto != PROTO {
            return Err(Error::BadProto(proto));
        }
        let kind = r.u8()?;
        let flags = r.u8()?;
        let header = Header { session: r.u32()?, seq: r.u16()?, ack: r.u16()?, ack_bits: r.u32()? };
        let mut events = Vec::new();
        if flags & FLAG_RELIABLE != 0 {
            let n = r.u8()? as usize;
            if n == 0 || n > MAX_RELIABLE_IN_FLIGHT {
                return Err(Error::BadValue("reliable count"));
            }
            for _ in 0..n {
                let rseq = r.u16()?;
                let len = r.u16()? as usize;
                let mut er = Reader::new(r.take(len)?);
                let ev = Event::decode(&mut er)?;
                if er.remaining() != 0 {
                    return Err(Error::Trailing(er.remaining()));
                }
                events.push((rseq, ev));
            }
        }
        let msg = Message::decode(kind, &mut r)?;
        if r.remaining() != 0 {
            return Err(Error::Trailing(r.remaining()));
        }
        Ok(Packet { header, events, msg })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{flags, MoveMode, VehicleState};

    fn vehicle_state(i: u8) -> PlayerState {
        let mut s = PlayerState {
            pos: [i as f64 * 100.0, -5000.0, 12.5],
            move_mode: MoveMode::Sprint,
            health: 150,
            ..Default::default()
        };
        s.set(flags::FIRING, true);
        s.set_vehicle(Some(VehicleState { model: 9, rot: [0.0, 0.0, 0.7, 0.7], colours: Some([12, 0, 111, 156]), ..Default::default() }));
        s
    }

    fn all_messages() -> Vec<Message> {
        vec![
            Message::Hello { name: "snotyep".into(), password_hash: [7; 32], version: [0, 1, 3], exe_sha256: [9; 32] },
            Message::Challenge { salt: [3; 16] },
            Message::Welcome { player_id: 2, tick_rate: 20, server_time_us: 123_456_789, players: vec![(1, "bot".into())] },
            Message::Refuse { reason: RefuseReason::WrongBuild, text: "exe hash differs".into() },
            Message::State { client_time_us: 42, state: vehicle_state(1) },
            Message::Snapshot {
                server_time_us: 99,
                players: (0..8).map(|i| SnapshotEntry { id: i, age_ms: 30, state: vehicle_state(i) }).collect(),
            },
            Message::Ping { t0: 1 },
            Message::Pong { t0: 1, t1: 2 },
            Message::Events,
            Message::Bye { reason: 0 },
            Message::Ambient { time_us: 5, entities: (0..12).map(ambient).collect() },
            Message::Voice { sender: 2, seq: 77, flags: voice_flags::PROXIMITY, channel: 0, data: vec![0x5A; 164] },
        ]
    }

    fn ambient(i: u16) -> crate::AmbientEntity {
        crate::AmbientEntity { key: i, model: 7, pos: [i as f64, 2.0, 3.0], rot: [0.0, 0.0, 0.0, 1.0], ..Default::default() }
    }

    #[test]
    fn ambient_message_holds_twelve_and_refuses_more() {
        let p = Packet { header: Header::default(), events: vec![], msg: Message::Ambient { time_us: 1, entities: (0..12).map(ambient).collect() } };
        let bytes = p.encode().unwrap();
        assert_eq!(bytes.len(), HEADER_LEN + 9 + 12 * crate::AMBIENT_ENTITY_LEN);
        // More than 12 given: the encoder sends the first 12.
        let more = Packet { msg: Message::Ambient { time_us: 1, entities: (0..20).map(ambient).collect() }, ..p.clone() };
        assert_eq!(Packet::decode(&more.encode().unwrap()).unwrap(), p);
        // A count over 12 on the wire is refused.
        let mut bad = bytes.clone();
        bad[HEADER_LEN + 8] = 13;
        assert_eq!(Packet::decode(&bad), Err(Error::BadValue("ambient count")));
    }

    fn all_events() -> Vec<Event> {
        vec![
            Event::Join { id: 1, name: "bot".into() },
            Event::Leave { id: 1 },
            Event::Chat { id: 1, text: "hi 👋".into() },
            Event::PvpState { id: 3, flags: pvp_flags::ACTIVE | (3 << pvp_flags::RULE_SHIFT), team: 2 },
            Event::Outfit { id: 3, items: vec![[0xdead_beef, 2], [7, 0]] },
            Event::AmbientOutfit { key: 0xBEEF, items: vec![[1, 2], [3, 4], [5, 6]] },
            Event::AmbientKill { key: 0xBEEF, how: 2 },
            Event::WorldWeather { prev: 0xAAAA_0001, next: 0xBBBB_0002, blend: 0.25 },
            Event::VehicleStatus { id: 3, key: 0x1234, doors_open: 0b101, doors_broken: 1, tyres: 2, windows: 0x80, body: 200, engine: 250 },
            Event::AmbientCombat { key: 0x0102, weapon: 0x7F02_43FE, target: 3, flags: 0b101, shots: 250 },
            Event::Wanted { id: 2, level: 3 },
            Event::WorldObject { id: 2, model: 0x9614_E598, pos: [-920.5, -1043.0, 7.5], state: 3 },
            Event::VehicleLook { id: 0, key: 0x0018, items: vec![0xAABB_CCDD, 1, 2, 3] },
            Event::EnterVehicle { seat: 0 },
            Event::ExitVehicle,
            Event::Shot { id: 4, origin: [1.0, 2.0, 3.0], dir: [0.0, 1.0, 0.0], weapon: 77 },
            Event::Hit { id: 4, target: 2, damage: 25 },
            Event::Weather { hash: 0xABCD, blend: 0.5 },
            Event::Clock { minutes: 720 },
            Event::AmbientOffer { on: true },
            Event::AmbientHost { id: 3 },
            Event::PluginRpc { plugin: "shop".into(), channel: "buy".into(), payload: br#"{"id":"medkit"}"#.to_vec() },
            Event::StateBag { scope: state_scope::PLAYER, target: 2, key: "cash".into(), value: b"500".to_vec() },
            Event::ClientAction { action: client_action::NOTIFY, payload: br#"{"text":"Welcome!"}"#.to_vec() },
            Event::ResourceManifest { http_port: 7778, token: [0xAB; 16], hash: [0xCD; 32] },
        ]
    }

    #[test]
    fn every_message_round_trips() {
        for (i, msg) in all_messages().into_iter().enumerate() {
            let p = Packet {
                header: Header { session: 0xC0FFEE, seq: i as u16, ack: 65535, ack_bits: 0xF0F0_0001 },
                events: vec![],
                msg,
            };
            let bytes = p.encode().unwrap();
            assert_eq!(Packet::decode(&bytes).unwrap(), p);
        }
    }

    #[test]
    fn events_ride_with_any_message() {
        let evs = all_events();
        let p = Packet {
            header: Header::default(),
            events: evs[..8].iter().cloned().enumerate().map(|(i, e)| (1000 + i as u16, e)).collect(),
            msg: Message::State { client_time_us: 5, state: PlayerState::default() },
        };
        assert_eq!(Packet::decode(&p.encode().unwrap()).unwrap(), p);
        let p2 = Packet { events: vec![(7, evs[8].clone())], msg: Message::Events, ..p };
        assert_eq!(Packet::decode(&p2.encode().unwrap()).unwrap(), p2);
    }

    #[test]
    fn full_snapshot_fits_in_one_packet() {
        let snap = all_messages().remove(5);
        let p = Packet { header: Header::default(), events: vec![], msg: snap };
        let n = p.encode().unwrap().len();
        assert_eq!(n, 1117, "docs/protocol.md quotes this size (8 cars with colours)");
    }

    #[test]
    fn rejects_garbage() {
        let p = Packet { header: Header::default(), events: vec![], msg: Message::Ping { t0: 1 } };
        let good = p.encode().unwrap();
        assert_eq!(Packet::decode(&good[..good.len() - 1]), Err(Error::Short));
        let mut extra = good.clone();
        extra.push(0);
        assert_eq!(Packet::decode(&extra), Err(Error::Trailing(1)));
        let mut magic = good.clone();
        magic[0] = b'X';
        assert_eq!(Packet::decode(&magic), Err(Error::BadMagic));
        let mut proto = good.clone();
        proto[4] = 2;
        assert_eq!(Packet::decode(&proto), Err(Error::BadProto(2)));
        assert_eq!(Packet::peek_proto(&proto), Ok(2));
        let mut kind = good.clone();
        kind[6] = 200;
        assert_eq!(Packet::decode(&kind), Err(Error::UnknownKind(200)));
        assert_eq!(Packet::decode(&[]), Err(Error::Short));
        assert_eq!(good.len(), HEADER_LEN + 8);
    }

    #[test]
    fn decode_never_panics_on_truncations_and_flips() {
        let p = Packet {
            header: Header::default(),
            events: all_events().into_iter().take(8).enumerate().map(|(i, e)| (i as u16, e)).collect(),
            msg: all_messages().remove(4),
        };
        let good = p.encode().unwrap();
        for n in 0..good.len() {
            let _ = Packet::decode(&good[..n]);
        }
        let mut x: u32 = 1;
        for _ in 0..5000 {
            let mut b = good.clone();
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let at = (x as usize >> 8) % b.len();
            b[at] ^= (x >> 24) as u8 | 1;
            let _ = Packet::decode(&b);
        }
    }

    #[test]
    fn long_names_are_cut_on_a_char_boundary() {
        let name = "é".repeat(20); // 40 bytes
        let p = Packet {
            header: Header::default(),
            events: vec![],
            msg: Message::Hello { name, password_hash: [0; 32], version: [0; 3], exe_sha256: [0; 32] },
        };
        match Packet::decode(&p.encode().unwrap()).unwrap().msg {
            Message::Hello { name, .. } => assert_eq!(name, "é".repeat(12)),
            _ => unreachable!(),
        }
    }

    #[test]
    fn plugin_events_round_trip_and_enforce_limits() {
        let evs = vec![
            Event::PluginRpc { plugin: "shop".into(), channel: "buy".into(), payload: vec![0x42; MAX_PLUGIN_PAYLOAD] },
            Event::StateBag { scope: state_scope::GLOBAL, target: 0, key: "motd".into(), value: vec![b'a'; MAX_STATE_VALUE] },
            Event::ClientAction { action: client_action::TELEPORT, payload: br#"{"x":1,"y":2,"z":3}"#.to_vec() },
            Event::ResourceManifest { http_port: 7778, token: [1; 16], hash: [2; 32] },
        ];
        for (i, ev) in evs.into_iter().enumerate() {
            let p = Packet { header: Header::default(), events: vec![(i as u16, ev)], msg: Message::Events };
            let bytes = p.encode().unwrap();
            assert!(bytes.len() <= MAX_PACKET);
            assert_eq!(Packet::decode(&bytes).unwrap(), p);
        }
        // Oversized blob on the wire must be rejected cleanly.
        let mut w = Writer::default();
        w.u8(22);
        w.str("shop", MAX_PLUGIN_NAME);
        w.str("buy", MAX_CHANNEL_NAME);
        w.u16((MAX_PLUGIN_PAYLOAD + 1) as u16);
        w.bytes(&vec![0u8; MAX_PLUGIN_PAYLOAD + 1]);
        assert_eq!(Event::decode(&mut Reader::new(&w.buf)), Err(Error::BadValue("blob too long")));
    }
}
