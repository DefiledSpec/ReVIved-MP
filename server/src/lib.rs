//! revived-server: UDP relay and session owner (docs/protocol.md "Server rules"). Owner: Agent B (B91).
//!
//! [`Server`] does no I/O and reads no clock: `handle` takes one packet, `tick` runs the 20 Hz
//! relay, and both return the packets to send. `main.rs` wires it to a socket.

pub mod ambient;
pub mod combat;
pub mod config;
pub mod plugins;
pub mod pvp;
pub mod record;

/// Oldest 0.0.x client this server accepts (0.0.33: Outfit event; 0.0.35: shooter id in Shot/Hit, B98;
/// 0.0.47: vehicle colours in PlayerState, B102; 0.0.50: aim direction in PlayerState, B117; 0.0.62: VehicleStatus health on the title's 0..1 scale, a 0.0.61
/// client sets every car copy to health 0; 0.0.63: vehicle presets in the ambient rot slots, AmbientCombat, Wanted;
/// 0.0.64: outfit lists end with outfit asset references and NPC copies are dressed from those alone, a wanted
/// player hosts its area: a 0.0.63 client next to 0.0.64 ones would dress and host differently;
/// 0.0.68: AmbientKill carries hits (how >= 0x80), which a host before 0.0.68 would take for a death).
/// Applies once the
/// server itself is at least this version.
pub const MIN_PATCH_0_0: u16 = 69;
/// A123: most world object states kept for joiners (B124: the least recently reported goes first).
pub const MAX_OBJECTS: usize = 2000;
/// A123: object states a joiner (or a restarted client) gets: the newest this many, through its paced backlog (B124).
pub const JOIN_OBJECTS: usize = 300;

use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::net::SocketAddr;

use revived_net::proto::{password_hash, voice_flags, Event, Message, MAX_AMBIENT_PER_MSG, MAX_VOICE_PAYLOAD, Packet, PlayerState, RefuseReason, SnapshotEntry, MAX_NAME};
use revived_net::{raw, Connection};

pub use config::Config;

/// Relay rate (docs/protocol.md: Welcome tick rate 20).
pub const TICK_RATE: u8 = 20;
pub const TICK_US: u64 = 1_000_000 / TICK_RATE as u64;
/// A player silent this long is dropped with Leave.
pub const PLAYER_TIMEOUT_US: u64 = 10_000_000;
/// B106: a Hello under a joined player's name, from that player's IP, replaces that player once it has
/// been silent this long (a restarted client); a live player's name stays taken.
pub const TAKEOVER_SILENT_US: u64 = 1_000_000;
/// Clock is sent this often.
pub const CLOCK_EVERY_US: u64 = 30_000_000;
/// Most addresses holding a Challenge at once; the oldest is forgotten past this.
const MAX_PENDING: usize = 64;

/// Bye reasons sent by the server.
pub mod bye {
    pub const SHUTDOWN: u8 = 1;
}

struct Player {
    id: u8,
    name: String,
    addr: SocketAddr,
    conn: Connection,
    /// The salt this player answered, so a resent Hello (lost Welcome) is accepted without a
    /// new Challenge.
    salt: [u8; 16],
    last_heard_us: u64,
    /// Newest state and the server time it arrived.
    state: Option<(u64, PlayerState)>,
    shots: combat::Bucket,
    hits: combat::Bucket,
    /// B102: their last outfit (A77), handed to players who join later.
    outfit: Option<Vec<[u32; 2]>>,
    /// B106: who else was in when this session started. A resent Welcome (the first was lost) lists
    /// these, not today's roster: Join/Leave since then are already queued on the same session, so the
    /// current roster plus those events would announce some players twice.
    roster: Vec<(u8, String)>,
    /// B121: the ambient host's ped outfits and vehicle looks for a player who starts following it (up to
    /// 64 + 120 events of up to ~800 bytes). Fed into `conn` a few at a time by `tick` (see
    /// [`BACKLOG_IN_FLIGHT`]), so a chat, shot or hit queued after them waits ~0.2 s, not the ~8 s the whole
    /// backlog takes to drain. A live outfit or look for the same key drops the pending one.
    backlog: VecDeque<Event>,
    /// B121: AmbientCombat and Wanted from this player, rate-limited (see `combat`).
    ambient_combat: combat::Bucket,
    wanted: combat::Bucket,
    /// A123: world object states (broken, looted) this player may report.
    objects: combat::Bucket,
    /// MyVived: rate-limit bucket for incoming `Event::PluginRpc` from this player.
    plugin_rpcs: combat::Bucket,
    /// MyVived (Phase 4): voice rate-limit bucket and server/plugin-controlled voice state.
    voice_bucket: combat::Bucket,
    voice_muted: bool,
    voice_range_m: f64,
    voice_radio_channel: u16,
    /// A137: the ReVIved version this player's Hello gave (events newer than it are not sent to it).
    version: [u16; 3],
    /// A137: the PvP state of each player as last sent to this one (id -> (flags, team)).
    pvp_known: BTreeMap<u8, (u8, u8)>,
}

/// A137: the first version that decodes [`Event::PvpState`].
const PVP_STATE_SINCE: [u16; 3] = [0, 0, 79];
/// A137: how often PvP states are checked for changes (countdowns end on their own).
const PVP_STATE_EVERY_US: u64 = 500_000;

/// B121: a player's join backlog is fed into its connection while fewer reliable events than this wait there.
pub const BACKLOG_IN_FLIGHT: usize = 4;

/// B121: the backlog event `ev` is about the same thing as `live` (an ambient ped outfit or vehicle look by key).
fn same_subject(ev: &Event, live: &Event) -> bool {
    match (ev, live) {
        (Event::AmbientOutfit { key: a, .. }, Event::AmbientOutfit { key: b, .. }) => a == b,
        (Event::VehicleLook { key: a, .. }, Event::VehicleLook { key: b, .. }) => a == b,
        _ => false,
    }
}

