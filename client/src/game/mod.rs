//! The `GameApi` contract between the client core (Agent B) and the game (Agent A).
//!
//! **This file is owned by Agent B** (docs/AGENTS.md §4). Agent A implements the trait in other
//! files under `client/src/game/`. To change the trait, file a board task `B<n> GameApi: ...`.
//! New methods get a default body that returns `None` (or does nothing), so a trait change never
//! breaks Agent A's build.
//!
//! The mock lives in `crate::core::mock` (Agent B's folder).

#[cfg(windows)]
pub mod blips;
#[cfg(windows)]
pub mod dedicated;
#[cfg(windows)]
pub mod menu;
pub mod mem;
pub mod puppet;
pub mod real;
pub mod trace;
pub mod vehicle;

pub use revived_proto::{AmbientEntity, PlayerState};

/// The local player's life as the game-frame tick last read it (A74 death sync): bits 0..7 health
/// in percent (0..=100), bit 8 dead/dying, bit 15 valid. Written by `dedicated`, read by `real`.
pub static LOCAL_LIFE: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
pub const LIFE_DEAD: u16 = 1 << 8;
/// The local player's 64-bit model hash (A77), written by `dedicated`, sent as its low 32 bits.
pub static LOCAL_MODEL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The local player's held weapon hash (0 = none) and aiming bit (A78), written by `dedicated`,
/// sent in PlayerState.weapon / flags::AIMING: bits 0..32 weapon, bit 32 aiming, bit 63 valid.
/// A105: the local aim, set while aiming: bit 63 valid, bits 16..48 yaw (f32 bits, heading convention),
/// bits 0..8 the pitch byte (0 = unknown, else 128 + degrees * 1.4).
pub static LOCAL_AIM: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub fn pitch_byte(pitch_rad: f32) -> u8 {
    (128.0 + pitch_rad.to_degrees().clamp(-89.0, 89.0) * 1.4).round().clamp(1.0, 255.0) as u8
}
pub fn pitch_of(byte: u8) -> Option<f32> {
    (byte != 0).then(|| ((byte as f32 - 128.0) / 1.4).to_radians())
}
/// A102: state flag bits used until the protocol names them (B116).
pub const FLAG_CLIMBING: u16 = 1 << 9;
pub const FLAG_CROUCHING: u16 = 1 << 10;
/// A100: the server's game clock from its last `Event::Clock`: `(count << 16) | minutes`, 0 = none yet.
pub static SERVER_CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static LOCAL_WEAPON: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// A96 test switch (command file `strict on|off`): the old rule, where any
/// camera but the gameplay one means "not in the world".
pub static IN_WORLD_STRICT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// A78/B103: shots the local player fired (origin, direction, weapon), filled by the game, sent as
/// Event::Shot by the session.
pub static LOCAL_SHOTS: std::sync::Mutex<Vec<([f64; 3], [f32; 3], u32)>> = std::sync::Mutex::new(Vec::new());
/// A78/B103: shots other players fired (shooter id, origin, direction, weapon), filled by the
/// session from Event::Shot, played by the game on the shooter's body.
pub static REMOTE_SHOTS: std::sync::Mutex<Vec<(u8, [f64; 3], [f32; 3], u32)>> = std::sync::Mutex::new(Vec::new());
/// A79: hits the local player's shots did to other players' bodies (target id, damage in the
/// game's health units), filled by the game, to be sent as Event::Hit by the session (B108).
pub static LOCAL_HITS: std::sync::Mutex<Vec<(u8, u16)>> = std::sync::Mutex::new(Vec::new());
/// A79: hits other players report on us (shooter id, damage), filled by the session from
/// Event::Hit (B108), applied to the local player by the game.
pub static REMOTE_HITS: std::sync::Mutex<Vec<(u8, u16)>> = std::sync::Mutex::new(Vec::new());
/// A80/B111: outfits of ambient peds the host reported (key, items), each sent once by the host's
/// game; the session sends them as an ambient-outfit event (B111).
pub static AMBIENT_OUTFITS_OUT: std::sync::Mutex<Vec<(u16, Vec<[u32; 2]>)>> = std::sync::Mutex::new(Vec::new());
/// A114: vehicle part states to send: (key, [doors open, doors broken, tyres burst, windows gone, body health / 4, engine health / 4]); key 0 is
/// the car the local player sits in, any other key one of our ambient vehicles (world host).
pub static VEHICLE_STATUS_OUT: std::sync::Mutex<Vec<(u16, [u8; 6])>> = std::sync::Mutex::new(Vec::new());
/// A114: vehicle part states received: (player id or 0 for the host's ambient vehicle, key, bits).
pub static VEHICLE_STATUS_IN: std::sync::Mutex<Vec<(u8, u16, [u8; 6])>> = std::sync::Mutex::new(Vec::new());
/// A116: what our ambient peds do with a gun, for the players who follow us (key, weapon, target player,
/// flags, shot counter), and what the host we follow sent about its peds.
pub static AMBIENT_COMBAT_OUT: std::sync::Mutex<Vec<(u16, u32, u8, u8, u8)>> = std::sync::Mutex::new(Vec::new());
pub static AMBIENT_COMBAT_IN: std::sync::Mutex<Vec<(u16, u32, u8, u8, u8)>> = std::sync::Mutex::new(Vec::new());
/// A114: the parts fitted to vehicles, to send (key 0 = the car we sit in, else our ambient vehicle as a host)
/// and received (player id or 0 for the host's ambient vehicle, key, item hashes).
pub static VEHICLE_LOOK_OUT: std::sync::Mutex<Vec<(u16, Vec<u32>)>> = std::sync::Mutex::new(Vec::new());
pub static VEHICLE_LOOK_IN: std::sync::Mutex<Vec<(u8, u16, Vec<u32>)>> = std::sync::Mutex::new(Vec::new());
/// A116: our wanted level when it is due to be sent, and other players' (player id, level).
pub static WANTED_OUT: std::sync::Mutex<Option<u8>> = std::sync::Mutex::new(None);
pub static WANTED_IN: std::sync::Mutex<Vec<(u8, u8)>> = std::sync::Mutex::new(Vec::new());
/// A113: the title's weather here (previous type, next type, blend 0..1), read by the game side every second.
pub static LOCAL_WEATHER: std::sync::Mutex<Option<(u32, u32, f32)>> = std::sync::Mutex::new(None);
/// A113: the weather authority's weather, waiting for the game side to set it.
pub static WEATHER_IN: std::sync::Mutex<Option<(u32, u32, f32)>> = std::sync::Mutex::new(None);
/// A110: copies of the host's ambient peds that died on this client (keys), for the session to report.
/// A123: world objects that broke / were looted here (model, place, state bits), for the session to send; and
/// the ones other players reported, for the game side to apply.
/// A137: chat lines (and server commands such as `/passive on`) the game wants sent; drained by the session.
pub static CHAT_OUT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
/// A137: the newest chat lines for the F8 menu: (sender id, 0 = the server; text), oldest first, at most 8.
pub static CHAT_LINES: std::sync::Mutex<std::collections::VecDeque<(u8, String)>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
/// A137: each player's PvP state from the server (Event::PvpState): id -> (flags, team). Ours included.
pub static PVP_IN: std::sync::Mutex<std::collections::BTreeMap<u8, (u8, u8)>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
/// A137: our player id on the server (0 = not joined).
pub static LOCAL_ID: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// MyVived (PROTO 1): outgoing plugin RPCs from client scripts (`plugin`, `channel`, `payload`).
pub static PLUGIN_RPCS_OUT: std::sync::Mutex<Vec<(String, String, Vec<u8>)>> = std::sync::Mutex::new(Vec::new());
/// MyVived (PROTO 1): incoming plugin RPCs from the server (`plugin`, `channel`, `payload`).
pub static PLUGIN_RPCS_IN: std::sync::Mutex<Vec<(String, String, Vec<u8>)>> = std::sync::Mutex::new(Vec::new());
/// MyVived (PROTO 1): incoming replicated StateBag updates `(scope, target, key, value)`.
pub static STATE_BAGS_IN: std::sync::Mutex<Vec<(u8, u16, String, Vec<u8>)>> = std::sync::Mutex::new(Vec::new());
/// MyVived (PROTO 1): incoming built-in server-to-client plugin actions `(action, payload)`.
pub static CLIENT_ACTIONS_IN: std::sync::Mutex<Vec<(u8, Vec<u8>)>> = std::sync::Mutex::new(Vec::new());
/// MyVived (PROTO 1): latest resource manifest notice `(http_port, token, hash)`.
pub static RESOURCE_MANIFEST_IN: std::sync::Mutex<Option<(u16, [u8; 16], [u8; 32])>> = std::sync::Mutex::new(None);
/// MyVived (Phase 2): resolved server IP set by `core::entry`, used by the HTTP resource downloader.
pub static SERVER_IP: std::sync::Mutex<Option<std::net::IpAddr>> = std::sync::Mutex::new(None);
/// MyVived (Phase 2 -> Phase 3): UI commands emitted by client Luau scripts for the NUI thread.
pub static UI_COMMANDS_OUT: std::sync::Mutex<Vec<crate::plugins::UiCommand>> = std::sync::Mutex::new(Vec::new());
/// MyVived (Phase 3 -> Phase 2): messages posted by WebView2 UIs back to client Luau `(plugin, channel, json)`.
pub static UI_MESSAGES_IN: std::sync::Mutex<Vec<(String, String, Vec<u8>)>> = std::sync::Mutex::new(Vec::new());
/// MyVived (Phase 2 -> Phase 3): latest verified `SyncedBundle` published for the NUI asset router.
pub static UI_BUNDLE_IN: std::sync::Mutex<Option<revived_resources::http::SyncedBundle>> = std::sync::Mutex::new(None);

