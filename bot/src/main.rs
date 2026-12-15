//! revived-bot: a fake player that replays a recorded path, for one-PC tests. Owner: Agent B (B91).
//!
//! ```text
//! revived-bot [--server 127.0.0.1:7777] [--name bot] [--password PW] [--path FILE]
//!             [--circle X,Y,Z] [--offset X,Y,Z] [--exe-sha256 HEX] [--seconds N] [--chat TEXT]
//!             [--latency-ms MS] [--jitter-ms MS] [--loss FRACTION] [--seed N]
//!             [--die-at S] [--respawn-after S] [--vanish-at S [--return-after S]] [--model HEX32]
//!             [--speed M/S] [--vehicle HEX32 --drive-from S --drive-to S] [--vehicle-shape bot|client|client-0.0.34] [--outfit H:V,H:V,...]
//! `--outfit` (A77): sends that outfit (item hash hex : variant) on join and every 10 s.
//! `--vehicle-colours P,S,PE,W` (B102): the car's paint indices (primary, secondary, pearlescent, wheel)
//! sent with the vehicle part; without it the bot sends none and receivers keep the car's own colours.
//! `--ambient-host N` (B99): offers to host ambient sync and, once the server picks it, reports N fake
//! cars circling 20-140 m around it at 5 Hz. Every bot logs the ambient host and how many ambient
//! entities it received (needs a server with `ambient = true` / `--ambient`).
//! `--ambient-models HEX,HEX,...` (B118) gives the fake cars real vehicle models, cycled by key (default 0, which
//! a real game can't spawn). `--ambient-paths DIR` (B113): the fake cars follow the path files in DIR instead
//! (bot path format, e.g. B107's `revived-server --record` files from a drive), in world coordinates, looping:
//! car i drives file i % F, started (i / F) * 7 s later, so N cars over F files spread along the same roads. A
//! file's own vehicle model wins over --ambient-models. `--ambient-swap-every S` makes key 0 a different car every S seconds: the next model
//! in the list, on the opposite side of its ring, as when the host's game reuses a handle (A106).
//! `--weapon HEX` (B103/A78): holds that weapon (PlayerState.weapon); `--shoot-every S`: fires a shot along
//! its heading every S seconds (Event::Shot from head height, slightly downward). B112: it aims (flags::AIMING, the
//! body turned to the aim, PlayerState::aim) from 0.5 s before each shot to 0.5 s after, and sets FIRING on the
//! shot's tick. `--shoot-at NAME_OR_ID` aims and shoots at that player's last snapshot position instead.
//! `--hit-target NAME_OR_ID` (B108/A79): reports a hit on that player every `--hit-every S` seconds (default 1)
//! for `--hit-damage N` (default 25, the game's health units; a full bar is ~200), as a shooter's client does.
//! A number is a player id, anything else a name looked up in the roster. The bot logs hits reported on it.
//! `--vehicle` (A70): in a car (seat 0, the driver) from `--drive-from` to `--drive-to` seconds after
//! joining; HEX32 is the car's model (low 32 bits), 0 = any car the receiver has loaded. `--speed`:
//! circle speed (default 1.5 m/s).
//! `--vehicle-shape client` (B101): send the vehicle part the way the real client (RealGame, 0.0.35+) fills it:
//! velocity = the player's position delta, smoothed over ~100 ms (RealGame::track_velocity: jumps over 100 m/s
//! read as 0); angular velocity, steer and pedals 0. `client-0.0.34`: as builds up to 0.0.34 did, every
//! velocity 0. `bot` (default) keeps the path's exact velocity. Applies to `--vehicle` and to path files with
//! vehicle columns.
//! `--ride-with NAME_OR_ID` (B125/A125): rides as a passenger in that player's car. While the player is in a
//! car, the bot reports itself in the same car (model, position, rotation, velocity of the car as the bot last
//! saw it, so it trails the driver by the link's delay as a real passenger's copy does) at `--ride-seat N`
//! (default 2, the front passenger as a client sends it: 0 is the driver, any other seat is its slot + 1, so slot 1
//! is 2; 0 is never reported by a passenger). While the player is
//! on foot or unknown, the bot does what it would do without the flag. `--ride-lag-ms MS` uses the car as seen
//! that long ago instead, like a passenger game whose copy of the car runs behind (A125: the driver's game
//! accepts a passenger within 4 m plus 0.6 s of travel). It logs getting in and out.
//! `--model` reports that player model (low 32 bits of the 64-bit hash, hex) for A77 tests.
//! ```
//! `--die-at S` (A74/A75 row 2): S seconds after joining the bot reports DEAD with health 0 and stays
//! where it fell; `--respawn-after S` brings it back alive S seconds later, 8 m from where it died
//! (its path shifted), as a respawn looks to other players.
//! `--latency-ms`/`--jitter-ms`/`--loss` simulate a bad link (A75 row 6): every packet in either
//! direction is dropped with probability FRACTION (0..1), else held for MS +- jitter before it is
//! sent or handed to the link. `--seed` makes the drops repeatable (default 1).
//! `--vanish-at S` (B109): S s after joining, stops sending and reading anything, no Bye, like a crashed larp.
//! `--return-after S`: S s later it comes back from a new port under the same name (B106's takeover).
//! `--path` replays a path file (format in revived-net `path`: `t x y z heading move [veh…]`),
//! looping. Without it the bot walks a 10 m circle round `--circle` (default 0,0,0).
//! `--exe-sha256` is the larp.exe hash to present when the server has a build check.
//! `--seconds` stops after N seconds (0 = run until killed). `--chat` says TEXT once joined.
//! Logs go to stdout. Exit code 0 on a clean stop, 3 if refused, 4 if the server went silent.

use std::net::{SocketAddr, ToSocketAddrs};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use revived_net::path::Path;
use revived_net::proto::{parse_hex32, Event};
use revived_net::{ClientConfig, ClientLink, LinkEvent, Socket};

const USAGE: &str = "usage: revived-bot [--server HOST:PORT] [--name NAME] [--password PW] [--path FILE] \
[--circle X,Y,Z] [--offset X,Y,Z] [--exe-sha256 HEX] [--seconds N] [--chat TEXT] \
[--latency-ms MS] [--jitter-ms MS] [--loss FRACTION] [--seed N] [--die-at S] [--respawn-after S] [--model HEX32] [--speed M/S] [--vehicle HEX32 --drive-from S --drive-to S] [--vehicle-shape bot|client|client-0.0.34] [--outfit H:V,...] [--weapon HEX --shoot-every S [--shoot-at NAME_OR_ID]] [--hit-target NAME_OR_ID --hit-every S --hit-damage N] [--vehicle-colours P,S,PE,W] [--ambient-host N] [--ambient-models HEX32,...] [--ambient-swap-every S] [--ambient-paths DIR] [--ride-with NAME_OR_ID [--ride-seat N] [--ride-lag-ms MS]]";
const SEND_EVERY_US: u64 = 50_000;