impl Player {
    /// B121: a live ambient outfit or look: drop a pending backlog copy for the same key (it is older), then send.
    fn send_live(&mut self, ev: Event) {
        self.backlog.retain(|b| !same_subject(b, &ev));
        self.conn.send_event(ev);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum LogLine {
    Joined { id: u8, name: String, addr: SocketAddr },
    Left { id: u8, name: String, why: &'static str },
    Refused { addr: SocketAddr, reason: RefuseReason, text: String },
    Chat { id: u8, text: String },
    /// A118: player `id` now gets the ambient world from `source` (its own id: it hosts its area; 0: nobody).
    AmbientSource { id: u8, source: u8 },
    /// MyVived: diagnostic or `print(...)` line from the Luau plugin host.
    Plugin(String),
}

pub struct Server {
    cfg: Config,
    version: [u16; 3],
    players: BTreeMap<u8, Player>,
    by_addr: HashMap<SocketAddr, u8>,
    pending: Vec<(SocketAddr, [u8; 16])>,
    last_clock_us: u64,
    /// A137: when PvP states were last checked.
    last_pvp_us: u64,
    /// A139: the first time the server saw (its first tick or packet), for the uptime in status answers.
    started_us: u64,
    /// Things worth a log line, drained by the caller.
    pub log: Vec<LogLine>,
    /// Events the server doesn't relay (Enter/ExitVehicle, and anything only the server sends).
    pub dropped_events: u64,
    /// A113: the weather authority's last report (prev type, next type, blend), for relays and joiners.
    pub weather_now: Option<(u32, u32, f32)>,
    /// A123: world objects reported broken / looted: (model, the place's bits) -> (place, state bits, B124: the
    /// report's number, for dropping the oldest and sending joiners the newest).
    pub objects: std::collections::BTreeMap<(u32, [u32; 3]), ([f32; 3], u8, u64)>,
    objects_seq: u64,
    /// Shots and hits relayed or refused (B98).
    pub combat: combat::CombatStats,
    /// B99: ambient sync (host choice, the host's entities, relay).
    pub ambient: ambient::Ambient,
    /// B129: the PvP rule and each player's passive mode (pvp.rs).
    pub pvp: pvp::Pvp,
    /// MyVived: Luau plugin host and replicated StateBag store.
    pub plugins: plugins::PluginHost,
    /// MyVived: per-server-run session token sent in `Event::ResourceManifest`.
    resource_token: [u8; 16],
}

fn random_u64() -> u64 {
    // RandomState is seeded from the OS RNG; good enough for salts and session ids.
    let mut h = RandomState::new().build_hasher();
    h.write_u64(0);
    h.finish()
}

impl Server {
    /// `version` is this server's ReVIved version; clients must match its first two numbers.
    pub fn new(cfg: Config, version: [u16; 3]) -> Self {
        let rule = cfg.pvp;
        let mut log = Vec::new();
        let plugins = if cfg.plugins_dir.is_empty() {
            plugins::PluginHost::empty(cfg.roles.clone()).expect("luau vm init")
        } else {
            match plugins::PluginHost::load_dir(std::path::Path::new(&cfg.plugins_dir), cfg.roles.clone()) {
                Ok(h) => h,
                Err(e) => {
                    log.push(LogLine::Plugin(format!("failed to load plugins_dir {:?}: {e}", cfg.plugins_dir)));
                    plugins::PluginHost::empty(cfg.roles.clone()).expect("luau vm init")
                }
            }
        };
        for line in plugins.drain_logs() {
            log.push(LogLine::Plugin(line));
        }
        let mut resource_token = [0u8; 16];
        resource_token[..8].copy_from_slice(&random_u64().to_le_bytes());
        resource_token[8..].copy_from_slice(&random_u64().to_le_bytes());
        Self {
            cfg,
            version,
            players: BTreeMap::new(),
            by_addr: HashMap::new(),
            pending: Vec::new(),
            last_clock_us: 0,
            last_pvp_us: 0,
            started_us: 0,
            log,
            dropped_events: 0,
            weather_now: None,
            objects: std::collections::BTreeMap::new(),
            objects_seq: 0,
            combat: combat::CombatStats::default(),
            ambient: ambient::Ambient::default(),
            pvp: pvp::Pvp::new(rule),
            plugins,
            resource_token,
        }
    }

    pub fn resource_token(&self) -> [u8; 16] {
        self.resource_token
    }

    pub fn resource_registry(&self) -> &revived_resources::ResourceRegistry {
        &self.plugins.registry
    }

    fn sync_plugins(&self, now_us: u64) {
        let snaps = self
            .players
            .values()
            .map(|p| {
                (
                    p.id,
                    plugins::PlayerSnap {
                        id: p.id,
                        name: p.name.clone(),
                        pos: p.state.map(|(_, s)| s.pos),
                        role: self.cfg.roles.role_of(&p.name),
                    },
                )
            })
            .collect();
        self.plugins.sync_context(now_us, snaps);
    }

    fn apply_plugin_effects(&mut self) {
        for line in self.plugins.drain_logs() {
            self.log.push(LogLine::Plugin(line));
        }
        for eff in self.plugins.drain_effects() {
            match eff {
                plugins::PluginEffect::ChatTo { target, text } => {
                    if let Some(p) = self.players.get_mut(&target) {
                        p.conn.send_event(Event::Chat { id: 0, text });
                    }
                }
                plugins::PluginEffect::BroadcastChat { text, except } => {
                    self.broadcast(Event::Chat { id: 0, text }, except);
                }
                plugins::PluginEffect::RpcTo { target, plugin, channel, payload } => {
                    if let Some(p) = self.players.get_mut(&target) {
                        p.conn.send_event(Event::PluginRpc { plugin, channel, payload });
                    }
                }
                plugins::PluginEffect::BroadcastRpc { plugin, channel, payload, except } => {
                    self.broadcast(Event::PluginRpc { plugin, channel, payload }, except);
                }
                plugins::PluginEffect::ActionTo { target, action, payload } => {
                    if let Some(p) = self.players.get_mut(&target) {
                        p.conn.send_event(Event::ClientAction { action, payload });
                    }
                }
                plugins::PluginEffect::StateChanged { scope, target, key, value } => {
                    self.broadcast(Event::StateBag { scope, target, key, value }, None);
                }
                plugins::PluginEffect::SetVoiceRange { target, range_m } => {
                    if let Some(p) = self.players.get_mut(&target) {
                        p.voice_range_m = range_m.clamp(1.0, 200.0);
                    }
                }
                plugins::PluginEffect::SetRadioChannel { target, channel } => {
                    if let Some(p) = self.players.get_mut(&target) {
                        p.voice_radio_channel = channel;
                    }
                }
                plugins::PluginEffect::SetVoiceMuted { target, muted } => {
                    if let Some(p) = self.players.get_mut(&target) {
                        p.voice_muted = muted;
                    }
                }
            }
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn player_count(&self) -> usize {
        self.players.len()
    }

    pub fn player_names(&self) -> Vec<(u8, String)> {
        self.players.values().map(|p| (p.id, p.name.clone())).collect()
    }

    /// B107: everyone with a state: (id, name, server time it arrived, newest state), for recording.
    pub fn states(&self) -> Vec<(u8, &str, u64, PlayerState)> {
        self.players.values().filter_map(|p| p.state.map(|(t, s)| (p.id, p.name.as_str(), t, s))).collect()
    }

    /// Game-clock minutes since midnight at server time `now_us`.
    pub fn clock_minutes(&self, now_us: u64) -> u16 {
        let mins = self.cfg.clock_start as f64 + now_us as f64 / 1e6 / self.cfg.seconds_per_minute.max(0.001);
        (mins as u64 % 1440) as u16
    }

    fn refuse(&mut self, from: SocketAddr, reason: RefuseReason, text: String) -> (Packet, SocketAddr) {
        self.log.push(LogLine::Refused { addr: from, reason, text: text.clone() });
        (raw(Message::Refuse { reason, text }), from)
    }

    /// Takes in one packet from `from` at server time `now_us`.
    pub fn handle(&mut self, p: Packet, from: SocketAddr, now_us: u64) -> Vec<(Packet, SocketAddr)> {
        let mut out = Vec::new();
        if let Message::Hello { name, password_hash: hash, version, exe_sha256 } = &p.msg {
            self.hello(from, name, hash, *version, exe_sha256, now_us, &mut out);
            return out;
        }
        let Some(&id) = self.by_addr.get(&from) else {
            return out; // not joined: only Hello is answered
        };
        let Some(pl) = self.players.get_mut(&id) else { return out };
        if p.header.session != pl.conn.session {
            return out;
        }
        let Some(r) = pl.conn.receive(p) else { return out };
        pl.last_heard_us = now_us;
        match r.msg {
            Message::State { state, .. } if r.newest => pl.state = Some((now_us, state)),
            Message::Ping { t0 } => {
                let pong = pl.conn.build(Message::Pong { t0, t1: now_us });
                out.push((pong, from));
            }
            Message::Bye { .. } => {
                self.remove(id, "bye", now_us);
                return out;
            }
            Message::Ambient { time_us, entities } => {
                if self.cfg.ambient {
                    self.ambient.report(id, &entities, time_us, now_us);
                } else {
                    self.ambient.stats.not_host += 1;
                }
            }
            Message::Voice { seq, flags, data, .. } => {
                self.relay_voice(id, seq, flags, data, now_us, &mut out);
            }
            _ => {}
        }
        for ev in r.events {
            match ev {
                Event::Chat { text, .. } => {
                    // B129: /passive, /pvp, /team are for the server, not the chat.
                    if text.starts_with('/') {
                        let name = self.players.get(&id).map(|p| p.name.clone()).unwrap_or_default();
                        if let Some(r) = self.pvp.command(&name, &text, now_us) {
                            if let Some(p) = self.players.get_mut(&id) {
                                p.conn.send_event(Event::Chat { id: 0, text: r.to_sender });
                            }
                            if let Some(o) = r.to_others {
                                self.broadcast(Event::Chat { id: 0, text: o }, Some(id));
                            }
                            continue;
                        }
                        self.sync_plugins(now_us);
                        if self.plugins.on_command(id, &text) {
                            self.apply_plugin_effects();
                            continue;
                        }
                    }
                    self.sync_plugins(now_us);
                    let allow = self.plugins.on_chat(id, &text);
                    self.apply_plugin_effects();
                    if !allow {
                        continue;
                    }
                    self.log.push(LogLine::Chat { id, text: text.clone() });
                    self.broadcast(Event::Chat { id, text }, Some(id));
                }
                Event::PluginRpc { plugin, channel, payload } => {
                    const RPC_RATE: f64 = 30.0;
                    const RPC_BURST: f64 = 60.0;
                    if self.players.get_mut(&id).is_some_and(|p| p.plugin_rpcs.take(now_us, RPC_RATE, RPC_BURST)) {
                        self.sync_plugins(now_us);
                        self.plugins.on_client_rpc(id, &plugin, &channel, &payload);
                        self.apply_plugin_effects();
                    } else {
                        self.dropped_events += 1;
                    }
                }
                // A77: relayed as is, with the sender's id.
                // B102: and kept for players who join later.
                Event::Outfit { items, .. } => {
                    if let Some(pl) = self.players.get_mut(&id) {
                        pl.outfit = Some(items.clone());
                    }
                    self.broadcast(Event::Outfit { id, items }, Some(id));
                }
                Event::Shot { origin, dir, weapon, .. } => self.shot(id, origin, dir, weapon, now_us),
                Event::Hit { target, damage, .. } => self.hit(id, target, damage, now_us),
                // B99: ignored (host stays 0) while ambient sync is off on this server.
                Event::AmbientOffer { on } if self.cfg.ambient => {
                    let changed = self.ambient.offer(id, on);
                    self.tell_sources(&changed);
                }
                // B111: the host's ped outfits, kept per key and relayed to everyone else.
                Event::AmbientOutfit { key, items } if self.cfg.ambient => {
                    if self.ambient.outfit(id, key, &items) {
                        for to in self.ambient.dependents(id) {
                            if let Some(p) = self.players.get_mut(&to) {
                                p.send_live(Event::AmbientOutfit { key, items: items.clone() });
                            }
                        }
                    }
                }
                // A114: a vehicle's parts. A player's own car (key 0) goes to everyone else under their id;
                // an ambient vehicle (key != 0) only from the ambient host, under id 0.
                Event::VehicleStatus { key, doors_open, doors_broken, tyres, windows, body, engine, .. } => {
                    if key == 0 {
                        self.broadcast(Event::VehicleStatus { id, key, doors_open, doors_broken, tyres, windows, body, engine }, Some(id));
                    } else if self.cfg.ambient && self.ambient.is_host(id) {
                        // A118: an ambient vehicle's key means something only to the players following this host.
                        for to in self.ambient.dependents(id) {
                            if let Some(p) = self.players.get_mut(&to) {
                                p.conn.send_event(Event::VehicleStatus { id: 0, key, doors_open, doors_broken, tyres, windows, body, engine });
                            }
                        }
                    }
                }
                // A114: the parts fitted to a vehicle. A player's own car (key 0) goes to everyone else under
                // their id; a host's ambient vehicle goes to its followers under id 0 and is kept for later ones.
                Event::VehicleLook { key, items, .. } => {
                    if key == 0 {
                        self.broadcast(Event::VehicleLook { id, key, items }, Some(id));
                    } else if self.cfg.ambient && self.ambient.look(id, key, &items) {
                        for to in self.ambient.dependents(id) {
                            if let Some(p) = self.players.get_mut(&to) {
                                p.send_live(Event::VehicleLook { id: 0, key, items: items.clone() });
                            }
                        }
                    }
                }
                // A116: a host's armed ped, to the players following that host.
                Event::AmbientCombat { key, weapon, target, flags, shots } if self.cfg.ambient => {
                    use combat::{AMBIENT_COMBAT_BURST, AMBIENT_COMBAT_RATE};
                    // B121: per host, AMBIENT_COMBAT_RATE on average (see combat.rs).
                    let ok = self.ambient.is_host(id)
                        && self.players.get_mut(&id).is_some_and(|p| p.ambient_combat.take(now_us, AMBIENT_COMBAT_RATE, AMBIENT_COMBAT_BURST));
                    if !ok {
                        self.combat.ambient_combat_dropped += 1;
                    } else {
                        for to in self.ambient.dependents(id) {
                            if let Some(p) = self.players.get_mut(&to) {
                                p.conn.send_event(Event::AmbientCombat { key, weapon, target, flags, shots });
                            }
                        }
                    }
                }
                // A116: a player's wanted level, to everyone else under their id.
                Event::Wanted { level, .. } => {
                    use combat::{WANTED_BURST, WANTED_RATE};
                    // B121: a player's wanted level changes a few times a minute; WANTED_RATE caps a looping client.
                    if self.players.get_mut(&id).is_some_and(|p| p.wanted.take(now_us, WANTED_RATE, WANTED_BURST)) {
                        self.broadcast(Event::Wanted { id, level: level.min(6) }, Some(id));
                        // A116: a wanted player hosts its area (see Ambient::set_wanted).
                        if self.cfg.ambient {
                            let changed = self.ambient.set_wanted(id, level.min(6));
                            self.tell_sources(&changed);
                        }
                    } else {
                        self.combat.wanted_dropped += 1;
                    }
                }
                // A123: a world object broke or was looted on a player's game: to everyone else, and kept.
                Event::WorldObject { model, pos, state, .. } => {
                    if pos.iter().all(|c| c.is_finite()) && self.players.get_mut(&id).is_some_and(|p| p.objects.take(now_us, combat::OBJECT_RATE, combat::OBJECT_BURST)) {
                        let key = (model, [pos[0].to_bits(), pos[1].to_bits(), pos[2].to_bits()]);
                        self.objects_seq += 1;
                        let s = self.objects.entry(key).or_insert((pos, 0, 0));
                        s.1 |= state & 3;
                        s.2 = self.objects_seq;
                        // B124: drop the least recently reported (the map's own order is by model hash, so its
                        // first entry could be the one just added).
                        if self.objects.len() > MAX_OBJECTS {
                            if let Some(old) = self.objects.iter().min_by_key(|(_, v)| v.2).map(|(k, _)| *k) {
                                self.objects.remove(&old);
                            }
                        }
                        self.broadcast(Event::WorldObject { id, model, pos, state: state & 3 }, Some(id));
                    } else {
                        self.dropped_events += 1;
                    }
                }
                // A113: the weather. Every client reports its own; only the authority's counts (the ambient
                // host, else the lowest player id) and goes to everyone else.
                Event::WorldWeather { prev, next, blend } => {
                    let host = self.ambient.host();
                    let authority = if host != 0 { host } else { self.players.keys().copied().min().unwrap_or(0) };
                    if id == authority && blend.is_finite() {
                        let blend = blend.clamp(0.0, 1.0);
                        self.weather_now = Some((prev, next, blend));
                        self.broadcast(Event::WorldWeather { prev, next, blend }, Some(id));
                    }
                }
                // A110: a player's copy of the host's ped died there: tell the host (only), who kills the ped.
                // P4.7 (0.0.90): how 4, "I threaten store staff": the sender takes its area over (Ambient::rob);
                // nothing goes to the host.
                Event::AmbientKill { how: 4, .. } if self.cfg.ambient => {
                    let changed = self.ambient.rob(id, now_us);
                    self.tell_sources(&changed);
                }
                Event::AmbientKill { key, how } if self.cfg.ambient => {
                    // B119/B120: only for a ped the sender's host holds, rate-limited per player.
                    if let Some(host) = self.ambient.kill(id, key, how, now_us) {
                        if let Some(h) = self.players.get_mut(&host) {
                            // 0.0.87: "threatened" (3) only to a host that knows it; an older one would kill the ped.
                            if how != 3 || h.version >= [0, 0, 87] {
                                h.conn.send_event(Event::AmbientKill { key, how });
                            }
                        }
                    }
                }
                _ => self.dropped_events += 1,
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn hello(
        &mut self,
        from: SocketAddr,
        name: &str,
        hash: &[u8; 32],
        version: [u16; 3],
        exe: &[u8; 32],
        now_us: u64,
        out: &mut Vec<(Packet, SocketAddr)>,
    ) {
        // Checks that need no password first, so a wrong build hears why straight away.
        // 0.0.33 added the Outfit event: older clients can't read it, so they're told to update.
        if version[0] == 0 && version[1] == 0 && version[2] < MIN_PATCH_0_0 && self.version == [0, 0, self.version[2]] && self.version[2] >= MIN_PATCH_0_0 {
            let text = format!(
                "this server needs ReVIved 0.0.{MIN_PATCH_0_0} or newer, you have {}.{}.{}: please update",
                version[0], version[1], version[2]
            );
            out.push(self.refuse(from, RefuseReason::WrongVersion, text));
            return;
        }
        if version[0] != self.version[0] || version[1] != self.version[1] {
            let text = format!(
                "server runs ReVIved {}.{}.x, you have {}.{}.{}",
                self.version[0], self.version[1], version[0], version[1], version[2]
            );
            out.push(self.refuse(from, RefuseReason::WrongVersion, text));
            return;
        }
        if let Some(want) = self.cfg.exe_sha256 {
            if *exe != want {
                let text = "your larp.exe differs from the server's (SHA-256)".to_string();
                out.push(self.refuse(from, RefuseReason::WrongBuild, text));
                return;
            }
        }
        let mut joined_salt = [0u8; 16];
        if !self.cfg.password.is_empty() {
            let pending = self.pending.iter().find(|(a, _)| *a == from).map(|(_, s)| *s);
            let salt = pending.or_else(|| self.by_addr.get(&from).map(|id| self.players[id].salt));
            let no_hash = *hash == [0; 32];
            match salt {
                Some(salt) if password_hash(&self.cfg.password, &salt) == *hash => {
                    self.pending.retain(|(a, _)| *a != from);
                    joined_salt = salt;
                }
                // No hash yet and a Challenge is out (it was lost): send the same one again.
                Some(salt) if no_hash && pending.is_some() => {
                    out.push((raw(Message::Challenge { salt }), from));
                    return;
                }
                Some(_) if !no_hash => {
                    self.pending.retain(|(a, _)| *a != from);
                    out.push(self.refuse(from, RefuseReason::Password, "wrong password".into()));
                    return;
                }
                // A new address, or a restarted client at a joined one: new Challenge.
                _ => {
                    let mut salt = [0u8; 16];
                    salt[..8].copy_from_slice(&random_u64().to_le_bytes());
                    salt[8..].copy_from_slice(&random_u64().to_le_bytes());
                    if self.pending.len() >= MAX_PENDING {
                        self.pending.remove(0);
                    }
                    self.pending.push((from, salt));
                    out.push((raw(Message::Challenge { salt }), from));
                    return;
                }
            }
        }

        let name = clean_name(name);
        // Hello from an address already in. If we've heard nothing from it since Welcome, the
        // Welcome was lost: send it again on the same connection. Otherwise the client restarted
        // (or a late copy of its Hello arrived): start a new session, so both ends begin fresh.
        if let Some(&id) = self.by_addr.get(&from) {
            if self.players[&id].name == name || name.is_empty() {
                if self.players[&id].conn.heard_from_peer() {
                    let session = self.new_session();
                    let mut conn = Connection::new(session);
                    let mut backlog = self.queue_outfits(&mut conn, id);
                    // B124: a restarted game is a fresh world: its broken and looted objects again.
                    self.prepend_objects(&mut backlog);
                    self.queue_plugin_join_state(&mut conn);
                    let roster = self.roster_for(id);
                    let pl = self.players.get_mut(&id).unwrap();
                    pl.conn = conn;
                    pl.roster = roster;
                    pl.backlog = backlog;
                    pl.pvp_known.clear();
                }
                let pl = self.players.get_mut(&id).unwrap();
                pl.salt = joined_salt;
                pl.last_heard_us = now_us;
                out.push(self.welcome(id, now_us));
                return;
            }
            self.remove(id, "rejoined under a new name", now_us);
        }
        // B106: a client that crashed (larp killed, no Bye) and restarted comes back from a new port under
        // the same name while its old self is still waiting out PLAYER_TIMEOUT_US. Same IP and the old one
        // silent for TAKEOVER_SILENT_US: that's the same player, so the new Hello replaces the old one
        // instead of hearing NameTaken (or Full) for up to 10 s.
        if !name.is_empty() {
            let stale = self.players.values().find(|p| {
                p.name.eq_ignore_ascii_case(&name)
                    && p.addr.ip() == from.ip()
                    && now_us.saturating_sub(p.last_heard_us) >= TAKEOVER_SILENT_US
            });
            if let Some(id) = stale.map(|p| p.id) {
                self.remove(id, "restarted (same name, same IP)", now_us);
            }
        }
        if self.players.len() >= self.cfg.max_players as usize {
            let text = format!("server is full ({} players)", self.cfg.max_players);
            out.push(self.refuse(from, RefuseReason::Full, text));
            return;
        }
        let Some(id) = (1..=u8::MAX).find(|i| !self.players.contains_key(i)) else { return };
        let name = if name.is_empty() { format!("player{id}") } else { name };
        if self.players.values().any(|p| p.name.eq_ignore_ascii_case(&name)) {
            out.push(self.refuse(from, RefuseReason::NameTaken, format!("the name {name:?} is taken")));
            return;
        }
        let session = self.new_session();
        let mut conn = Connection::new(session);
        // What a new player should know, reliably: motd, clock, weather.
        if !self.cfg.motd.is_empty() {
            conn.send_event(Event::Chat { id: 0, text: self.cfg.motd.clone() });
        }
        conn.send_event(Event::Clock { minutes: self.clock_minutes(now_us) });
        if self.cfg.weather != 0 {
            conn.send_event(Event::Weather { hash: self.cfg.weather, blend: 1.0 });
        }
        if let Some((prev, next, blend)) = self.weather_now {
            conn.send_event(Event::WorldWeather { prev, next, blend });
        }
        // A118: known to ambient sync from now on (it follows the first host until its first State says where
        // it is); queue_outfits tells it.
        if self.cfg.ambient {
            for (p, source) in self.ambient.join(id) {
                self.log.push(LogLine::AmbientSource { id: p, source });
            }
        }
        let mut backlog = self.queue_outfits(&mut conn, id);
        self.prepend_objects(&mut backlog);
        self.queue_plugin_join_state(&mut conn);
        self.broadcast(Event::Join { id, name: name.clone() }, None);
        let roster = self.roster_for(id);
        self.players.insert(id, Player { id, name: name.clone(), addr: from, conn, salt: joined_salt, last_heard_us: now_us, state: None, shots: combat::Bucket::new(combat::SHOT_BURST), hits: combat::Bucket::new(combat::HIT_BURST), outfit: None, roster, backlog, ambient_combat: combat::Bucket::new(combat::AMBIENT_COMBAT_BURST), wanted: combat::Bucket::new(combat::WANTED_BURST), objects: combat::Bucket::new(combat::OBJECT_BURST), plugin_rpcs: combat::Bucket::new(60.0), voice_bucket: combat::Bucket::new(80.0), voice_muted: false, voice_range_m: self.cfg.voice_range_m, voice_radio_channel: 0, version, pvp_known: BTreeMap::new() });
        self.by_addr.insert(from, id);
        self.pvp.join(&name, now_us);
        self.log.push(LogLine::Joined { id, name, addr: from });
        self.sync_plugins(now_us);
        self.plugins.on_join(id);
        self.apply_plugin_effects();
        out.push(self.welcome(id, now_us));
    }

    fn queue_plugin_join_state(&self, conn: &mut Connection) {
        if self.cfg.http_port > 0 && self.plugins.registry.has_client_assets() {
            conn.send_event(Event::ResourceManifest {
                http_port: self.cfg.http_port,
                token: self.resource_token,
                hash: self.plugins.registry.manifest_hash,
            });
        }
        for (scope, target, key, value) in self.plugins.all_state_bags() {
            conn.send_event(Event::StateBag { scope, target, key, value });
        }
    }

    /// B102: the outfits everyone else has sent so far, queued (reliable) on a new or restarted
    /// session of player `id`, so they don't wait for the next 10 s resend. B111: then the ambient host
    /// (restarted sessions too) and, if `id` isn't it, the host's ped outfits for peds still held.
    /// B121: returns the host's outfits and looks as the player's backlog instead of queuing them.
    fn queue_outfits(&self, conn: &mut Connection, id: u8) -> VecDeque<Event> {
        let mut backlog = VecDeque::new();
        for p in self.players.values().filter(|p| p.id != id) {
            if let Some(items) = &p.outfit {
                conn.send_event(Event::Outfit { id: p.id, items: items.clone() });
            }
        }
        let host = self.ambient.source_of(id);
        if host != 0 {
            conn.send_event(Event::AmbientHost { id: host });
            if host != id {
                for (key, items) in self.ambient.outfits_for_joiner(host) {
                    backlog.push_back(Event::AmbientOutfit { key, items });
                }
                for (key, items) in self.ambient.looks_for_joiner(host) {
                    backlog.push_back(Event::VehicleLook { id: 0, key, items });
                }
            }
        }
        backlog
    }

    /// A123/B124: what was broken or looted before a player came (the newest [`JOIN_OBJECTS`], oldest first),
    /// ahead of its backlog. Sent through the paced backlog, not straight into the connection: WorldObject is
    /// an urgent event (it jumps queued bulk), so 300 of them queued at once would hold up every other player's
    /// outfit, chat, shot and hit to this player until they drained.
    fn prepend_objects(&self, backlog: &mut VecDeque<Event>) {
        let mut newest: Vec<_> = self.objects.iter().collect();
        newest.sort_by_key(|(_, v)| std::cmp::Reverse(v.2));
        for ((model, _), (pos, state, _)) in newest.into_iter().take(JOIN_OBJECTS) {
            backlog.push_front(Event::WorldObject { id: 0, model: *model, pos: *pos, state: *state });
        }
    }

    /// A118: tell each player in `changed` (player, its new ambient source) who it gets the world from now
    /// (its own id: it hosts its area), with that host's ped outfits when it starts following one.
    fn tell_sources(&mut self, changed: &[(u8, u8)]) {
        for (id, source) in changed {
            let following = *source != 0 && source != id;
            let outfits = if following { self.ambient.outfits_for_joiner(*source) } else { Vec::new() };
            let looks = if following { self.ambient.looks_for_joiner(*source) } else { Vec::new() };
            if let Some(p) = self.players.get_mut(id) {
                p.conn.send_event(Event::AmbientHost { id: *source });
                // B121: a new source makes the old one's keys meaningless, pending ones too. B124: object
                // states name their object by model and place, so they stay.
                p.backlog.retain(|e| matches!(e, Event::WorldObject { .. }));
                p.backlog.extend(outfits.into_iter().map(|(key, items)| Event::AmbientOutfit { key, items }));
                p.backlog.extend(looks.into_iter().map(|(key, items)| Event::VehicleLook { id: 0, key, items }));
            }
            self.log.push(LogLine::AmbientSource { id: *id, source: *source });
        }
    }

    fn new_session(&self) -> u32 {
        loop {
            let s = random_u64() as u32;
            if s != 0 && self.players.values().all(|p| p.conn.session != s) {
                return s;
            }
        }
    }

    fn roster_for(&self, id: u8) -> Vec<(u8, String)> {
        self.players.values().filter(|p| p.id != id).map(|p| (p.id, p.name.clone())).collect()
    }

    fn welcome(&mut self, id: u8, now_us: u64) -> (Packet, SocketAddr) {
        let pl = self.players.get_mut(&id).unwrap();
        let players = pl.roster.clone();
        let p = pl.conn.build(Message::Welcome { player_id: id, tick_rate: TICK_RATE, server_time_us: now_us, players });
        (p, pl.addr)
    }

    /// Queues a reliable event for every player but `except`.
    fn pos(&self, id: u8) -> Option<[f64; 3]> {
        self.players.get(&id)?.state.map(|(_, s)| s.pos)
    }

    /// MyVived (Phase 4): relays an unreliable voice frame to nearby players and/or radio channel peers.
    fn relay_voice(
        &mut self,
        sender_id: u8,
        seq: u16,
        flags: u8,
        data: Vec<u8>,
        now_us: u64,
        out: &mut Vec<(Packet, SocketAddr)>,
    ) {
        if !self.cfg.voice || data.is_empty() || data.len() > MAX_VOICE_PAYLOAD {
            return;
        }
        const VOICE_RATE: f64 = 60.0;
        const VOICE_BURST: f64 = 80.0;
        let Some(sender) = self.players.get_mut(&sender_id) else { return };
        if sender.voice_muted || !sender.voice_bucket.take(now_us, VOICE_RATE, VOICE_BURST) {
            return;
        }
        let sender_pos = sender.state.map(|(_, s)| s.pos);
        let range = sender.voice_range_m;
        let radio_ch = sender.voice_radio_channel;
        let want_prox = flags & voice_flags::PROXIMITY != 0;
        let want_radio = (flags & voice_flags::RADIO != 0) && radio_ch != 0;

        for p in self.players.values_mut().filter(|p| p.id != sender_id) {
            let radio_match = want_radio && p.voice_radio_channel == radio_ch;
            let prox_match = want_prox
                && match (sender_pos, p.state) {
                    (Some(a), Some((_, b))) => combat::dist(a, b.pos) <= range,
                    _ => false,
                };
            if !radio_match && !prox_match {
                continue;
            }
            let out_flags = (if prox_match { voice_flags::PROXIMITY } else { 0 })
                | (if radio_match { voice_flags::RADIO } else { 0 });
            let out_ch = if radio_match { radio_ch } else { 0 };
            let pkt = p.conn.build(Message::Voice {
                sender: sender_id,
                seq,
                flags: out_flags,
                channel: out_ch,
                data: data.clone(),
            });
            out.push((pkt, p.addr));
        }
    }

    /// B98: relay a shot to the players in range (see `combat`).
    fn shot(&mut self, id: u8, origin: [f64; 3], dir: [f32; 3], weapon: u32, now_us: u64) {
        use combat::*;
        let near_shooter = self.pos(id).is_none_or(|p| dist(p, origin) <= SHOT_ORIGIN_SLACK_M);
        let ok = shot_ok(origin, dir)
            && near_shooter
            && self.players.get_mut(&id).is_some_and(|p| p.shots.take(now_us, SHOT_RATE, SHOT_BURST));
        if !ok {
            self.combat.shots_dropped += 1;
            return;
        }
        self.combat.shots_relayed += 1;
        let ev = Event::Shot { id, origin, dir, weapon };
        for p in self.players.values_mut().filter(|p| p.id != id) {
            if p.state.is_none_or(|(_, s)| dist(s.pos, origin) <= SHOT_RANGE_M) {
                p.conn.send_event(ev.clone());
            }
        }
    }

    /// B98: deliver a shooter-reported hit to its target only (see `combat`).
    fn hit(&mut self, id: u8, target: u8, damage: u16, now_us: u64) {
        use combat::*;
        let in_range = match (self.pos(id), self.pos(target)) {
            (Some(a), Some(b)) => dist(a, b) <= HIT_RANGE_M,
            _ => true,
        };
        let ok = target != id
            && self.players.contains_key(&target)
            && in_range
            && self.players.get_mut(&id).is_some_and(|p| p.hits.take(now_us, HIT_RATE, HIT_BURST));
        if !ok {
            self.combat.hits_dropped += 1;
            return;
        }
        // B129: both players must be PvP-active (rule, passive mode, teams).
        let (shooter, victim) = (self.players[&id].name.clone(), self.players[&target].name.clone());
        if self.pvp.may_damage(&shooter, &victim, now_us).is_err() {
            self.combat.hits_dropped += 1;
            return;
        }
        self.pvp.hurt_someone(&shooter, now_us);
        if damage > DAMAGE_CAP {
            self.combat.damage_capped += 1;
        }
        self.combat.hits_delivered += 1;
        if let Some(t) = self.players.get_mut(&target) {
            t.conn.send_event(Event::Hit { id, target, damage: damage.min(DAMAGE_CAP) });
        }
    }

    /// A137: every player's PvP state, to each player (0.0.79+) that doesn't have it yet or has an older one.
    fn send_pvp_states(&mut self, now_us: u64) {
        let names: Vec<(u8, String)> = self.players.values().map(|p| (p.id, p.name.clone())).collect();
        let states: Vec<(u8, (u8, u8))> = names.iter().map(|(id, name)| (*id, self.pvp.flags(name, now_us))).collect();
        for p in self.players.values_mut().filter(|p| p.version >= PVP_STATE_SINCE) {
            p.pvp_known.retain(|id, _| states.iter().any(|(s, _)| s == id));
            for &(id, st) in &states {
                if p.pvp_known.get(&id) != Some(&st) {
                    p.pvp_known.insert(id, st);
                    p.conn.send_event(Event::PvpState { id, flags: st.0, team: st.1 });
                }
            }
        }
    }

    fn broadcast(&mut self, ev: Event, except: Option<u8>) {
        for p in self.players.values_mut().filter(|p| Some(p.id) != except) {
            p.conn.send_event(ev.clone());
        }
    }

    fn remove(&mut self, id: u8, why: &'static str, now_us: u64) {
        if self.players.contains_key(&id) {
            self.sync_plugins(now_us);
            self.plugins.on_leave(id, why);
        }
        if let Some(p) = self.players.remove(&id) {
            self.by_addr.remove(&p.addr);
            self.pvp.leave(&p.name, now_us);
            self.log.push(LogLine::Left { id, name: p.name, why });
            self.broadcast(Event::Leave { id }, None);
            let changed = self.ambient.remove(id);
            self.tell_sources(&changed);
            self.plugins.clear_player_state(id);
            self.apply_plugin_effects();
        }
    }

    /// The 20 Hz relay: drops silent players, sends Clock every 30 s, and one or more Snapshots to every
    /// player with the newest state of everyone else.
    /// A139: what a status query is answered with (the launcher's server list).
    pub fn info(&mut self, now_us: u64) -> revived_net::proto::info::ServerInfo {
        if self.started_us == 0 {
            self.started_us = now_us;
        }
        let rule = match self.pvp.rule {
            pvp::Rule::Off => 0,
            pvp::Rule::OptIn => 1,
            pvp::Rule::On => 2,
            pvp::Rule::Teams => 3,
        };
        revived_net::proto::info::ServerInfo {
            name: if self.cfg.name.is_empty() { "ReVIvedMP server".into() } else { self.cfg.name.clone() },
            description: self.cfg.description.clone(),
            tags: self.cfg.tags.clone(),
            players: self.players.len().min(255) as u8,
            max_players: self.cfg.max_players,
            uptime_s: (now_us.saturating_sub(self.started_us) / 1_000_000).min(u32::MAX as u64) as u32,
            version: self.version,
            lobby: self.cfg.lobby,
            password: !self.cfg.password.is_empty(),
            pvp: rule,
            ambient: self.cfg.ambient,
            player_names: self.players.values().map(|p| p.name.clone()).collect(),
        }
    }

    pub fn tick(&mut self, now_us: u64) -> Vec<(Packet, SocketAddr)> {
        if self.started_us == 0 {
            self.started_us = now_us;
        }
        let silent: Vec<u8> = self
            .players
            .values()
            .filter(|p| now_us.saturating_sub(p.last_heard_us) > PLAYER_TIMEOUT_US)
            .map(|p| p.id)
            .collect();
        for id in silent {
            self.remove(id, "timed out", now_us);
        }
        if now_us.saturating_sub(self.last_pvp_us) >= PVP_STATE_EVERY_US {
            self.last_pvp_us = now_us;
            self.send_pvp_states(now_us);
        }
        if now_us.saturating_sub(self.last_clock_us) >= CLOCK_EVERY_US {
            self.last_clock_us = now_us;
            let minutes = self.clock_minutes(now_us);
            self.broadcast(Event::Clock { minutes }, None);
        }
        self.sync_plugins(now_us);
        self.plugins.tick_timers(now_us);
        self.apply_plugin_effects();
        let states: Vec<(u8, u64, PlayerState)> =
            self.players.values().filter_map(|p| p.state.map(|(t, s)| (p.id, t, s))).collect();
        let mut out = Vec::with_capacity(self.players.len());
        // B99: the host's ambient entities near each other player, at 5 Hz.
        // A118: who hosts where follows the players' places.
        if self.cfg.ambient {
            let places: Vec<(u8, [f64; 3])> = states.iter().map(|(id, _, s)| (*id, s.pos)).collect();
            let changed = self.ambient.place(&places, now_us);
            self.tell_sources(&changed);
        }
        if self.cfg.ambient && self.ambient.relay_due(now_us) {
            for p in self.players.values_mut() {
                let Some((_, s)) = p.state else { continue };
                let near = self.ambient.near(p.id, s.pos);
                for chunk in near.chunks(MAX_AMBIENT_PER_MSG) {
                    out.push((p.conn.build(Message::Ambient { time_us: now_us, entities: chunk.to_vec() }), p.addr));
                }
            }
        }
        for p in self.players.values_mut() {
            // B121: the join backlog, a few events at a time.
            while p.conn.unacked_events() < BACKLOG_IN_FLIGHT {
                let Some(ev) = p.backlog.pop_front() else { break };
                p.conn.send_event(ev);
            }
            let players: Vec<_> = states
                .iter()
                .filter(|(id, _, _)| *id != p.id)
                .map(|(id, t, s)| SnapshotEntry {
                    id: *id,
                    age_ms: (now_us.saturating_sub(*t) / 1000).min(u16::MAX as u64) as u16,
                    state: *s,
                })
                .collect();
            // Seven entries always fit, even with vehicle state. Preserve a heartbeat
            // when no peer has published state yet.
            if players.is_empty() {
                out.push((p.conn.build(Message::Snapshot { server_time_us: now_us, players }), p.addr));
            } else {
                for batch in players.chunks(7) {
                    let msg = Message::Snapshot { server_time_us: now_us, players: batch.to_vec() };
                    out.push((p.conn.build(msg), p.addr));
                }
            }
            // Reliable events still waiting (e.g. a 515-byte Outfit that doesn't fit beside a full
            // in-vehicle batch): give them a packet of their own each tick until acked (B100).
            if p.conn.unacked_events() > 0 {
                out.push((p.conn.build(Message::Events), p.addr));
            }
        }
        out
    }

    /// Bye to everyone, for a clean shutdown.
    pub fn shutdown(&mut self) -> Vec<(Packet, SocketAddr)> {
        let out = self.players.values_mut().map(|p| (p.conn.build(Message::Bye { reason: bye::SHUTDOWN }), p.addr)).collect();
        self.players.clear();
        self.by_addr.clear();
        out
    }
}

/// Trims, drops control characters and cuts to `MAX_NAME` bytes on a char boundary.
fn clean_name(name: &str) -> String {
    let mut s: String = name.trim().chars().filter(|c| !c.is_control()).collect();
    while s.len() > MAX_NAME {
        s.pop();
    }
    s
}