/// MyVived (Phase 4): lightweight 3D spatial snapshot published by `Session` for the voice mixer.
#[derive(Clone, Debug, Default)]
pub struct VoiceSpatialSnap {
    pub listener_pos: [f64; 3],
    pub listener_right: [f32; 3],
    pub peers: std::collections::BTreeMap<u8, [f64; 3]>,
}
pub static VOICE_SPATIAL: std::sync::Mutex<VoiceSpatialSnap> = std::sync::Mutex::new(VoiceSpatialSnap {
    listener_pos: [0.0; 3],
    listener_right: [1.0, 0.0, 0.0],
    peers: std::collections::BTreeMap::new(),
});
/// MyVived (Phase 4): incoming voice frames `(sender, seq, flags, channel, adpcm_bytes)` net -> audio.
pub static VOICE_IN: std::sync::Mutex<std::collections::VecDeque<(u8, u16, u8, u16, Vec<u8>)>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
/// MyVived (Phase 4): outgoing voice frames `(seq, flags, channel, adpcm_bytes)` audio -> net.
pub static VOICE_OUT: std::sync::Mutex<std::collections::VecDeque<(u16, u8, u16, Vec<u8>)>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
/// MyVived (Phase 4): remote player ids currently speaking (published by the audio mixer for HUD/tags).
pub static VOICE_TALKING: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
pub static OBJECTS_OUT: std::sync::Mutex<Vec<(u32, [f32; 3], u8)>> = std::sync::Mutex::new(Vec::new());
pub static OBJECTS_IN: std::sync::Mutex<Vec<(u32, [f32; 3], u8)>> = std::sync::Mutex::new(Vec::new());
pub static AMBIENT_KILLS_OUT: std::sync::Mutex<Vec<(u16, u8)>> = std::sync::Mutex::new(Vec::new());
/// A110: as host, peds of ours (keys) whose copy died on another client: the game kills them.
pub static AMBIENT_KILLS_IN: std::sync::Mutex<Vec<(u16, u8)>> = std::sync::Mutex::new(Vec::new());
/// A80/B111: the host's ambient ped outfits by key, filled by the session; cleared on a host change.
pub static AMBIENT_OUTFITS_IN: std::sync::Mutex<std::collections::BTreeMap<u16, Vec<[u32; 2]>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
/// The local player's outfit items `[hash, variant]` (A77), refreshed by `dedicated`; the session
/// sends it when it changes and every 10 s.
pub static LOCAL_OUTFIT: std::sync::Mutex<Vec<[u32; 2]>> = std::sync::Mutex::new(Vec::new());
/// Remote players' outfits by player id (A77), filled by the session from `Event::Outfit`.
pub static REMOTE_OUTFITS: std::sync::Mutex<std::collections::BTreeMap<u8, Vec<[u32; 2]>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
pub const LIFE_VALID: u16 = 1 << 15;