struct Args {
    server: SocketAddr,
    name: String,
    password: String,
    path: Path,
    exe: [u8; 32],
    seconds: f64,
    chat: Option<String>,
    bad: BadLink,
    die_at: Option<f64>,
    /// B109: go silent this long after joining, and come back this long after that.
    vanish_at: Option<f64>,
    return_after: Option<f64>,
    respawn_after: Option<f64>,
    model: u32,
    vehicle: Option<(u32, f64, f64)>,
    /// B101: send the vehicle part as a real client build does.
    shape: Shape,
    outfit: Vec<[u32; 2]>,
    weapon: u32,
    shoot_every: Option<f64>,
    /// B112: aim and shoot at this player (name or id).
    shoot_at: Option<String>,
    /// B108: (target name or id, every s, damage).
    hit: Option<(String, f64, u16)>,
    colours: Option<[u8; 4]>,
    ambient_host: u16,
    /// B118: models for the fake cars (cycled by key), and key 0's swap period in seconds.
    ambient_models: Vec<u32>,
    ambient_swap_every: Option<f64>,
    /// B113: paths for the fake cars (empty = rings round the bot).
    ambient_paths: Vec<Path>,
    /// B125: ride in this player's car (name or id), at this seat, using its car as seen this long ago (us).
    ride: Option<(String, u8, u64)>,
}

/// Simulated bad link: drop, delay and jitter, both directions.
struct BadLink {
    latency_us: u64,
    jitter_us: u64,
    loss: f64,
    rng: u64,
    dropped: u64,
}

impl BadLink {
    fn active(&self) -> bool {
        self.latency_us > 0 || self.jitter_us > 0 || self.loss > 0.0
    }
    fn next(&mut self) -> f64 {
        // xorshift64*
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        (self.rng.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11) as f64 / (1u64 << 53) as f64
    }
    /// None = dropped, Some(when) = deliver at that time.
    fn due(&mut self, now_us: u64) -> Option<u64> {
        if self.loss > 0.0 && self.next() < self.loss {
            self.dropped += 1;
            return None;
        }
        let j = if self.jitter_us > 0 { ((self.next() * 2.0 - 1.0) * self.jitter_us as f64) as i64 } else { 0 };
        Some(now_us + (self.latency_us as i64 + j).max(0) as u64)
    }
}

/// Packets held by the bad link, delivered once due.
struct Held(Vec<(u64, revived_net::proto::Packet)>);

impl Held {
    fn take_due(&mut self, now_us: u64) -> Vec<revived_net::proto::Packet> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.0.len() {
            if self.0[i].0 <= now_us {
                out.push(self.0.swap_remove(i).1);
            } else {
                i += 1;
            }
        }
        out
    }
}

fn xyz(s: &str) -> Result<[f64; 3], String> {
    let v: Vec<f64> = s.split(',').map(|x| x.trim().parse::<f64>()).collect::<Result<_, _>>().map_err(|_| format!("{s:?}: expected X,Y,Z"))?;
    v.try_into().map_err(|_| format!("{s:?}: expected X,Y,Z"))
}

fn parse_args(argv: &[String]) -> Result<Args, String> {
    let mut server = "127.0.0.1:7777".to_string();
    let (mut name, mut password) = ("bot".to_string(), String::new());
    let (mut path_file, mut circle, mut offset) = (None, [0.0; 3], [0.0; 3]);
    let (mut exe, mut seconds, mut chat) = ([0u8; 32], 0.0, None);
    let (mut die_at, mut respawn_after, mut model) = (None, None, 0u32);
    let (mut vanish_at, mut return_after) = (None, None);
    let (mut speed, mut veh, mut drive_from, mut drive_to) = (1.5f64, None, 0.0f64, f64::MAX);
    let mut outfit: Vec<[u32; 2]> = Vec::new();
    let (mut weapon, mut shoot_every, mut shoot_at) = (0u32, None, None);
    let (mut hit_target, mut hit_every, mut hit_damage) = (None, 1.0f64, 25u16);
    let mut colours = None;
    let mut ambient_host = 0u16;
    let (mut ambient_models, mut ambient_swap_every) = (Vec::new(), None);
    let mut ambient_paths = Vec::new();
    let (mut ride_with, mut ride_seat, mut ride_lag_us) = (None, 2u8, 0u64);
    let mut shape = Shape::Bot;
    let mut bad = BadLink { latency_us: 0, jitter_us: 0, loss: 0.0, rng: 1, dropped: 0 };
    let ms = |f: &str, v: &str| -> Result<u64, String> {
        let x: f64 = v.parse().map_err(|_| format!("{f}: {v:?} is not a number"))?;
        if x < 0.0 { return Err(format!("{f}: must be >= 0")); }
        Ok((x * 1000.0) as u64)
    };
    let mut i = 0;
    while i < argv.len() {
        let flag = argv[i].as_str();
        if flag == "-h" || flag == "--help" {
            return Err(USAGE.into());
        }
        let v = argv.get(i + 1).ok_or(format!("{flag} needs a value\n{USAGE}"))?.clone();
        match flag {
            "--server" => server = v,
            "--name" => name = v,
            "--password" => password = v,
            "--path" => path_file = Some(v),
            "--circle" => circle = xyz(&v)?,
            "--offset" => offset = xyz(&v)?,
            "--exe-sha256" => exe = parse_hex32(&v).ok_or("--exe-sha256: expected 64 hex digits")?,
            "--seconds" => seconds = v.parse().map_err(|_| format!("--seconds: {v:?} is not a number"))?,
            "--chat" => chat = Some(v),
            "--latency-ms" => bad.latency_us = ms(flag, &v)?,
            "--jitter-ms" => bad.jitter_us = ms(flag, &v)?,
            "--loss" => {
                bad.loss = v.parse().map_err(|_| format!("--loss: {v:?} is not a number"))?;
                if !(0.0..=1.0).contains(&bad.loss) {
                    return Err("--loss: expected a fraction from 0 to 1".into());
                }
            }
            "--weapon" => weapon = u32::from_str_radix(v.trim_start_matches("0x"), 16).map_err(|_| format!("--weapon: {v:?} is not hex"))?,
            "--shoot-every" => shoot_every = Some(v.parse::<f64>().map_err(|_| format!("--shoot-every: {v:?} is not a number"))?.max(0.1)),
            "--shoot-at" => shoot_at = Some(v),
            "--hit-target" => hit_target = Some(v),
            "--hit-every" => hit_every = v.parse::<f64>().map_err(|_| format!("--hit-every: {v:?} is not a number"))?.max(0.05),
            "--hit-damage" => hit_damage = v.parse().map_err(|_| format!("--hit-damage: {v:?} is not 0-65535"))?,
            "--vehicle-colours" => colours = Some(parse_colours(&v)?),
            "--ambient-host" => ambient_host = v.parse().map_err(|_| format!("--ambient-host: {v:?} is not a count"))?,
            "--ambient-models" => {
                for m in v.split(',').filter(|x| !x.trim().is_empty()) {
                    ambient_models.push(u32::from_str_radix(m.trim().trim_start_matches("0x"), 16).map_err(|_| format!("--ambient-models: {m:?} is not hex"))?);
                }
            }
            "--ambient-paths" => ambient_paths = load_paths(std::path::Path::new(&v))?,
            "--ambient-swap-every" => {
                ambient_swap_every = Some(v.parse::<f64>().map_err(|_| format!("--ambient-swap-every: {v:?} is not a number"))?.max(0.2))
            }
            "--ride-with" => ride_with = Some(v),
            "--ride-seat" => {
                ride_seat = v.parse().map_err(|_| format!("--ride-seat: {v:?} is not a seat number"))?;
                if ride_seat == 0 || ride_seat == 0xff {
                    return Err("--ride-seat: 0 is the driver's seat; a passenger seat is 1..=254".into());
                }
            }
            "--ride-lag-ms" => ride_lag_us = ms(flag, &v)?,
            "--outfit" => {
                for item in v.split(',').filter(|x| !x.trim().is_empty()) {
                    let (h, var) = item.trim().split_once(':').ok_or(format!("--outfit: {item:?} is not HASH:VARIANT"))?;
                    let h = u32::from_str_radix(h.trim_start_matches("0x"), 16).map_err(|_| format!("--outfit: {h:?} is not hex"))?;
                    let var = var.parse::<u32>().map_err(|_| format!("--outfit: {var:?} is not a number"))?;
                    outfit.push([h, var]);
                }
            }
            "--speed" => speed = v.parse().map_err(|_| format!("--speed: {v:?} is not a number"))?,
            "--vehicle" => veh = Some(u32::from_str_radix(v.trim_start_matches("0x"), 16).map_err(|_| format!("--vehicle: {v:?} is not hex"))?),
            "--vehicle-shape" => {
                shape = match v.as_str() {
                    "client" => Shape::Client,
                    "client-0.0.34" => Shape::Client034,
                    "bot" => Shape::Bot,
                    _ => return Err(format!("--vehicle-shape: expected bot, client or client-0.0.34, got {v:?}")),
                }
            }
            "--drive-from" => drive_from = v.parse().map_err(|_| format!("--drive-from: {v:?} is not a number"))?,
            "--drive-to" => drive_to = v.parse().map_err(|_| format!("--drive-to: {v:?} is not a number"))?,
            "--model" => model = u32::from_str_radix(v.trim_start_matches("0x"), 16).map_err(|_| format!("--model: {v:?} is not hex"))?,
            "--vanish-at" => vanish_at = Some(v.parse::<f64>().map_err(|_| format!("--vanish-at: {v:?} is not a number"))?.max(0.0)),
            "--return-after" => return_after = Some(v.parse::<f64>().map_err(|_| format!("--return-after: {v:?} is not a number"))?.max(0.0)),
            "--die-at" => die_at = Some(v.parse::<f64>().map_err(|_| format!("--die-at: {v:?} is not a number"))?),
            "--respawn-after" => {
                respawn_after = Some(v.parse::<f64>().map_err(|_| format!("--respawn-after: {v:?} is not a number"))?)
            }
            "--seed" => bad.rng = v.parse::<u64>().map_err(|_| format!("--seed: {v:?} is not a whole number"))?.max(1),
            _ => return Err(format!("unknown argument {flag:?}\n{USAGE}")),
        }
        i += 2;
    }
    let server = server.to_socket_addrs().map_err(|e| format!("--server {server}: {e}"))?.next().ok_or("--server: no address")?;
    let mut path = match path_file {
        Some(f) => {
            let text = std::fs::read_to_string(&f).map_err(|e| format!("can't read {f}: {e}"))?;
            Path::parse(&text).map_err(|e| format!("{f}: {e}"))?
        }
        None => Path::circle(circle, if veh.is_some() { 25.0 } else { 10.0 }, speed),
    };
    path.offset(offset);
    Ok(Args { server, name, password, path, exe, seconds, chat, bad, die_at, vanish_at, return_after, respawn_after, model, vehicle: veh.map(|m| (m, drive_from, drive_to)), shape, outfit, weapon, shoot_every, shoot_at, hit: hit_target.map(|t| (t, hit_every, hit_damage)), colours, ambient_host, ambient_models, ambient_swap_every, ambient_paths, ride: ride_with.map(|r| (r, ride_seat, ride_lag_us)) })
}

/// B113: every readable path file directly in `dir`, by file name. Errors if there is none.
fn load_paths(dir: &std::path::Path) -> Result<Vec<Path>, String> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("--ambient-paths {}: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    let mut out = Vec::new();
    for f in files {
        let Ok(text) = std::fs::read_to_string(&f) else { continue };
        match Path::parse(&text) {
            Ok(p) if p.len() >= 2 => out.push(p),
            Ok(_) => {}
            Err(e) => return Err(format!("--ambient-paths {}: {e}", f.display())),
        }
    }
    if out.is_empty() {
        return Err(format!("--ambient-paths {}: no path files with 2+ keyframes", dir.display()));
    }
    Ok(out)
}

/// B113: N cars along `paths` (see `--ambient-paths`), `t` seconds in.
fn path_traffic(paths: &[Path], n: u16, t: f64, models: &[u32]) -> Vec<revived_net::proto::AmbientEntity> {
    use revived_net::proto::{ambient_flags, AmbientEntity, AmbientKind};
    if paths.is_empty() {
        return Vec::new();
    }
    (0..n)
        .map(|i| {
            let f = i as usize % paths.len();
            let s = paths[f].sample(t + (i as usize / paths.len()) as f64 * 7.0);
            let (pos, rot, vel, model) = match s.vehicle {
                Some(v) => (v.pos, v.rot, v.vel, v.model),
                None => {
                    let h = s.heading;
                    (s.pos, [0.0, 0.0, (h / 2.0).sin(), (h / 2.0).cos()], s.vel, 0)
                }
            };
            let model = if model != 0 || models.is_empty() { model } else { models[i as usize % models.len()] };
            AmbientEntity { key: i, kind: AmbientKind::Vehicle, model, pos, rot, vel, flags: ambient_flags::DRIVEN }
        })
        .collect()
}

/// B99 `--ambient-host N`: N cars on rings 20-140 m around `centre`, driving round at 8-15 m/s. B118: models
/// cycled by key from `models` (0 if empty); with `swap_every`, key 0 becomes another car every so many seconds.
fn fake_traffic(centre: [f64; 3], n: u16, t: f64, models: &[u32], swap_every: Option<f64>) -> Vec<revived_net::proto::AmbientEntity> {
    use revived_net::proto::{ambient_flags, AmbientEntity, AmbientKind};
    (0..n)
        .map(|i| {
            let r = 20.0 + (i % 7) as f64 * 20.0;
            let speed = 8.0 + (i % 8) as f64;
            let swaps = match swap_every {
                Some(s) if i == 0 => (t / s).floor() as usize,
                _ => 0,
            };
            let model = if models.is_empty() { 0 } else { models[(i as usize + swaps) % models.len()] };
            let a = i as f64 * 2.399 + t * speed / r + swaps as f64 * std::f64::consts::PI;
            let (sa, ca) = a.sin_cos();
            let h = (a + std::f64::consts::FRAC_PI_2) as f32;
            AmbientEntity {
                key: i,
                kind: AmbientKind::Vehicle,
                model,
                pos: [centre[0] + r * ca, centre[1] + r * sa, centre[2]],
                rot: [0.0, 0.0, (h / 2.0).sin(), (h / 2.0).cos()],
                vel: [(-sa * speed) as f32, (ca * speed) as f32, 0.0],
                flags: ambient_flags::DRIVEN,
            }
        })
        .collect()
}

/// `--vehicle-colours P,S,PE,W`: four paint indices, 0..=255 each.
fn parse_colours(v: &str) -> Result<[u8; 4], String> {
    let parts: Vec<&str> = v.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return Err(format!("--vehicle-colours: {v:?} needs 4 numbers (primary,secondary,pearl,wheel)"));
    }
    let mut c = [0u8; 4];
    for (out, p) in c.iter_mut().zip(&parts) {
        *out = p.parse().map_err(|_| format!("--vehicle-colours: {p:?} is not 0..255"))?;
    }
    Ok(c)
}