/// Handle for a remote player's puppet ped, handed out by [`GameApi::puppet_create`].
/// Opaque to the core: Agent A decides what the number means.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PuppetId(pub u32);

/// The active camera, read once a frame, for name tags and distance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    /// Camera position, world metres.
    pub pos: [f64; 3],
    /// View-projection matrix, **camera-relative** (the camera's translation removed, so f32 keeps
    /// its precision far from the origin). Row-major, row-vector convention as in Direct3D:
    /// `clip = [x - pos.x, y - pos.y, z - pos.z, 1] * view_proj`.
    pub view_proj: [[f32; 4]; 4],
}

impl Camera {
    /// Projects a world point to normalised screen coordinates: `[0, 0]` top-left, `[1, 1]`
    /// bottom-right. Points off screen give values outside 0..1 (useful for edge arrows).
    /// `None` if the point is behind the camera.
    pub fn project(&self, world: [f64; 3]) -> Option<[f32; 2]> {
        let rel = [
            (world[0] - self.pos[0]) as f32,
            (world[1] - self.pos[1]) as f32,
            (world[2] - self.pos[2]) as f32,
            1.0,
        ];
        let m = &self.view_proj;
        let mut clip = [0.0f32; 4];
        for (col, out) in clip.iter_mut().enumerate() {
            *out = (0..4).map(|row| rel[row] * m[row][col]).sum();
        }
        if clip[3] <= 1e-6 {
            return None;
        }
        let ndc_x = clip[0] / clip[3];
        let ndc_y = clip[1] / clip[3];
        Some([(ndc_x + 1.0) * 0.5, (1.0 - ndc_y) * 0.5])
    }