/// Where the bot is in its scripted death and respawn.
#[derive(Default)]
struct Life {
    /// State at the moment of death (position frozen there while dead).
    fell: Option<revived_net::proto::PlayerState>,
    logged_death: bool,
    logged_respawn: bool,
}

/// The path's state at `since` s after joining, with `--die-at` / `--respawn-after` applied.
fn life_state(path: &Path, die_at: Option<f64>, respawn_after: Option<f64>, since: f64, life: &mut Life) -> revived_net::proto::PlayerState {
    use revived_net::proto::flags;
    let mut s = path.sample(since);
    s.health = 100;
    let Some(die) = die_at else { return s };
    let back = respawn_after.map(|r| die + r);
    if since >= die && back.is_none_or(|b| since < b) {
        let mut dead = *life.fell.get_or_insert(s);
        dead.vel = [0.0; 3];
        dead.health = 0;
        dead.set(flags::DEAD, true);
        if !life.logged_death {
            life.logged_death = true;
            println!("died at ({:.1}, {:.1}, {:.1})", dead.pos[0], dead.pos[1], dead.pos[2]);
        }
        return dead;
    }
    if back.is_some_and(|b| since >= b) {
        s.pos[0] += 8.0;
        if !life.logged_respawn {
            life.logged_respawn = true;
            println!("respawned at ({:.1}, {:.1}, {:.1})", s.pos[0], s.pos[1], s.pos[2]);
        }
    }
    s
}

/// Which vehicle part the bot sends (B101).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    /// The path's exact velocity.
    Bot,
    /// RealGame from 0.0.35 (57cba8e): vel = the player's smoothed position delta, the rest 0.
    Client,
    /// RealGame up to 0.0.34: every velocity 0.
    Client034,
}

/// RealGame::track_velocity (client/src/game/real.rs) on the bot's own sent positions: the position delta
/// per second, eased over ~100 ms; a jump over 100 m/s (teleport, respawn) reads as 0.
#[derive(Default)]
struct VelTrack {
    last: Option<([f64; 3], u64)>,
    vel: [f32; 3],
}

impl VelTrack {
    fn update(&mut self, pos: [f64; 3], t_us: u64) -> [f32; 3] {
        match self.last {
            Some((p, t)) => {
                let dt = t_us.saturating_sub(t) as f64 / 1e6;
                if dt > 0.004 {
                    let d = [(pos[0] - p[0]) / dt, (pos[1] - p[1]) / dt, (pos[2] - p[2]) / dt];
                    self.vel = if d.iter().any(|c| c.abs() > 100.0) {
                        [0.0; 3]
                    } else {
                        let a = (dt / 0.1).min(1.0) as f32;
                        std::array::from_fn(|i| self.vel[i] + a * (d[i] as f32 - self.vel[i]))
                    };
                    self.last = Some((pos, t_us));
                }
            }
            None => self.last = Some((pos, t_us)),
        }
        self.vel
    }
}

/// B101: the vehicle part as RealGame fills it (client/src/game/vehicle.rs `vehicle_state` + real.rs):
/// model, type, seat, position and rotation; velocity per `shape` (`vel` = the tracked player velocity);
/// angular velocity, steer and pedals stay 0. `Shape::Bot` leaves the state as it is.
fn client_shaped(state: &mut revived_net::proto::PlayerState, shape: Shape, vel: [f32; 3]) {
    if shape == Shape::Bot {
        return;
    }
    if let Some(v) = state.vehicle.as_mut() {
        v.vel = if shape == Shape::Client { vel } else { [0.0; 3] };
        v.angvel = [0.0; 3];
        v.steer = 0.0;
        v.throttle = 0;
        v.brake = 0;
    }
}