    /// Straight-line distance from the camera, metres.
    pub fn distance(&self, world: [f64; 3]) -> f64 {
        let d = [world[0] - self.pos[0], world[1] - self.pos[1], world[2] - self.pos[2]];
        (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt()
    }
}

/// Everything the client core needs from the game.
///
/// **Every method is called on the game thread**, from the core's once-a-frame tick, and must be
/// cheap: the whole tick has a 0.3 ms budget. Readers return `None` when the value can't be read
/// right now (loading, menus, a pointer not set up yet) rather than guessing.
pub trait GameApi {
    /// Called once a frame before anything else. False = not in the world (loading, title
    /// screen); the core then skips the rest of the frame.
    fn in_world(&self) -> bool;

    /// The local player's state, as it goes on the wire (docs/protocol.md `PlayerState`).
    fn local_state(&self) -> Option<PlayerState>;

    /// The active camera, for name tags.
    fn camera(&self) -> Option<Camera>;

    /// Where a world point sits on the pause map, in normalised screen coordinates (as
    /// [`Camera::project`]). `None` if the map is closed.
    fn map_to_screen(&self, world: [f64; 3]) -> Option<[f32; 2]>;

    /// Creates (or borrows) a ped for a remote player. `model` is a ped model hash; 0 = default.
    /// `None` if it can't be done this frame; the core retries on a later frame.
    fn puppet_create(&mut self, model: u32) -> Option<PuppetId>;

    /// Drives a puppet towards `state`. `dt` is seconds since the last call for this puppet.
    /// An unknown or removed id is ignored.
    fn puppet_apply(&mut self, id: PuppetId, state: &PlayerState, dt: f32);

    /// Removes a puppet (or hands a borrowed ped back). An unknown id is ignored.
    fn puppet_remove(&mut self, id: PuppetId);

    /// Applies the server's world state. `None` leaves that part as it is.
    /// `clock_minutes` is minutes since midnight (0..1440); `weather` is a weather type hash.
    fn set_world(&mut self, clock_minutes: Option<u32>, weather: Option<u32>);

    /// B99/A80: the ambient host changed. `host` is its player id (0 = nobody, ambient sync off);
    /// `is_me` = we are the host now: keep our own traffic and report it. Otherwise, with a host,
    /// hide our own ambient population near players and show the host's (`ambient_apply`).
    fn ambient_host(&mut self, _host: u8, _is_me: bool) {}

    /// B99/A80, host only, at 5 Hz: our ambient vehicles and peds near any player (nearest first;
    /// the core sends at most `MAX_AMBIENT_REPORT`). `key` must be stable while the entity exists.
    fn ambient_report(&mut self) -> Vec<AmbientEntity> {
        Vec::new()
    }

    /// B99/A80, not the host: one relay message of the host's entities near us (up to 36 per relay,
    /// in messages of 12, all with the same `server_time_us`). An entity no message has carried for
    /// ~1 s is gone. Called on the tick thread, as the messages arrive.
    fn ambient_apply(&mut self, _server_time_us: u64, _entities: &[AmbientEntity]) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity_camera() -> Camera {
        let mut m = [[0.0f32; 4]; 4];
        // x -> x, y -> y, z (forward) -> w: a simple perspective with the camera looking down +z.
        m[0][0] = 1.0;
        m[1][1] = 1.0;
        m[2][3] = 1.0;
        Camera { pos: [1000.0, 2000.0, 30.0], view_proj: m }
    }

    #[test]
    fn project_centre_edges_and_behind() {
        let cam = identity_camera();
        assert_eq!(cam.project([1000.0, 2000.0, 40.0]), Some([0.5, 0.5]));
        let up_left = cam.project([990.0, 2010.0, 40.0]).unwrap();
        assert_eq!(up_left, [0.0, 0.0]);
        assert!(cam.project([1000.0, 2000.0, 20.0]).is_none());
        let off = cam.project([1030.0, 2000.0, 40.0]).unwrap();
        assert!(off[0] > 1.0);
    }

    #[test]
    fn distance_is_euclidean() {
        let cam = identity_camera();
        assert_eq!(cam.distance([1003.0, 2004.0, 30.0]), 5.0);
    }
}