fn version() -> [u16; 3] {
    let v: Vec<u16> = env!("CARGO_PKG_VERSION").split('.').map(|x| x.parse().unwrap_or(0)).collect();
    [v[0], v[1], v[2]]
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = match parse_args(&argv) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let bind = if args.server.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let mut sock = match Socket::bind(bind) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("can't open a udp socket: {e}");
            return ExitCode::from(1);
        }
    };
    let start = Instant::now();
    let now_us = || start.elapsed().as_micros() as u64;
    let log = |msg: String| println!("[{:9.3}] {msg}", start.elapsed().as_secs_f64());
    log(format!(
        "revived-bot {} as {:?} -> {} ({} keyframes, {:.1} s loop)",
        env!("CARGO_PKG_VERSION"),
        args.name,
        args.server,
        args.path.len(),
        args.path.duration()
    ));
    if args.bad.active() {
        log(format!(
            "bad link: {:.0} ms +- {:.0} ms, {:.1}% loss, seed {}",
            args.bad.latency_us as f64 / 1000.0,
            args.bad.jitter_us as f64 / 1000.0,
            args.bad.loss * 100.0,
            args.bad.rng
        ));
    }
    let mut link = ClientLink::new(ClientConfig {
        name: args.name.clone(),
        password: args.password.clone(),
        version: version(),
        exe_sha256: args.exe,
    });
    let send = |sock: &Socket, p: &revived_net::proto::Packet| {
        if let Err(e) = sock.send(p, args.server) {
            println!("[{:9.3}] send failed: {e}", start.elapsed().as_secs_f64());
        }
    };
    let mut bad = args.bad;
    let (mut outq, mut inq) = (Held(Vec::new()), Held(Vec::new()));
    // Sends now, or holds/drops the packet when a bad link is simulated.
    macro_rules! xmit {
        ($p:expr) => {{
            let p = $p;
            if bad.active() {
                if let Some(d) = bad.due(now_us()) {
                    outq.0.push((d, p));
                }
            } else {
                send(&sock, &p);
            }
        }};
    }
    let mut life = Life::default();
    let mut vel_track = VelTrack::default();
    let mut joined_at: Option<u64> = None;
    // B109: when we went silent (None = not now), and whether we already did.
    let (mut vanished, mut vanish_done): (Option<u64>, bool) = (None, false);
    let mut next_send = 0u64;
    let mut next_status = 5_000_000u64;
    let mut next_outfit = 0u64;
    let (mut next_shot, mut shots) = (0u64, 0u64);
    // B112: aiming lasts until this time; each peer's last position (for --shoot-at).
    let mut aim_until = 0u64;
    let mut peer_pos: std::collections::HashMap<u8, [f64; 3]> = std::collections::HashMap::new();
    let mut shoot_at_missing_logged = false;
    // B108: the roster (id -> name) to find --hit-target, hits sent and hits taken (count, damage).
    let mut roster: std::collections::HashMap<u8, String> = std::collections::HashMap::new();
    let (mut next_hit, mut hits_sent, mut hits_taken, mut damage_taken) = (0u64, 0u64, 0u64, 0u64);
    let mut hit_missing_logged = false;
    // B99: ambient host id (0 = nobody), our reports, and what we received.
    let (mut ambient_host, mut next_ambient, mut ambient_sent, mut ambient_got) = (0u8, 0u64, 0u64, 0u64);
    let mut snaps = 0u64;
    // Distinct players heard from, by id -> last time seen (snapshots come in batches of 7).
    let mut seen: std::collections::HashMap<u8, u64> = std::collections::HashMap::new();
    let mut worst_age_ms = 0u16;
    let mut dead_seen: std::collections::HashMap<u8, bool> = std::collections::HashMap::new();
    // B114: each peer's last (weapon, flags), to log weapon and aiming/climbing/crouching changes.
    let mut gear_seen: std::collections::HashMap<u8, (u32, u16)> = std::collections::HashMap::new();
    // B125: the ride target's id and its car sightings (time, car or None on foot); whether we're in it now.
    let mut ride_hist: std::collections::VecDeque<(u64, Option<revived_net::proto::VehicleState>)> = std::collections::VecDeque::new();
    let (mut ride_id, mut riding, mut ride_missing_logged) = (None::<u8>, false, false);
    // The position last sent (the status line's "at"; B125: the car's when riding).
    let mut sent_pos = args.path.sample(0.0).pos;
    let code = loop {
        let t = now_us();
        if args.seconds > 0.0 && t as f64 / 1e6 >= args.seconds {
            send(&sock, &link.bye());
            log("done (--seconds reached)".into());
            break ExitCode::SUCCESS;
        }
        // B109: silent (crashed) from --vanish-at until --return-after, then a new client from a new port.
        if let (Some(j), Some(v), None) = (joined_at, args.vanish_at, vanished) {
            if !vanish_done && t >= j + (v * 1e6) as u64 {
                vanished = Some(t);
                vanish_done = true;
                log("vanished (--vanish-at): sending nothing, no Bye".into());
            }
        }
        if let Some(since) = vanished {
            while let Ok(Some(_)) = sock.recv() {}
            match args.return_after {
                Some(r) if t >= since + (r * 1e6) as u64 => {
                    match Socket::bind(bind) {
                        Ok(s) => sock = s,
                        Err(e) => log(format!("--return-after: can't open a new udp socket ({e}), reusing the old one")),
                    }
                    link = ClientLink::new(ClientConfig {
                        name: args.name.clone(),
                        password: args.password.clone(),
                        version: version(),
                        exe_sha256: args.exe,
                    });
                    (outq.0, inq.0) = (Vec::new(), Vec::new());
                    joined_at = None;
                    vanished = None;
                    log("back (--return-after): joining again from a new port".into());
                }
                _ => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    continue;
                }
            }
        }
        for p in outq.take_due(t) {
            send(&sock, &p);
        }
        let mut events = Vec::new();
        let (out, ev) = link.poll(t);
        for p in out {
            xmit!(p);
        }
        events.extend(ev);
        let mut arrived = Vec::new();
        loop {
            match sock.recv() {
                Ok(Some((p, from))) if from == args.server => {
                    if bad.active() {
                        if let Some(d) = bad.due(now_us()) {
                            inq.0.push((d, p));
                        }
                    } else {
                        arrived.push(p);
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => {
                    log(format!("recv error: {e}"));
                    break;
                }
            }
        }
        arrived.extend(inq.take_due(now_us()));
        for p in arrived {
            let (out, ev) = link.receive(p, now_us());
            for p in out {
                xmit!(p);
            }
            events.extend(ev);
        }
        let mut stop = None;
        for e in events {
            match e {
                LinkEvent::Joined { player_id, players } => {
                    joined_at = Some(now_us());
                    log(format!("joined as #{player_id}; already in: {players:?}"));
                    roster = players.iter().cloned().collect();
                    if let Some(text) = &args.chat {
                        link.send_event(Event::Chat { id: 0, text: text.clone() });
                    }
                    if args.ambient_host > 0 {
                        link.send_event(Event::AmbientOffer { on: true });
                    }
                }
                LinkEvent::Refused { reason, text } => {
                    log(format!("refused: {reason:?}: {text}"));
                    stop = Some(ExitCode::from(3));
                }
                LinkEvent::Snapshot { players, .. } => {
                    snaps += 1;
                    let t = now_us();
                    for p in &players {
                        let dead = p.state.has(revived_net::proto::flags::DEAD);
                        if dead_seen.insert(p.id, dead).is_none_or(|was| was != dead) && (dead || dead_seen.len() > 0) {
                            log(format!("peer #{} {} (health {})", p.id, if dead { "is dead" } else { "is alive" }, p.state.health));
                        }
                        let now = (p.state.weapon, p.state.flags);
                        for line in peer_changes(p.id, gear_seen.insert(p.id, now), now) {
                            log(line);
                        }
                        seen.insert(p.id, t);
                        peer_pos.insert(p.id, p.state.vehicle.as_ref().map_or(p.state.pos, |v| v.pos));
                        if ride_id == Some(p.id) {
                            ride_hist.push_back((t, p.state.vehicle));
                        }
                        worst_age_ms = worst_age_ms.max(p.age_ms);
                    }
                }
                LinkEvent::Event(Event::AmbientHost { id }) => {
                    ambient_host = id;
                    log(format!("ambient host is #{id}{}", if Some(id) == link.player_id() { " (us)" } else { "" }));
                }
                LinkEvent::Event(Event::Hit { id, damage, .. }) => {
                    hits_taken += 1;
                    damage_taken += u64::from(damage);
                    log(format!("hit by #{id} for {damage} (taken {hits_taken}, damage {damage_taken})"));
                }
                LinkEvent::Event(ev) => {
                    match &ev {
                        Event::Join { id, name } => {
                            roster.insert(*id, name.clone());
                        }
                        Event::Leave { id } => {
                            roster.remove(id);
                            peer_pos.remove(id);
                        }
                        _ => {}
                    }
                    log(format!("event: {ev:?}"))
                }
                LinkEvent::Ambient { entities, .. } => ambient_got += entities.len() as u64,
                LinkEvent::Voice { .. } => {}
                LinkEvent::Closed => {
                    log("server closed the session or went silent".into());
                    stop = Some(ExitCode::from(4));
                }
            }
        }
        if let Some(c) = stop {
            break c;
        }
        if let Some(j) = joined_at {
            let t = now_us();
            if t >= next_send {
                next_send = t + SEND_EVERY_US;
                let since = (t - j) as f64 / 1e6;
                let mut state = life_state(&args.path, args.die_at, args.respawn_after, since, &mut life);
                state.model = args.model;
                state.weapon = args.weapon;
                if let Some(every) = args.shoot_every {
                    let origin = [state.pos[0], state.pos[1], state.pos[2] + 1.4];
                    // B112: at the --shoot-at player's chest (1 m above its position), else along our heading.
                    let target = args.shoot_at.as_deref().and_then(|n| hit_target(n, &roster, link.player_id())).and_then(|id| peer_pos.get(&id).copied());
                    if args.shoot_at.is_some() && target.is_none() && !shoot_at_missing_logged {
                        shoot_at_missing_logged = true;
                        log(format!("--shoot-at {:?}: no position for it yet, shooting along the heading", args.shoot_at.as_deref().unwrap_or("")));
                    }
                    let (yaw, pitch, dir) = aim_at(origin, target.map(|p| [p[0], p[1], p[2] + 1.0]), state.heading);
                    let aiming = t + 500_000 >= next_shot || t < aim_until;
                    if aiming {
                        state.set(revived_net::proto::flags::AIMING, true);
                        state.heading = yaw;
                        state.aim = Some([yaw, pitch]);
                    }
                    if t >= next_shot {
                        next_shot = t + (every * 1e6) as u64;
                        aim_until = t + 500_000;
                        state.set(revived_net::proto::flags::FIRING, true);
                        link.send_event(Event::Shot { id: 0, origin, dir, weapon: args.weapon });
                        shots += 1;
                    }
                }
                if let Some((target, every, damage)) = &args.hit {
                    if t >= next_hit {
                        next_hit = t + (every * 1e6) as u64;
                        match hit_target(target, &roster, link.player_id()) {
                            Some(id) => {
                                link.send_event(Event::Hit { id: 0, target: id, damage: *damage });
                                hits_sent += 1;
                            }
                            None if !hit_missing_logged => {
                                hit_missing_logged = true;
                                log(format!("--hit-target {target:?}: not in the roster (yet)"));
                            }
                            None => {}
                        }
                    }
                }
                if let Some((m, from, to)) = args.vehicle {
                    if since >= from && since < to && state.vehicle.is_none() {
                        let h = state.heading;
                        let (sh, ch) = ((h / 2.0).sin(), (h / 2.0).cos());
                        state.set_vehicle(Some(revived_net::proto::VehicleState {
                            model: m,
                            seat: 0,
                            pos: state.pos,
                            rot: [0.0, 0.0, sh, ch],
                            vel: state.vel,
                            colours: args.colours,
                            ..Default::default()
                        }));
                    }
                }
                if let Some((target, seat, lag)) = &args.ride {
                    let id = hit_target(target, &roster, link.player_id());
                    if id != ride_id {
                        ride_id = id;
                        ride_hist.clear();
                    }
                    if id.is_none() && !ride_missing_logged {
                        ride_missing_logged = true;
                        log(format!("--ride-with {target:?}: not in the roster (yet)"));
                    }
                    let car = car_seen_at(&mut ride_hist, t, *lag);
                    if let (Some(id), Some(car)) = (id, car.as_ref()) {
                        state = ride_state(state, car, *seat);
                        if !riding {
                            log(format!("riding in #{id}'s car (model {:#x}, seat {seat}) at ({:.1}, {:.1}, {:.1})", car.model, car.pos[0], car.pos[1], car.pos[2]));
                        }
                    } else if riding {
                        log(format!("out of the car: --ride-with {target:?} is on foot or gone"));
                    }
                    riding = id.is_some() && car.is_some();
                }
                // RealGame tracks the player's position every call, on foot too.
                sent_pos = state.pos;
                let tracked = vel_track.update(state.pos, t);
                client_shaped(&mut state, args.shape, tracked);
                if let Some(p) = link.send_state(state, t) {
                    xmit!(p);
                }
                if args.ambient_host > 0 && ambient_host != 0 && Some(ambient_host) == link.player_id() && t >= next_ambient {
                    next_ambient = t + 200_000;
                    let secs = (t - j) as f64 / 1e6;
                    let cars = if args.ambient_paths.is_empty() {
                        fake_traffic(state.pos, args.ambient_host, secs, &args.ambient_models, args.ambient_swap_every)
                    } else {
                        path_traffic(&args.ambient_paths, args.ambient_host, secs, &args.ambient_models)
                    };
                    ambient_sent += cars.len() as u64;
                    for p in link.send_ambient(&cars, t) {
                        xmit!(p);
                    }
                }
            }
            if !args.outfit.is_empty() && t >= next_outfit {
                next_outfit = t + 10_000_000;
                link.send_event(Event::Outfit { id: 0, items: args.outfit.clone() });
            }
            if t >= next_status {
                next_status = t + 5_000_000;
                let s = sent_pos;
                seen.retain(|_, last| t.saturating_sub(*last) < 1_000_000);
                let others = seen.len();
                let age = std::mem::take(&mut worst_age_ms);
                let rtt = link.clock().best().map(|s| format!("{:.1} ms", s.rtt_us as f64 / 1000.0)).unwrap_or("-".into());
                log(format!(
                    "at ({:.1}, {:.1}, {:.1}); {snaps} snapshots, {others} others (last 1 s), worst state age {age} ms, rtt {rtt}, {} packets unacked, {} dropped by --loss, {} shots sent, hits sent {hits_sent} taken {hits_taken} (damage {damage_taken}), ambient host #{ambient_host} sent {ambient_sent} got {ambient_got}{}",
                    s[0],
                    s[1],
                    s[2],
                    link.conn().stats.sent.saturating_sub(link.conn().stats.acked),
                    bad.dropped,
                    shots,
                    match (args.ride.is_some(), riding, ride_id) {
                        (false, ..) => String::new(),
                        (true, true, Some(id)) => format!(", riding in #{id}'s car"),
                        (true, ..) => ", not riding".to_string(),
                    }
                ));
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    code
}

/// B108: `--hit-target` as a player id (a number) or a name in the roster; never ourselves.
/// B114: log lines for a peer whose held weapon or aiming/climbing/crouching flags changed since `prev`
/// (None = first snapshot of it: only what's set is logged).
fn peer_changes(id: u8, prev: Option<(u32, u16)>, now: (u32, u16)) -> Vec<String> {
    use revived_net::proto::flags;
    let mut out = Vec::new();
    let (was_weapon, was_flags) = prev.unwrap_or((0, 0));
    if now.0 != was_weapon {
        out.push(format!("peer #{id} weapon {was_weapon:#x} -> {:#x}", now.0));
    }
    for (bit, name) in [(flags::AIMING, "aiming"), (flags::CLIMBING, "climbing"), (flags::CROUCHING, "crouching")] {
        let (was, is) = (was_flags & bit != 0, now.1 & bit != 0);
        if was != is {
            out.push(format!("peer #{id} {name} {}", if is { "on" } else { "off" }));
        }
    }
    out
}

/// B112: yaw (as `heading`), pitch and unit direction from `origin` to `target`; with no target (or one on top
/// of us), along `heading` slightly downward, as before B112.
fn aim_at(origin: [f64; 3], target: Option<[f64; 3]>, heading: f32) -> (f32, f32, [f32; 3]) {
    let (yaw, pitch) = match target {
        Some(p) => {
            let d = [p[0] - origin[0], p[1] - origin[1], p[2] - origin[2]];
            let flat = (d[0] * d[0] + d[1] * d[1]).sqrt();
            if flat < 0.1 {
                (heading, -0.1)
            } else {
                ((-d[0]).atan2(d[1]) as f32, d[2].atan2(flat) as f32)
            }
        }
        None => (heading, -0.1),
    };
    let (sy, cy) = yaw.sin_cos();
    let (sp, cp) = pitch.sin_cos();
    (yaw, pitch, [-sy * cp, cy * cp, sp])
}

/// B125: the passenger's state: `own` moved into `car` (the driver's vehicle part as the bot saw it) at `seat`.
/// Position, velocity and heading follow the car; health, model, weapon and the other flags stay the bot's own.
fn ride_state(own: revived_net::proto::PlayerState, car: &revived_net::proto::VehicleState, seat: u8) -> revived_net::proto::PlayerState {
    let mut s = own;
    s.pos = car.pos;
    s.vel = car.vel;
    s.heading = 2.0 * car.rot[2].atan2(car.rot[3]);
    s.set_vehicle(Some(revived_net::proto::VehicleState { seat, ..*car }));
    s
}

/// B125: the driver's car as seen `lag_us` before `now` (the newest sighting at or before then), from a history
/// of (time seen, car or None on foot), oldest first. Drops sightings older than the one returned.
fn car_seen_at(hist: &mut std::collections::VecDeque<(u64, Option<revived_net::proto::VehicleState>)>, now: u64, lag_us: u64) -> Option<revived_net::proto::VehicleState> {
    let when = now.saturating_sub(lag_us);
    while hist.len() > 1 && hist[1].0 <= when {
        hist.pop_front();
    }
    match hist.front() {
        Some((t, car)) if *t <= when => *car,
        _ => None,
    }
}

fn hit_target(target: &str, roster: &std::collections::HashMap<u8, String>, me: Option<u8>) -> Option<u8> {
    let id = match target.parse::<u8>() {
        Ok(id) => Some(id),
        Err(_) => roster.iter().filter(|(_, n)| n.as_str() == target).map(|(&id, _)| id).min(),
    };
    id.filter(|&id| id != 0 && Some(id) != me)
}

#[cfg(test)]
mod tests {
    use super::*;
    use revived_net::proto::{PlayerState, VehicleState};

    fn driving(vel: [f32; 3]) -> PlayerState {
        let mut s = PlayerState { pos: [10.0, 0.0, 0.0], vel, ..Default::default() };
        s.set_vehicle(Some(VehicleState { model: 7, seat: 0, pos: s.pos, rot: [0.0, 0.0, 0.0, 1.0], vel, ..Default::default() }));
        s
    }

    #[test]
    fn ride_state_puts_the_bot_in_the_drivers_car_at_its_seat() {
        let car = driving([25.0, 0.0, 0.0]).vehicle.unwrap();
        let mut car = VehicleState { rot: [0.0, 0.0, (0.5f32).sin(), (0.5f32).cos()], colours: Some([1, 2, 3, 4]), ..car };
        car.pos = [100.0, 50.0, 3.0];
        let own = PlayerState { pos: [0.0; 3], health: 100, model: 9, weapon: 5, ..Default::default() };
        let s = ride_state(own, &car, 1);
        let v = s.vehicle.unwrap();
        assert_eq!((v.model, v.seat, v.pos, v.vel, v.colours), (7, 1, [100.0, 50.0, 3.0], [25.0, 0.0, 0.0], Some([1, 2, 3, 4])));
        assert!(s.in_vehicle() && s.has(revived_net::proto::flags::IN_VEHICLE));
        assert_eq!((s.pos, s.vel, s.health, s.model, s.weapon), ([100.0, 50.0, 3.0], [25.0, 0.0, 0.0], 100, 9, 5));
        assert!((s.heading - 1.0).abs() < 1e-5, "heading {}", s.heading);
    }

    #[test]
    fn car_seen_at_uses_the_sighting_lag_ago_and_follows_the_driver_out() {
        use std::collections::VecDeque;
        let at = |x: f64| Some(VehicleState { pos: [x, 0.0, 0.0], ..Default::default() });
        let mut h: VecDeque<_> = [(0, at(0.0)), (100_000, at(2.5)), (200_000, at(5.0)), (300_000, None)].into();
        // No lag: the newest sighting, which is "on foot".
        assert_eq!(car_seen_at(&mut h.clone(), 300_000, 0), None);
        // 150 ms lag at 300 ms: the 100 ms sighting; older ones are dropped, the rest kept.
        assert_eq!(car_seen_at(&mut h, 300_000, 150_000).unwrap().pos[0], 2.5);
        assert_eq!(h.len(), 3);
        // Nothing seen that long ago yet.
        let mut fresh: VecDeque<_> = [(500_000, at(1.0))].into();
        assert_eq!(car_seen_at(&mut fresh, 600_000, 200_000), None);
        assert_eq!(car_seen_at(&mut fresh, 700_000, 200_000).unwrap().pos[0], 1.0);
        assert_eq!(car_seen_at(&mut VecDeque::new(), 1, 0), None);
    }

    #[test]
    fn ride_flags_parse_and_refuse_the_drivers_seat() {
        let a = |v: &[&str]| parse_args(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let r = a(&["--ride-with", "choccy"]).unwrap().ride.unwrap();
        assert_eq!(r, ("choccy".to_string(), 2, 0));
        let r = a(&["--ride-with", "3", "--ride-seat", "2", "--ride-lag-ms", "250"]).unwrap().ride.unwrap();
        assert_eq!(r, ("3".to_string(), 2, 250_000));
        assert!(a(&["--ride-with", "x", "--ride-seat", "0"]).is_err());
        assert!(a(&[]).unwrap().ride.is_none());
    }

    #[test]
    fn peer_changes_logs_weapon_and_flag_edges_only() {
        use revived_net::proto::flags;
        assert!(peer_changes(1, None, (0, 0)).is_empty());
        assert_eq!(peer_changes(1, None, (0x39e0_c0cd, 0)), ["peer #1 weapon 0x0 -> 0x39e0c0cd"]);
        assert_eq!(
            peer_changes(1, Some((0x39e0_c0cd, 0)), (0xd5dc_4865, flags::AIMING)),
            ["peer #1 weapon 0x39e0c0cd -> 0xd5dc4865", "peer #1 aiming on"]
        );
        assert!(peer_changes(1, Some((7, flags::AIMING | flags::RAGDOLL)), (7, flags::AIMING)).is_empty());
        assert_eq!(
            peer_changes(2, Some((7, flags::AIMING)), (7, flags::CROUCHING | flags::CLIMBING)),
            ["peer #2 aiming off", "peer #2 climbing on", "peer #2 crouching on"]
        );
    }

    #[test]
    fn hit_target_takes_an_id_or_a_roster_name_but_never_us() {
        let roster: std::collections::HashMap<u8, String> = [(2, "alice".to_string()), (3, "bot2".to_string())].into();
        assert_eq!(hit_target("alice", &roster, Some(1)), Some(2));
        assert_eq!(hit_target("3", &roster, Some(1)), Some(3));
        assert_eq!(hit_target("9", &roster, Some(1)), Some(9), "an id needn't be in the roster");
        assert_eq!(hit_target("nobody", &roster, Some(1)), None);
        assert_eq!(hit_target("1", &roster, Some(1)), None, "not ourselves");
        assert_eq!(hit_target("0", &roster, Some(1)), None);
        let a = parse_args(&["--hit-target".into(), "alice".into(), "--hit-damage".into(), "40".into()]).unwrap();
        assert_eq!(a.hit, Some(("alice".to_string(), 1.0, 40)));
    }

    #[test]
    fn client_shape_keeps_transform_and_sets_velocity_by_build() {
        for (shape, want) in [(Shape::Bot, [15.0, 0.0, 0.0]), (Shape::Client, [14.0, 1.0, 0.0]), (Shape::Client034, [0.0; 3])] {
            let mut s = driving([15.0, 0.0, 0.0]);
            s.vehicle.as_mut().unwrap().angvel = [0.0, 0.0, 0.5];
            let before = s.vehicle.unwrap();
            client_shaped(&mut s, shape, [14.0, 1.0, 0.0]);
            let v = s.vehicle.unwrap();
            assert_eq!((v.model, v.seat, v.pos, v.rot), (before.model, before.seat, before.pos, before.rot));
            assert_eq!(v.vel, want, "{shape:?}");
            assert_eq!(v.angvel, if shape == Shape::Bot { [0.0, 0.0, 0.5] } else { [0.0; 3] }, "{shape:?}");
        }
        // On foot nothing changes.
        let mut foot = PlayerState { vel: [3.0, 0.0, 0.0], ..Default::default() };
        client_shaped(&mut foot, Shape::Client, [9.0, 0.0, 0.0]);
        assert_eq!(foot.vel, [3.0, 0.0, 0.0]);
    }

    /// RealGame::track_velocity on a straight 15 m/s drive sent every 50 ms: settles on 15 m/s within ~0.3 s;
    /// a teleport reads as 0, then it recovers.
    #[test]
    fn vel_track_follows_position_deltas() {
        let mut tr = VelTrack::default();
        let mut x = 0.0;
        let mut v = [0.0; 3];
        for k in 0..20u64 {
            v = tr.update([x, 5.0, 0.0], k * SEND_EVERY_US);
            x += 15.0 * 0.05;
            if k == 6 {
                assert!((v[0] - 15.0).abs() < 0.5, "after 0.3 s: {v:?}");
            }
        }
        assert!((v[0] - 15.0).abs() < 0.01 && v[1].abs() < 1e-6, "{v:?}");
        // Teleport 500 m in one step.
        assert_eq!(tr.update([x + 500.0, 5.0, 0.0], 20 * SEND_EVERY_US), [0.0; 3]);
        // Same time stamp twice: no division by ~0, the last value stands.
        assert_eq!(tr.update([x + 501.0, 5.0, 0.0], 20 * SEND_EVERY_US), [0.0; 3]);
    }

    /// B101: the receiver's InterpBuffer extrapolates a car along `vehicle.vel`. A 0.0.34-shaped car (vel 0)
    /// stands still past the newest snapshot; bot- and 0.0.35-client-shaped ones keep moving.
    #[test]
    fn client_shaped_car_in_extrapolation() {
        for (shape, moved) in [(Shape::Bot, true), (Shape::Client, true), (Shape::Client034, false)] {
            let mut b = revived_net::InterpBuffer::new();
            let mut s = driving([15.0, 0.0, 0.0]);
            client_shaped(&mut s, shape, [15.0, 0.0, 0.0]);
            b.push(1_000_000, s);
            let (out, _) = b.sample(1_000_000 + 100_000 + 200_000).unwrap(); // 200 ms past it
            let x = out.vehicle.unwrap().pos[0];
            assert_eq!(x > 12.0, moved, "{shape:?}: x={x}");
        }
    }

    #[test]
    fn vehicle_shape_flag() {
        let a = |v: &[&str]| parse_args(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(a(&[]).unwrap().shape, Shape::Bot);
        assert_eq!(a(&["--vehicle-shape", "client"]).unwrap().shape, Shape::Client);
        assert_eq!(a(&["--vehicle-shape", "client-0.0.34"]).unwrap().shape, Shape::Client034);
        assert!(a(&["--vehicle-shape", "real"]).is_err());
    }

    #[test]
    fn vehicle_colours_flag() {
        let a = |v: &[&str]| parse_args(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(a(&[]).unwrap().colours, None);
        assert_eq!(a(&["--vehicle-colours", "12, 0,111,156"]).unwrap().colours, Some([12, 0, 111, 156]));
        assert!(a(&["--vehicle-colours", "1,2,3"]).is_err());
        assert!(a(&["--vehicle-colours", "1,2,3,256"]).is_err());
    }

    #[test]
    fn fake_traffic_models_cycle_and_key_0_swaps() {
        let models = [0xA, 0xB, 0xC];
        let at = |t: f64| fake_traffic([0.0; 3], 4, t, &models, Some(2.0));
        let (a, b) = (at(1.9), at(2.1));
        assert_eq!(a.iter().map(|e| e.model).collect::<Vec<_>>(), vec![0xA, 0xB, 0xC, 0xA]);
        assert_eq!((b[0].key, b[0].model), (0, 0xB), "key 0 is now another model");
        let d = ((a[0].pos[0] - b[0].pos[0]).powi(2) + (a[0].pos[1] - b[0].pos[1]).powi(2)).sqrt();
        assert!(d > 30.0, "and somewhere else on its ring: {d}");
        assert_eq!(b[1].model, 0xB, "other keys keep theirs");
        assert!(fake_traffic([0.0; 3], 2, 5.0, &[], None).iter().all(|e| e.model == 0));
    }

    #[test]
    fn aim_at_points_at_the_target_or_along_the_heading() {
        // Target due west (-x), 10 m away and 1 m lower: heading +90 degrees, pitch slightly down.
        let (yaw, pitch, dir) = aim_at([0.0, 0.0, 1.4], Some([-10.0, 0.0, 0.4]), 0.0);
        assert!((yaw - std::f32::consts::FRAC_PI_2).abs() < 1e-5, "{yaw}");
        assert!((pitch - (-1.0f32).atan2(10.0)).abs() < 1e-5);
        assert!((dir[0] + pitch.cos()).abs() < 1e-5 && dir[1].abs() < 1e-5 && dir[2] < 0.0, "{dir:?}");
        // No target: the old shot (heading, slightly down).
        let (yaw, pitch, dir) = aim_at([0.0; 3], None, 1.0);
        assert_eq!((yaw, pitch), (1.0, -0.1));
        let n = (dir[0] * dir[0] + dir[1] * dir[1] + dir[2] * dir[2]).sqrt();
        assert!((n - 1.0).abs() < 1e-5);
        assert_eq!(aim_at([0.0; 3], Some([0.0, 0.0, 5.0]), 2.0).0, 2.0, "straight above us: keep the heading");
    }

    #[test]
    fn path_traffic_follows_the_files_spread_out() {
        let road = Path::parse("0 0 0 5 0 0 1234 0 0 0 0 0 1\n10 100 0 5 0 0 1234 0 0 0 0 0 1\n").unwrap();
        let walk = Path::parse("0 50 50 5 0 1\n10 50 60 5 0 1\n").unwrap();
        let paths = [road, walk];
        let cars = path_traffic(&paths, 4, 1.0, &[0xAB]);
        assert_eq!(cars.iter().map(|e| e.key).collect::<Vec<_>>(), vec![0, 1, 2, 3]);
        assert_eq!((cars[0].pos[0], cars[0].model), (10.0, 1234), "1 s along the road, the file's car");
        assert!((cars[0].vel[0] - 10.0).abs() < 1e-4);
        assert_eq!((cars[1].pos[1], cars[1].model), (51.0, 0xAB), "walk file: --ambient-models");
        assert_eq!(cars[2].pos[0], 80.0, "second car on the road starts 7 s later");
        assert!(path_traffic(&[], 3, 0.0, &[]).is_empty());
    }

    #[test]
    fn load_paths_reads_a_folder_and_refuses_an_empty_one() {
        let d = std::env::temp_dir().join(format!("revived-b113-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert!(load_paths(&d).is_err());
        std::fs::write(d.join("b.txt"), "0 0 0 0 0 0\n1 1 0 0 0 0\n").unwrap();
        std::fs::write(d.join("a.txt"), "0 5 0 0 0 0\n1 6 0 0 0 0\n").unwrap();
        let p = load_paths(&d).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].sample(0.0).pos[0], 5.0, "sorted by name");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
